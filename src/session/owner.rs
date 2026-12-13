//! Serialize terminal changes while serving outstanding waits.
use super::{
    automation::{self, Condition},
    fault,
    ipc::{accept_requests, Responder, IO_TIMEOUT, MAX_PENDING},
    local, screen_wait_mode,
    storage::{hold_owner_lock, publish_entry},
    terminal::pty_size,
    Action, Cursor, Delivery, Entry, ErrorCode, Fault, Reply, Request, ScreenMode, Size, Startup,
    Terminal, TransferConnection, WaitStatus, MAX_INPUT,
};
use crate::{
    cli::{context, expected_id, key, size, validate, validate_action},
    reply::{apply_fault, ActionKind},
};
use std::{
    fs,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn handle(
    terminal: &mut Terminal,
    entry: &Entry,
    req: Request,
    condition: &mut Condition,
    reply: &mut Reply,
) -> Result<bool, Fault> {
    if req.token != entry.token {
        return Err(fault(
            ErrorCode::Unauthorized,
            "invalid local session credential",
        ));
    }
    validate_action(&req.action)?;
    let (_, host, name) = context(&req.action);
    if host != entry.host || name != Some(&entry.session) {
        return Err(fault(ErrorCode::Conflict, "wrong session"));
    }
    if expected_id(&req.action).is_some_and(|id| id != entry.id) {
        return Err(fault(ErrorCode::Conflict, "session identity changed"));
    }
    reply.id = Some(entry.id.clone());
    let timeout = req.timeout.clamp(1, 120);
    match req.action {
        Action::View {
            bytes,
            width,
            height,
            screen_revision,
            ..
        } => {
            size(width, height)?;
            if bytes.len() > MAX_INPUT {
                return Err(local("viewer input too large"));
            }
            if !bytes.is_empty() {
                terminal.send(bytes, timeout)?;
            }
            {
                let mut parser = terminal.parser.lock().unwrap();
                if parser.screen().size() != (height, width) {
                    terminal
                        .master
                        .resize(pty_size(width, height))
                        .map_err(local)?;
                    parser.screen_mut().set_size(height, width);
                }
                // Polling viewers skip formatting and transferring an unchanged screen.
                if screen_revision != Some(parser.changes) {
                    reply.screen = Some(
                        String::from_utf8_lossy(&parser.screen().state_formatted()).into_owned(),
                    );
                }
                reply.screen_revision = Some(parser.changes);
            }
            reply.pane_dead = Some(terminal.dead()?);
        }
        Action::Status { .. } => {
            reply.pane_dead = Some(terminal.dead()?);
            let parser = terminal.parser.lock().unwrap();
            let (height, width) = parser.screen().size();
            let (y, x) = parser.screen().cursor_position();
            reply.size = Some(Size { height, width });
            reply.cursor = Some(Cursor { x, y });
            reply.screen_revision = Some(parser.changes);
        }
        Action::Show { .. } => terminal.snapshot(0, None, reply)?,
        Action::Wait {
            text,
            regex,
            since,
            change,
            ..
        } => {
            *condition = if change {
                Condition::Change(since.unwrap_or_else(|| terminal.parser.lock().unwrap().changes))
            } else {
                let pattern = if let Some(value) = text {
                    regex::escape(&value)
                } else {
                    regex.unwrap()
                };
                Condition::Match {
                    pattern: crate::cli::wait_regex(&pattern)?,
                    checked: None,
                    next: Instant::now(),
                }
            };
        }
        Action::Run {
            text: Some(text),
            stdin: false,
            file: None,
            ..
        } => {
            reply.completed = Some(false);
            *condition = Condition::Run;
            automation::start_run(terminal, &text, timeout)?;
            reply.delivery = Delivery::Acknowledged;
        }
        Action::Read {
            history,
            screen,
            since,
            tail,
            ..
        } => terminal.read(history, screen, since, tail, reply)?,
        Action::Send {
            text: Some(text),
            enter,
            stdin: false,
            file: None,
            ..
        } => {
            if text.len() > MAX_INPUT
                || text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                return Err(fault(ErrorCode::Validation, "invalid terminal input"));
            }
            let mut bytes = text.into_bytes();
            if enter {
                bytes.push(b'\r');
            }
            terminal.send(bytes, timeout)?;
            reply.delivery = Delivery::Acknowledged;
        }
        Action::Keys { keys, .. } => {
            let application = terminal
                .parser
                .lock()
                .unwrap()
                .screen()
                .application_cursor();
            let mut bytes = String::new();
            for k in keys {
                let mapped = key(&k).unwrap();
                if application
                    && matches!(
                        mapped,
                        "\x1b[A" | "\x1b[B" | "\x1b[C" | "\x1b[D" | "\x1b[H" | "\x1b[F"
                    )
                {
                    bytes.push_str(&mapped.replace('[', "O"));
                } else {
                    bytes.push_str(mapped);
                }
            }
            terminal.send(bytes.into_bytes(), timeout)?;
            reply.delivery = Delivery::Acknowledged;
        }
        Action::Resize {
            width,
            height,
            async_mode,
            ..
        } => {
            size(width, height)?;
            if terminal.dead()? {
                return Err(fault(ErrorCode::SessionClosed, "SSH disconnected"));
            }
            // Hold the screen lock so repaint bytes cannot precede the parser resize.
            let mut parser = terminal.parser.lock().unwrap();
            let unchanged = parser.screen().size() == (height, width);
            reply.delivery = Delivery::Unknown;
            terminal
                .master
                .resize(pty_size(width, height))
                .map_err(local)?;
            parser.screen_mut().set_size(height, width);
            reply.size = Some(Size { width, height });
            reply.delivery = Delivery::Acknowledged;
            drop(parser);
            // An unchanged size need not produce any remote output to wait for.
            if unchanged && !async_mode {
                terminal.snapshot(0, Some(ScreenMode::Full), reply)?;
                reply.wait_status = Some(WaitStatus::Unchanged);
            }
        }
        Action::Close { .. } => {
            reply.delivery = Delivery::Unknown;
            terminal.child.kill().map_err(local)?;
            terminal.child.wait().map_err(local)?;
            reply.delivery = Delivery::Acknowledged;
            return Ok(true);
        }
        _ => {
            return Err(fault(
                ErrorCode::Validation,
                "unsupported local session request",
            ))
        }
    }
    Ok(false)
}

