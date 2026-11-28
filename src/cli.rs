//! Command-line definitions and validation of actions before any transport.
use crate::reply::{fault, ActionKind, ErrorCode, Fault};
use crate::{config, output, transfer};
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use uuid::Uuid;

pub(crate) const MAX_INPUT: usize = 16_384;

#[derive(Parser)]
#[command(
    name = "shell",
    bin_name = "shell",
    version,
    about = "Persistent SSH terminal sessions for agents"
)]
pub(crate) struct Cli {
    #[arg(long, global = true, default_value = "ssh")]
    pub(crate) ssh: PathBuf,
    #[arg(long, global = true, default_value_t = 15)]
    pub(crate) timeout: u64,
    #[command(flatten)]
    pub(crate) output: output::Options,
    #[command(flatten)]
    pub(crate) connection_options: config::Options,
    #[arg(skip)]
    pub(crate) connection: config::Connection,
    #[command(subcommand)]
    pub(crate) command: Action,
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
pub(crate) enum Action {
    /// Run a command over a separate SSH connection without a terminal; wait for its exit.
    Exec {
        #[arg(default_value = "")]
        host: String,
        #[arg(long, conflicts_with_all = ["stdin", "file"])]
        text: Option<String>,
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Inspect configured connection profiles without connecting.
    Profiles {
        #[command(subcommand)]
        command: ProfilesAction,
    },
    /// Inspect shell-cli connection settings without connecting.
    Config {
        #[command(subcommand)]
        command: ConfigAction,
    },
    /// Upload local files or directory trees over a separate SFTP connection.
    Upload {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        #[arg(required = true, num_args = 1..)]
        local: Vec<PathBuf>,
        /// Absolute destination path; a directory for multiple sources.
        remote: String,
        #[arg(short, long)]
        recursive: bool,
        // Internal instance guard pinning the session generation; not a CLI option.
        #[arg(skip)]
        id: Option<String>,
        #[arg(long)]
        overwrite: bool,
    },
    /// Download remote files or directory trees over a separate SFTP connection.
    Download {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        /// Absolute source paths.
        #[arg(required = true, num_args = 1..)]
        remote: Vec<String>,
        local: PathBuf,
        #[arg(short, long)]
        recursive: bool,
        // Internal instance guard pinning the session generation; not a CLI option.
        #[arg(skip)]
        id: Option<String>,
        #[arg(long)]
        overwrite: bool,
    },
    Doctor {
        #[arg(default_value = "")]
        host: String,
    },
    Show {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
    },
    #[command(hide = true)]
    View {
        host: String,
        session: String,
        id: String,
        #[arg(long, value_delimiter = ',')]
        bytes: Vec<u8>,
        #[arg(long)]
        width: u16,
        #[arg(long)]
        height: u16,
        /// `screen_revision` of the last screen received; the owner omits an
        /// unchanged screen.
        #[arg(long)]
        #[serde(default)]
        screen_revision: Option<u64>,
    },
    Open {
        session: String,
        #[arg(default_value = "")]
        host: String,
        #[arg(long)]
        headed: bool,
        #[arg(long, default_value_t = 120)]
        width: u16,
        #[arg(long, default_value_t = 40)]
        height: u16,
    },
    /// List local sessions, optionally filtered by host (or selected profile).
    List {
        #[arg(default_value = "")]
        host: String,
    },
    Status {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
    },
    Read {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        #[arg(long, default_value_t = 0)]
        history: u16,
        #[arg(long, value_enum, default_value = "delta")]
        screen: ScreenMode,
    },
    Send {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        // Internal instance guard pinning the session generation; not a CLI option.
        #[arg(skip)]
        id: Option<String>,
        /// Acknowledge local input delivery immediately, without a screen snapshot.
        #[arg(long = "async")]
        async_mode: bool,
        #[arg(long, value_enum, default_value = "delta")]
        screen: ScreenMode,
        #[arg(long, conflicts_with_all = ["stdin", "file"])]
        text: Option<String>,
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        enter: bool,
    },
    Keys {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        // Internal instance guard pinning the session generation; not a CLI option.
        #[arg(skip)]
        id: Option<String>,
        /// Acknowledge local input delivery immediately, without a screen snapshot.
        #[arg(long = "async")]
        async_mode: bool,
        #[arg(long, value_enum, default_value = "delta")]
        screen: ScreenMode,
        keys: Vec<String>,
    },
    /// Resize the terminal, wait for its redraw and return a full screen.
    Resize {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        // Internal instance guard pinning the session generation; not a CLI option.
        #[arg(skip)]
        id: Option<String>,
        /// Return the applied size immediately, without waiting for a screen snapshot.
        #[arg(long = "async")]
        async_mode: bool,
        width: u16,
        height: u16,
    },
    Close {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        // Internal instance guard pinning the session generation; not a CLI option.
        #[arg(skip)]
        id: Option<String>,
    },
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
pub(crate) enum ProfilesAction {
    List,
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
pub(crate) enum ConfigAction {
    /// Show effective shell-cli settings; OpenSSH configuration is not expanded.
    Show {
        #[arg(default_value = "")]
        host: String,
    },
}

#[derive(Clone, Copy, Default, ValueEnum, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ScreenMode {
    Full,
    #[default]
    Delta,
}

impl std::fmt::Display for ScreenMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Full => "full",
            Self::Delta => "delta",
        })
    }
}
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

