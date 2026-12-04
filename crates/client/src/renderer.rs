use std::io::Write;

use paneo_protocol::{Cell, Color, CursorShape, CursorState, PassthroughEvent, RenderFrame, cell_flags};

pub struct AnsiRenderer {
    cols: u16,
    rows: u16,
    prev_cells: Vec<Cell>,
    prev_hyperlinks: Vec<String>,
    last_title: Option<String>,
    last_cwd: Option<String>,
    last_cursor: Option<CursorState>,
    buf: Vec<u8>,
}

impl Default for AnsiRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl AnsiRenderer {
    pub fn new() -> Self {
        Self {
            cols: 0,
            rows: 0,
            prev_cells: Vec::new(),
            prev_hyperlinks: Vec::new(),
            last_title: None,
            last_cwd: None,
            last_cursor: None,
            buf: Vec::with_capacity(64 * 1024),
        }
    }

    pub fn render<W: Write>(&mut self, out: &mut W, frame: &RenderFrame) -> std::io::Result<()> {
        let size_changed = self.cols != frame.cols || self.rows != frame.rows;
        if !size_changed
            && !frame.full
            && frame.dirty_rows.is_empty()
            && self.last_cursor == Some(frame.cursor)
            && self.last_title == frame.title
        {
            return Ok(());
        }

        self.buf.clear();

        // Begin DEC 2026 Synchronized Update (prevents tearing & flicker).
        self.buf.extend_from_slice(b"\x1b[?2026h");
        // Hide cursor and disable autowrap while painting so edge cells or wide/ambiguous
        // glyphs can never wrap onto the next row or scroll the outer terminal.
        self.buf.extend_from_slice(b"\x1b[?25l\x1b[?7l");

        if size_changed || frame.full {
            self.cols = frame.cols;
            self.rows = frame.rows;
            self.prev_cells = vec![Cell::default(); (frame.cols as usize) * (frame.rows as usize)];
            self.prev_hyperlinks.clear();
            // Always clear the outer screen on resize or full redraw (flicker-free inside DEC 2026)
            // so reflowed or stale characters can never linger on screen.
            self.buf.extend_from_slice(b"\x1b]8;;\x07\x1b[0m\x1b[2J");
        }

        let mut cur_fg = Color::Default;
        let mut cur_bg = Color::Default;
        let mut cur_ul: Option<Color> = None;
        let mut cur_flags = 0u16;
        let mut style_initialized = false;
        let mut cur_hyperlink: Option<&str> = None;

        let cols = frame.cols as usize;
        let mut paint = vec![false; cols];
        for dirty_row in &frame.dirty_rows {
            let y = dirty_row.y;
            if y >= frame.rows {
                continue;
            }
            let row_offset = (y as usize) * cols;
            let row_len = dirty_row.cells.len().min(cols);
            paint[..row_len].fill(false);

            for (x_idx, cell) in dirty_row.cells.iter().take(row_len).enumerate() {
                let idx = row_offset + x_idx;
                let cell_uri = resolve_hyperlink(&frame.hyperlinks, cell.hyperlink);
                let prev_uri =
                    resolve_hyperlink(&self.prev_hyperlinks, self.prev_cells[idx].hyperlink);
                paint[x_idx] = frame.full
                    || size_changed
                    || self.prev_cells[idx] != *cell
                    || cell_uri != prev_uri;
            }

            // Propagate dirty flags across wide-glyph pairs so neither half can ever linger
            // as a stale phantom character on the outer terminal.
            for x_idx in 0..row_len {
                let idx = row_offset + x_idx;
                let cell = dirty_row.cells[x_idx];
                let prev = self.prev_cells[idx];

                if (cell.flags & cell_flags::WIDE_CHAR) != 0
                    && x_idx + 1 < row_len
                    && (paint[x_idx + 1]
                        || (self.prev_cells[idx + 1].flags & cell_flags::WIDE_CHAR_SPACER) == 0)
                {
                    paint[x_idx] = true;
                }
                if (prev.flags & cell_flags::WIDE_CHAR) != 0
                    && paint[x_idx]
                    && (cell.flags & cell_flags::WIDE_CHAR) == 0
                    && x_idx + 1 < row_len
                {
                    paint[x_idx + 1] = true;
                }
            }

            let mut non_default_end = row_len;
            while non_default_end > 0 && dirty_row.cells[non_default_end - 1] == Cell::default() {
                non_default_end -= 1;
            }

            let mut cursor_x: Option<u16> = None;

            for (x_idx, &cell) in dirty_row.cells.iter().take(non_default_end).enumerate() {
                let x = x_idx as u16;
                let idx = row_offset + x_idx;
                if !paint[x_idx] {
                    continue;
                }
                self.prev_cells[idx] = cell;

                let is_valid_spacer = (cell.flags & cell_flags::WIDE_CHAR_SPACER) != 0
                    && x_idx > 0
                    && (dirty_row.cells[x_idx - 1].flags & cell_flags::WIDE_CHAR) != 0;
                if is_valid_spacer {
                    continue;
                }

                let cell_uri = resolve_hyperlink(&frame.hyperlinks, cell.hyperlink);

                // Before painting a wide glyph at `x`, explicitly clear `x + 1` if it previously
                // held visible content so width disagreements on outer terminals cannot leave a
                // phantom character at `x + 1`.
                if (cell.flags & cell_flags::WIDE_CHAR) != 0 && x_idx + 1 < row_len {
                    let prev_right = self.prev_cells[idx + 1];
                    let right_needs_clear = (prev_right.flags & cell_flags::WIDE_CHAR_SPACER) == 0
                        && (prev_right.ch != ' '
                            || prev_right.bg != cell.bg
                            || prev_right.flags != 0
                            || prev_right.hyperlink != 0);
                    if right_needs_clear {
                        if cur_hyperlink.is_some() {
                            self.buf.extend_from_slice(b"\x1b]8;;\x07");
                            cur_hyperlink = None;
                        }
                        let _ = write!(self.buf, "\x1b[{};{}H", y + 1, x + 2);
                        emit_sgr(&mut self.buf, cell.fg, cell.bg, None, 0);
                        cur_fg = cell.fg;
                        cur_bg = cell.bg;
                        cur_ul = None;
                        cur_flags = 0;
                        style_initialized = true;
                        self.buf.push(b' ');
                        cursor_x = None;
                    }
                }

                if cursor_x != Some(x) {
                    if cur_hyperlink.is_some() && cur_hyperlink != cell_uri {
                        self.buf.extend_from_slice(b"\x1b]8;;\x07");
                        cur_hyperlink = None;
                    }
                    let _ = write!(self.buf, "\x1b[{};{}H", y + 1, x + 1);
                }

                let style_flags = cell.flags & !(cell_flags::WIDE_CHAR | cell_flags::WIDE_CHAR_SPACER);
                if !style_initialized
                    || cur_fg != cell.fg
                    || cur_bg != cell.bg
                    || cur_ul != cell.underline_color
                    || cur_flags != style_flags
                {
                    emit_sgr(&mut self.buf, cell.fg, cell.bg, cell.underline_color, style_flags);
                    cur_fg = cell.fg;
                    cur_bg = cell.bg;
                    cur_ul = cell.underline_color;
                    cur_flags = style_flags;
                    style_initialized = true;
                }

                if cur_hyperlink != cell_uri {
                    match cell_uri {
                        Some(uri) => {
                            self.buf.extend_from_slice(b"\x1b]8;;");
                            for ch in uri.chars() {
                                if !ch.is_control() {
                                    let mut u = [0u8; 4];
                                    self.buf.extend_from_slice(ch.encode_utf8(&mut u).as_bytes());
                                }
                            }
                            self.buf.push(0x07);
                        }
                        None => {
                            self.buf.extend_from_slice(b"\x1b]8;;\x07");
                        }
                    }
                    cur_hyperlink = cell_uri;
                }

                let ch = if cell.ch.is_control() { ' ' } else { cell.ch };
                let mut utf8 = [0u8; 4];
                self.buf
                    .extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());

                // Re-anchor explicit cursor position after any non-ASCII or wide glyph
                // so ambiguous-width terminal icons/symbols can never drift subsequent cells.
                cursor_x = if (ch.is_ascii_graphic() || ch == ' ')
                    && (cell.flags & cell_flags::WIDE_CHAR) == 0
                {
                    Some(x + 1)
                } else {
                    None
                };
            }

            if cur_hyperlink.is_some() {
                self.buf.extend_from_slice(b"\x1b]8;;\x07");
                cur_hyperlink = None;
            }

            // Erase any newly-cleared default blank suffix with EL (`\x1b[K`) instead of writing
            // explicit space glyphs so outer terminal selections (Shift+Drag) stay whitespace-free.
            if non_default_end < row_len {
                let mut first_dirty_blank = None;
                for (x_idx, &cell) in dirty_row
                    .cells
                    .iter()
                    .enumerate()
                    .take(row_len)
                    .skip(non_default_end)
                {
                    self.prev_cells[row_offset + x_idx] = cell;
                    if first_dirty_blank.is_none() && paint[x_idx] {
                        first_dirty_blank = Some(x_idx as u16);
                    }
                }
                if !frame.full
                    && !size_changed
                    && let Some(clear_x) = first_dirty_blank
                {
                    if cursor_x != Some(clear_x) {
                        let _ = write!(self.buf, "\x1b[{};{}H", y + 1, clear_x + 1);
                    }
                    if !style_initialized
                        || cur_fg != Color::Default
                        || cur_bg != Color::Default
                        || cur_ul.is_some()
                        || cur_flags != 0
                    {
                        self.buf.extend_from_slice(b"\x1b[0m");
                        cur_fg = Color::Default;
                        cur_bg = Color::Default;
                        cur_ul = None;
                        cur_flags = 0;
                        style_initialized = true;
                    }
                    self.buf.extend_from_slice(b"\x1b[K");
                }
            }
        }

