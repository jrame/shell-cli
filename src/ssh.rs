//! The single place OpenSSH command lines are built, plus bounded capture of
//! child-process output shared by one-shot commands and transfers.
use crate::config::Connection;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

pub(crate) const MAX_OUTPUT: usize = 1_048_576;

/// What the SSH connection runs on the remote side.
pub(crate) enum Remote<'a> {
    /// A noninteractive command without a PTY (`exec`, `doctor`).
    Exec(&'a str),
    /// An interactive PTY running this bootstrap script.
    Terminal(&'a str),
    /// The SFTP subsystem, without forwarding or connection sharing.
    Sftp,
}

/// Ordered OpenSSH arguments: options, then `--`, the host and the remote command.
pub(crate) fn args(connection: &Connection, host: &str, remote: Remote) -> Vec<OsString> {
    let mode: &[&str] = match remote {
        Remote::Exec(_) => &["-T"],
        Remote::Terminal(_) => &[
            "-tt",
            "-e",
            "none",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
        ],
        Remote::Sftp => &[
            "-T",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
        ],
    };
    let mut args: Vec<OsString> = [
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=10",
    ]
    .iter()
    .chain(mode)
    .map(OsString::from)
    .collect();
    let command = match remote {
        Remote::Exec(script) | Remote::Terminal(script) => {
            args.extend(connection.args());
            script
        }
        Remote::Sftp => {
            args.extend(connection.for_transfer().args());
            args.push("-s".into());
            "sftp"
        }
    };
    args.extend(["--", host, command].map(OsString::from));
    args
}

/// A piped SSH process that never opens a console window on Windows.
pub(crate) fn command(ssh: &Path, args: Vec<OsString>) -> Command {
    let mut command = Command::new(ssh);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        keep_standard_handles();
    }
    command
}

/// Stop child processes from inheriting this process's standard handles. Windows
/// passes on every inheritable handle, not only the redirected ones, so an SSH
/// descendant that outlives a timeout would keep the caller's pipes open and
/// block a caller that reads our output to its end.
#[cfg(windows)]
fn keep_standard_handles() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: this only changes a flag. A missing or closed handle makes the
        // call fail, and then there is nothing to inherit.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

#[derive(Default)]
pub(crate) struct Capture {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
    pub(crate) error: Option<String>,
}

/// Read a pipe to its end, keeping at most `MAX_OUTPUT` bytes. Output read so
/// far stays available even when the reader is never joined.
pub(crate) fn capture(
    mut pipe: impl Read + Send + 'static,
) -> (Arc<Mutex<Capture>>, thread::JoinHandle<()>) {
    let data = Arc::new(Mutex::new(Capture::default()));
    let shared = Arc::clone(&data);
    let worker = thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut data = shared.lock().unwrap();
                    let room = MAX_OUTPUT.saturating_sub(data.bytes.len());
                    data.bytes.extend_from_slice(&buf[..n.min(room)]);
                    data.truncated |= n > room;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    shared.lock().unwrap().error = Some(e.to_string());
                    break;
                }
            }
        }
    });
    (data, worker)
}

pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(crate) fn lines(out: &[u8]) -> String {
    String::from_utf8_lossy(out)
        .trim_end_matches(['\n', '\r'])
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_roundtrip_shape() {
        assert_eq!(quote("a'b;$\n雪"), "'a'\\''b;$\n雪'");
    }

    #[test]
    #[ignore = "requires a working POSIX sh; run explicitly with --ignored"]
    fn posix_shell_quote_roundtrip() {
        let sample = "a'b;\"$`\n雪";
        let script = format!("printf %s {}", quote(sample));
        let output = Command::new("sh")
            .args(["-c", &script])
            .output()
            .expect("this optional test requires a working POSIX sh");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, sample.as_bytes());
    }

    #[test]
    fn modes_share_options_and_end_with_host_and_command() {
        let connection: Connection = serde_json::from_str(
            r#"{"port":2222,"local_forward":["8080:host:80"],"dynamic_forward":["1080"]}"#,
        )
        .unwrap();
        let text = |remote| {
            args(&connection, "user@lab", remote)
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        let base = [
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=10",
        ];
        for (remote, command) in [
            (Remote::Exec("uptime"), "uptime"),
            (Remote::Terminal("boot"), "boot"),
            (Remote::Sftp, "sftp"),
        ] {
            let sftp = matches!(remote, Remote::Sftp);
            let terminal = matches!(remote, Remote::Terminal(_));
            let args = text(remote);
            assert_eq!(args[..base.len()], base);
            assert!(args.ends_with(&["--".into(), "user@lab".into(), command.into()]));
            let separator = args.len() - 3;
            assert!(args[..separator].windows(2).any(|w| w == ["-p", "2222"]));
            assert_eq!(args.contains(&"-tt".into()), terminal);
            assert_eq!(args.contains(&"-T".into()), !terminal);
            assert_eq!(args.contains(&"ServerAliveInterval=15".into()), terminal);
            assert_eq!(args.contains(&"ClearAllForwardings=yes".into()), sftp);
            assert_eq!(args.contains(&"ControlPath=none".into()), sftp);
            assert_eq!(args[separator - 1] == "-s", sftp);
            assert_eq!(args.contains(&"-L".into()), !sftp);
            assert_eq!(args.contains(&"ExitOnForwardFailure=yes".into()), !sftp);
        }
    }
}
