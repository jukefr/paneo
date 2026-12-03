pub mod input;
pub mod osc;

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags as AlacFlags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    Color as AnsiColor, CursorShape as AnsiCursorShape, NamedColor, Processor,
};
use paneo_protocol::{Cell, Color, CursorShape, CursorState, Size, cell_flags};

pub use input::{encode_key_to_pty, encode_mouse_to_pty, encode_paste_to_pty};
use osc::{OscEvent, OscScanner};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtEvent {
    TitleChanged(Option<String>),
    CwdChanged(String),
    ClipboardCopy(String),
    Bell,
    PtyWrite(Vec<u8>),
    CommandFinished { exit_code: Option<i32> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalModes {
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub mouse_mode: bool,
    pub mouse_report_click: bool,
    pub mouse_sgr: bool,
    pub mouse_drag: bool,
    pub mouse_motion: bool,
    pub alt_screen: bool,
    pub line_wrap: bool,
    pub show_cursor: bool,
    pub focus_in_out: bool,
}

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub cursor: CursorState,
    pub scroll_offset: usize,
    pub history_lines: usize,
}

pub trait TerminalBackend: Send {
    fn feed(&mut self, bytes: &[u8]) -> Vec<VtEvent>;
    fn resize(&mut self, size: Size);
    fn size(&self) -> Size;
    fn snapshot(&self) -> TerminalSnapshot;
    fn modes(&self) -> TerminalModes;
    fn scroll_display(&mut self, delta: i32);
    fn reset_scroll(&mut self);
    fn history_lines(&self) -> usize;
    fn display_offset(&self) -> usize;
    fn title(&self) -> Option<&str>;
    fn cwd(&self) -> Option<&str>;
    fn last_command_output(&self) -> Option<&str>;
    fn prompt_history_lines(&self) -> &[i64];
    fn line_text(&self, grid_line: i32) -> String;
    fn all_lines_text(&self) -> Vec<String>;
    /// Export scrollback + visible screen with SGR styling and cursor position
    /// as an ANSI byte stream that reproduces the terminal state after hot-reload.
    fn export_ansi_replay(&self) -> Vec<u8>;
}

#[derive(Clone, Copy)]
struct TermDimensions {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Default)]
struct EventCollector {
    events: Arc<Mutex<Vec<Event>>>,
}

impl EventCollector {
    fn drain(&self) -> Vec<Event> {
        let mut guard = self.events.lock().expect("event collector poisoned");
        std::mem::take(&mut *guard)
    }
}

impl EventListener for EventCollector {
    fn send_event(&self, event: Event) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

pub struct AlacrittyBackend {
    term: Term<EventCollector>,
    processor: Processor,
    events: EventCollector,
    osc_scanner: OscScanner,
    cols: u16,
    rows: u16,
    title: Option<String>,
    cwd: Option<String>,
    /// Monotonic line counter tracking shell prompts (OSC 133;A) & output starts (OSC 133;C).
    prompt_lines: Vec<i64>,
    active_output_capture: Option<Vec<String>>,
    last_command_output: Option<String>,
    last_cmd_start_history: Option<usize>,
    last_cmd_start_cursor_line: Option<i32>,
}

impl AlacrittyBackend {
    pub fn new(size: Size, scrollback_lines: usize) -> Self {
        let cols = size.cols.max(2);
        let rows = size.rows.max(1);
        let dims = TermDimensions {
            cols: cols as usize,
            rows: rows as usize,
        };
        let config = TermConfig {
            scrolling_history: scrollback_lines,
            ..TermConfig::default()
        };
        let events = EventCollector::default();
        let term = Term::new(config, &dims, events.clone());
        Self {
            term,
            processor: Processor::new(),
            events,
            osc_scanner: OscScanner::default(),
            cols,
            rows,
            title: None,
            cwd: None,
            prompt_lines: Vec::new(),
            active_output_capture: None,
            last_command_output: None,
            last_cmd_start_history: None,
            last_cmd_start_cursor_line: None,
        }
    }

