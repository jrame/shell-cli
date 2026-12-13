//! Owner-side waits. The reader observes run markers even if output has
//! scrolled out of the VT grid before the owner processes its next request.
use super::{
    fault, local, quote, ssh, Delivery, ErrorCode, Fault, Instant, Reply, Terminal, Uuid,
    WaitStatus, MAX_INPUT,
};

pub(super) enum Condition {
    Quiet,
    Run,
    Change(u64),
    Match {
        pattern: regex::Regex,
        checked: Option<u64>,
        next: Instant,
    },
}

/// A scan may cost tens of milliseconds on a large Unicode screen. Waiting
/// four times its cost bounds each wait to about a fifth of the owner loop.
const SCAN_BACKOFF: u32 = 4;

impl Condition {
    pub(super) fn poll(
        &mut self,
        terminal: &Terminal,
        revision: u64,
        deadline: Instant,
        dead: bool,
    ) -> Option<WaitStatus> {
        let now = Instant::now();
        match self {
            Self::Quiet if !dead => {
                return terminal
                    .parser
                    .lock()
                    .unwrap()
                    .activity
                    .outcome(revision, deadline, now)
            }
            Self::Quiet => {}
            Self::Run => {
                let capture = terminal.run.lock().unwrap();
                if capture
                    .as_ref()
                    .is_some_and(|run| run.code.is_some() && run.finished <= deadline)
                {
                    return Some(WaitStatus::Completed);
                }
            }
            Self::Change(start) => {
                if terminal.parser.lock().unwrap().changes != *start {
                    return Some(WaitStatus::Changed);
                }
            }
            Self::Match {
                pattern,
                checked,
                next,
            } => {
                // Always check the final screen before reporting a timeout or close.
                if now >= *next || now >= deadline || dead {
                    let screen = {
                        let parser = terminal.parser.lock().unwrap();
                        (*checked != Some(parser.changes)).then(|| {
                            *checked = Some(parser.changes);
                            parser.screen().contents()
                        })
                    };
                    // Match without the parser lock so output keeps flowing.
                    if let Some(screen) = screen {
                        let found = pattern.is_match(&screen);
                        *next = Instant::now() + now.elapsed() * SCAN_BACKOFF;
                        if found {
                            return Some(WaitStatus::Matched);
                        }
                    }
                }
            }
        }
        if dead {
            Some(WaitStatus::Closed)
        } else if now >= deadline {
            Some(WaitStatus::Timeout)
        } else {
            None
        }
    }
}

/// Each marker fits the smallest supported terminal. The shell assembles
/// both halves so even an echoed command cannot complete its own request.
pub(super) struct RunCapture {
    start: String,
    end: String,
    started: Instant,
    finished: Instant,
    recording: bool,
    code: Option<i32>,
    pending: Vec<u8>,
    data: Vec<u8>,
    truncated: bool,
}

impl RunCapture {
    fn new() -> Self {
        let now = Instant::now();
        let token = Uuid::new_v4().simple().to_string();
        Self {
            start: token[..16].into(),
            end: token[16..].into(),
            started: now,
            finished: now,
            recording: false,
            code: None,
            pending: Vec::new(),
            data: Vec::new(),
            truncated: false,
        }
    }

    fn command(&self, script: &str) -> String {
        // Encode control characters so readline cannot interpret tabs or
        // newlines before eval. Break long lines only between quoted chunks.
        let mut encoded = String::new();
        let mut piece = String::new();
        for ch in script.chars() {
            match ch {
                '\\' => piece.push_str("\\0134"),
                '\n' => piece.push_str("\\0012"),
                '\r' => piece.push_str("\\0015"),
                '\t' => piece.push_str("\\0011"),
                '!' => piece.push_str("\\0041"),
                '\'' => piece.push_str("\\0047"),
                _ => piece.push(ch),
            }
            if piece.len() >= 1024 {
                encoded.push_str(&quote(&piece));
                encoded.push_str("\\\r");
                piece.clear();
            }
        }
        encoded.push_str(&quote(&piece));
        format!("printf '\\n%s%s\\n' {} {}; eval \"$(printf '%b' {})\"; printf '\\n%s%s%03d.\\n' {} {} \"$?\"\r",
            &self.start[..8], &self.start[8..], encoded, &self.end[..8], &self.end[8..])
    }

    fn consume(&mut self, n: usize) {
        let keep = n.min(ssh::MAX_OUTPUT - self.data.len());
        self.data.extend_from_slice(&self.pending[..keep]);
        self.truncated |= keep < n;
        self.pending.drain(..n);
    }

