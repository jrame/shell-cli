//! A bounded SFTP v3 client over `ssh -s sftp`. Paths are protocol strings,
//! never shell commands or sftp batch input. One file is open at a time; its
//! READ/WRITE requests are pipelined up to `WINDOW` outstanding requests.
//! Wire format: draft-ietf-secsh-filexfer-02, as implemented by OpenSSH.
use crate::{
    cli::{Action, Cli},
    config,
    reply::{fault, Delivery, ErrorCode, Fault, Reply},
    ssh,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

mod download;
mod plan;
mod protocol;
#[cfg(test)]
mod tests;
mod upload;

use plan::{check_destination, local_directory, remote_join, remote_path, Entry};
use protocol::Client;

const CHUNK: usize = 32 * 1024;
/// Maximum outstanding READ or WRITE requests for the open file.
const WINDOW: usize = 16;
#[derive(Serialize, Deserialize)]
pub(super) struct Report {
    source: String,
    destination: String,
    bytes: u64,
    sources: Vec<String>,
    files: usize,
    directories: usize,
}

pub(super) fn validate_paths(local: &Path, remote: &str) -> Result<(), Fault> {
    if local.as_os_str().is_empty() || local.to_string_lossy().chars().any(char::is_control) {
        return Err(fault(
            ErrorCode::Validation,
            "provide a local filename without control characters",
        ));
    }
    if !remote.starts_with('/')
        || remote.chars().any(char::is_control)
        || remote.len() > 32 * 1024
        || remote.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(fault(
            ErrorCode::Validation,
            "remote path must be absolute, without dot components or control characters",
        ));
    }
    Ok(())
}

fn local(e: impl std::fmt::Display) -> Fault {
    fault(ErrorCode::Local, e.to_string())
}

fn transport(e: impl std::fmt::Display) -> Fault {
    fault(ErrorCode::Transport, format!("SFTP: {e}"))
}

fn conflict() -> Fault {
    fault(
        ErrorCode::Conflict,
        "destination already exists; use --overwrite to replace its contents",
    )
}

fn invalid(message: impl Into<String>) -> Fault {
    fault(ErrorCode::Validation, message)
}

fn timeout() -> Fault {
    fault(
        ErrorCode::Timeout,
        "file transfer deadline exceeded; inspect the destination before retrying",
    )
}

fn check_deadline(deadline: Instant) -> Result<(), Fault> {
    if Instant::now() >= deadline {
        Err(timeout())
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Upload { atomic: bool },
    Download,
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bounded<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> Result<T, Fault> + Send + 'static,
) -> Result<T, Fault> {
    check_deadline(deadline)?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(local)?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(timeout()),
        Err(_) => Err(transport("transfer worker stopped")),
    }
}

