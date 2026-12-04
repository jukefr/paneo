pub mod input;
pub mod osc;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    pub kitty_disambiguate: bool,
    pub kitty_report_all: bool,
    pub modify_other_keys: u8,
    pub sync_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkMatch {
    pub url: String,
    /// Highlight spans in viewport coordinates: `(row, start_col, end_col_exclusive)`.
    pub spans: Vec<(u16, u16, u16)>,
}

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub hyperlinks: Vec<String>,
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
    /// Detect a clickable OSC 8 hyperlink or plain-text URL at viewport `(col, row)`.
    fn link_at(&self, col: u16, row: u16) -> Option<LinkMatch>;
    /// Detect the first clickable OSC 8 hyperlink or plain-text URL on viewport `row`.
    fn first_link_on_row(&self, row: u16) -> Option<LinkMatch>;
    /// Export scrollback + visible screen with SGR styling and cursor position
    /// as an ANSI byte stream that reproduces the terminal state after hot-reload.
    fn export_ansi_replay(&self) -> Vec<u8>;
    /// True while the inner application is inside a DEC 2026 synchronized update (`\x1b[?2026h`).
    fn is_sync_updating(&self) -> bool {
        false
    }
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

#[derive(Default)]
struct ModifyOtherKeysScanner {
    state: MokState,
    buf: Vec<u8>,
}

#[derive(Default, Clone, Copy)]
enum MokState {
    #[default]
    Ground,
    Esc,
    CsiStart,
    CsiBody { prefix: u8 },
}

enum MokEvent {
    Set(u8),
    Query,
    SyncUpdate(bool),
}

impl ModifyOtherKeysScanner {
    fn scan(&mut self, bytes: &[u8]) -> Vec<MokEvent> {
        let mut events = Vec::new();
        for &b in bytes {
            match self.state {
                MokState::Ground => {
                    if b == 0x1b {
                        self.state = MokState::Esc;
                    }
                }
                MokState::Esc => {
                    if b == b'[' {
                        self.state = MokState::CsiStart;
                    } else if b != 0x1b {
                        self.state = MokState::Ground;
                    }
                }
                MokState::CsiStart => {
                    if b == b'>' || b == b'?' {
                        self.buf.clear();
                        self.state = MokState::CsiBody { prefix: b };
                    } else if b == 0x1b {
                        self.state = MokState::Esc;
                    } else {
                        self.state = MokState::Ground;
                    }
                }
                MokState::CsiBody { prefix } => {
                    if b.is_ascii_digit() || b == b';' {
                        if self.buf.len() < 32 {
                            self.buf.push(b);
                        } else {
                            self.state = MokState::Ground;
                        }
                    } else {
                        if let Ok(params) = std::str::from_utf8(&self.buf) {
                            if b == b'm' {
                                if prefix == b'>' {
                                    if params == "4" || params == "4;0" {
                                        events.push(MokEvent::Set(0));
                                    } else if let Some(rest) = params.strip_prefix("4;")
                                        && let Ok(level) = rest.parse::<u8>()
                                    {
                                        events.push(MokEvent::Set(level.min(2)));
                                    }
                                } else if prefix == b'?' && params == "4" {
                                    events.push(MokEvent::Query);
                                }
                            } else if prefix == b'?'
                                && (b == b'h' || b == b'l')
                                && params.split(';').any(|p| p == "2026")
                            {
                                events.push(MokEvent::SyncUpdate(b == b'h'));
                            }
                        }
                        self.state = if b == 0x1b {
                            MokState::Esc
                        } else {
                            MokState::Ground
                        };
                    }
                }
            }
        }
        events
    }
}

/// Cap DEC 2026 render deferral so a crashed app that never sends `\x1b[?2026l` can never freeze display.
const MAX_SYNC_UPDATE_HOLD: Duration = Duration::from_millis(150);