    pub(super) fn process(&mut self, bytes: &[u8]) {
        if self.code.is_some() {
            return;
        }
        self.pending.extend_from_slice(bytes);
        if !self.recording {
            let Some(pos) = self
                .pending
                .windows(16)
                .position(|w| w == self.start.as_bytes())
            else {
                let drop = self.pending.len().saturating_sub(15);
                self.pending.drain(..drop);
                return;
            };
            self.pending.drain(..pos + 16);
            self.recording = true;
        }
        let marker = self.pending.windows(20).enumerate().find_map(|(i, w)| {
            if w[..16] != *self.end.as_bytes()
                || w[19] != b'.'
                || !w[16..19].iter().all(u8::is_ascii_digit)
            {
                return None;
            }
            let code = std::str::from_utf8(&w[16..19]).ok()?.parse::<u8>().ok()?;
            Some((i, i32::from(code)))
        });
        if let Some((n, code)) = marker {
            self.consume(n);
            self.pending.clear();
            self.code = Some(code);
            self.finished = Instant::now();
        } else {
            self.consume(self.pending.len().saturating_sub(19));
        }
    }

    fn finish(mut self, status: WaitStatus, reply: &mut Reply) -> Result<(), Fault> {
        self.consume(self.pending.len());
        let complete = status == WaitStatus::Completed;
        let elapsed = if complete {
            self.finished - self.started
        } else {
            self.started.elapsed()
        };
        reply.duration_ms = Some(elapsed.as_millis() as u64);
        let (text, clipped) = displayed(&String::from_utf8_lossy(&self.data));
        self.truncated |= clipped;
        reply.truncated = self.truncated;
        let text = text.strip_prefix('\n').unwrap_or(&text);
        // ConPTY can repaint blank rows left by the echoed command line.
        let text = if cfg!(windows) {
            text.trim_start_matches('\n')
        } else {
            text
        };
        reply.output = Some(
            if complete && !self.truncated {
                text.strip_suffix('\n').unwrap_or(text)
            } else {
                text
            }
            .to_owned(),
        );
        reply.completed = Some(complete);
        if !complete {
            reply.delivery = Delivery::Unknown;
            return Err(fault(
                if status == WaitStatus::Closed {
                    ErrorCode::SessionClosed
                } else {
                    ErrorCode::Timeout
                },
                "no completion marker received in time; inspect the session before retrying",
            ));
        }
        reply.exit_code = self.code;
        if let Some(code) = self.code.filter(|code| *code != 0) {
            return Err(fault(
                ErrorCode::Remote,
                format!("shell command exited with code {code}"),
            ));
        }
        Ok(())
    }
}

/// Longest rendered line; longer lines are clipped and reported as truncated.
const MAX_LINE: usize = 65_536;

/// Approximates the text the terminal displayed for the captured bytes.
/// Carriage returns, backspaces, cursor-forward, erase-in-line and
/// erase-character apply within a line; other control sequences are dropped
/// and trailing spaces trimmed. Returns whether a line was clipped.
fn displayed(raw: &str) -> (String, bool) {
    let mut text = String::with_capacity(raw.len());
    let (mut line, mut col, mut clipped) = (Vec::<char>::new(), 0usize, false);
    let mut chars = raw.chars().peekable();
    let end_line = |text: &mut String, line: &mut Vec<char>| {
        let end = line.iter().rposition(|c| *c != ' ').map_or(0, |i| i + 1);
        text.extend(&line[..end]);
        line.clear();
    };
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let mut last = None;
                    for p in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&p) {
                            last = Some(p);
                            break;
                        }
                        params.push(p);
                    }
                    let n = params.parse::<usize>().unwrap_or(0).clamp(1, MAX_LINE);
                    match last {
                        Some('C') => col = (col + n).min(MAX_LINE),
                        Some('X') => {
                            let end = (col + n).min(line.len());
                            line[col.min(end)..end].fill(' ');
                        }
                        Some('K') if params.is_empty() || params == "0" => line.truncate(col),
                        _ => {}
                    }
                }
                // OSC, DCS, SOS, PM and APC strings end with BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(p) = chars.next() {
                        if p == '\x07' || (p == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // Character set selection and similar: one more byte.
                Some(' '..='/') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' => col = 0,
            '\n' => {
                end_line(&mut text, &mut line);
                text.push('\n');
                col = 0;
            }
            '\x08' => col = col.saturating_sub(1),
            c if c.is_control() && c != '\t' => {}
            _ if col >= MAX_LINE => clipped = true,
            c => {
                if col < line.len() {
                    line[col] = c;
                } else {
                    line.resize(col, ' ');
                    line.push(c);
                }
                col += 1;
            }
        }
    }
    end_line(&mut text, &mut line);
    (text, clipped)
}