        self.prev_hyperlinks = frame.hyperlinks.clone();

        // Reset SGR after frame cells.
        self.buf.extend_from_slice(b"\x1b[0m");

        // Update outer terminal title if changed.
        if frame.title != self.last_title {
            if let Some(title) = &frame.title {
                let sanitized: String = title
                    .chars()
                    .filter(|&c| c != '\x07' && c != '\x1b' && !c.is_control())
                    .collect();
                let _ = write!(self.buf, "\x1b]0;{sanitized}\x07");
            }
            self.last_title = frame.title.clone();
        }

        // Position & show cursor according to active pane / overlay.
        if frame.cursor.visible && frame.cursor.shape != CursorShape::Hidden {
            let shape_code = match frame.cursor.shape {
                CursorShape::Block => 2,
                CursorShape::Underline => 4,
                CursorShape::Beam => 6,
                CursorShape::Hidden => 2,
            };
            let _ = write!(
                self.buf,
                "\x1b[{shape_code} q\x1b[{};{}H\x1b[?25h",
                frame.cursor.y + 1,
                frame.cursor.x + 1
            );
        }

        self.last_cursor = Some(frame.cursor);

        // Re-enable autowrap and end DEC 2026 Synchronized Update.
        self.buf.extend_from_slice(b"\x1b[?7h\x1b[?2026l");

