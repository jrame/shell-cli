//! Terminal output audit, activity tracking, screen baselines and grid rendering.
use super::{Reply, ScreenMode, TerminalReplies, WaitStatus, HISTORY, MAX_FRAME, SCREEN_QUIET};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

// Keep the evidence for an append beside the parser, under the same lock. A
// string suffix overlap cannot distinguish new repeated lines from old output.
#[derive(Default)]
pub(super) struct AppendAudit {
    pub(super) unsafe_output: bool,
    pub(super) escape: u8,
    pub(super) carriage_return: bool,
    parameters: Vec<u8>,
}

impl AppendAudit {
    pub(super) fn process(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.carriage_return {
                self.carriage_return = false;
                // ConPTY can redraw the current prompt after CR. The cell
                // comparison below proves that its existing prefix survived.
            }
            match self.escape {
                1 => {
                    self.parameters.clear();
                    match byte {
                        b'[' => self.escape = 2,
                        b']' => self.escape = 3,
                        _ => {
                            self.escape = 0;
                            self.unsafe_output = true;
                        }
                    }
                }
                2 => {
                    if (0x40..=0x7e).contains(&byte) {
                        // Colors, cursor visibility and bracketed paste do not
                        // change cells or cursor position. Bash toggles paste
                        // mode around every command, including through ConPTY.
                        let cosmetic = byte == b'm'
                            && self
                                .parameters
                                .iter()
                                .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':'));
                        let input_or_cursor_mode = matches!(byte, b'h' | b'l')
                            && matches!(self.parameters.as_slice(), b"25" | b"?25" | b"?2004");
                        // ConPTY clears blank padding with ECH/EL and can move
                        // right over spaces with CUF. The cell comparison
                        // rejects changed prefixes and text beyond the cursor.
                        let padding = (matches!(byte, b'X' | b'C')
                            && self.parameters.iter().all(u8::is_ascii_digit))
                            || (byte == b'K' && matches!(self.parameters.as_slice(), b"" | b"0"));
                        // ConPTY also pads a repainted prompt with spaces,
                        // then positions the cursor back at its actual end.
                        let position = matches!(byte, b'H' | b'f')
                            && self
                                .parameters
                                .iter()
                                .all(|b| b.is_ascii_digit() || *b == b';');
                        self.unsafe_output |=
                            !cosmetic && !input_or_cursor_mode && !padding && !position;
                        self.escape = 0;
                    } else {
                        self.parameter(byte);
                    }
                }
                3 => {
                    // Only window/icon titles are allowed. Other OSC commands
                    // remain a full-screen fallback, as do incomplete strings.
                    if byte == b';' {
                        self.unsafe_output |=
                            !matches!(self.parameters.as_slice(), b"0" | b"1" | b"2");
                        self.escape = 4;
                    } else if byte.is_ascii_digit() {
                        self.parameter(byte);
                    } else {
                        self.unsafe_output = true;
                        self.escape = 0;
                    }
                }
                4 => match byte {
                    0x07 => self.escape = 0,
                    0x1b => self.escape = 5,
                    _ => {}
                },
                5 => {
                    self.unsafe_output |= byte != b'\\';
                    self.escape = 0;
                }
                _ => match byte {
                    0x1b => {
                        self.escape = 1;
                    }
                    b'\r' => self.carriage_return = true,
                    b'\n' | b'\t' | 0x20..=0x7e | 0x80..=0xff => {}
                    _ => self.unsafe_output = true,
                },
            }
        }
    }

    fn parameter(&mut self, byte: u8) {
        if self.parameters.len() < 32 {
            self.parameters.push(byte);
        } else {
            self.unsafe_output = true;
        }
    }

    pub(super) fn safe(&self) -> bool {
        !self.unsafe_output && self.escape == 0 && !self.carriage_return
    }
}

pub(super) struct TerminalScreen {
    pub(super) parser: vt100::Parser<TerminalReplies>,
    pub(super) audit: AppendAudit,
    pub(super) activity: OutputActivity,
    /// Counts every possible screen change (output or direct mutation such as
    /// a resize). Unlike `activity.revision`, it never satisfies a screen wait.
    pub(super) changes: u64,
    /// Number of physical rows pushed into scrollback, including evicted rows.
    scrolled: u64,
}