    fn capture_output_since_start(&self) -> Option<String> {
        let start_hist = self.last_cmd_start_history?;
        let start_cursor = self.last_cmd_start_cursor_line?;
        let grid = self.term.grid();
        let cur_hist = grid.history_size();
        let cur_line = grid.cursor.point.line.0;

        let hist_delta = cur_hist.saturating_sub(start_hist) as i32;
        let begin_line = start_cursor - hist_delta;
        let end_line = cur_line;
        if end_line < begin_line {
            return None;
        }

        let min_line = -(cur_hist as i32);
        let clamped_begin = begin_line.max(min_line);
        let mut lines = Vec::new();
        for l in clamped_begin..=end_line {
            lines.push(self.line_text(l));
        }
        while lines.last().is_some_and(|s| s.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }
}

impl TerminalBackend for AlacrittyBackend {
    fn feed(&mut self, bytes: &[u8]) -> Vec<VtEvent> {
        let osc_events = self.osc_scanner.scan(bytes);
        let mut out = Vec::new();
        let mut cursor = 0usize;

        for (offset, osc) in osc_events {
            if offset > cursor {
                self.processor.advance(&mut self.term, &bytes[cursor..offset]);
                cursor = offset;
            }
            match osc {
                OscEvent::Cwd(path) => {
                    if self.cwd.as_deref() != Some(path.as_str()) {
                        self.cwd = Some(path.clone());
                        out.push(VtEvent::CwdChanged(path));
                    }
                }
                OscEvent::PromptStart => {
                    let grid = self.term.grid();
                    let abs_line = grid.history_size() as i64 + grid.cursor.point.line.0 as i64;
                    if self.prompt_lines.last().copied() != Some(abs_line) {
                        self.prompt_lines.push(abs_line);
                        if self.prompt_lines.len() > 512 {
                            self.prompt_lines.remove(0);
                        }
                    }
                }
                OscEvent::CommandOutputStart => {
                    let grid = self.term.grid();
                    self.last_cmd_start_history = Some(grid.history_size());
                    self.last_cmd_start_cursor_line = Some(grid.cursor.point.line.0);
                    self.active_output_capture = Some(Vec::new());
                }
                OscEvent::CommandFinished(exit_code) => {
                    if let Some(captured) = self.capture_output_since_start() {
                        self.last_command_output = Some(captured);
                    }
                    self.active_output_capture = None;
                    out.push(VtEvent::CommandFinished { exit_code });
                }
            }
        }

        if cursor < bytes.len() {
            self.processor.advance(&mut self.term, &bytes[cursor..]);
        }

        for ev in self.events.drain() {
            match ev {
                Event::Title(t) => {
                    self.title = Some(t.clone());
                    out.push(VtEvent::TitleChanged(Some(t)));
                }
                Event::ResetTitle => {
                    self.title = None;
                    out.push(VtEvent::TitleChanged(None));
                }
                Event::ClipboardStore(_, text) => {
                    out.push(VtEvent::ClipboardCopy(text));
                }
                Event::Bell => {
                    out.push(VtEvent::Bell);
                }
                Event::PtyWrite(text) => {
                    out.push(VtEvent::PtyWrite(text.into_bytes()));
                }
                Event::TextAreaSizeRequest(cb) => {
                    let reply = cb(alacritty_terminal::event::WindowSize {
                        num_lines: self.rows,
                        num_cols: self.cols,
                        cell_width: 8,
                        cell_height: 16,
                    });
                    if !reply.is_empty() {
                        out.push(VtEvent::PtyWrite(reply.into_bytes()));
                    }
                }
                _ => {}
            }
        }

        out
    }

    fn resize(&mut self, size: Size) {
        let cols = size.cols.max(2);
        let rows = size.rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let dims = TermDimensions {
            cols: cols as usize,
            rows: rows as usize,
        };
        self.term.resize(dims);
    }

    fn size(&self) -> Size {
        Size {
            cols: self.cols,
            rows: self.rows,
        }
    }

