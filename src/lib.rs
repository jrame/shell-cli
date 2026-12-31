//! Entry point: parse the CLI, run one action and print exactly one reply.
use clap::Parser;
use cli::{context, input, validate_action, Action, Cli};
use reply::{apply_fault, fault, ActionKind, ErrorCode, Fault, Reply};
use std::time::{Duration, Instant};

mod background;
mod cli;
mod config;
mod exec;
mod output;
mod reply;
mod session;
mod ssh;
mod transfer;

fn execute(cli: &mut Cli, reply: &mut Reply) -> Result<(), Fault> {
    let deadline = Instant::now() + Duration::from_secs(cli.timeout.min(120));
    if !(1..=120).contains(&cli.timeout) {
        return Err(fault(
            ErrorCode::Validation,
            "timeout must be 1..120 seconds",
        ));
    }
    let (connection, diagnostic) = cli.connection_options.resolve(&mut cli.command)?;
    cli.connection = connection;
    let (action, host, name) = context(&cli.command);
    *reply = Reply::new(action, host, name);
    validate_action(&cli.command)?;
    if let Some(report) = diagnostic {
        reply.screen = Some(
            serde_json::to_string_pretty(&report)
                .map_err(|e| fault(ErrorCode::Local, e.to_string()))?,
        );
        reply.configuration = Some(report);
        return Ok(());
    }
    if let Action::Exec {
        host,
        text,
        stdin,
        file,
    } = &cli.command
    {
        let script = input(text.as_ref(), *stdin, file.as_ref())?;
        if script.trim().is_empty() {
            return Err(fault(ErrorCode::Validation, "command must not be empty"));
        }
        return exec::execute(cli, host, &script, reply);
    }
    if let Action::Run {
        text, stdin, file, ..
    } = &mut cli.command
    {
        let script = input(text.as_ref(), *stdin, file.as_ref())?;
        if script.trim().is_empty() {
            return Err(fault(ErrorCode::Validation, "command must not be empty"));
        }
        *text = Some(script);
        *stdin = false;
        *file = None;
        reply.completed = Some(false);
    }
    if let Action::Send {
        text,
        stdin,
        file,
        enter,
        ..
    } = &mut cli.command
    {
        let value = input(text.as_ref(), *stdin, file.as_ref())?;
        if value.is_empty() && !*enter {
            return Err(fault(ErrorCode::Validation, "empty text; use keys Enter"));
        }
        *text = Some(value);
        *stdin = false;
        *file = None;
    }
    if let Action::Doctor { host } = &cli.command {
        return exec::doctor(cli, host, reply);
    }
    #[cfg(not(windows))]
    if matches!(cli.command, Action::Open { headed: true, .. }) {
        return Err(fault(
            ErrorCode::Local,
            "visible windows are currently supported on Windows only",
        ));
    }
    let target = session::resolve_host(&mut cli.command)?;
    let (action, host, name) = context(&cli.command);
    *reply = Reply::new(action, host, name);
    if matches!(cli.command, Action::Run { .. }) {
        reply.completed = Some(false);
    }
    *reply = session::dispatch(cli, target, deadline)?;
    if reply.error.is_none()
        && matches!(
            cli.command,
            Action::Show { .. } | Action::Open { headed: true, .. }
        )
    {
        let shown = reply
            .id
            .as_deref()
            .ok_or_else(|| fault(ErrorCode::Local, "missing owner identity"))
            .and_then(|id| session::show(cli, id));
        if let Err(e) = shown {
            return Err(match &cli.command {
                Action::Open { host, session, .. } => window_fault(e, host, session),
                _ => e,
            });
        }
    }
    Ok(())
}

/// `open --headed` failed after the session started: say that it is running,
/// because a retry of `open` would conflict with it.
fn window_fault(mut e: Fault, host: &str, session: &str) -> Fault {
    e.message = format!(
        "session is open, but its window could not be launched: {}; \
         retry with `shell show {session} --host {host}`",
        e.message
    );
    e
}

/// Parse one invocation and return its process exit code. Owner and viewer
/// subprocesses have their own output channels.
pub fn run() -> i32 {
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("__serve-session") => {
            session::serve();
            return 0;
        }
        Some("__view-session") => {
            session::view();
            return 0;
        }
        _ => {}
    }
    let raw_args = std::env::args_os().collect::<Vec<_>>();
    let mut cli = match Cli::try_parse_from(&raw_args) {
        Ok(cli) => cli,
        Err(e) => {
            let mut reply = Reply::new(ActionKind::Parse, "", None);
            let informational = matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            let exit = if informational {
                reply.screen = Some(e.to_string());
                0
            } else {
                apply_fault(&mut reply, fault(ErrorCode::Validation, e.to_string()))
            };
            let fallback_output = output::Options::from_raw_args(&raw_args);
            let _ = fallback_output.write(&mut std::io::stdout().lock(), &reply);
            return exit;
        }
    };
    let (action, host, session) = context(&cli.command);
    let mut reply = Reply::new(action, host, session);
    let exit = match execute(&mut cli, &mut reply) {
        Ok(()) => reply.error.as_ref().map_or(0, |e| e.code.exit()),
        Err(e) => apply_fault(&mut reply, e),
    };
    let mut stdout = std::io::stdout().lock();
    if cli.output.write(&mut stdout, &reply).is_err() && exit == 0 {
        return ErrorCode::Local.exit();
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_failure_reports_the_open_session() {
        let e = window_fault(fault(ErrorCode::Local, "access denied"), "lab", "debug");
        assert_eq!(e.code, ErrorCode::Local);
        assert!(!e.unknown);
        assert_eq!(
            e.message,
            "session is open, but its window could not be launched: access denied; \
             retry with `shell show debug --host lab`"
        );
    }
}
