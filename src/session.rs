//! A local session owner keeps OpenSSH and its terminal alive between CLI calls.
use crate::{
    cli::{validate, Action, ScreenMode, MAX_INPUT},
    config,
    reply::{fault, Cursor, Delivery, ErrorCode, Fault, Reply, Size, WaitStatus},
    ssh::{self, quote},
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};
use uuid::Uuid;
mod attach;
mod automation;
mod ipc;
mod snapshots;
mod storage;
mod terminal;
mod viewer;
use automation::RunCapture;
#[cfg(unix)]
use ipc::request;
use snapshots::{ReadCache, TerminalScreen};
use terminal::{Terminal, TerminalReplies};
pub(super) use viewer::{show, view};

const MAX_FRAME: u64 = 8 * 1024 * 1024;
const HISTORY: usize = 2000;
const SCREEN_QUIET: Duration = Duration::from_millis(200);

#[derive(Serialize, Deserialize)]
struct Entry {
    host: String,
    session: String,
    id: String,
    token: String,
    port: u16,
    transfer: TransferConnection,
}

#[derive(Serialize, Deserialize)]
struct TransferConnection {
    ssh: PathBuf,
    connection: config::Connection,
}

#[derive(Serialize, Deserialize)]
struct Startup {
    ssh: PathBuf,
    connection: config::Connection,
    host: String,
    session: String,
    id: String,
    width: u16,
    height: u16,
    timeout: u64,
    path: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    action: Action,
    timeout: u64,
}

fn local(e: impl std::fmt::Display) -> Fault {
    fault(ErrorCode::Local, e.to_string())
}

fn io_fault(e: std::io::Error) -> Fault {
    if matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        fault(ErrorCode::Timeout, e.to_string())
    } else {
        local(e)
    }
}

fn screen_wait_mode(action: &Action) -> Option<(bool, ScreenMode)> {
    match action {
        Action::Send {
            async_mode, screen, ..
        }
        | Action::Keys {
            async_mode, screen, ..
        } => Some((*async_mode, *screen)),
        Action::Resize { async_mode, .. } => Some((*async_mode, ScreenMode::Full)),
        Action::Wait { .. } | Action::Run { .. } => Some((false, ScreenMode::Full)),
        _ => None,
    }
}

mod client;
mod lifecycle;
mod owner;
pub(crate) use client::{dispatch, resolve_host};
pub(crate) use lifecycle::serve;

type Input = (Vec<u8>, mpsc::Sender<Result<(), String>>);

#[cfg(test)]
mod tests;