    fn snapshot(&self) -> TerminalSnapshot {
        let content = self.term.renderable_content();
        let cols = self.cols as usize;
        let rows = self.rows as usize;
        let display_offset = content.display_offset;
        let mut cells = vec![Cell::default(); cols * rows];

        for indexed in content.display_iter {
            let line = indexed.point.line.0 + display_offset as i32;
            let col = indexed.point.column.0;
            if line < 0 || line >= rows as i32 || col >= cols {
                continue;
            }
            let idx = (line as usize) * cols + col;
            cells[idx] = convert_cell(indexed.cell);
        }

        let cursor_point = content.cursor.point;
        let cursor_line = cursor_point.line.0 + display_offset as i32;
        let cursor_visible = content.mode.contains(TermMode::SHOW_CURSOR)
            && display_offset == 0
            && cursor_line >= 0
            && cursor_line < rows as i32
            && cursor_point.column.0 < cols
            && !matches!(content.cursor.shape, AnsiCursorShape::Hidden);

        let shape = match content.cursor.shape {
            AnsiCursorShape::Block | AnsiCursorShape::HollowBlock => CursorShape::Block,
            AnsiCursorShape::Underline => CursorShape::Underline,
            AnsiCursorShape::Beam => CursorShape::Beam,
            AnsiCursorShape::Hidden => CursorShape::Hidden,
        };

        let cursor = CursorState {
            x: cursor_point.column.0.min(cols.saturating_sub(1)) as u16,
            y: cursor_line.clamp(0, rows.saturating_sub(1) as i32) as u16,
            shape,
            visible: cursor_visible,
        };

        TerminalSnapshot {
            cols: self.cols,
            rows: self.rows,
            cells,
            cursor,
            scroll_offset: display_offset,
            history_lines: self.term.grid().history_size(),
        }
    }

    fn modes(&self) -> TerminalModes {
        let m = *self.term.mode();
        TerminalModes {
            app_cursor: m.contains(TermMode::APP_CURSOR),
            bracketed_paste: m.contains(TermMode::BRACKETED_PASTE),
            mouse_mode: m.intersects(TermMode::MOUSE_MODE),
            mouse_report_click: m.contains(TermMode::MOUSE_REPORT_CLICK),
            mouse_sgr: m.contains(TermMode::SGR_MOUSE),
            mouse_drag: m.contains(TermMode::MOUSE_DRAG),
            mouse_motion: m.contains(TermMode::MOUSE_MOTION),
            alt_screen: m.contains(TermMode::ALT_SCREEN),
            line_wrap: m.contains(TermMode::LINE_WRAP),
            show_cursor: m.contains(TermMode::SHOW_CURSOR),
            focus_in_out: m.contains(TermMode::FOCUS_IN_OUT),
        }
    }