struct PendingResponse {
    responder: Responder,
    reply: Reply,
    revision: u64,
    deadline: Instant,
    mode: ScreenMode,
    condition: Condition,
}

/// Reply to every wait whose outcome is known; returns their write signals.
fn finish_pending(
    terminal: &mut Terminal,
    pending: &mut Vec<PendingResponse>,
) -> Result<Vec<mpsc::Receiver<()>>, Fault> {
    let mut written = Vec::new();
    let dead = terminal.dead()?;
    let mut index = 0;
    while index < pending.len() {
        let wait = &mut pending[index];
        let outcome = wait
            .condition
            .poll(terminal, wait.revision, wait.deadline, dead);
        let Some(outcome) = outcome else {
            index += 1;
            continue;
        };
        let mut wait = pending.remove(index);
        wait.reply.wait_status = Some(outcome);
        if wait.reply.action == ActionKind::Run {
            if let Err(e) = automation::finish_run(terminal, outcome, &mut wait.reply) {
                apply_fault(&mut wait.reply, e);
            }
        } else if wait.reply.action == ActionKind::Wait {
            if let Err(e) = terminal.snapshot(0, None, &mut wait.reply) {
                apply_fault(&mut wait.reply, e);
            } else if matches!(outcome, WaitStatus::Timeout | WaitStatus::Closed) {
                let code = if outcome == WaitStatus::Closed {
                    ErrorCode::SessionClosed
                } else {
                    ErrorCode::Timeout
                };
                apply_fault(
                    &mut wait.reply,
                    fault(code, "screen condition not observed"),
                );
            }
        } else if let Err(e) = terminal.snapshot(0, Some(wait.mode), &mut wait.reply) {
            apply_fault(&mut wait.reply, e);
        } else if outcome == WaitStatus::Timeout {
            let message = if wait.reply.action == ActionKind::Resize {
                "terminal did not redraw and become quiet before the wait deadline; resize was acknowledged locally"
            } else {
                "terminal did not react and become quiet before the wait deadline; input was acknowledged locally; remote command completion is unknown"
            };
            apply_fault(&mut wait.reply, fault(ErrorCode::Timeout, message));
        }
        written.push(wait.responder.send(wait.reply));
    }
    Ok(written)
}