pub struct AlacrittyBackend {
    term: Term<EventCollector>,
    processor: Processor,
    events: EventCollector,
    osc_scanner: OscScanner,
    mok_scanner: ModifyOtherKeysScanner,
    modify_other_keys: u8,
    sync_update_since: Option<Instant>,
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
            kitty_keyboard: true,
            ..TermConfig::default()
        };
        let events = EventCollector::default();
        let term = Term::new(config, &dims, events.clone());
        Self {
            term,
            processor: Processor::new(),
            events,
            osc_scanner: OscScanner::default(),
            mok_scanner: ModifyOtherKeysScanner::default(),
            modify_other_keys: 0,
            sync_update_since: None,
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
        let mok_events = self.mok_scanner.scan(bytes);
        let mut out = Vec::new();
        for mok in mok_events {
            match mok {
                MokEvent::Set(level) => self.modify_other_keys = level,
                MokEvent::Query => {
                    let reply = format!("\x1b[>4;{}m", self.modify_other_keys);
                    out.push(VtEvent::PtyWrite(reply.into_bytes()));
                }
                MokEvent::SyncUpdate(active) => {
                    self.sync_update_since = if active { Some(Instant::now()) } else { None };
                }
            }
        }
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
        let mut hyperlinks: Vec<String> = Vec::new();
        let mut link_ids: HashMap<String, u16> = HashMap::new();

        for indexed in content.display_iter {
            let line = indexed.point.line.0 + display_offset as i32;
            let col = indexed.point.column.0;
            if line < 0 || line >= rows as i32 || col >= cols {
                continue;
            }
            let idx = (line as usize) * cols + col;
            let hyperlink_idx = if let Some(hl) = indexed.cell.hyperlink() {
                let uri = hl.uri();
                if uri.is_empty() {
                    0
                } else if let Some(&existing) = link_ids.get(uri) {
                    existing
                } else if hyperlinks.len() < u16::MAX as usize {
                    hyperlinks.push(uri.to_string());
                    let id = hyperlinks.len() as u16;
                    link_ids.insert(uri.to_string(), id);
                    id
                } else {
                    0
                }
            } else {
                0
            };
            let mut cell = convert_cell(indexed.cell);
            cell.hyperlink = hyperlink_idx;
            cells[idx] = cell;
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
            hyperlinks,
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
            kitty_disambiguate: m.contains(TermMode::DISAMBIGUATE_ESC_CODES),
            kitty_report_all: m.contains(TermMode::REPORT_ALL_KEYS_AS_ESC),
            modify_other_keys: self.modify_other_keys,
            sync_update: self.is_sync_updating(),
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

    fn link_at(&self, col: u16, row: u16) -> Option<LinkMatch> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let grid_line = row as i32 - display_offset;
        let min_line = -(grid.history_size() as i32);
        let max_line = (self.rows as i32) - 1;
        if grid_line < min_line || grid_line > max_line {
            return None;
        }

        // 1. Explicit OSC 8 hyperlink on the clicked cell (takes precedence over regex scanning).
        let cell = &grid[Point::new(Line(grid_line), Column(col as usize))];
        if let Some(hl) = cell.hyperlink()
            && is_safe_openable_url(hl.uri())
        {
            let uri = hl.uri().trim().to_string();
            let spans = collect_osc8_spans(grid, self.cols, self.rows, display_offset, grid_line, col, &uri);
            return Some(LinkMatch { url: uri, spans });
        }

        // 2. Plain-text URL spanning `(col, row)` across soft-wrapped (`WRAPLINE`) rows.
        detect_plain_url(
            grid,
            self.cols,
            self.rows,
            display_offset,
            min_line,
            max_line,
            grid_line,
            Some(col),
        )
    }

    fn first_link_on_row(&self, row: u16) -> Option<LinkMatch> {
        if row >= self.rows {
            return None;
        }
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let grid_line = row as i32 - display_offset;
        let min_line = -(grid.history_size() as i32);
        let max_line = (self.rows as i32) - 1;
        if grid_line < min_line || grid_line > max_line {
            return None;
        }

        for c in 0..self.cols {
            let cell = &grid[Point::new(Line(grid_line), Column(c as usize))];
            if let Some(hl) = cell.hyperlink()
                && is_safe_openable_url(hl.uri())
            {
                let uri = hl.uri().trim().to_string();
                let spans =
                    collect_osc8_spans(grid, self.cols, self.rows, display_offset, grid_line, c, &uri);
                return Some(LinkMatch { url: uri, spans });
            }
        }

        detect_plain_url(
            grid,
            self.cols,
            self.rows,
            display_offset,
            min_line,
            max_line,
            grid_line,
            None,
        )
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
            // Disable autowrap per line so exact-width rows do not double-wrap before `\r\n`.
            for line_idx in min_line..0 {
                out.push_str("\x1b[?7l");
                append_styled_line(&mut out, grid, line_idx, cols);
                out.push_str("\x1b[0m\x1b[?7h\r\n");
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
        let kitty_flags = kitty_flags_from_mode(mode);
        if kitty_flags != 0 {
            let _ = write!(out, "\x1b[>{kitty_flags}u");
        }
        if self.modify_other_keys > 0 {
            let _ = write!(out, "\x1b[>4;{}m", self.modify_other_keys);
        }

        out.into_bytes()
    }

    fn is_sync_updating(&self) -> bool {
        self.sync_update_since
            .is_some_and(|started| started.elapsed() < MAX_SYNC_UPDATE_HOLD)
    }
}

fn kitty_flags_from_mode(mode: TermMode) -> u8 {
    let mut flags = 0u8;
    if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        flags |= 1;
    }
    if mode.contains(TermMode::REPORT_EVENT_TYPES) {
        flags |= 2;
    }
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        flags |= 4;
    }
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        flags |= 8;
    }
    if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        flags |= 16;
    }
    flags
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
    let mut cur_hyperlink: Option<String> = None;

    for c in 0..last_non_empty {
        let raw = &grid[Point::new(Line(line_idx), Column(c))];
        let cell = convert_cell(raw);
        if (cell.flags & cell_flags::WIDE_CHAR_SPACER) != 0 {
            continue;
        }
        let next_hl = raw
            .hyperlink()
            .map(|h| sanitize_osc8_uri(h.uri()))
            .filter(|u| !u.is_empty());
        if next_hl != cur_hyperlink {
            match &next_hl {
                Some(uri) => {
                    let _ = write!(out, "\x1b]8;;{uri}\x07");
                }
                None => out.push_str("\x1b]8;;\x07"),
            }
            cur_hyperlink = next_hl;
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
        out.push(if cell.ch.is_control() { ' ' } else { cell.ch });
    }
    if cur_hyperlink.is_some() {
        out.push_str("\x1b]8;;\x07");
    }
}