impl TerminalScreen {
    pub(super) fn new(rows: u16, cols: u16, replies: TerminalReplies) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(rows, cols, HISTORY, replies),
            audit: AppendAudit::default(),
            activity: OutputActivity::default(),
            // Avoid reusing a previous owner's revision when a session name is
            // recycled. Leave room for increments within JSON's exact range.
            changes: ((Uuid::new_v4().as_u128() >> 80) as u64) + 1,
            scrolled: 0,
        }
    }

    pub(super) fn process(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.audit.process(bytes);
        // vt100 keeps a scrolled viewport anchored to its content as the
        // drawing grid advances. Use a one-line offset as a counter even
        // after scrollback fills. No other reader sees this temporary view.
        self.parser.screen_mut().set_scrollback(1);
        let before = self.screen().scrollback();
        self.parser.process(bytes);
        let screen = self.parser.screen_mut();
        if before == 0 {
            // The first row in history has no previous anchor.
            screen.set_scrollback(HISTORY);
        }
        let after = screen.scrollback();
        screen.set_scrollback(0);
        // If the anchor was lost (reset or excessive output in one chunk),
        // no delta spanning this update can be proven correct.
        self.audit.unsafe_output |= after < before || after == HISTORY;
        self.scrolled = self
            .scrolled
            .wrapping_add(after.saturating_sub(before) as u64);
        self.activity.record(Instant::now());
        self.changes = self.changes.wrapping_add(1);
    }

    pub(super) fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub(super) fn screen_mut(&mut self) -> &mut vt100::Screen {
        self.audit.unsafe_output = true;
        self.changes = self.changes.wrapping_add(1);
        self.parser.screen_mut()
    }
}

#[derive(Default)]
pub(super) struct OutputActivity {
    pub(super) revision: u64,
    pub(super) last_output: Option<Instant>,
}

impl OutputActivity {
    pub(super) fn record(&mut self, now: Instant) {
        self.revision = self.revision.wrapping_add(1);
        self.last_output = Some(now);
    }

    pub(super) fn outcome(
        &self,
        revision: u64,
        deadline: Instant,
        now: Instant,
    ) -> Option<WaitStatus> {
        // Quiet must have been reached by the deadline, even if the owner wakes
        // slightly late. Receiving bytes (including an echo) is only a heuristic.
        if self.revision != revision
            && self
                .last_output
                .is_some_and(|last| last + SCREEN_QUIET <= now && last + SCREEN_QUIET <= deadline)
        {
            Some(WaitStatus::Quiet)
        } else if now >= deadline {
            Some(WaitStatus::Timeout)
        } else {
            None
        }
    }
}

// Store only the visible grid. A compact byte offset per column lets us
// slice UTF-8 by terminal coordinates, including combining and wide cells.
#[derive(PartialEq, Eq)]
struct PhysicalRow {
    text: String,
    offsets: Vec<u16>,
    wrapped: bool,
}

fn cell_text(screen: &vt100::Screen, row: u16, col: u16) -> &str {
    match screen.cell(row, col) {
        Some(cell) if cell.is_wide_continuation() => "",
        Some(cell) if cell.has_contents() => cell.contents(),
        _ => " ",
    }
}

impl PhysicalRow {
    fn capture(screen: &vt100::Screen, row: u16) -> Self {
        let cols = screen.size().1;
        let mut text = String::with_capacity(cols as usize);
        let mut offsets = Vec::with_capacity(cols as usize + 1);
        offsets.push(0);
        for col in 0..cols {
            text.push_str(cell_text(screen, row, col));
            // At most 500 columns of 22 bytes per vt100 cell.
            offsets.push(text.len() as u16);
        }
        Self {
            text,
            offsets,
            wrapped: screen.row_wrapped(row),
        }
    }

    fn from(&self, col: usize) -> &str {
        &self.text[self.offsets[col] as usize..]
    }

    fn until(&self, col: usize) -> &str {
        &self.text[..self.offsets[col] as usize]
    }
}

struct ReadBaseline {
    revision: u64,
    scrolled: u64,
    rows: Vec<PhysicalRow>,
    cursor: (usize, usize),
    size: (u16, u16),
    alternate: bool,
}

