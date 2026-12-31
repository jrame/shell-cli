//! Command-line definitions and validation of actions before any transport.
use crate::reply::ActionKind;
use crate::{config, output};
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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
    /// Run at an idle POSIX shell prompt and wait for its exit marker.
    Run {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        #[arg(skip)]
        id: Option<String>,
        #[arg(long, conflicts_with_all = ["stdin", "file"])]
        text: Option<String>,
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Wait for a visible text or regex match, or for the next screen change.
    Wait {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
        #[arg(long, conflicts_with_all = ["regex", "change"])]
        text: Option<String>,
        #[arg(long, conflicts_with = "change")]
        regex: Option<String>,
        #[arg(long)]
        change: bool,
        /// Compare against a prior screen_revision instead of starting now.
        #[arg(long, requires = "change")]
        since: Option<u64>,
    },
    /// Interact with an existing session on a Unix terminal. Ctrl-] detaches.
    Attach {
        #[arg(long, default_value = "")]
        host: String,
        session: String,
    },
    /// Clean stopped sessions and quarantine damaged records.
    Cleanup,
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
        /// Stage each file beside its destination and rename after a successful close.
        #[arg(long)]
        #[serde(default)]
        atomic: bool,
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
        /// Read independently from screen_revision. Start with 0 for a full screen.
        #[arg(long)]
        since: Option<u64>,
        /// Return the last N physical rows including scrollback.
        #[arg(long, conflicts_with_all = ["since", "history"], value_parser = clap::value_parser!(u16).range(1..=2000))]
        tail: Option<u16>,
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
mod validation;
pub(crate) use validation::{
    input, key, size, valid_host, valid_name, validate, validate_action, wait_regex,
};

pub(crate) fn context(action: &Action) -> (ActionKind, &str, Option<&str>) {
    match action {
        Action::Cleanup => (ActionKind::Cleanup, "", None),
        Action::Attach { host, session } => (ActionKind::Attach, host, Some(session)),
        Action::Wait { host, session, .. } => (ActionKind::Wait, host, Some(session)),
        Action::Run { host, session, .. } => (ActionKind::Run, host, Some(session)),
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
        Action::Run { id, .. }
        | Action::Send { id, .. }
        | Action::Keys { id, .. }
        | Action::Resize { id, .. }
        | Action::Upload { id, .. }
        | Action::Download { id, .. }
        | Action::Close { id, .. } => id.as_deref(),
        _ => None,
    }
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
    fn open_rejects_a_leading_hyphen_in_the_session_name() {
        let validate = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            validate_action(&cli.command)
        };
        let error = validate(&["shell", "open", "--", "-test", "lab"]).unwrap_err();
        assert_eq!(error.message, "session name must not start with '-'");
        assert!(validate(&["shell", "open", "my-test", "lab"]).is_ok());
        // A session opened by an older version can still be closed.
        assert!(validate(&["shell", "close", "--", "-test"]).is_ok());
    }
    #[test]
    fn keys_are_explicit() {
        assert_eq!(key("Ctrl-C"), Some("\u{3}"));
        assert_eq!(key("SQL"), None);
    }
}