fn sanitize_osc8_uri(uri: &str) -> String {
    uri.chars()
        .filter(|&c| !c.is_control() && c != '\x07' && c != '\x1b')
        .collect()
}

/// Validate that a link URI uses a safe browser/desktop scheme before opening it externally.
pub fn is_safe_openable_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        return !host.is_empty() && !host.starts_with('.');
    }
    if let Some(rest) = lower.strip_prefix("file://") {
        return !rest.is_empty();
    }
    if let Some(rest) = lower.strip_prefix("mailto:") {
        return rest.contains('@') && rest.len() >= 3;
    }
    false
}

fn collect_osc8_spans(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    cols: u16,
    rows: u16,
    display_offset: i32,
    anchor_line: i32,
    anchor_col: u16,
    target_uri: &str,
) -> Vec<(u16, u16, u16)> {
    let min_vis_line = -display_offset;
    let max_vis_line = (rows as i32) - 1 - display_offset;
    let matches_cell = |line: i32, c: u16| -> bool {
        grid[Point::new(Line(line), Column(c as usize))]
            .hyperlink()
            .is_some_and(|h| h.uri().trim() == target_uri)
    };

    // Walk contiguous rows up/down if the hyperlink wraps across row boundaries.
    let mut start_line = anchor_line;
    while start_line > min_vis_line
        && matches_cell(start_line, 0)
        && matches_cell(start_line - 1, cols - 1)
    {
        start_line -= 1;
    }
    let mut end_line = anchor_line;
    while end_line < max_vis_line
        && matches_cell(end_line, cols - 1)
        && matches_cell(end_line + 1, 0)
    {
        end_line += 1;
    }

    let mut spans = Vec::new();
    for l in start_line..=end_line {
        let vrow = l + display_offset;
        if vrow < 0 || vrow >= rows as i32 {
            continue;
        }
        if l == anchor_line {
            let mut c0 = anchor_col;
            while c0 > 0 && matches_cell(l, c0 - 1) {
                c0 -= 1;
            }
            let mut c1 = anchor_col + 1;
            while c1 < cols && matches_cell(l, c1) {
                c1 += 1;
            }
            spans.push((vrow as u16, c0, c1));
        } else if l < anchor_line {
            let mut c0 = cols - 1;
            while c0 > 0 && matches_cell(l, c0 - 1) {
                c0 -= 1;
            }
            spans.push((vrow as u16, c0, cols));
        } else {
            let mut c1 = 0u16;
            while c1 < cols && matches_cell(l, c1) {
                c1 += 1;
            }
            if c1 > 0 {
                spans.push((vrow as u16, 0, c1));
            }
        }
    }
    spans
}

