//! The single JSON reply shape, typed faults and their process exit codes.
use crate::cli::ScreenMode;
use crate::transfer;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// A closed set of JSON wire values. `as_str` and `Display` must print exactly
/// what serde writes; `wire_names_match_serde` checks every variant.
macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub(crate) enum $name {
            $($variant),+
        }
        impl $name {
            #[cfg(test)]
            pub(crate) const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub(crate) const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

wire_enum! {
    /// The command a reply answers; `Parse` is a command line clap rejected.
    ActionKind {
        Profiles => "profiles",
        Config => "config",
        Show => "show",
        View => "view",
        Doctor => "doctor",
        Exec => "exec",
        Run => "run",
        Wait => "wait",
        Cleanup => "cleanup",
        Attach => "attach",
        Open => "open",
        List => "list",
        Status => "status",
        Read => "read",
        Send => "send",
        Keys => "keys",
        Resize => "resize",
        Close => "close",
        Upload => "upload",
        Download => "download",
        Parse => "parse",
    }
}

wire_enum! {
    /// Whether the request reached its target.
    Delivery {
        NotSent => "not_sent",
        Acknowledged => "acknowledged",
        Unknown => "unknown",
    }
}

wire_enum! {
    /// How a screen wait ended.
    WaitStatus {
        Quiet => "quiet",
        Completed => "completed",
        Matched => "matched",
        Changed => "changed",
        Timeout => "timeout",
        Closed => "closed",
        Skipped => "skipped",
        Unchanged => "unchanged",
    }
}

wire_enum! {
    /// Error categories; each maps to one process exit status.
    ErrorCode {
        Validation => "validation",
        SessionNotFound => "session_not_found",
        Conflict => "conflict",
        Timeout => "timeout",
        Transport => "transport",
        Remote => "remote",
        Local => "local",
        Unauthorized => "unauthorized",
        SessionClosed => "session_closed",
    }
}

impl ErrorCode {
    /// The process exit status for an error code; the only place it is defined.
    pub(crate) const fn exit(self) -> i32 {
        match self {
            Self::Validation => 2,
            Self::SessionNotFound => 4,
            Self::Conflict => 5,
            Self::Timeout => 6,
            Self::Transport
            | Self::Remote
            | Self::Local
            | Self::Unauthorized
            | Self::SessionClosed => 3,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Reply {
    pub(crate) version: u8,
    pub(crate) action: ActionKind,
    pub(crate) host: String,
    pub(crate) session: Option<String>,
    pub(crate) id: Option<String>,
    pub(crate) delivery: Delivery,
    pub(crate) timestamp_ms: u128,
    pub(crate) screen: Option<String>,
    pub(crate) screen_mode: Option<ScreenMode>,
    pub(crate) wait_status: Option<WaitStatus>,
    pub(crate) row_wrapped: Option<Vec<bool>>,
    pub(crate) cursor: Option<Cursor>,
    pub(crate) size: Option<Size>,
    pub(crate) pane_dead: Option<bool>,
    pub(crate) alternate_screen: Option<bool>,
    pub(crate) history: Option<String>,
    pub(crate) truncated: bool,
    pub(crate) sessions: Option<Vec<Session>>,
    pub(crate) error: Option<Problem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) transfer: Option<transfer::Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) configuration: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stderr: Option<String>,
    pub(crate) exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) duration_ms: Option<u64>,
    /// Identifies the current screen state for viewers and independent readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) screen_revision: Option<u64>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Cursor {
    pub(crate) x: u16,
    pub(crate) y: u16,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Size {
    pub(crate) width: u16,
    pub(crate) height: u16,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host: Option<String>,
    pub(crate) name: String,
    pub(crate) id: String,
    /// Why this session's owner could not confirm its status; absent when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<Problem>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Problem {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
}
impl Reply {
    pub(crate) fn new(action: ActionKind, host: &str, session: Option<&str>) -> Self {
        Self {
            version: 1,
            action,
            host: host.into(),
            session: session.map(str::to_owned),
            id: None,
            delivery: Delivery::NotSent,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            screen: None,
            screen_mode: None,
            wait_status: None,
            row_wrapped: None,
            cursor: None,
            size: None,
            pane_dead: None,
            alternate_screen: None,
            history: None,
            truncated: false,
            sessions: None,
            error: None,
            transfer: None,
            configuration: None,
            stdout: None,
            stderr: None,
            exit_code: None,
            completed: None,
            output: None,
            duration_ms: None,
            screen_revision: None,
        }
    }
}
#[derive(Debug)]
pub(crate) struct Fault {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
    pub(crate) unknown: bool,
}
pub(crate) fn fault(code: ErrorCode, message: impl Into<String>) -> Fault {
    Fault {
        code,
        message: message.into(),
        unknown: false,
    }
}
pub(crate) fn apply_fault(reply: &mut Reply, e: Fault) -> i32 {
    if e.unknown {
        reply.delivery = Delivery::Unknown;
    }
    let exit = e.code.exit();
    reply.error = Some(Problem {
        code: e.code,
        message: e.message,
    });
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_controls() {
        let mut r = Reply::new(ActionKind::Read, "host", Some("s"));
        r.screen = Some("a\u{1b}[31m\n".into());
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains("\\u001b"));
    }

    #[test]
    fn exit_codes_follow_error_codes() {
        for (code, exit) in [
            (ErrorCode::Validation, 2),
            (ErrorCode::Transport, 3),
            (ErrorCode::Unauthorized, 3),
            (ErrorCode::SessionNotFound, 4),
            (ErrorCode::Conflict, 5),
            (ErrorCode::Timeout, 6),
        ] {
            let mut reply = Reply::new(ActionKind::Read, "host", None);
            assert_eq!(apply_fault(&mut reply, fault(code, "")), exit);
            assert_eq!(reply.error.unwrap().code, code);
        }
    }

    fn assert_wire<T: Serialize + std::fmt::Display>(values: &[T]) {
        for value in values {
            let text = value.to_string();
            assert_eq!(serde_json::to_value(value).unwrap(), text.as_str());
        }
    }

    #[test]
    fn wire_names_match_serde() {
        assert_wire(ActionKind::ALL);
        assert_wire(Delivery::ALL);
        assert_wire(WaitStatus::ALL);
        assert_wire(ErrorCode::ALL);
        assert_wire(&[ScreenMode::Full, ScreenMode::Delta]);
        let names = ErrorCode::ALL
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "validation",
                "session_not_found",
                "conflict",
                "timeout",
                "transport",
                "remote",
                "local",
                "unauthorized",
                "session_closed"
            ]
        );
    }
}
