//! Entry point: parse the CLI, run one action and print exactly one reply.
//!
//! The imports below double as the shared prelude of the submodules that use
//! `use super::*` (exec, session, transfer).
use clap::Parser;
use cli::{
    context, expected_id, input, key, size, validate, validate_action, Action, Cli, ScreenMode,
    MAX_INPUT,
};
use reply::{
    apply_fault, fault, ActionKind, Cursor, Delivery, ErrorCode, Fault, Reply, Session, Size,
    WaitStatus,
};
use serde::{Deserialize, Serialize};
use ssh::{lines, quote};
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
#[cfg(any(windows, test))]
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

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
    if let Action::Send {
        text, stdin, file, ..
    } = &cli.command
    {
        let value = input(text.as_ref(), *stdin, file.as_ref())?;
        if let Action::Send {
            text,
            stdin,
            file,
            enter,
            ..
        } = &mut cli.command
        {
            if value.is_empty() && !*enter {
                return Err(fault(ErrorCode::Validation, "empty text; use keys Enter"));
            }
            *text = Some(value);
            *stdin = false;
            *file = None;
        }
    }
    if let Action::Doctor { host } = &cli.command {
        return exec::doctor(cli, host, reply);
    }
    session::resolve_host(&mut cli.command)?;
    let (action, host, name) = context(&cli.command);
    *reply = Reply::new(action, host, name);
    *reply = session::dispatch(cli)?;
    if reply.error.is_none()
        && matches!(
            cli.command,
            Action::Show { .. } | Action::Open { headed: true, .. }
        )
    {
        session::show(cli, reply.id.as_deref().unwrap())?;
    }
    Ok(())
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("__serve-session") {
        session::serve();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("__view-session") {
        session::view();
        return;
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
            std::process::exit(exit);
        }
    };
    let (action, host, session) = context(&cli.command);
    let mut reply = Reply::new(action, host, session);
    let exit = match execute(&mut cli, &mut reply) {
        Ok(()) => reply.error.as_ref().map_or(0, |e| e.code.exit()),
        Err(e) => apply_fault(&mut reply, e),
    };
    let mut stdout = std::io::stdout().lock();
    let _ = cli.output.write(&mut stdout, &reply);
    std::process::exit(exit);
}