#[allow(clippy::too_many_arguments)]
fn detect_plain_url(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    cols: u16,
    rows: u16,
    display_offset: i32,
    min_line: i32,
    max_line: i32,
    anchor_line: i32,
    target_col: Option<u16>,
) -> Option<LinkMatch> {
    let last_col = Column(cols.saturating_sub(1) as usize);
    let mut start_line = anchor_line;
    let mut up = 0;
    while start_line > min_line
        && up < 6
        && grid[Point::new(Line(start_line - 1), last_col)]
            .flags
            .contains(AlacFlags::WRAPLINE)
    {
        start_line -= 1;
        up += 1;
    }

    let mut end_line = anchor_line;
    let mut down = 0;
    while end_line < max_line
        && down < 6
        && grid[Point::new(Line(end_line), last_col)]
            .flags
            .contains(AlacFlags::WRAPLINE)
    {
        end_line += 1;
        down += 1;
    }

    let mut chars: Vec<char> = Vec::new();
    let mut cells: Vec<(i32, u16, u16)> = Vec::new(); // (grid_line, col_start, col_width)
    let mut target_idx: Option<usize> = None;

    for l in start_line..=end_line {
        for c in 0..cols {
            let cell = &grid[Point::new(Line(l), Column(c as usize))];
            if cell.flags.contains(AlacFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(AlacFlags::LEADING_WIDE_CHAR_SPACER)
            {
                if target_col == Some(c) && l == anchor_line && !chars.is_empty() {
                    target_idx = Some(chars.len() - 1);
                }
                continue;
            }
            if target_col == Some(c) && l == anchor_line {
                target_idx = Some(chars.len());
            }
            let width = if cell.flags.contains(AlacFlags::WIDE_CHAR) {
                2
            } else {
                1
            };
            chars.push(if cell.c == '\0' { ' ' } else { cell.c });
            cells.push((l, c, width));
        }
    }

    if target_col.is_some() && target_idx.is_none() {
        return None;
    }

    let matches = find_plain_urls(&chars);
    let chosen = match target_idx {
        Some(idx) => matches.into_iter().find(|(s, e, _)| idx >= *s && idx < *e)?,
        None => matches.into_iter().find(|(s, e, _)| {
            (*s..*e).any(|i| cells[i].0 == anchor_line)
        })?,
    };

    let (s_idx, e_idx, url) = chosen;
    let mut spans: Vec<(u16, u16, u16)> = Vec::new();
    for &(l, col, w) in &cells[s_idx..e_idx] {
        let vrow = l + display_offset;
        if vrow < 0 || vrow >= rows as i32 {
            continue;
        }
        let vr = vrow as u16;
        let c_end = (col + w).min(cols);
        if let Some(last) = spans.last_mut()
            && last.0 == vr
            && last.2 == col
        {
            last.2 = c_end;
        } else {
            spans.push((vr, col, c_end));
        }
    }

    Some(LinkMatch { url, spans })
}

fn find_plain_urls(chars: &[char]) -> Vec<(usize, usize, String)> {
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let n = lower.len();
    let mut out = Vec::new();
    let mut i = 0;

    let starts_with_at = |pos: usize, pat: &[char]| -> bool {
        pos + pat.len() <= n && lower[pos..pos + pat.len()] == *pat
    };

    const HTTPS: &[char] = &['h', 't', 't', 'p', 's', ':', '/', '/'];
    const HTTP: &[char] = &['h', 't', 't', 'p', ':', '/', '/'];
    const FILE: &[char] = &['f', 'i', 'l', 'e', ':', '/', '/'];
    const MAILTO: &[char] = &['m', 'a', 'i', 'l', 't', 'o', ':'];
    const WWW: &[char] = &['w', 'w', 'w', '.'];

    while i < n {
        let is_www = starts_with_at(i, WWW)
            && (i == 0
                || !matches!(
                    chars[i - 1],
                    'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' | '.' | '/'
                ));
        let is_scheme = starts_with_at(i, HTTPS)
            || starts_with_at(i, HTTP)
            || starts_with_at(i, FILE)
            || starts_with_at(i, MAILTO);
        if !is_scheme && !is_www {
            i += 1;
            continue;
        }
        // Avoid matching `http://` inside `foohttp://` unless separated cleanly.
        if is_scheme
            && i > 0
            && (chars[i - 1].is_ascii_alphanumeric() || matches!(chars[i - 1], '_' | '-'))
        {
            i += 1;
            continue;
        }

        let mut end = i;
        while end < n {
            let ch = chars[end];
            if ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '<' | '>' | '"' | '\'' | '`')
                || ('\u{2500}'..='\u{259F}').contains(&ch)
            {
                break;
            }
            end += 1;
        }

        // Trim trailing punctuation and unbalanced closing delimiters.
        while end > i {
            let last = chars[end - 1];
            let should_trim = match last {
                '.' | ',' | ';' | ':' | '!' | '?' => true,
                ')' => unbalanced_close(&chars[i..end], '(', ')'),
                ']' => unbalanced_close(&chars[i..end], '[', ']'),
                '}' => unbalanced_close(&chars[i..end], '{', '}'),
                _ => false,
            };
            if should_trim {
                end -= 1;
            } else {
                break;
            }
        }

        if end > i {
            let raw: String = chars[i..end].iter().collect();
            let normalized = if is_www {
                if raw[4..].contains('.') {
                    format!("https://{raw}")
                } else {
                    String::new()
                }
            } else {
                raw
            };
            if is_safe_openable_url(&normalized) {
                out.push((i, end, normalized));
                i = end;
                continue;
            }
        }
        i += 1;
    }

    out
}