    fn scroll_display(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    fn reset_scroll(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    fn history_lines(&self) -> usize {
        self.term.grid().history_size()
    }

    fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    fn last_command_output(&self) -> Option<&str> {
        self.last_command_output.as_deref()
    }

    fn prompt_history_lines(&self) -> &[i64] {
        &self.prompt_lines
    }

    fn line_text(&self, grid_line: i32) -> String {
        let grid = self.term.grid();
        let min_line = -(grid.history_size() as i32);
        let max_line = (self.rows as i32) - 1;
        if grid_line < min_line || grid_line > max_line {
            return String::new();
        }
        let mut s = String::with_capacity(self.cols as usize);
        for c in 0..(self.cols as usize) {
            let cell = &grid[Point::new(Line(grid_line), Column(c))];
            if cell.flags.contains(AlacFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(AlacFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            s.push(cell.c);
        }
        s.trim_end().to_string()
    }

    fn all_lines_text(&self) -> Vec<String> {
        let grid = self.term.grid();
        let min_line = -(grid.history_size() as i32);
        let max_line = (self.rows as i32) - 1;
        let mut out = Vec::with_capacity((max_line - min_line + 1) as usize);
        for l in min_line..=max_line {
            out.push(self.line_text(l));
        }
        out
    }

    fn export_ansi_replay(&self) -> Vec<u8> {
        use std::fmt::Write as _;

        let mode = *self.term.mode();
        let is_alt = mode.contains(TermMode::ALT_SCREEN);
        let grid = self.term.grid();
        let history = if is_alt { 0 } else { grid.history_size() };
        // Cap replayed scrollback to 4000 lines so hot-reload stays instant (<20ms).
        let replay_history = history.min(4000);
        let min_line = -(replay_history as i32);
        let max_line = (self.rows as i32) - 1;
        let cols = self.cols as usize;

        let mut out = String::with_capacity((replay_history + self.rows as usize) * 48);

        if is_alt {
            // Re-enter alternate screen before painting so full-screen TUIs stay off the
            // primary scrollback buffer (preventing line reflow on subsequent resizes).
            out.push_str("\x1b[?1049h");
        } else if replay_history > 0 {
            // 1. Replay primary-screen scrollback lines (text + colors) into history.
            for line_idx in min_line..0 {
                append_styled_line(&mut out, grid, line_idx, cols);
                out.push_str("\x1b[0m\r\n");
            }
            // Push the last scrollback line up into history by writing `rows` blank lines,
            // then home and paint the exact visible screen.
            for _ in 0..self.rows {
                out.push_str("\r\n");
            }
        }

        // 2. Disable autowrap while painting visible rows so full-width lines (e.g. box borders)
        // never wrap onto the following row or scroll the bottom line during replay.
        out.push_str("\x1b[?7l\x1b[0m\x1b[2J");
        for line_idx in 0..=max_line {
            let _ = write!(out, "\x1b[{};1H", line_idx + 1);
            append_styled_line(&mut out, grid, line_idx, cols);
            out.push_str("\x1b[0m");
        }

        // 3. Restore cursor position.
        let cur = grid.cursor.point;
        let cur_row = cur.line.0.clamp(0, max_line) + 1;
        let cur_col = (cur.column.0.min(cols.saturating_sub(1))) + 1;
        let _ = write!(out, "\x1b[{cur_row};{cur_col}H");

        // 4. Restore active DEC private terminal modes (mouse, paste, wrap, cursor, focus).
        if mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7h");
        }
        if !mode.contains(TermMode::SHOW_CURSOR) {
            out.push_str("\x1b[?25l");
        }
        if mode.contains(TermMode::APP_CURSOR) {
            out.push_str("\x1b[?1h");
        }
        if mode.contains(TermMode::BRACKETED_PASTE) {
            out.push_str("\x1b[?2004h");
        }
        if mode.contains(TermMode::FOCUS_IN_OUT) {
            out.push_str("\x1b[?1004h");
        }
        if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            out.push_str("\x1b[?1000h");
        }
        if mode.contains(TermMode::MOUSE_DRAG) {
            out.push_str("\x1b[?1002h");
        }
        if mode.contains(TermMode::MOUSE_MOTION) {
            out.push_str("\x1b[?1003h");
        }
        if mode.contains(TermMode::SGR_MOUSE) {
            out.push_str("\x1b[?1006h");
        }

        out.into_bytes()
    }
}

fn append_styled_line(
    out: &mut String,
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    line_idx: i32,
    cols: usize,
) {
    use std::fmt::Write as _;

    // Find last non-default cell so we don't emit trailing empty cells.
    let mut last_non_empty = 0usize;
    for c in (0..cols).rev() {
        let cell = &grid[Point::new(Line(line_idx), Column(c))];
        let conv = convert_cell(cell);
        if conv.ch != ' ' || conv.bg != Color::Default || conv.flags != 0 {
            last_non_empty = c + 1;
            break;
        }
    }

    let mut cur_fg = Color::Default;
    let mut cur_bg = Color::Default;
    let mut cur_flags = 0u16;

    for c in 0..last_non_empty {
        let raw = &grid[Point::new(Line(line_idx), Column(c))];
        let cell = convert_cell(raw);
        if (cell.flags & cell_flags::WIDE_CHAR_SPACER) != 0 {
            continue;
        }
        let sflags = cell.flags & !(cell_flags::WIDE_CHAR | cell_flags::WIDE_CHAR_SPACER);
        if cell.fg != cur_fg || cell.bg != cur_bg || sflags != cur_flags {
            out.push_str("\x1b[0");
            if (sflags & cell_flags::BOLD) != 0 {
                out.push_str(";1");
            }
            if (sflags & cell_flags::DIM) != 0 {
                out.push_str(";2");
            }
            if (sflags & cell_flags::ITALIC) != 0 {
                out.push_str(";3");
            }
            if (sflags & cell_flags::UNDERLINE) != 0 {
                out.push_str(";4");
            }
            if (sflags & cell_flags::INVERSE) != 0 {
                out.push_str(";7");
            }
            if (sflags & cell_flags::STRIKETHROUGH) != 0 {
                out.push_str(";9");
            }
            match cell.fg {
                Color::Default => {}
                Color::Indexed(i) => {
                    let _ = write!(out, ";38;5;{i}");
                }
                Color::Rgb(r, g, b) => {
                    let _ = write!(out, ";38;2;{r};{g};{b}");
                }
            }
            match cell.bg {
                Color::Default => {}
                Color::Indexed(i) => {
                    let _ = write!(out, ";48;5;{i}");
                }
                Color::Rgb(r, g, b) => {
                    let _ = write!(out, ";48;2;{r};{g};{b}");
                }
            }
            out.push('m');
            cur_fg = cell.fg;
            cur_bg = cell.bg;
            cur_flags = sflags;
        }
        out.push(if cell.ch == '\0' { ' ' } else { cell.ch });
    }
}

fn convert_color(c: AnsiColor) -> Color {
    match c {
        AnsiColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        AnsiColor::Indexed(idx) => Color::Indexed(idx),
        AnsiColor::Named(named) => match named {
            NamedColor::Black => Color::Indexed(0),
            NamedColor::Red => Color::Indexed(1),
            NamedColor::Green => Color::Indexed(2),
            NamedColor::Yellow => Color::Indexed(3),
            NamedColor::Blue => Color::Indexed(4),
            NamedColor::Magenta => Color::Indexed(5),
            NamedColor::Cyan => Color::Indexed(6),
            NamedColor::White => Color::Indexed(7),
            NamedColor::BrightBlack => Color::Indexed(8),
            NamedColor::BrightRed => Color::Indexed(9),
            NamedColor::BrightGreen => Color::Indexed(10),
            NamedColor::BrightYellow => Color::Indexed(11),
            NamedColor::BrightBlue => Color::Indexed(12),
            NamedColor::BrightMagenta => Color::Indexed(13),
            NamedColor::BrightCyan => Color::Indexed(14),
            NamedColor::BrightWhite => Color::Indexed(15),
            NamedColor::DimBlack => Color::Indexed(0),
            NamedColor::DimRed => Color::Indexed(1),
            NamedColor::DimGreen => Color::Indexed(2),
            NamedColor::DimYellow => Color::Indexed(3),
            NamedColor::DimBlue => Color::Indexed(4),
            NamedColor::DimMagenta => Color::Indexed(5),
            NamedColor::DimCyan => Color::Indexed(6),
            NamedColor::DimWhite => Color::Indexed(7),
            NamedColor::Foreground
            | NamedColor::Background
            | NamedColor::Cursor
            | NamedColor::BrightForeground
            | NamedColor::DimForeground => Color::Default,
        },
    }
}

fn convert_cell(cell: &alacritty_terminal::term::cell::Cell) -> Cell {
    let mut flags = 0u16;
    if cell.flags.contains(AlacFlags::BOLD) {
        flags |= cell_flags::BOLD;
    }
    if cell.flags.contains(AlacFlags::DIM) {
        flags |= cell_flags::DIM;
    }
    if cell.flags.contains(AlacFlags::ITALIC) {
        flags |= cell_flags::ITALIC;
    }
    if cell.flags.contains(AlacFlags::UNDERLINE) {
        flags |= cell_flags::UNDERLINE;
    }
    if cell.flags.contains(AlacFlags::DOUBLE_UNDERLINE) {
        flags |= cell_flags::DOUBLE_UNDERLINE;
    }
    if cell.flags.contains(AlacFlags::UNDERCURL) {
        flags |= cell_flags::UNDERCURL;
    }
    if cell.flags.contains(AlacFlags::INVERSE) {
        flags |= cell_flags::INVERSE;
    }
    if cell.flags.contains(AlacFlags::HIDDEN) {
        flags |= cell_flags::HIDDEN;
    }
    if cell.flags.contains(AlacFlags::STRIKEOUT) {
        flags |= cell_flags::STRIKETHROUGH;
    }
    if cell.flags.contains(AlacFlags::WIDE_CHAR) {
        flags |= cell_flags::WIDE_CHAR;
    }
    // Only mark the trailing half of a wide glyph as WIDE_CHAR_SPACER (skipped by renderer).
    // LEADING_WIDE_CHAR_SPACER is an empty right-margin pad cell before a wrapped wide glyph
    // and must still be painted as a space so stale glyphs at the right edge are cleared.
    if cell.flags.contains(AlacFlags::WIDE_CHAR_SPACER) {
        flags |= cell_flags::WIDE_CHAR_SPACER;
    }

    Cell {
        ch: cell.c,
        fg: convert_color(cell.fg),
        bg: convert_color(cell.bg),
        underline_color: cell.underline_color().map(convert_color),
        flags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feeds_text_colors_and_osc7_cwd() {
        let mut vt = AlacrittyBackend::new(Size { cols: 40, rows: 10 }, 500);
        let events = vt.feed(b"\x1b]7;file://host/home/user/my%20dir\x07\x1b[38;2;10;20;30mHi\r\n");
        assert!(events.contains(&VtEvent::CwdChanged("/home/user/my dir".into())));
        let snap = vt.snapshot();
        assert_eq!(snap.cells[0].ch, 'H');
        assert_eq!(snap.cells[0].fg, Color::Rgb(10, 20, 30));
        assert_eq!(snap.cells[1].ch, 'i');
    }

    #[test]
    fn osc133_captures_last_command_output() {
        let mut vt = AlacrittyBackend::new(Size { cols: 40, rows: 10 }, 500);
        vt.feed(b"\x1b]133;A\x07$ echo hello\r\n\x1b]133;C\x07hello world\r\nline 2\r\n\x1b]133;D;0\x07");
        assert_eq!(vt.last_command_output(), Some("hello world\nline 2"));
    }

    #[test]
    fn export_ansi_replay_preserves_alt_screen_and_tui_modes() {
        let mut vt = AlacrittyBackend::new(Size { cols: 30, rows: 8 }, 500);
        vt.feed(
            b"\x1b[?1049h\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[?1h\x1b[?25l\x1b[1;1H012345678901234567890123456789",
        );
        let replay = vt.export_ansi_replay();

        let mut restored = AlacrittyBackend::new(Size { cols: 30, rows: 8 }, 500);
        restored.feed(&replay);
        let modes = restored.modes();
        assert!(modes.alt_screen);
        assert!(modes.bracketed_paste);
        assert!(modes.mouse_drag);
        assert!(modes.mouse_sgr);
        assert!(modes.focus_in_out);
        assert!(modes.app_cursor);
        assert!(!modes.show_cursor);
        assert!(modes.line_wrap);
        assert_eq!(restored.line_text(0), "012345678901234567890123456789");
        assert_eq!(restored.history_lines(), 0);
    }

    #[test]
    fn text_area_size_pixel_query_replies() {
        let mut vt = AlacrittyBackend::new(Size { cols: 50, rows: 20 }, 200);
        let events = vt.feed(b"\x1b[14t");
        assert!(events.iter().any(|e| matches!(
            e,
            VtEvent::PtyWrite(bytes) if bytes == b"\x1b[4;320;400t"
        )));
    }
}