pub(super) fn start_run(terminal: &mut Terminal, script: &str, timeout: u64) -> Result<(), Fault> {
    if script.len() > MAX_INPUT
        || script.trim().is_empty()
        || script
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(fault(ErrorCode::Validation, "invalid run input"));
    }
    // Windows pipes and editors add CRLF; a POSIX shell would read the CR
    // as part of each command or heredoc delimiter.
    let capture = RunCapture::new();
    let command = capture.command(&script.replace("\r\n", "\n"));
    {
        let mut slot = terminal.run.lock().unwrap();
        if slot.is_some() {
            return Err(fault(ErrorCode::Conflict, "a run is already pending"));
        }
        *slot = Some(capture);
    }
    if let Err(e) = terminal.send(command.into_bytes(), timeout) {
        terminal.run.lock().unwrap().take();
        return Err(e);
    }
    Ok(())
}

pub(super) fn finish_run(
    terminal: &Terminal,
    status: WaitStatus,
    reply: &mut Reply,
) -> Result<(), Fault> {
    let capture = terminal
        .run
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| local("missing command capture"))?;
    capture.finish(status, reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reply::ActionKind;
    #[test]
    fn echoed_input_and_split_markers() {
        let mut run = RunCapture::new();
        let cmd = run.command("printf '%s' 'abc'");
        run.process(cmd.as_bytes());
        assert!(!run.recording);
        let stream = format!("{}\r\nabc\r\n{}007.\r\nprompt", run.start, run.end);
        for b in stream.bytes() {
            run.process(&[b]);
        }
        let mut reply = Reply::new(ActionKind::Run, "lab", Some("demo"));
        assert_eq!(
            run.finish(WaitStatus::Completed, &mut reply)
                .unwrap_err()
                .code,
            ErrorCode::Remote
        );
        assert_eq!(reply.exit_code, Some(7));
        assert_eq!(reply.output.as_deref(), Some("abc"));
    }
    #[test]
    fn displayed_text_applies_line_controls_and_drops_sequences() {
        let cases = [
            // Streams observed from Windows ConPTY with a real SSH server.
            ("\x1b[K\n\x1b[?2004hok\x1b[22X", "\nok"),
            (
                "        \na          b|\x1b[11X\nx       y|\x1b[14X\n1\x1b[23X\n",
                "\na          b|\nx       y|\n1\n",
            ),
            ("\r\n198\x1b[21X\r\n\x1b[24X", "\n198\n"),
            // Progress redraws, cursor moves, erases, OSC titles and charsets.
            ("50%\r100%\x1b[K\r\ndone", "100%\ndone"),
            ("abcdef\rxy\x1b[Kz", "xyz"),
            ("a\x1b[3Cb\x08\x08c", "a  cb"),
            ("abcdef\r\x1b[2Cx\x1b[2X", "abx  f"),
            (
                "\x1b]0;title\x07\x1b(Bplain\x1b]8;;u\x1b\\link\x1b[1;31m!",
                "plainlink!",
            ),
            ("tab\there  \n", "tab\there\n"),
        ];
        for (raw, expected) in cases {
            assert_eq!(displayed(raw), (expected.to_owned(), false), "{raw:?}");
        }
        let (text, clipped) = displayed(&format!("\x1b[{}Cx", MAX_LINE * 4));
        assert!(clipped && text.is_empty());
    }
    #[test]
    fn marker_survives_truncation() {
        let mut run = RunCapture::new();
        run.process(run.start.clone().as_bytes());
        for _ in 0..130 {
            run.process(&[b'x'; 8192]);
        }
        run.process(format!("{}000.", run.end).as_bytes());
        assert!(run.truncated);
        assert_eq!(run.code, Some(0));
        assert_eq!(run.data.len(), ssh::MAX_OUTPUT);
    }
    #[cfg(unix)]
    #[test]
    fn shell_state_persists_and_multiline_input_roundtrips() {
        let mut run = RunCapture::new();
        let command = run
            .command("x='a b'\nprintf '%s' \"$x!\\é\"\nfalse")
            .replace('\r', "\n");
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("{command}printf '%s' \"$x\"")])
            .output()
            .unwrap();
        assert!(output.stdout.ends_with(b"a b"));
        run.process(&output.stdout);
        assert_eq!(run.code, Some(1));
        assert_eq!(run.data, b"\na b!\\\xc3\xa9\n");
    }
}