fn unbalanced_close(slice: &[char], open: char, close: char) -> bool {
    let opens = slice.iter().filter(|&&c| c == open).count();
    let closes = slice.iter().filter(|&&c| c == close).count();
    closes > opens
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

    // `alacritty_terminal::put_tab` stores literal `'\t'` in `cell.c` (advancing the grid cursor
    // to the next tab stop). Replace control characters with `' '` here so differential renderers
    // and hot-reload replay never emit raw tab/control bytes that shift cursor columns on screen.
    let ch = if cell.c.is_control() { ' ' } else { cell.c };

    Cell {
        ch,
        fg: convert_color(cell.fg),
        bg: convert_color(cell.bg),
        underline_color: cell.underline_color().map(convert_color),
        flags,
        hyperlink: 0,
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

    #[test]
    fn osc8_hyperlinks_snapshot_link_at_and_replay() {
        let mut vt = AlacrittyBackend::new(Size { cols: 40, rows: 6 }, 200);
        vt.feed(
            b"See \x1b]8;;https://example.com/docs\x07Docs\x1b]8;;\x07 and \x1b]8;;javascript:alert(1)\x07Bad\x1b]8;;\x07\r\n",
        );

        let snap = vt.snapshot();
        assert_eq!(snap.hyperlinks.len(), 2);
        assert_eq!(snap.cells[0].hyperlink, 0); // 'S'
        assert!(snap.cells[4].hyperlink > 0); // 'D' in "Docs"
        assert_eq!(
            snap.hyperlinks[(snap.cells[4].hyperlink - 1) as usize],
            "https://example.com/docs"
        );

        let hit = vt.link_at(5, 0).expect("OSC 8 hit");
        assert_eq!(hit.url, "https://example.com/docs");
        assert_eq!(hit.spans, vec![(0, 4, 8)]);

        // Unsafe schemes like javascript: are never returned by link_at.
        assert!(vt.link_at(14, 0).is_none());

        // Hot-reload replay preserves OSC 8 hyperlink metadata.
        let replay = vt.export_ansi_replay();
        let mut restored = AlacrittyBackend::new(Size { cols: 40, rows: 6 }, 200);
        restored.feed(&replay);
        let restored_hit = restored.link_at(5, 0).expect("restored OSC 8 hit");
        assert_eq!(restored_hit.url, "https://example.com/docs");
    }

    #[test]
    fn plain_url_detection_handles_soft_wrap_parens_punctuation_and_www() {
        // Soft-wrapped URL across two 24-column rows.
        let mut vt = AlacrittyBackend::new(Size { cols: 24, rows: 6 }, 200);
        vt.feed(b"Go https://example.com/a/very/long/path, ok\r\n");
        let wrapped = vt.link_at(10, 0).expect("wrapped url row 0");
        assert_eq!(wrapped.url, "https://example.com/a/very/long/path");
        assert_eq!(wrapped.spans.len(), 2);
        let wrapped_row1 = vt.link_at(2, 1).expect("wrapped url row 1");
        assert_eq!(wrapped_row1.url, "https://example.com/a/very/long/path");

        // Balanced parens, trailing punctuation, box-drawing boundaries, and www. prefix.
        let mut vt2 = AlacrittyBackend::new(Size { cols: 80, rows: 6 }, 200);
        vt2.feed(
            b"\xe2\x94\x82(https://en.wikipedia.org/wiki/Rust_(programming_language)).\xe2\x94\x82\r\nVisit www.rust-lang.org.\r\n",
        );
        let wiki = vt2.link_at(10, 0).expect("wiki url");
        assert_eq!(
            wiki.url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        let www = vt2.first_link_on_row(1).expect("www url");
        assert_eq!(www.url, "https://www.rust-lang.org");
    }

    #[test]
    fn kitty_keyboard_and_modify_other_keys_encode_shift_enter_and_survive_replay() {
        use paneo_protocol::{KeyCode, KeyEvent, KeyModifiers};

        let mut vt = AlacrittyBackend::new(Size { cols: 40, rows: 8 }, 200);
        // Simulate agy enabling alt screen + modifyOtherKeys=2 + Kitty mode 5 + querying ?u.
        let evs = vt.feed(b"\x1b[?1049h\x1b[>4;2m\x1b[>5u\x1b[?u");
        assert!(
            evs.iter()
                .any(|e| matches!(e, VtEvent::PtyWrite(b) if b == b"\x1b[?5u")),
            "expected Kitty keyboard query reply \\x1b[?5u, got {evs:?}"
        );
        let modes = vt.modes();
        assert!(modes.kitty_disambiguate);
        assert_eq!(modes.modify_other_keys, 2);

        let shift_enter = KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers {
                shift: true,
                ..KeyModifiers::NONE
            },
        };
        assert_eq!(encode_key_to_pty(&shift_enter, modes), b"\x1b[13;2u");
        assert_eq!(
            encode_key_to_pty(
                &KeyEvent {
                    code: KeyCode::Enter,
                    modifiers: KeyModifiers::NONE,
                },
                modes
            ),
            b"\r"
        );
        assert_eq!(
            encode_key_to_pty(
                &KeyEvent {
                    code: KeyCode::Esc,
                    modifiers: KeyModifiers::NONE,
                },
                modes
            ),
            b"\x1b[27u"
        );
        assert_eq!(
            encode_key_to_pty(
                &KeyEvent {
                    code: KeyCode::Char('c'),
                    modifiers: KeyModifiers {
                        ctrl: true,
                        ..KeyModifiers::NONE
                    },
                },
                modes
            ),
            b"\x1b[99;5u"
        );

        // Even in legacy mode (e.g. an already-running TUI across hot-reload), Shift+Enter forwards CSI-u.
        let legacy = TerminalModes::default();
        assert_eq!(encode_key_to_pty(&shift_enter, legacy), b"\x1b[13;2u");
        assert_eq!(
            encode_key_to_pty(
                &KeyEvent {
                    code: KeyCode::Esc,
                    modifiers: KeyModifiers::NONE,
                },
                legacy
            ),
            b"\x1b"
        );

        // Hot-reload replay preserves both Kitty keyboard flags and modifyOtherKeys.
        let replay = vt.export_ansi_replay();
        let mut restored = AlacrittyBackend::new(Size { cols: 40, rows: 8 }, 200);
        restored.feed(&replay);
        assert!(restored.modes().kitty_disambiguate);
        assert_eq!(restored.modes().modify_other_keys, 2);
    }

    #[test]
    fn tab_cells_are_sanitized_in_snapshot_and_replay_and_sync_update_tracked() {
        let mut vt = AlacrittyBackend::new(Size { cols: 30, rows: 6 }, 200);
        vt.feed(b"a\tb\r\n");

        let snap = vt.snapshot();
        assert!(
            snap.cells.iter().all(|c| !c.ch.is_control()),
            "snapshot cells must never contain raw tab or control characters"
        );
        assert_eq!(snap.cells[0].ch, 'a');
        assert_eq!(snap.cells[1].ch, ' ');
        assert_eq!(snap.cells[8].ch, 'b');

        // Replay must not emit raw tabs and must restore `'b'` at exact column 8.
        let replay = vt.export_ansi_replay();
        assert!(!replay.contains(&b'\t'));
        let mut restored = AlacrittyBackend::new(Size { cols: 30, rows: 6 }, 200);
        restored.feed(&replay);
        assert_eq!(restored.snapshot().cells[8].ch, 'b');

        // DEC 2026 synchronized output tracking (including split chunks & compound DECSET).
        assert!(!vt.is_sync_updating());
        vt.feed(b"\x1b[?25;2026hhello");
        assert!(vt.is_sync_updating());
        assert!(vt.modes().sync_update);
        vt.feed(b" world\x1b[?2026l");
        assert!(!vt.is_sync_updating());
        assert!(!vt.modes().sync_update);
    }
}
