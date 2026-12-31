//! Validate targets, text and structured actions before connecting.
use super::{context, expected_id, Action, MAX_INPUT};
use crate::{
    reply::{fault, ErrorCode, Fault},
    transfer,
};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use uuid::Uuid;
pub(crate) fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub(crate) fn valid_host(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_' || b == b'@')
        && s.matches('@').count() <= 1
}
pub(crate) fn size(w: u16, h: u16) -> Result<(), Fault> {
    if (20..=500).contains(&w) && (5..=200).contains(&h) {
        Ok(())
    } else {
        Err(fault(
            ErrorCode::Validation,
            "size must be 20..500 columns and 5..200 rows",
        ))
    }
}
pub(crate) fn validate(host: &str, session: Option<&str>) -> Result<(), Fault> {
    if !valid_host(host) {
        return Err(fault(ErrorCode::Validation, "invalid SSH host or alias"));
    }
    if let Some(s) = session {
        if !valid_name(s) {
            return Err(fault(ErrorCode::Validation, "invalid session name"));
        }
    }
    Ok(())
}
pub(crate) fn input(
    text: Option<&String>,
    stdin: bool,
    file: Option<&PathBuf>,
) -> Result<String, Fault> {
    let data = if let Some(s) = text {
        s.as_bytes().to_vec()
    } else if stdin {
        let mut b = Vec::new();
        std::io::stdin()
            .take((MAX_INPUT + 1) as u64)
            .read_to_end(&mut b)
            .map_err(|e| fault(ErrorCode::Validation, e.to_string()))?;
        b
    } else if let Some(p) = file {
        let mut b = Vec::new();
        File::open(p)
            .map_err(|e| fault(ErrorCode::Validation, e.to_string()))?
            .take((MAX_INPUT + 1) as u64)
            .read_to_end(&mut b)
            .map_err(|e| fault(ErrorCode::Validation, e.to_string()))?;
        b
    } else {
        return Err(fault(
            ErrorCode::Validation,
            "provide --text, --stdin, or --file",
        ));
    };
    if data.len() > MAX_INPUT {
        return Err(fault(ErrorCode::Validation, "input exceeds 16 KiB"));
    }
    let s =
        String::from_utf8(data).map_err(|_| fault(ErrorCode::Validation, "input must be UTF-8"))?;
    if s.chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\n' && c != '\r' && c != '\t'))
    {
        return Err(fault(
            ErrorCode::Validation,
            "unsupported control character; use keys",
        ));
    }
    Ok(s)
}

pub(crate) fn key(s: &str) -> Option<&'static str> {
    match s.to_ascii_lowercase().as_str() {
        "enter" => Some("\r"),
        "escape" | "esc" => Some("\x1b"),
        "tab" => Some("\t"),
        "backspace" => Some("\x7f"),
        "delete" => Some("\x1b[3~"),
        "up" => Some("\x1b[A"),
        "down" => Some("\x1b[B"),
        "right" => Some("\x1b[C"),
        "left" => Some("\x1b[D"),
        "home" => Some("\x1b[H"),
        "end" => Some("\x1b[F"),
        "pageup" => Some("\x1b[5~"),
        "pagedown" => Some("\x1b[6~"),
        "ctrl-c" => Some("\x03"),
        "ctrl-d" => Some("\x04"),
        "ctrl-z" => Some("\x1a"),
        "ctrl-l" => Some("\x0c"),
        _ => None,
    }
}

pub(crate) fn wait_regex(pattern: &str) -> Result<regex::Regex, Fault> {
    regex::RegexBuilder::new(pattern)
        .size_limit(1024 * 1024)
        .build()
        .map_err(|e| fault(ErrorCode::Validation, format!("invalid wait regex: {e}")))
}

pub(crate) fn validate_action(action: &Action) -> Result<(), Fault> {
    let (_, host, session) = context(action);
    if matches!(
        action,
        Action::Cleanup | Action::Profiles { .. } | Action::Config { .. }
    ) || matches!(action, Action::List { host } if host.is_empty())
    {
        return Ok(());
    }
    if host.is_empty()
        && matches!(
            action,
            Action::Attach { .. }
                | Action::Wait { .. }
                | Action::Run { .. }
                | Action::Show { .. }
                | Action::Status { .. }
                | Action::Read { .. }
                | Action::Send { .. }
                | Action::Keys { .. }
                | Action::Resize { .. }
                | Action::Close { .. }
                | Action::Upload { .. }
                | Action::Download { .. }
        )
    {
        if !valid_name(session.unwrap()) {
            return Err(fault(ErrorCode::Validation, "invalid session name"));
        }
    } else {
        validate(host, session)?;
    }
    if expected_id(action).is_some_and(|id| Uuid::parse_str(id).is_err()) {
        return Err(fault(ErrorCode::Validation, "invalid session id"));
    }
    match action {
        // Other commands would parse the name as an option. They still accept
        // it after `--`, so a session opened by an older version can be closed.
        Action::Open { session, .. } if session.starts_with('-') => {
            return Err(fault(
                ErrorCode::Validation,
                "session name must not start with '-'",
            ))
        }
        Action::Read {
            tail: Some(n),
            history,
            since,
            ..
        } if !(1..=2000).contains(n) || *history != 0 || since.is_some() => {
            return Err(fault(ErrorCode::Validation, "invalid tail selection"))
        }
        Action::Wait {
            text,
            regex,
            change,
            since,
            ..
        } => {
            if usize::from(text.is_some()) + usize::from(regex.is_some()) + usize::from(*change)
                != 1
                || (since.is_some() && !*change)
                || text
                    .as_ref()
                    .or(regex.as_ref())
                    .is_some_and(|v| v.is_empty() || v.len() > 4096)
            {
                return Err(fault(
                    ErrorCode::Validation,
                    "provide exactly one of --text, --regex (1..4096 bytes) or --change",
                ));
            }
            if let Some(pattern) = regex {
                wait_regex(pattern)?;
            }
        }
        Action::Upload {
            local,
            remote,
            recursive,
            ..
        } => {
            if !recursive && local.len() == 1 && remote.ends_with('/') {
                return Err(fault(
                    ErrorCode::Validation,
                    "a single-file destination must be a filename without a trailing slash",
                ));
            }
            for path in local {
                transfer::validate_paths(path, remote)?;
            }
        }
        Action::Download {
            local,
            remote,
            recursive,
            ..
        } => {
            if !recursive && remote.len() == 1 && remote[0].ends_with('/') {
                return Err(fault(
                    ErrorCode::Validation,
                    "a single-file source must be a filename without a trailing slash",
                ));
            }
            for path in remote {
                transfer::validate_paths(local, path)?;
            }
        }
        Action::Open { width, height, .. } | Action::Resize { width, height, .. } => {
            size(*width, *height)?
        }
        Action::Read { history, .. } if *history > 2000 => {
            return Err(fault(
                ErrorCode::Validation,
                "history is limited to 2000 lines",
            ))
        }
        Action::Keys { keys, .. }
            if keys.is_empty() || keys.len() > 32 || keys.iter().any(|k| key(k).is_none()) =>
        {
            return Err(fault(ErrorCode::Validation, "provide 1..32 supported keys"));
        }
        _ => {}
    }
    Ok(())
}
