//! Resolve and pin local sessions before dispatching requests.
use super::{
    fault,
    ipc::{deadline_error, remaining, request, request_until},
    local,
    storage::{
        cleanup_records, clear_corrupt_record, entry_path, load, lock, lock_within, owner_stopped,
        remove_orphans, remove_stopped_record, scan_entries, state_dir, stopped_owner,
    },
    Action, Delivery, Entry, ErrorCode, Fault, Reply, Startup,
};
use crate::{
    cli::{context, expected_id, Cli},
    reply::{Problem, Session},
    transfer,
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

fn matching_entries(dir: &Path, name: &str) -> Result<Vec<Entry>, Fault> {
    Ok(scan_entries(dir)?
        .into_iter()
        .filter(|e| e.session == name)
        .collect())
}

pub(crate) struct Target {
    dir: PathBuf,
    generation: Option<String>,
}

pub(crate) fn resolve_host(action: &mut Action) -> Result<Target, Fault> {
    let dir = state_dir()?;
    let generation = resolve_in(action, &dir)?;
    Ok(Target { dir, generation })
}

fn resolve_in(action: &mut Action, dir: &Path) -> Result<Option<String>, Fault> {
    let (host, name) = match action {
        Action::Attach { host, session }
        | Action::Wait { host, session, .. }
        | Action::Run { host, session, .. }
        | Action::Show { host, session }
        | Action::Status { host, session }
        | Action::Read { host, session, .. }
        | Action::Send { host, session, .. }
        | Action::Keys { host, session, .. }
        | Action::Resize { host, session, .. }
        | Action::Upload { host, session, .. }
        | Action::Download { host, session, .. }
        | Action::Close { host, session, .. } => (host, session),
        _ => return Ok(None),
    };
    if !host.is_empty() {
        return Ok(None);
    }
    let entries = matching_entries(dir, name)?;
    match entries.as_slice() {
        [entry] => {
            *host = entry.host.clone();
            Ok(Some(entry.id.clone()))
        }
        [] => Err(fault(
            ErrorCode::SessionNotFound,
            "session does not exist on this client",
        )),
        _ => Err(fault(
            ErrorCode::Conflict,
            "session name exists on multiple hosts; specify --host HOST",
        )),
    }
}

/// One listed session, or `None` once its stopped record is removed. A session
/// that cannot be checked stays listed with its error, so it hides no other.
fn list_one(dir: &Path, entry: &Entry, timeout: u64) -> Option<Session> {
    let error = match check_listed(dir, entry, timeout) {
        Ok(true) => None,
        Ok(false) => return None,
        Err(e) => Some(Problem {
            code: e.code,
            message: e.message,
        }),
    };
    Some(Session {
        host: Some(entry.host.clone()),
        name: entry.session.clone(),
        id: entry.id.clone(),
        error,
    })
}

/// Whether the owner answers; a stopped owner's record is removed.
fn check_listed(dir: &Path, entry: &Entry, timeout: u64) -> Result<bool, Fault> {
    let path = entry_path(dir, &entry.host, &entry.session);
    if !owner_stopped(&path)? {
        let action = Action::Status {
            host: entry.host.clone(),
            session: entry.session.clone(),
        };
        match request(entry, action, timeout) {
            Ok(r) if r.error.is_none() => return Ok(true),
            Ok(_) => return Err(local("local session owner rejected status")),
            Err(e) if e.code == ErrorCode::SessionNotFound => {}
            Err(e) => return Err(e),
        }
    }
    remove_stopped_record(&path, &entry.id)?;
    Ok(false)
}

pub(crate) fn dispatch(cli: &Cli, target: Target, deadline: Instant) -> Result<Reply, Fault> {
    let Target { dir, generation } = target;
    let (action, host, name) = context(&cli.command);
    let mut reply = Reply::new(action, host, name);
    if matches!(cli.command, Action::Cleanup) {
        let _guard = lock(&dir.join("open-global"))?;
        reply.screen = Some(cleanup_records(&dir)?);
        remove_orphans(&dir);
        return Ok(reply);
    }
    if matches!(cli.command, Action::List { .. }) {
        let entries: Vec<_> = scan_entries(&dir)?
            .into_iter()
            .filter(|entry| host.is_empty() || host == entry.host)
            .collect();
        let mut sessions = Vec::new();
        // Keep resource use bounded when many sessions are open. A slow
        // owner need not delay the other status requests in its group.
        for batch in entries.chunks(8) {
            std::thread::scope(|scope| -> Result<(), Fault> {
                let mut tasks = Vec::new();
                for entry in batch {
                    let dir = &dir;
                    tasks.push(
                        std::thread::Builder::new()
                            .spawn_scoped(scope, move || list_one(dir, entry, cli.timeout))
                            .map_err(local)?,
                    );
                }
                for task in tasks {
                    if let Some(session) =
                        task.join().map_err(|_| local("status worker stopped"))?
                    {
                        sessions.push(session);
                    }
                }
                Ok(())
            })?;
        }
        sessions.sort_by(|a, b| a.name.cmp(&b.name));
        reply.sessions = Some(sessions);
        return Ok(reply);
    }
    let name = name.ok_or_else(|| local("missing session name"))?;
    let path = entry_path(&dir, host, name);
    // A global open lock covers the name scan through the owner's atomic
    // publication. Host-specific locks alone allow two simultaneous opens of
    // the same name on different hosts.
    let _open_lock = if matches!(cli.command, Action::Open { .. }) {
        Some(lock(&dir.join("open-global"))?)
    } else {
        None
    };
    // Protect record loading against publication/removal. Release the lock
    // before ordinary requests so a pending screen wait cannot reject Ctrl-C.
    let transfer = matches!(cli.command, Action::Upload { .. } | Action::Download { .. });
    let record_lock = if transfer {
        let remaining = remaining(deadline)?;
        lock_within(&path, remaining.min(Duration::from_secs(2))).map_err(|e| {
            if Instant::now() >= deadline {
                deadline_error()
            } else {
                e
            }
        })?
    } else {
        lock(&path)?
    };
    if let Action::Open { width, height, .. } = &cli.command {
        // Under the global open lock; this record's own lock is held above.
        remove_orphans(&dir);
        for existing in matching_entries(&dir, name)? {
            let existing_path = entry_path(&dir, &existing.host, &existing.session);
            let _other_lock = if existing_path != path {
                Some(lock(&existing_path)?)
            } else {
                None
            };
            // A concurrent close may have removed the scanned record.
            let existing = match load(&existing_path) {
                Ok(entry) => entry,
                Err(e) if e.code == ErrorCode::SessionNotFound => continue,
                Err(e) => return Err(e),
            };
            if owner_stopped(&existing_path)? {
                fs::remove_file(existing_path).map_err(local)?;
                continue;
            }
            return Err(fault(
                ErrorCode::Conflict,
                format!(
                    "session name already exists; \
                     close it explicitly first with `shell close {} --host {}`",
                    existing.session, existing.host
                ),
            ));
        }
        clear_corrupt_record(&path)?;
        if path.exists() {
            return Err(local("session metadata collision"));
        }
        let mut connection = cli.connection.clone();
        connection.absolute_paths()?;
        let ssh = if cli.ssh.is_relative() && cli.ssh.components().count() > 1 {
            std::env::current_dir().map_err(local)?.join(&cli.ssh)
        } else {
            cli.ssh.clone()
        };
        return super::lifecycle::start(Startup {
            ssh,
            connection,
            host: host.into(),
            session: name.into(),
            id: Uuid::new_v4().to_string(),
            width: *width,
            height: *height,
            timeout: cli.timeout,
            path,
        });
    }
    let entry = load(&path)?;
    if entry.host != host || entry.session != name {
        return Err(local("session metadata collision"));
    }
    if generation.is_some_and(|id| id != entry.id)
        || expected_id(&cli.command).is_some_and(|id| id != entry.id)
    {
        return Err(fault(ErrorCode::Conflict, "session identity changed"));
    }
    if owner_stopped(&path)? {
        fs::remove_file(&path).map_err(local)?;
        if matches!(cli.command, Action::Close { .. }) {
            reply.id = Some(entry.id);
            reply.delivery = Delivery::Acknowledged;
            return Ok(reply);
        }
        return Err(stopped_owner());
    }
    if matches!(cli.command, Action::Attach { .. }) {
        drop(record_lock);
        if cli.output.json() {
            return Err(fault(
                ErrorCode::Validation,
                "attach requires an interactive terminal without --format json",
            ));
        }
        return super::attach::attach(&entry, reply);
    }
    if transfer {
        // Status authenticates the selected owner and pins its generation. This
        // does not consume the screen baseline or send input to the terminal.
        let status = request_until(
            &entry,
            Action::Status {
                host: host.into(),
                session: name.into(),
            },
            cli.timeout,
            Some(deadline),
        )?;
        if status.id.as_deref() != Some(&entry.id) {
            return Err(fault(ErrorCode::Conflict, "session identity changed"));
        }
        if status.error.is_some() {
            reply.id = Some(entry.id);
            reply.error = status.error;
            return Ok(reply);
        }
        if status.pane_dead == Some(true) {
            return Err(local(
                "SSH session has ended; open a new session before transferring",
            ));
        }
        reply.id = Some(entry.id.clone());
        drop(record_lock);
        transfer::execute(
            &entry.transfer.ssh,
            &entry.transfer.connection,
            cli,
            &mut reply,
            deadline,
        )?;
        return Ok(reply);
    }
    let mut command = cli.command.clone();
    if let Action::Run { id, .. }
    | Action::Send { id, .. }
    | Action::Keys { id, .. }
    | Action::Resize { id, .. }
    | Action::Close { id, .. } = &mut command
    {
        // Pin the instance selected by name so a replacement generation that
        // reuses the name cannot receive this request.
        if id.is_none() {
            *id = Some(entry.id.clone());
        }
    }
    let _lifecycle_lock = if matches!(cli.command, Action::Close { .. }) {
        Some(record_lock)
    } else {
        drop(record_lock);
        None
    };
    match request(&entry, command, cli.timeout) {
        Err(e)
            if e.code == ErrorCode::SessionNotFound
                && matches!(cli.command, Action::Close { .. })
                && owner_stopped(&path)? =>
        {
            fs::remove_file(path).map_err(local)?;
            reply.id = Some(entry.id);
            reply.delivery = Delivery::Acknowledged;
            Ok(reply)
        }
        Err(e)
            if e.code == ErrorCode::SessionNotFound
                && !matches!(cli.command, Action::Close { .. }) =>
        {
            remove_stopped_record(&path, &entry.id)?;
            Err(e)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config,
        session::{storage::publish_entry, TransferConnection},
    };
    use clap::Parser;

    #[test]
    fn replacement_between_lookup_and_lock_is_never_closed() {
        let dir = std::env::temp_dir().join(format!("shell-cli-identity-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = entry_path(&dir, "lab", "debug");
        let mut entry = Entry {
            host: "lab".into(),
            session: "debug".into(),
            id: Uuid::new_v4().to_string(),
            token: "test".into(),
            port: 1,
            transfer: TransferConnection {
                ssh: "ssh".into(),
                connection: config::Connection::default(),
            },
        };
        publish_entry(&path, &entry).unwrap();
        let mut cli = Cli::try_parse_from(["shell", "close", "debug"]).unwrap();
        let generation = resolve_in(&mut cli.command, &dir).unwrap();
        assert_eq!(generation.as_ref(), Some(&entry.id));
        fs::remove_file(&path).unwrap();
        entry.id = Uuid::new_v4().to_string();
        publish_entry(&path, &entry).unwrap();
        let err = dispatch(
            &cli,
            Target {
                dir: dir.clone(),
                generation,
            },
            Instant::now(),
        )
        .err()
        .unwrap();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert_eq!(load(&path).unwrap().id, entry.id);
        fs::remove_dir_all(dir).unwrap();
    }
}