        out.write_all(&self.buf)?;
        out.flush()
    }

    pub fn emit_passthrough<W: Write>(
        &mut self,
        out: &mut W,
        event: &PassthroughEvent,
    ) -> std::io::Result<()> {
        match event {
            PassthroughEvent::Osc52Clipboard {
                selection,
                data_base64,
            } => {
                let safe_sel: String = selection
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect();
                let safe_b64: String = data_base64
                    .chars()
                    .filter(|&c| !c.is_control() && c != '\x07' && c != '\x1b')
                    .collect();
                let sel = if safe_sel.is_empty() { "c" } else { &safe_sel };
                write!(out, "\x1b]52;{sel};{safe_b64}\x07")?;
                if let Some(decoded) = base64_decode(&safe_b64) {
                    copy_to_local_clipboard(decoded);
                }
            }
            PassthroughEvent::Bell => {
                out.write_all(b"\x07")?;
            }
            PassthroughEvent::Title(t) => {
                let sanitized: String = t
                    .chars()
                    .filter(|&c| c != '\x07' && c != '\x1b' && !c.is_control())
                    .collect();
                write!(out, "\x1b]0;{sanitized}\x07")?;
            }
            PassthroughEvent::Cwd(dir) => {
                if self.last_cwd.as_deref() != Some(dir.as_str()) {
                    let _ = std::env::set_current_dir(dir);
                    let host = local_hostname();
                    let encoded = percent_encode_path(dir);
                    write!(out, "\x1b]7;file://{host}{encoded}\x07")?;
                    self.last_cwd = Some(dir.clone());
                }
            }
            PassthroughEvent::OpenUrl(url) => {
                open_url_in_browser(url.clone());
            }
            PassthroughEvent::Raw(bytes) => {
                out.write_all(bytes)?;
            }
        }
        out.flush()
    }
}