pub(super) fn serve_inner(
    config: Startup,
    ready_path: &Path,
    started: &mut bool,
) -> Result<(), Fault> {
    validate(&config.host, Some(&config.session))?;
    size(config.width, config.height)?;
    if !(1..=120).contains(&config.timeout) {
        return Err(local("invalid startup timeout"));
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(local)?;
    let mut terminal = Terminal::open(&config)?;
    // Acquire before publication and keep until after metadata cleanup. Orphan
    // cleanup only unlinks an unheld lock whose record does not exist.
    let _owner_lock = hold_owner_lock(&config.path)?;
    let entry = Entry {
        host: config.host,
        session: config.session,
        id: config.id,
        token: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
        port: listener.local_addr().map_err(local)?.port(),
        transfer: TransferConnection {
            ssh: config.ssh.clone(),
            connection: config.connection.clone(),
        },
    };
    publish_entry(&config.path, &entry)?;
    let mut ready = Reply::new(ActionKind::Open, &entry.host, Some(&entry.session));
    ready.id = Some(entry.id.clone());
    ready.delivery = Delivery::Acknowledged;
    if let Err(e) = super::lifecycle::publish_ready(ready_path, &ready) {
        let _ = fs::remove_file(&config.path);
        return Err(e);
    }
    *started = true;
    let mut pending = Vec::new();
    let result = (|| {
        // Connection threads read frames and write replies; this loop stays the
        // only place that touches the terminal, so input remains serialized.
        let (_acceptor, requests) = accept_requests(listener)?;
        loop {
            finish_pending(&mut terminal, &mut pending)?;
            terminal.dead()?;
            if terminal
                .dead_since
                .is_some_and(|t| t.elapsed() > Duration::from_secs(300))
            {
                break;
            }
            // Requests wake the loop at once; poll quickly only for screen waits.
            let tick = if pending.is_empty() {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(10)
            };
            let (req, responder) = match requests.recv_timeout(tick) {
                Ok(incoming) => incoming?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(local("local session listener stopped"))
                }
            };
            let (action, host, name) = context(&req.action);
            let mut reply = Reply::new(action, host, name);
            let wait_mode = screen_wait_mode(&req.action);
            if matches!(wait_mode, Some((false, _))) && pending.len() >= MAX_PENDING {
                apply_fault(
                    &mut reply,
                    fault(ErrorCode::Conflict, "too many pending screen waits"),
                );
                responder.send(reply);
                continue;
            }
            let deadline = Instant::now() + Duration::from_secs(req.timeout.clamp(1, 120));
            let revision = terminal.parser.lock().unwrap().activity.revision;
            let mut condition = Condition::Quiet;
            let close = match handle(&mut terminal, &entry, req, &mut condition, &mut reply) {
                Ok(close) => close,
                Err(e) => {
                    apply_fault(&mut reply, e);
                    false
                }
            };
            if close {
                fs::remove_file(&config.path).map_err(local)?;
                let mut written = finish_pending(&mut terminal, &mut pending)?;
                written.push(responder.send(reply));
                // Let connection threads deliver the final replies before exit.
                let deadline = Instant::now() + IO_TIMEOUT + Duration::from_secs(1);
                for done in written {
                    let _ = done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                }
                return Ok(());
            }
            if reply.error.is_none() {
                if let Some((async_mode, mode)) = wait_mode {
                    if !async_mode && reply.wait_status.is_none() {
                        // Park the reply while serving viewer refreshes, Ctrl-C,
                        // reads and other requests on the same owner loop.
                        pending.push(PendingResponse {
                            responder,
                            reply,
                            revision,
                            deadline,
                            mode,
                            condition,
                        });
                        continue;
                    }
                    if async_mode {
                        reply.wait_status = Some(WaitStatus::Skipped);
                    }
                }
            }
            responder.send(reply);
        }
        Ok(())
    })();
    let _ = fs::remove_file(&config.path);
    result
}
