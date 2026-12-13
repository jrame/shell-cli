//! One-shot SSH commands: pipe output and process exit, independent of terminal sessions.
use crate::{
    cli::Cli,
    config,
    reply::{fault, Delivery, ErrorCode, Fault, Reply},
    ssh,
};
use ssh::{capture, lines, Remote};
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

/// A finished or abandoned noninteractive SSH run.
struct Run {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    /// The remote exit code, or why SSH cannot report one.
    status: Result<i32, Fault>,
}

/// Start SSH and wait for its exit and both pipes to close, up to `timeout`.
/// Only a failure to start SSH is an `Err`: the command may have run otherwise.
fn run(
    ssh: &Path,
    connection: &config::Connection,
    host: &str,
    script: &str,
    timeout: Duration,
) -> Result<Run, Fault> {
    let deadline = Instant::now() + timeout;
    let mut child = ssh::command(ssh, ssh::args(connection, host, Remote::Exec(script)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| fault(ErrorCode::Transport, format!("cannot start SSH: {e}")))?;
    let (stdout, out_worker) = capture(child.stdout.take().unwrap());
    let (stderr, err_worker) = capture(child.stderr.take().unwrap());
    let mut status = None;
    let outcome = loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(result) => status = result,
                Err(e) => {
                    break Err(fault(
                        ErrorCode::Transport,
                        format!("cannot wait for SSH: {e}"),
                    ))
                }
            }
        }
        if status.is_some() && out_worker.is_finished() && err_worker.is_finished() {
            break Ok(());
        }
        if Instant::now() >= deadline {
            break Err(fault(
                ErrorCode::Timeout,
                "SSH deadline exceeded; remote outcome may be unknown; command was not replayed",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    if outcome.is_err() && status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    // Never join a blocked pipe reader: a descendant may still hold its pipe.
    // Incremental capture preserves output already read even at the deadline.
    let out = stdout.lock().unwrap();
    let err = stderr.lock().unwrap();
    let status = outcome.and_then(|()| {
        if let Some(error) = out.error.as_ref().or(err.error.as_ref()) {
            return Err(fault(ErrorCode::Local, format!("cannot read SSH output: {error}")));
        }
        status.and_then(|s| s.code()).filter(|&code| code != 255)
            .ok_or_else(|| fault(ErrorCode::Transport, "SSH failed or was interrupted (255 is reserved by OpenSSH); inspect stderr; remote outcome may be unknown"))
    });
    Ok(Run {
        stdout: out.bytes.clone(),
        stderr: err.bytes.clone(),
        truncated: out.truncated || err.truncated,
        status,
    })
}

fn report(run: Run, reply: &mut Reply) -> Result<(), Fault> {
    // Starting SSH cannot establish that the remote command was delivered.
    reply.delivery = Delivery::Unknown;
    reply.stdout = Some(String::from_utf8_lossy(&run.stdout).into_owned());
    reply.stderr = Some(String::from_utf8_lossy(&run.stderr).into_owned());
    reply.truncated = run.truncated;
    let code = run.status?;
    reply.delivery = Delivery::Acknowledged;
    reply.completed = Some(true);
    reply.exit_code = Some(code);
    if code != 0 {
        return Err(fault(
            ErrorCode::Remote,
            format!("remote command exited with code {code}; inspect stderr and stdout"),
        ));
    }
    Ok(())
}

pub(super) fn execute(cli: &Cli, host: &str, script: &str, reply: &mut Reply) -> Result<(), Fault> {
    reply.completed = Some(false);
    reply.stdout = Some(String::new());
    reply.stderr = Some(String::new());
    let run = run(
        &cli.ssh,
        &cli.connection,
        host,
        script,
        Duration::from_secs(cli.timeout),
    )?;
    report(run, reply)
}

/// Check that SSH can run a trivial command. Nothing is mutated remotely, so
/// delivery stays `not_sent`; stderr is folded into the error message.
pub(super) fn doctor(cli: &Cli, host: &str, reply: &mut Reply) -> Result<(), Fault> {
    let run = run(
        &cli.ssh,
        &cli.connection,
        host,
        "printf 'SSH connection OK\\n'",
        Duration::from_secs(cli.timeout),
    )?;
    reply.truncated = run.truncated;
    let diagnostic = lines(&run.stderr);
    let mut error = match run.status {
        Ok(0) => {
            reply.screen = Some(lines(&run.stdout));
            return Ok(());
        }
        Ok(code) => fault(ErrorCode::Remote, format!("remote command failed ({code})")),
        Err(e) => e,
    };
    if !diagnostic.is_empty() {
        error.message.push_str(&format!("; SSH: {diagnostic}"));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reply::ActionKind;
    use clap::Parser;
    use uuid::Uuid;

    #[test]
    fn transport_mock_and_ambiguous_timeout() {
        let dir = std::env::temp_dir().join(format!("shell-cli-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("mock.rs");
        let exe = dir.join(format!("mock{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&source, r#"fn main() {
            let args: Vec<String> = std::env::args().skip(1).collect();
            if args.last().is_some_and(|s| s == "sleep") { std::thread::sleep(std::time::Duration::from_secs(3)); }
            else if args.last().is_some_and(|s| s == "fork") {
                let _ = std::process::Command::new(std::env::current_exe().unwrap()).arg("hold")
                    .stdout(std::process::Stdio::inherit()).stderr(std::process::Stdio::inherit()).spawn().unwrap();
            }
            else if args.last().is_some_and(|s| s == "hold") { std::thread::sleep(std::time::Duration::from_secs(3)); }
            else if args.iter().any(|s| s == "fail") { eprintln!("denied"); std::process::exit(255); }
            else { print!("{}", args.join("|")); }
        }"#).unwrap();
        let built = std::process::Command::new("rustc")
            .args([source.as_os_str(), "-o".as_ref(), exe.as_os_str()])
            .status()
            .unwrap();
        assert!(built.success());
        let connection = config::Connection::default();
        let r = run(
            &exe,
            &connection,
            "example",
            "printf hello",
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(r.status.unwrap(), 0);
        let args = String::from_utf8(r.stdout).unwrap();
        assert!(args.contains("BatchMode=yes"));
        assert!(args.contains("StrictHostKeyChecking=yes"));
        assert!(args.ends_with("example|printf hello"));
        for (script, timeout) in [("sleep", 100), ("fork", 200)] {
            let start = Instant::now();
            let r = run(
                &exe,
                &connection,
                "example",
                script,
                Duration::from_millis(timeout),
            )
            .unwrap();
            assert!(start.elapsed() < Duration::from_secs(2));
            let mut reply = Reply::new(ActionKind::Exec, "example", None);
            let e = report(r, &mut reply).unwrap_err();
            assert_eq!(e.code, ErrorCode::Timeout);
            // A started command whose outcome is unknown never claims delivery.
            assert_eq!(reply.delivery, Delivery::Unknown);
            assert!(reply.exit_code.is_none());
        }
        // Doctor shares the same capture, and reports SSH's own 255 diagnostics.
        let cli = Cli {
            ssh: exe.clone(),
            timeout: 2,
            ..Cli::try_parse_from(["shell", "doctor", "example"]).unwrap()
        };
        let mut reply = Reply::new(ActionKind::Doctor, "example", None);
        let e = doctor(&cli, "fail", &mut reply).unwrap_err();
        assert_eq!(e.code, ErrorCode::Transport);
        assert!(e.message.ends_with("; SSH: denied"), "{}", e.message);
        assert_eq!(reply.delivery, Delivery::NotSent);
        let _ = std::fs::remove_dir_all(dir);
    }
}