fn resolve_hyperlink(table: &[String], index: u16) -> Option<&str> {
    if index == 0 {
        None
    } else {
        table.get((index - 1) as usize).map(String::as_str)
    }
}

fn is_safe_open_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(char::is_control) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("file://")
        || lower.starts_with("mailto:")
}

fn run_open_candidates(candidates: &[(&str, &[&str])], target: &str) -> Option<usize> {
    use std::process::{Command, Stdio};

    for (idx, &(bin, prefix_args)) in candidates.iter().enumerate() {
        if let Ok(mut child) = Command::new(bin)
            .args(prefix_args)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            && child.wait().is_ok_and(|s| s.success())
        {
            return Some(idx);
        }
    }
    None
}

fn run_clipboard_candidates(candidates: &[(&str, &[&str])], bytes: &[u8]) -> Option<usize> {
    use std::process::{Command, Stdio};

    for (idx, &(bin, args)) in candidates.iter().enumerate() {
        if let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let write_ok = if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(bytes).is_ok()
            } else {
                false
            };
            if child.wait().is_ok_and(|s| s.success()) && write_ok {
                return Some(idx);
            }
        }
    }
    None
}

/// Open a validated URL using the attached client's desktop environment (`xdg-open`, fallback
/// `gio open`) on a detached background thread so browser output never touches the terminal.
fn open_url_in_browser(url: String) {
    let trimmed = url.trim().to_string();
    if !is_safe_open_url(&trimmed) {
        return;
    }
    let has_desktop = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("BROWSER").is_some();
    if !has_desktop {
        return;
    }

    std::thread::spawn(move || {
        let candidates: [(&str, &[&str]); 2] = [("xdg-open", &[]), ("gio", &["open"])];
        let _ = run_open_candidates(&candidates, &trimmed);
    });
}

/// Best-effort local clipboard sync (Wayland `wl-copy` or X11 `xclip`/`xsel`)
/// running off the render thread so OSC 52 works over SSH and local paste works everywhere.
fn copy_to_local_clipboard(bytes: Vec<u8>) {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let has_x11 = std::env::var_os("DISPLAY").is_some();
    if !has_wayland && !has_x11 {
        return;
    }

    std::thread::spawn(move || {
        let candidates: Vec<(&str, &[&str])> = if has_wayland {
            vec![
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--input"]),
            ]
        } else {
            vec![
                ("xclip", &["-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--input"]),
            ]
        };

        let _ = run_clipboard_candidates(&candidates, &bytes);
    });
}

