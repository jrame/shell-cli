//! Human-facing CLI output. The local owner continues to use JSON frames.
use crate::reply::{ActionKind, Reply};
use clap::{Args, ValueEnum};
use serde_json::Value;
#[cfg(test)]
use std::ffi::OsString;
use std::io::{self, Write};

#[derive(Clone, Copy, Default, ValueEnum)]
enum Format {
    #[default]
    Markdown,
    Json,
}

impl Format {
    fn parse(value: &str) -> Self {
        if value == "json" {
            Self::Json
        } else {
            Self::Markdown
        }
    }
}

mod fallback;
#[cfg(test)]
use fallback::ValueOptions;
#[derive(Args, Default)]
pub(super) struct Options {
    /// Include every response field in metadata (also enabled on errors).
    #[arg(long, global = true)]
    detail: bool,
    /// Output format. JSON is available for scripts.
    #[arg(long, global = true, value_enum, default_value = "markdown")]
    format: Format,
}

impl Options {
    pub(crate) fn json(&self) -> bool {
        matches!(self.format, Format::Json)
    }
    pub(super) fn write(&self, out: &mut impl Write, reply: &Reply) -> io::Result<()> {
        if matches!(self.format, Format::Json) {
            serde_json::to_writer(&mut *out, reply)?;
            return writeln!(out);
        }
        // `open` has no screen yet: report success or the error alone.
        if reply.action == ActionKind::Open && !self.detail {
            return match &reply.error {
                None => writeln!(out, "ok"),
                Some(problem) => {
                    let code = serde_json::to_value(problem.code)?;
                    let code = code.as_str().unwrap_or("error");
                    write!(out, "error: {code}: ")?;
                    write_raw(out, &problem.message)
                }
            };
        }
        // Administrative reports and acknowledgements are not terminal screens.
        let plain = matches!(
            reply.action,
            ActionKind::Cleanup
                | ActionKind::Attach
                | ActionKind::Status
                | ActionKind::Profiles
                | ActionKind::Config
                | ActionKind::List
                | ActionKind::Doctor
                | ActionKind::Parse
                | ActionKind::Upload
                | ActionKind::Download
                | ActionKind::Close
        ) || (matches!(
            reply.action,
            ActionKind::Send | ActionKind::Keys | ActionKind::Resize
        ) && reply.screen.is_none()
            && reply.screen_mode.is_none());
        if reply.action == ActionKind::Run {
            writeln!(out, "###output")?;
            if let Some(value) = &reply.output {
                write_raw(out, value)?;
            }
        } else if reply.completed.is_some() {
            writeln!(out, "###stdout")?;
            if let Some(stdout) = &reply.stdout {
                write_raw(out, stdout)?;
            }
            writeln!(out, "###stderr")?;
            if let Some(stderr) = &reply.stderr {
                write_raw(out, stderr)?;
            }
        } else {
            if !plain {
                match &reply.screen_mode {
                    Some(mode) => writeln!(out, "###screen {mode}")?,
                    None => writeln!(out, "###screen")?,
                }
            }
            // Requested scrollback precedes the visible screen, in terminal order.
            if let Some(history) = reply.history.as_deref().filter(|s| !s.is_empty()) {
                write_raw(out, history)?;
            }
            if let Some(screen) = &reply.screen {
                write_raw(out, screen)?;
            }
            if let Some(sessions) = &reply.sessions {
                if sessions.is_empty() {
                    writeln!(out, "No sessions.")?;
                } else {
                    writeln!(out, "| Session | Host | ID |\n| --- | --- | --- |")?;
                    for session in sessions {
                        writeln!(
                            out,
                            "| {} | {} | {} |",
                            session.name,
                            session.host.as_deref().unwrap_or(&reply.host),
                            session.id
                        )?;
                    }
                    for session in sessions {
                        if let Some(error) = &session.error {
                            // Without a blank line, Markdown reads the text
                            // as another table row.
                            writeln!(
                                out,
                                "\n{} on {} could not be checked: {}: {}",
                                session.name,
                                session.host.as_deref().unwrap_or(&reply.host),
                                error.code,
                                error.message
                            )?;
                        }
                    }
                }
            }
        }
        if plain && !self.detail && reply.error.is_none() {
            // A transfer's screen already states its totals; `transfer`
            // stays in JSON and `--detail` for scripts.
            if reply.screen.is_none() && reply.sessions.is_none() {
                let value = serde_json::to_value(reply)?;
                for key in [
                    "action",
                    "host",
                    "session",
                    "id",
                    "delivery",
                    "size",
                    "wait_status",
                    "pane_dead",
                    "screen_revision",
                ] {
                    if !value[key].is_null() && value[key] != "" {
                        write_field(out, key, &value[key], 0)?;
                    }
                }
            }
            return Ok(());
        }
        writeln!(out, "###metadata")?;
        match &reply.cursor {
            Some(c) => writeln!(out, "cursor: x: {} y: {}", c.x, c.y)?,
            None => writeln!(out, "cursor: null")?,
        }
        match &reply.size {
            Some(s) => writeln!(out, "size: height: {} width: {}", s.height, s.width)?,
            None => writeln!(out, "size: null")?,
        }
        writeln!(out, "timestamp_ms: {}", reply.timestamp_ms)?;
        if let Some(rev) = reply.screen_revision {
            writeln!(out, "screen_revision: {rev}")?;
        }
        if let Some(duration) = reply.duration_ms {
            writeln!(out, "duration_ms: {duration}")?;
        }
        if let Some(mode) = &reply.screen_mode {
            writeln!(out, "screen_mode: {mode}")?;
        }
        if let Some(status) = &reply.wait_status {
            writeln!(out, "wait_status: {status}")?;
        }
        if let Some(transfer) = &reply.transfer {
            write_field(out, "transfer", &serde_json::to_value(transfer)?, 0)?;
        }
        if let Some(completed) = reply.completed {
            writeln!(out, "completed: {completed}")?;
            write_field(out, "exit_code", &serde_json::to_value(reply.exit_code)?, 0)?;
            writeln!(out, "truncated: {}", reply.truncated)?;
        }
        if self.detail || reply.error.is_some() {
            let value = serde_json::to_value(reply)?;
            for key in [
                "action",
                "alternate_screen",
                "delivery",
                "error",
                "history",
                "host",
                "id",
                "pane_dead",
                "row_wrapped",
                "screen",
                "session",
                "sessions",
                "truncated",
                "version",
            ] {
                if key == "truncated" && reply.completed.is_some() {
                    continue;
                }
                write_field(out, key, &value[key], 0)?;
            }
        }
        Ok(())
    }
}