impl ReadBaseline {
    fn capture(parser: &TerminalScreen) -> Self {
        let screen = parser.screen();
        let size = screen.size();
        let (row, col) = screen.cursor_position();
        Self {
            revision: parser.changes,
            scrolled: parser.scrolled,
            rows: (0..size.0)
                .map(|row| PhysicalRow::capture(screen, row))
                .collect(),
            cursor: (row as usize, col as usize),
            size,
            alternate: screen.alternate_screen(),
        }
    }

    fn full(&self) -> (String, Vec<bool>) {
        let text = self
            .rows
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        (text, self.rows.iter().map(|r| r.wrapped).collect())
    }

    fn blank_after_cursor(&self) -> bool {
        let (row, col) = self.cursor;
        self.rows[row].from(col).trim_matches(' ').is_empty()
            && self.rows[row + 1..]
                .iter()
                .all(|r| r.text.trim_matches(' ').is_empty())
    }

    fn delta(&self, next: &Self, screen: &mut vt100::Screen) -> Option<(String, Vec<bool>)> {
        if self.revision == next.revision {
            return Some((String::new(), Vec::new()));
        }
        if self.size != next.size || self.alternate || next.alternate {
            return None;
        }
        let scrolled = usize::try_from(next.scrolled.checked_sub(self.scrolled)?).ok()?;
        // If the previous cursor itself scrolled off the screen, return a
        // full screen instead of guessing at lost text.
        let start = self.cursor.0.checked_sub(scrolled)?;
        let col = self.cursor.1;
        let (end, end_col) = next.cursor;
        // A cursor at the last column can mean a pending automatic wrap.
        if (end, end_col) < (start, col)
            || col >= self.size.1 as usize - 1
            || end_col >= next.size.1 as usize - 1
            || self.rows[scrolled..self.cursor.0] != next.rows[..start]
            || self.rows[self.cursor.0].until(col) != next.rows[start].until(col)
            || !self.blank_after_cursor()
            || !next.blank_after_cursor()
        {
            return None;
        }
        if scrolled > 0 {
            // A repaint followed by scrolling could otherwise hide a change
            // above the previous cursor. Inspect only the rows that moved.
            screen.set_scrollback(scrolled);
            let unchanged = screen.scrollback() == scrolled
                && (0..scrolled)
                    .all(|row| self.rows[row] == PhysicalRow::capture(screen, row as u16));
            screen.set_scrollback(0);
            if !unchanged {
                return None;
            }
        }
        if (start, col) == next.cursor {
            return (self.rows[scrolled..] == next.rows[..next.rows.len() - scrolled])
                .then(|| (String::new(), Vec::new()));
        }
        let mut text = String::new();
        let mut wrapped = Vec::with_capacity(end - start + 1);
        for row in start..=end {
            let line = &next.rows[row];
            let begin = if row == start { col } else { 0 };
            let stop = if row == end {
                end_col
            } else {
                self.size.1 as usize
            };
            if row > start {
                text.push('\n');
            }
            text.push_str(&line.text[line.offsets[begin] as usize..line.offsets[stop] as usize]);
            wrapped.push(line.wrapped);
        }
        Some((text, wrapped))
    }
}

/// Keep explicit readers independent of the ordinary read/send cursor.
/// A missing or invalidated revision always produces a full snapshot.
#[derive(Default)]
pub(super) struct ReadCache {
    shared: Option<Arc<ReadBaseline>>,
    recent: VecDeque<Arc<ReadBaseline>>,
}

impl ReadCache {
    fn capture(&mut self, parser: &mut TerminalScreen) -> Arc<ReadBaseline> {
        if let Some(last) = self
            .recent
            .back()
            .filter(|last| last.revision == parser.changes)
        {
            return last.clone();
        }
        if !parser.audit.safe() {
            // Every cursor preceding a repaint has to resynchronize, even
            // when a different reader saw the repaint first.
            self.recent.clear();
            self.shared = None;
        }
        parser.audit.unsafe_output = parser.audit.escape != 0 || parser.audit.carriage_return;
        let next = Arc::new(ReadBaseline::capture(parser));
        self.recent.push_back(next.clone());
        next
    }