fn local_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| {
            s.trim()
                .chars()
                .filter(|&c| !c.is_control() && c != '\x07' && c != '\x1b')
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{b:02X}"));
        }
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in input.as_bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn emit_sgr(buf: &mut Vec<u8>, fg: Color, bg: Color, ul_color: Option<Color>, flags: u16) {
    buf.extend_from_slice(b"\x1b[0");

    if (flags & cell_flags::BOLD) != 0 {
        buf.extend_from_slice(b";1");
    }
    if (flags & cell_flags::DIM) != 0 {
        buf.extend_from_slice(b";2");
    }
    if (flags & cell_flags::ITALIC) != 0 {
        buf.extend_from_slice(b";3");
    }
    if (flags & cell_flags::UNDERCURL) != 0 {
        buf.extend_from_slice(b";4:3");
    } else if (flags & cell_flags::DOUBLE_UNDERLINE) != 0 {
        buf.extend_from_slice(b";4:2");
    } else if (flags & cell_flags::UNDERLINE) != 0 {
        buf.extend_from_slice(b";4");
    }
    if (flags & cell_flags::BLINK) != 0 {
        buf.extend_from_slice(b";5");
    }
    if (flags & cell_flags::INVERSE) != 0 {
        buf.extend_from_slice(b";7");
    }
    if (flags & cell_flags::HIDDEN) != 0 {
        buf.extend_from_slice(b";8");
    }
    if (flags & cell_flags::STRIKETHROUGH) != 0 {
        buf.extend_from_slice(b";9");
    }

    match fg {
        Color::Default => {}
        Color::Indexed(idx) if idx < 8 => {
            let _ = write!(buf, ";{}", 30 + idx);
        }
        Color::Indexed(idx) if idx < 16 => {
            let _ = write!(buf, ";{}", 90 + (idx - 8));
        }
        Color::Indexed(idx) => {
            let _ = write!(buf, ";38;5;{idx}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(buf, ";38;2;{r};{g};{b}");
        }
    }

    match bg {
        Color::Default => {}
        Color::Indexed(idx) if idx < 8 => {
            let _ = write!(buf, ";{}", 40 + idx);
        }
        Color::Indexed(idx) if idx < 16 => {
            let _ = write!(buf, ";{}", 100 + (idx - 8));
        }
        Color::Indexed(idx) => {
            let _ = write!(buf, ";48;5;{idx}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(buf, ";48;2;{r};{g};{b}");
        }
    }

    if let Some(ul) = ul_color {
        match ul {
            Color::Default => {}
            Color::Indexed(idx) => {
                let _ = write!(buf, ";58;5;{idx}");
            }
            Color::Rgb(r, g, b) => {
                let _ = write!(buf, ";58;2;{r};{g};{b}");
            }
        }
    }

    buf.push(b'm');
}

#[cfg(test)]
mod tests {
    use super::*;
    use paneo_protocol::{CursorState, DirtyRow};

    #[test]
    fn renderer_wraps_in_dec2026_and_skips_unchanged_cells() {
        let mut r = AnsiRenderer::new();
        let row = DirtyRow {
            y: 0,
            cells: vec![
                Cell {
                    ch: 'A',
                    fg: Color::Rgb(255, 0, 128),
                    bg: Color::Default,
                    underline_color: None,
                    flags: cell_flags::BOLD,
                    hyperlink: 0,
                },
                Cell::default(),
            ],
        };
        let frame = RenderFrame {
            cols: 2,
            rows: 1,
            full: true,
            dirty_rows: vec![row],
            hyperlinks: Vec::new(),
            cursor: CursorState {
                x: 1,
                y: 0,
                shape: CursorShape::Beam,
                visible: true,
            },
            title: Some("paneo".into()),
            mouse_tracking: true,
        };
        let mut out = Vec::new();
        r.render(&mut out, &frame).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("\x1b[?2026h"));
        assert!(s.contains("\x1b[?7l"));
        assert!(s.ends_with("\x1b[?7h\x1b[?2026l"));
        assert!(s.contains("38;2;255;0;128"));
        assert!(s.contains('A'));
    }

    #[test]
    fn cwd_passthrough_emits_percent_encoded_osc7_once() {
        let mut r = AnsiRenderer::new();
        let mut out = Vec::new();
        r.emit_passthrough(&mut out, &PassthroughEvent::Cwd("/tmp/my folder".into()))
            .unwrap();
        let first = String::from_utf8(out).unwrap();
        assert!(first.starts_with("\x1b]7;file://"));
        assert!(first.ends_with("/tmp/my%20folder\x07"));

        // Duplicate CWD is skipped.
        let mut out2 = Vec::new();
        r.emit_passthrough(&mut out2, &PassthroughEvent::Cwd("/tmp/my folder".into()))
            .unwrap();
        assert!(out2.is_empty());
    }

    #[test]
    fn renderer_emits_and_closes_osc8_hyperlinks_and_updates_when_uri_changes() {
        let mut r = AnsiRenderer::new();
        let make_frame = |uri: &str, full: bool| RenderFrame {
            cols: 3,
            rows: 1,
            full,
            dirty_rows: vec![DirtyRow {
                y: 0,
                cells: vec![
                    Cell {
                        ch: 'H',
                        hyperlink: 1,
                        ..Cell::default()
                    },
                    Cell {
                        ch: 'i',
                        hyperlink: 1,
                        ..Cell::default()
                    },
                    Cell {
                        ch: '!',
                        hyperlink: 0,
                        ..Cell::default()
                    },
                ],
            }],
            hyperlinks: vec![uri.to_string()],
            cursor: CursorState {
                x: 0,
                y: 0,
                shape: CursorShape::Block,
                visible: true,
            },
            title: None,
            mouse_tracking: true,
        };

        let mut out1 = Vec::new();
        r.render(&mut out1, &make_frame("https://example.com\x1b/bad", true))
            .unwrap();
        let s1 = String::from_utf8(out1).unwrap();
        // Control chars are stripped from URI, link opens once for "Hi" and closes before '!'.
        assert!(s1.contains("\x1b]8;;https://example.com/bad\x07"));
        assert!(s1.contains("\x1b]8;;\x07"));

        // Reusing hyperlink index 1 with a different URI must still re-emit OSC 8.
        let mut out2 = Vec::new();
        r.render(&mut out2, &make_frame("https://paneo.dev", false))
            .unwrap();
        let s2 = String::from_utf8(out2).unwrap();
        assert!(s2.contains("\x1b]8;;https://paneo.dev\x07"));
    }

    #[test]
    fn renderer_prevents_wide_char_phantom_characters_on_partial_overwrite_and_width_mismatch() {
        let mut r = AnsiRenderer::new();
        let make = |cells: Vec<Cell>, full: bool| RenderFrame {
            cols: 4,
            rows: 1,
            full,
            dirty_rows: vec![DirtyRow { y: 0, cells }],
            hyperlinks: Vec::new(),
            cursor: CursorState {
                x: 0,
                y: 0,
                shape: CursorShape::Block,
                visible: true,
            },
            title: None,
            mouse_tracking: true,
        };

        // Frame 1: plain ASCII "abcd".
        let mut out = Vec::new();
        r.render(
            &mut out,
            &make(
                vec![
                    Cell { ch: 'a', ..Cell::default() },
                    Cell { ch: 'b', ..Cell::default() },
                    Cell { ch: 'c', ..Cell::default() },
                    Cell { ch: 'd', ..Cell::default() },
                ],
                true,
            ),
        )
        .unwrap();

        // Frame 2: wide char at col 0..2 replacing "ab". Col 1 must be explicitly cleared
        // with a space before painting the wide char so width-1 terminals cannot leave 'b'.
        out.clear();
        let wide = Cell {
            ch: '✅',
            flags: cell_flags::WIDE_CHAR,
            ..Cell::default()
        };
        let spacer = Cell {
            ch: ' ',
            flags: cell_flags::WIDE_CHAR_SPACER,
            ..Cell::default()
        };
        r.render(
            &mut out,
            &make(
                vec![
                    wide,
                    spacer,
                    Cell { ch: 'c', ..Cell::default() },
                    Cell { ch: 'd', ..Cell::default() },
                ],
                false,
            ),
        )
        .unwrap();
        let s2 = String::from_utf8(out.clone()).unwrap();
        let clear_pos = s2.find("\x1b[1;2H").expect("must clear col 1 before wide char");
        let wide_pos = s2.find("✅").expect("must emit wide char");
        assert!(clear_pos < wide_pos);

        // Frame 3: col 1 temporarily overwritten by 'Z' while col 0 stays `wide`.
        out.clear();
        r.render(
            &mut out,
            &make(
                vec![
                    wide,
                    Cell { ch: 'Z', ..Cell::default() },
                    Cell { ch: 'c', ..Cell::default() },
                    Cell { ch: 'd', ..Cell::default() },
                ],
                false,
            ),
        )
        .unwrap();

        // Frame 4: col 1 reverts to spacer. Renderer must repaint col 0 AND clear 'Z' at col 1.
        out.clear();
        r.render(
            &mut out,
            &make(
                vec![
                    wide,
                    spacer,
                    Cell { ch: 'c', ..Cell::default() },
                    Cell { ch: 'd', ..Cell::default() },
                ],
                false,
            ),
        )
        .unwrap();
        let s4 = String::from_utf8(out).unwrap();
        assert!(s4.contains("\x1b[1;2H"), "must clear old 'Z' at col 1: {s4:?}");
        assert!(s4.contains("✅"), "must repaint wide char at col 0: {s4:?}");
    }

    #[test]
    fn renderer_uses_el_for_trailing_default_blanks_instead_of_explicit_spaces() {
        let mut r = AnsiRenderer::new();
        let make = |cells: Vec<Cell>, full: bool| RenderFrame {
            cols: 5,
            rows: 1,
            full,
            dirty_rows: vec![DirtyRow { y: 0, cells }],
            hyperlinks: Vec::new(),
            cursor: CursorState {
                x: 0,
                y: 0,
                shape: CursorShape::Block,
                visible: true,
            },
            title: None,
            mouse_tracking: true,
        };

        let mut out = Vec::new();
        r.render(
            &mut out,
            &make(
                vec![
                    Cell { ch: 'h', ..Cell::default() },
                    Cell { ch: 'i', ..Cell::default() },
                    Cell { ch: '!', ..Cell::default() },
                    Cell::default(),
                    Cell::default(),
                ],
                true,
            ),
        )
        .unwrap();
        let s1 = String::from_utf8(out.clone()).unwrap();
        assert!(s1.contains("hi!"));
        assert!(!s1.contains("hi!  "), "full frame should not paint explicit trailing spaces");

        // Shorten line from "hi!" to "h": cols 1..5 cleared with EL (`\x1b[K`).
        out.clear();
        r.render(
            &mut out,
            &make(
                vec![
                    Cell { ch: 'h', ..Cell::default() },
                    Cell::default(),
                    Cell::default(),
                    Cell::default(),
                    Cell::default(),
                ],
                false,
            ),
        )
        .unwrap();
        let s2 = String::from_utf8(out).unwrap();
        assert!(s2.contains("\x1b[K"), "delta clear should emit EL: {s2:?}");
    }

    #[test]
    fn renderer_clears_styled_space_under_wide_char_and_sanitizes_osc52() {
        let mut r = AnsiRenderer::new();
        let make = |cells: Vec<Cell>, full: bool| RenderFrame {
            cols: 2,
            rows: 1,
            full,
            dirty_rows: vec![DirtyRow { y: 0, cells }],
            hyperlinks: Vec::new(),
            cursor: CursorState::default(),
            title: None,
            mouse_tracking: true,
        };

        let mut out = Vec::new();
        r.render(
            &mut out,
            &make(
                vec![
                    Cell::default(),
                    Cell {
                        ch: ' ',
                        flags: cell_flags::INVERSE,
                        ..Cell::default()
                    },
                ],
                true,
            ),
        )
        .unwrap();

        out.clear();
        r.render(
            &mut out,
            &make(
                vec![
                    Cell {
                        ch: '✅',
                        flags: cell_flags::WIDE_CHAR,
                        ..Cell::default()
                    },
                    Cell {
                        ch: ' ',
                        flags: cell_flags::WIDE_CHAR_SPACER,
                        ..Cell::default()
                    },
                ],
                false,
            ),
        )
        .unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(
            s.contains("\x1b[1;2H"),
            "must explicitly clear styled INVERSE space at col 1 before painting wide char: {s:?}"
        );

        let mut osc_out = Vec::new();
        r.emit_passthrough(
            &mut osc_out,
            &PassthroughEvent::Osc52Clipboard {
                selection: "c;\x07evil".into(),
                data_base64: "aGVs\x1b\x07bG8=".into(),
            },
        )
        .unwrap();
        let osc = String::from_utf8(osc_out).unwrap();
        assert_eq!(osc, "\x1b]52;cevil;aGVsbG8=\x07");
    }

    #[test]
    fn open_and_clipboard_helpers_fall_back_when_first_candidate_exits_nonzero() {
        let open_candidates: [(&str, &[&str]); 3] = [
            ("/bin/sh", &["-c", "exit 1"]),
            ("/bin/sh", &["-c", "exit 0"]),
            ("/bin/sh", &["-c", "exit 1"]),
        ];
        assert_eq!(
            run_open_candidates(&open_candidates, "https://example.com"),
            Some(1)
        );

        let all_fail: [(&str, &[&str]); 2] = [
            ("/bin/sh", &["-c", "exit 1"]),
            ("paneo-nonexistent-helper-binary-xyz", &[]),
        ];
        assert!(run_open_candidates(&all_fail, "https://example.com").is_none());

        let clip_candidates: [(&str, &[&str]); 3] = [
            ("/bin/sh", &["-c", "cat >/dev/null; exit 1"]),
            ("/bin/sh", &["-c", "cat >/dev/null; exit 0"]),
            ("/bin/sh", &["-c", "exit 1"]),
        ];
        assert_eq!(run_clipboard_candidates(&clip_candidates, b"hello"), Some(1));
    }
}