fn write_raw(out: &mut impl Write, text: &str) -> io::Result<()> {
    write!(out, "{text}")?;
    if !text.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

fn write_field(out: &mut impl Write, key: &str, value: &Value, indent: usize) -> io::Result<()> {
    write!(
        out,
        "{:indent$}{key}{}",
        "",
        if key == "-" { "" } else { ":" }
    )?;
    match value {
        Value::Object(fields) => {
            writeln!(out)?;
            for (key, value) in fields {
                write_field(out, key, value, indent + 2)?;
            }
        }
        Value::Array(items) if !items.is_empty() => {
            writeln!(out)?;
            for item in items {
                write_field(out, "-", item, indent + 2)?;
            }
        }
        Value::String(s) if !s.is_empty() && !s.contains(['\r', '\n']) => writeln!(out, " {s}")?,
        _ => writeln!(out, " {value}")?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ScreenMode;
    use crate::reply::{Cursor, Delivery, ErrorCode, Problem, Size, WaitStatus};

    #[test]
    fn raw_markdown_and_terminal_spacing_are_preserved() {
        let mut reply = Reply::new(ActionKind::Read, "lab", Some("debug"));
        reply.timestamp_ms = 1793172517943;
        reply.cursor = Some(Cursor { x: 24, y: 24 });
        reply.size = Some(Size {
            height: 24,
            width: 24,
        });
        reply.screen = Some("$ cat README.md\n# Mon projet\n```bash\necho hello  \n```".into());
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "###screen\n$ cat README.md\n# Mon projet\n```bash\necho hello  \n```\n###metadata\ncursor: x: 24 y: 24\nsize: height: 24 width: 24\ntimestamp_ms: 1793172517943\n");
    }

    #[test]
    fn details_are_automatic_for_errors_and_never_mix_with_raw_screen() {
        let mut reply = Reply::new(ActionKind::Send, "lab", Some("debug"));
        reply.error = Some(Problem {
            code: ErrorCode::Timeout,
            message: "first\n###screen".into(),
        });
        reply.delivery = Delivery::Unknown;
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("action: send\n"));
        assert!(text.contains("delivery: unknown\n"));
        assert!(text.contains("error:\n  code: timeout\n"));
        assert!(text.contains("message: \"first\\n###screen\""));
        assert!(text.contains("screen: null\n"));
    }

    #[test]
    fn acknowledgements_keep_delivery_and_wait_status_without_a_fake_screen() {
        let mut reply = Reply::new(ActionKind::Send, "lab", Some("debug"));
        reply.id = Some("session-id".into());
        reply.delivery = Delivery::Acknowledged;
        reply.wait_status = Some(WaitStatus::Skipped);
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "action: send\nhost: lab\nsession: debug\nid: session-id\ndelivery: acknowledged\nwait_status: skipped\n"
        );
    }

    #[test]
    fn transfer_totals_are_printed_once() {
        let mut reply = Reply::new(ActionKind::Download, "lab", Some("debug"));
        reply.delivery = Delivery::Acknowledged;
        reply.screen = Some("Downloaded 1 files, 0 directories, 5 bytes.".into());
        reply.transfer = Some(crate::transfer::Report {
            bytes: 5,
            files: 1,
            directories: 0,
        });
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Downloaded 1 files, 0 directories, 5 bytes.\n"
        );
        let mut out = Vec::new();
        Options {
            detail: true,
            ..Options::default()
        }
        .write(&mut out, &reply)
        .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("transfer:\n"));
    }

    #[test]
    fn open_prints_ok_or_the_error_alone() {
        let mut reply = Reply::new(ActionKind::Open, "lab", Some("debug"));
        reply.id = Some("session-id".into());
        reply.delivery = Delivery::Acknowledged;
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "ok\n");

        reply.error = Some(Problem {
            code: ErrorCode::Transport,
            message: "SSH startup failed: host key unknown".into(),
        });
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "error: transport: SSH startup failed: host key unknown\n"
        );
    }

    fn format(args: &[&str]) -> Format {
        let args: Vec<OsString> = std::iter::once("shell")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        Options::from_raw_args(&args).format
    }

    #[test]
    fn value_options_come_from_the_clap_definition() {
        let values = ValueOptions::from_cli();
        for long in [
            "ssh",
            "timeout",
            "host",
            "text",
            "file",
            "width",
            "height",
            "history",
            "bytes",
            "screen",
            "config",
            "profile",
            "identity",
            "port",
            "jump",
            "local-forward",
            "remote-forward",
            "dynamic-forward",
            "ssh-config",
            "format",
        ] {
            assert!(values.long.iter().any(|n| n == long), "--{long}");
        }
        for short in ['i', 'p', 'J', 'L', 'R', 'D', 'F'] {
            assert!(values.short.contains(&short), "-{short}");
        }
        for flag in ["detail", "stdin", "recursive", "overwrite", "async"] {
            assert!(!values.long.iter().any(|n| n == flag), "--{flag}");
        }
        assert!(!values.short.contains(&'r'));
    }

    #[test]
    fn every_value_option_takes_exactly_one_value() {
        // `from_raw_args` skips exactly one argument after a value option.
        let mut command = <crate::Cli as clap::CommandFactory>::command();
        command.build();
        let mut pending = vec![&command];
        while let Some(command) = pending.pop() {
            for arg in command.get_arguments().filter(|a| !a.is_positional()) {
                if let Some(n) = arg.get_num_args().filter(|n| n.takes_values()) {
                    assert_eq!(n.max_values(), 1, "{}", arg.get_id());
                }
            }
            pending.extend(command.get_subcommands());
        }
    }

    #[test]
    fn option_values_cannot_change_output_preferences() {
        for option in [
            "--ssh",
            "--host",
            "--text",
            "--file",
            "--config",
            "--profile",
            "--identity",
            "-i",
            "--jump",
            "-J",
            "--screen",
            "--local-forward",
            "-L",
            "--ssh-config",
            "-F",
            "-ri",
        ] {
            assert!(
                matches!(format(&[option, "--format=json"]), Format::Markdown),
                "{option}"
            );
            assert!(
                matches!(format(&[option, "x", "--format", "json"]), Format::Json),
                "{option}"
            );
        }
        assert!(matches!(
            format(&["send", "debug", "--text", "--format json"]),
            Format::Markdown
        ));
    }

    #[test]
    fn output_flags_are_recovered_from_rejected_command_lines() {
        assert!(matches!(format(&["bogus", "--format=json"]), Format::Json));
        assert!(matches!(
            format(&["--format", "json", "bogus"]),
            Format::Json
        ));
        assert!(matches!(
            format(&["--text=x", "--format=json"]),
            Format::Json
        ));
        assert!(matches!(format(&["-ikey", "--format=json"]), Format::Json));
        assert!(matches!(format(&["-r", "--format=json"]), Format::Json));
        assert!(matches!(
            format(&["exec", "--", "--format=json"]),
            Format::Markdown
        ));
        let options = Options::from_raw_args(&["shell".into(), "--detail".into()]);
        assert!(options.detail);
    }

    #[test]
    fn screen_mode_is_always_visible_and_wraps_are_in_details() {
        let mut reply = Reply::new(ActionKind::Read, "lab", Some("debug"));
        reply.screen_mode = Some(ScreenMode::Delta);
        reply.wait_status = Some(WaitStatus::Quiet);
        reply.row_wrapped = Some(vec![false, true]);
        let mut out = Vec::new();
        Options::default().write(&mut out, &reply).unwrap();
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.starts_with("###screen delta\n"));
        assert!(text.contains("screen_mode: delta\n"));
        assert!(text.contains("wait_status: quiet\n"));
        assert!(!text.contains("row_wrapped:"));
        out.clear();
        Options {
            detail: true,
            ..Options::default()
        }
        .write(&mut out, &reply)
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("screen_mode:").count(), 1);
        assert_eq!(text.matches("wait_status:").count(), 1);
        assert!(text.contains("row_wrapped:\n  - false\n  - true\n"));
    }
}