pub(crate) fn context(action: &Action) -> (ActionKind, &str, Option<&str>) {
    match action {
        Action::Profiles { .. } => (ActionKind::Profiles, "", None),
        Action::Config {
            command: ConfigAction::Show { host },
        } => (ActionKind::Config, host, None),
        Action::Show { host, session } => (ActionKind::Show, host, Some(session)),
        Action::View { host, session, .. } => (ActionKind::View, host, Some(session)),
        Action::Doctor { host } => (ActionKind::Doctor, host, None),
        Action::Exec { host, .. } => (ActionKind::Exec, host, None),
        Action::Open { host, session, .. } => (ActionKind::Open, host, Some(session)),
        Action::List { host } => (ActionKind::List, host, None),
        Action::Status { host, session } => (ActionKind::Status, host, Some(session)),
        Action::Read { host, session, .. } => (ActionKind::Read, host, Some(session)),
        Action::Send { host, session, .. } => (ActionKind::Send, host, Some(session)),
        Action::Keys { host, session, .. } => (ActionKind::Keys, host, Some(session)),
        Action::Resize { host, session, .. } => (ActionKind::Resize, host, Some(session)),
        Action::Close { host, session, .. } => (ActionKind::Close, host, Some(session)),
        Action::Upload { host, session, .. } => (ActionKind::Upload, host, Some(session)),
        Action::Download { host, session, .. } => (ActionKind::Download, host, Some(session)),
    }
}

pub(crate) fn expected_id(action: &Action) -> Option<&str> {
    match action {
        Action::View { id, .. } => Some(id),
        Action::Send { id, .. }
        | Action::Keys { id, .. }
        | Action::Resize { id, .. }
        | Action::Upload { id, .. }
        | Action::Download { id, .. }
        | Action::Close { id, .. } => id.as_deref(),
        _ => None,
    }
}

pub(crate) fn validate_action(action: &Action) -> Result<(), Fault> {
    let (_, host, session) = context(action);
    if matches!(action, Action::Profiles { .. } | Action::Config { .. })
        || matches!(action, Action::List { host } if host.is_empty())
    {
        return Ok(());
    }
    if host.is_empty()
        && matches!(
            action,
            Action::Show { .. }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_target_cli_forms() {
        for args in [
            vec!["shell", "read", "debug", "--host", "lab"],
            vec!["shell", "read", "--host", "lab", "debug"],
            vec!["shell", "read", "--host=lab", "--", "debug"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Action::Read { host, session, .. } if host == "lab" && session == "debug")
            );
        }
        for args in [
            vec!["shell", "read", "lab", "debug"],
            vec!["shell", "keys", "lab", "debug", "Enter"],
        ] {
            let cli = Cli::try_parse_from(args);
            assert!(cli.is_err() || validate_action(&cli.unwrap().command).is_err());
        }
        let cli = Cli::try_parse_from(["shell", "open", "debug"]).unwrap();
        assert!(validate_action(&cli.command).is_err());
    }
    #[test]
    fn new_cli_forms_and_defaults() {
        let cli = Cli::try_parse_from(["shell", "open", "debug", "lab"]).unwrap();
        assert!(
            matches!(cli.command, Action::Open { session, host, .. } if session == "debug" && host == "lab")
        );
        let cli =
            Cli::try_parse_from(["shell", "send", "debug", "--text", "hello", "--async"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Send {
                id: None,
                async_mode: true,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["shell", "keys", "debug", "--async", "Enter"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Keys {
                id: None,
                async_mode: true,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["shell", "resize", "debug", "80", "24"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Resize {
                id: None,
                async_mode: false,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["shell", "resize", "debug", "80", "24", "--async"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Resize {
                id: None,
                async_mode: true,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["shell", "read", "debug", "--screen", "delta"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Read {
                screen: ScreenMode::Delta,
                ..
            }
        ));
        for args in [
            vec!["shell", "read", "debug"],
            vec!["shell", "send", "debug", "--text", "hello"],
            vec!["shell", "keys", "debug", "Enter"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Action::Read {
                    screen: ScreenMode::Delta,
                    ..
                } | Action::Send {
                    screen: ScreenMode::Delta,
                    async_mode: false,
                    ..
                } | Action::Keys {
                    screen: ScreenMode::Delta,
                    async_mode: false,
                    ..
                }
            ));
        }
        for args in [
            vec![
                "shell", "send", "debug", "--text", "hello", "--screen", "full",
            ],
            vec!["shell", "keys", "debug", "Enter", "--screen", "full"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Action::Send {
                    screen: ScreenMode::Full,
                    ..
                } | Action::Keys {
                    screen: ScreenMode::Full,
                    ..
                }
            ));
        }
    }
    #[test]
    fn validation() {
        assert!(!valid_host("-oProxyCommand=x"));
        assert!(!valid_host("a b"));
        assert!(valid_host("user@host.example"));
        assert!(!valid_name("../../oops"));
    }
    #[test]
    fn keys_are_explicit() {
        assert_eq!(key("Ctrl-C"), Some("\u{3}"));
        assert_eq!(key("SQL"), None);
    }
}