pub(super) fn execute(
    ssh: &Path,
    connection: &config::Connection,
    cli: &Cli,
    reply: &mut Reply,
    deadline: Instant,
) -> Result<(), Fault> {
    check_deadline(deadline)?;
    let (direction, locals, remotes, overwrite, recursive) = match &cli.command {
        Action::Upload {
            atomic,
            local,
            remote,
            overwrite,
            recursive,
            ..
        } => (
            Direction::Upload { atomic: *atomic },
            local.clone(),
            vec![remote_path(remote)],
            *overwrite,
            *recursive,
        ),
        Action::Download {
            local,
            remote,
            overwrite,
            recursive,
            ..
        } => (
            Direction::Download,
            vec![local.clone()],
            remote.iter().map(|p| remote_path(p)).collect(),
            *overwrite,
            *recursive,
        ),
        _ => return Err(fault(ErrorCode::Validation, "expected a transfer command")),
    };
    let upload = matches!(direction, Direction::Upload { .. });
    let sources: Vec<String> = if upload {
        locals
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    } else {
        remotes.clone()
    };
    let destination = if upload {
        remotes[0].clone()
    } else {
        locals[0].to_string_lossy().into_owned()
    };
    // Discovery may block on a network filesystem. Leave it on a separate
    // worker and wait only for the budget left by session resolution.
    let (upload_plan, locals, remotes) = bounded(deadline, move || {
        let entries = if upload {
            Some(plan::upload_plan(
                &locals,
                &remotes[0],
                recursive,
                deadline,
            )?)
        } else {
            if remotes.len() == 1 && !recursive {
                check_destination(&locals[0], overwrite)?;
            }
            None
        };
        Ok((entries, locals, remotes))
    })?;
    check_deadline(deadline)?;
    let mut process = Process(
        ssh::command(ssh, ssh::args(connection, &reply.host, ssh::Remote::Sftp))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| transport(format!("cannot start SSH: {e}")))?,
    );
    let input = process.0.stdin.take().unwrap();
    let output = process.0.stdout.take().unwrap();
    let (stderr, err_worker) = ssh::capture(process.0.stderr.take().unwrap());
    let changed = Arc::new(AtomicBool::new(false));
    let mutation = changed.clone();
    let temporary = download::Temporary::default();
    let worker_temp = temporary.clone();
    let mut result = bounded(deadline, move || {
        let mut client = Client::connect(input, output, deadline)?;
        client.temporary = worker_temp;
        let entries = match upload_plan {
            Some(entries) => entries,
            None => client.download_plan(&remotes, &locals[0], recursive)?,
        };
        client.copy_plan(entries, direction, overwrite, &mutation)
    });
    let remaining = || deadline.saturating_duration_since(Instant::now());
    if result.is_ok() {
        loop {
            match process.0.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        result = Err(transport(format!("SSH exited with {status}")));
                    }
                    break;
                }
                Ok(None) if !remaining().is_zero() => {
                    thread::sleep(remaining().min(Duration::from_millis(10)))
                }
                Ok(None) => {
                    result = Err(timeout());
                    break;
                }
                Err(e) => {
                    result = Err(transport(e));
                    break;
                }
            }
        }
    }
    // Stop SSH before returning errors/timeouts; no worker can continue remote
    // I/O after the connection is killed. Never retry an ambiguous operation.
    drop(process);
    if let Err(mut e) = result {
        temporary.cleanup();
        let waited = Instant::now();
        while !err_worker.is_finished()
            && !remaining().is_zero()
            && waited.elapsed() < Duration::from_millis(100)
        {
            thread::sleep(remaining().min(Duration::from_millis(5)));
        }
        if err_worker.is_finished() {
            let diagnostic = ssh::lines(&stderr.lock().unwrap().bytes);
            if !diagnostic.is_empty() {
                e.message.push_str(&format!("; SSH: {diagnostic}"));
            }
        }
        e.unknown = changed.load(Ordering::SeqCst);
        if e.unknown && e.code == ErrorCode::Validation {
            // Exit 2 is reserved for invalid input with no changes.
            e.code = if upload {
                ErrorCode::Remote
            } else {
                ErrorCode::Local
            };
        }
        return Err(e);
    }
    let (bytes, files, directories) = result.unwrap();
    reply.transfer = Some(Report {
        source: sources[0].clone(),
        destination,
        bytes,
        sources,
        files,
        directories,
    });
    reply.delivery = Delivery::Acknowledged;
    reply.screen = Some(format!(
        "{} {files} files, {directories} directories, {bytes} bytes.",
        if upload { "Uploaded" } else { "Downloaded" }
    ));
    Ok(())
}

impl<R: Read, W: Write> Client<R, W> {
    fn copy_plan(
        &mut self,
        plan: Vec<Entry>,
        direction: Direction,
        overwrite: bool,
        changed: &AtomicBool,
    ) -> Result<(u64, usize, usize), Fault> {
        if matches!(direction, Direction::Upload { atomic: true }) && overwrite {
            self.require_posix_rename()?;
        }
        let (mut bytes, mut files, mut directories) = (0u64, 0usize, 0usize);
        for entry in plan {
            // Empty directory trees may perform no SFTP I/O on download, so
            // killing SSH alone cannot enforce the command's deadline.
            check_deadline(self.deadline)?;
            let result = match (direction, entry.directory) {
                (Direction::Download, true) => local_directory(&entry.local, changed).map(|()| 0),
                (Direction::Upload { .. }, true) => {
                    self.directory(&entry.remote, changed).map(|()| 0)
                }
                (Direction::Download, false) => {
                    self.download(&entry.local, &entry.remote, overwrite, changed)
                }
                (Direction::Upload { atomic }, false) => {
                    self.upload(&entry.local, &entry.remote, overwrite, changed, atomic)
                }
            };
            let n = result.map_err(|mut e| {
                let local = entry.local.display().to_string();
                let (source, destination) = match direction {
                    Direction::Upload { .. } => (local, entry.remote),
                    Direction::Download => (entry.remote, local),
                };
                e.message = format!(
                    "{} -> {}: {}; completed {files} files, {bytes} bytes",
                    source, destination, e.message
                );
                e
            })?;
            bytes = bytes
                .checked_add(n)
                .ok_or_else(|| transport("total byte count overflow"))?;
            if entry.directory {
                directories += 1;
            } else {
                files += 1;
            }
        }
        Ok((bytes, files, directories))
    }
}