    pub(super) fn render(
        &mut self,
        parser: &mut TerminalScreen,
        mode: ScreenMode,
        history: u16,
        since: Option<u64>,
        tail: Option<u16>,
        reply: &mut Reply,
    ) {
        let next = self.capture(parser);
        reply.screen_revision = Some(next.revision);
        let screen = parser.parser.screen_mut();
        let mut delta = None;
        if matches!(mode, ScreenMode::Delta) && history == 0 && tail.is_none() {
            let previous = match since {
                Some(id) => self.recent.iter().find(|r| r.revision == id),
                None => self.shared.as_ref(),
            };
            delta = previous.and_then(|previous| previous.delta(&next, screen));
        }
        // The eighth previous revision is valid for this request.
        if self.recent.len() > 8 {
            self.recent.pop_front();
        }
        reply.history = None;
        reply.truncated = false;
        reply.screen_mode = Some(ScreenMode::Full);
        let (text, wrapped) = if let Some(n) = tail {
            // Skip unused space beneath the last text row while keeping
            // an empty cursor line after a trailing newline.
            let last = next
                .rows
                .iter()
                .rposition(|r| !r.text.trim_matches(' ').is_empty())
                .unwrap_or(0)
                .max(next.cursor.0);
            let first = (last + 1).saturating_sub(n as usize);
            let count = (n as usize).saturating_sub(last + 1);
            let (mut text, mut wraps, clipped) = history_rows(screen, count);
            reply.truncated = first > 0 || clipped;
            for row in &next.rows[first..=last] {
                if !wraps.is_empty() {
                    text.push('\n');
                }
                text.push_str(&row.text);
                wraps.push(row.wrapped);
            }
            (text, wraps)
        } else if let Some(delta) = delta {
            reply.screen_mode = Some(ScreenMode::Delta);
            delta
        } else {
            if history > 0 {
                let (text, _, clipped) = history_rows(screen, history as usize);
                reply.history = Some(text);
                reply.truncated = clipped;
            }
            next.full()
        };
        reply.screen = Some(text);
        reply.row_wrapped = Some(wrapped);
        if since.is_none() && tail.is_none() {
            self.shared = Some(next);
        }
    }
}

fn history_rows(screen: &mut vt100::Screen, count: usize) -> (String, Vec<bool>, bool) {
    // Reserve room for the visible grid, metadata and JSON escaping. A cell
    // can hold multiple combining marks, so a row limit alone is insufficient.
    bounded_history(screen, count, MAX_FRAME as usize / 2)
}

pub(super) fn bounded_history(
    screen: &mut vt100::Screen,
    count: usize,
    budget: usize,
) -> (String, Vec<bool>, bool) {
    let (rows, cols) = screen.size();
    screen.set_scrollback(HISTORY);
    let available = screen.scrollback();
    let wanted = count.min(available);
    let mut offset = 0;
    let mut bytes = 0;
    let mut lines = Vec::with_capacity(wanted);
    // Prefer the newest complete rows if the byte budget is exhausted.
    'pages: while offset < wanted {
        let batch = (wanted - offset).min(rows as usize);
        offset += batch;
        screen.set_scrollback(offset);
        for row in (0..batch as u16).rev() {
            let mut line = String::with_capacity(cols as usize);
            for col in 0..cols {
                line.push_str(cell_text(screen, row, col));
            }
            bytes += line.len() + usize::from(!lines.is_empty());
            if bytes > budget {
                break 'pages;
            }
            lines.push((line, screen.row_wrapped(row)));
        }
    }
    screen.set_scrollback(0);
    let clipped = available > lines.len() || available == HISTORY;
    let mut text = String::with_capacity(bytes.min(budget));
    let mut wraps = Vec::with_capacity(lines.len());
    for (line, wrapped) in lines.into_iter().rev() {
        if !wraps.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
        wraps.push(wrapped);
    }
    (text, wraps, clipped)
}

#[cfg(test)]
pub(super) fn grid(screen: &vt100::Screen) -> String {
    let (rows, cols) = screen.size();
    let mut output = String::with_capacity(rows as usize * (cols as usize + 1));
    for row in 0..rows {
        if row != 0 {
            output.push('\n');
        }
        for col in 0..cols {
            output.push_str(cell_text(screen, row, col));
        }
    }
    output
}
