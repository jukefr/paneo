use std::collections::HashMap;

use paneo_config::{BorderChars, BorderStyle, Config, PaneFrames, ResolvedTheme, StatusBarPosition};
use paneo_protocol::{
    Action, Cell, Color, CursorShape, CursorState, Direction, PaneId, Rect, Size, SplitAxis,
    cell_flags,
};
use paneo_vt::TerminalSnapshot;
use unicode_width::UnicodeWidthChar;

use crate::layout::DividerHit;
use crate::overlay::{
    ClientMode, ConfigField, ConfigPanelState, ConfigSection, CopyModeState, CwdSuggestionKind,
    PaletteState, SetCwdState, SwitcherState, UpdatePromptPhase, UpdatePromptState,
};

pub struct PaneRenderInput<'a> {
    pub id: PaneId,
    pub rect: Rect,
    pub is_active: bool,
    pub is_floating: bool,
    pub is_zoomed: bool,
    pub has_bell: bool,
    pub exited: bool,
    pub label: String,
    pub snapshot: TerminalSnapshot,
    pub copy_state: Option<&'a CopyModeState>,
    /// Optional mouse drag selection range `((start_abs_line, start_col), (end_abs_line, end_col))`.
    pub mouse_selection: Option<((usize, u16), (usize, u16))>,
    /// Optional hovered link spans `(row, start_col, end_col_exclusive)` in pane-local coordinates.
    pub hovered_link_spans: Option<&'a [(u16, u16, u16)]>,
}

pub struct TabBarItem {
    pub index: usize,
    pub name: String,
    pub active: bool,
    pub has_bell: bool,
    pub pane_count: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct TabHitbox {
    pub tab_index: usize,
    pub x_start: u16,
    pub x_end: u16,
    pub row: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct ConfigRowHitbox {
    pub field_index: usize,
    pub row: u16,
    pub x_start: u16,
    pub x_end: u16,
}

#[derive(Debug, Clone, Default)]
pub struct ConfigPanelHitboxes {
    pub panel_rect: Option<Rect>,
    pub rows: Vec<ConfigRowHitbox>,
}

#[derive(Debug, Clone, Copy)]
pub struct ModalRowHitbox {
    pub item_index: usize,
    pub row: u16,
    pub x_start: u16,
    pub x_end: u16,
}

#[derive(Debug, Clone, Default)]
pub struct ModalListHitboxes {
    pub panel_rect: Option<Rect>,
    pub rows: Vec<ModalRowHitbox>,
    pub scroll_offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropZone {
    Swap,
    Side(Direction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneDropPreview {
    pub source_pane: PaneId,
    pub target_pane: PaneId,
    pub zone: DropZone,
    pub preview_rect: Rect,
}

pub struct ComposeContext<'a> {
    pub screen_size: Size,
    pub config: &'a Config,
    pub session_name: &'a str,
    pub tabs: &'a [TabBarItem],
    pub tiled_panes: Vec<PaneRenderInput<'a>>,
    pub dividers: Vec<DividerHit>,
    pub floating_pane: Option<PaneRenderInput<'a>>,
    pub dragging_float: bool,
    pub pane_drop_preview: Option<PaneDropPreview>,
    pub mode: &'a ClientMode,
    pub previewing_session: bool,
    pub toast: Option<&'a str>,
    pub hovered_url: Option<&'a str>,
    pub active_title: Option<String>,
    pub active_pane_label: Option<String>,
    pub mouse_tracking: bool,
    pub is_recording: bool,
}

pub struct ComposedFrame {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub hyperlinks: Vec<String>,
    pub cursor: CursorState,
    pub title: Option<String>,
    pub mouse_tracking: bool,
    pub tab_hitboxes: Vec<TabHitbox>,
    pub session_hitbox: Option<Rect>,
    pub config_hitboxes: ConfigPanelHitboxes,
    pub modal_hitboxes: ModalListHitboxes,
}

pub fn workspace_rect(screen: Size, status_bar: StatusBarPosition) -> Rect {
    if screen.rows <= 1 || status_bar == StatusBarPosition::Hidden {
        return Rect {
            x: 0,
            y: 0,
            cols: screen.cols,
            rows: screen.rows,
        };
    }
    match status_bar {
        StatusBarPosition::Bottom => Rect {
            x: 0,
            y: 0,
            cols: screen.cols,
            rows: screen.rows - 1,
        },
        StatusBarPosition::Top => Rect {
            x: 0,
            y: 1,
            cols: screen.cols,
            rows: screen.rows - 1,
        },
        StatusBarPosition::Hidden => unreachable!(),
    }
}

pub fn status_bar_row(screen: Size, status_bar: StatusBarPosition) -> Option<u16> {
    if screen.rows <= 1 {
        return None;
    }
    match status_bar {
        StatusBarPosition::Bottom => Some(screen.rows - 1),
        StatusBarPosition::Top => Some(0),
        StatusBarPosition::Hidden => None,
    }
}

struct Canvas {
    cols: u16,
    rows: u16,
    cells: Vec<Cell>,
    hyperlinks: Vec<String>,
    hyperlink_index: HashMap<String, u16>,
}

impl Canvas {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            cells: vec![Cell::default(); (cols as usize) * (rows as usize)],
            hyperlinks: Vec::new(),
            hyperlink_index: HashMap::new(),
        }
    }

    fn intern_hyperlink(&mut self, uri: &str) -> u16 {
        if let Some(&idx) = self.hyperlink_index.get(uri) {
            return idx;
        }
        if self.hyperlinks.len() >= u16::MAX as usize {
            return 0;
        }
        self.hyperlinks.push(uri.to_string());
        let idx = self.hyperlinks.len() as u16;
        self.hyperlink_index.insert(uri.to_string(), idx);
        idx
    }

    fn set(&mut self, x: u16, y: u16, cell: Cell) {
        if x >= self.cols || y >= self.rows {
            return;
        }
        let idx = (y as usize) * (self.cols as usize) + (x as usize);
        let old = self.cells[idx];
        // Clean up the companion half whenever an overlay, pill, or border partially overwrites
        // an existing wide glyph so orphaned WIDE_CHAR / WIDE_CHAR_SPACER cells never reach the renderer.
        if (old.flags & cell_flags::WIDE_CHAR) != 0
            && (cell.flags & cell_flags::WIDE_CHAR) == 0
            && x + 1 < self.cols
        {
            let right = &mut self.cells[idx + 1];
            if (right.flags & cell_flags::WIDE_CHAR_SPACER) != 0 {
                *right = Cell::blank(right.fg, right.bg);
            }
        }
        if (old.flags & cell_flags::WIDE_CHAR_SPACER) != 0
            && (cell.flags & cell_flags::WIDE_CHAR_SPACER) == 0
            && x > 0
        {
            let left = &mut self.cells[idx - 1];
            if (left.flags & cell_flags::WIDE_CHAR) != 0 {
                *left = Cell::blank(left.fg, left.bg);
            }
        }
        self.cells[idx] = cell;
    }

    fn get_mut(&mut self, x: u16, y: u16) -> Option<&mut Cell> {
        if x < self.cols && y < self.rows {
            Some(&mut self.cells[(y as usize) * (self.cols as usize) + (x as usize)])
        } else {
            None
        }
    }

    fn fill_rect(&mut self, rect: Rect, fg: Color, bg: Color) {
        let cell = Cell::blank(fg, bg);
        for y in rect.y..rect.y.saturating_add(rect.rows).min(self.rows) {
            for x in rect.x..rect.x.saturating_add(rect.cols).min(self.cols) {
                self.set(x, y, cell);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        x: u16,
        y: u16,
        max_cols: u16,
        text: &str,
        fg: Color,
        bg: Color,
        flags: u16,
    ) -> u16 {
        if y >= self.rows || max_cols == 0 {
            return 0;
        }
        let mut dx = 0u16;
        for ch in text.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
            if w == 0 {
                continue;
            }
            if dx + w > max_cols || x + dx + w > self.cols {
                break;
            }
            let mut cflags = flags;
            if w == 2 {
                cflags |= cell_flags::WIDE_CHAR;
            }
            self.set(
                x + dx,
                y,
                Cell {
                    ch,
                    fg,
                    bg,
                    underline_color: None,
                    flags: cflags,
                    hyperlink: 0,
                },
            );
            if w == 2 && x + dx + 1 < self.cols && dx + 1 < max_cols {
                self.set(
                    x + dx + 1,
                    y,
                    Cell {
                        ch: ' ',
                        fg,
                        bg,
                        underline_color: None,
                        flags: cell_flags::WIDE_CHAR_SPACER,
                        hyperlink: 0,
                    },
                );
            }
            dx += w;
        }
        dx
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_box(
        &mut self,
        rect: Rect,
        chars: BorderChars,
        border_fg: Color,
        bg: Color,
        title: Option<&str>,
        title_fg: Color,
        bold_title: bool,
    ) {
        if rect.cols < 2 || rect.rows < 2 {
            return;
        }
        let right = rect.x + rect.cols - 1;
        let bottom = rect.y + rect.rows - 1;

        let bcell = |ch: char| Cell {
            ch,
            fg: border_fg,
            bg,
            underline_color: None,
            flags: 0,
            hyperlink: 0,
        };

        self.set(rect.x, rect.y, bcell(chars.top_left));
        self.set(right, rect.y, bcell(chars.top_right));
        self.set(rect.x, bottom, bcell(chars.bottom_left));
        self.set(right, bottom, bcell(chars.bottom_right));

        for x in (rect.x + 1)..right {
            self.set(x, rect.y, bcell(chars.horizontal));
            self.set(x, bottom, bcell(chars.horizontal));
        }
        for y in (rect.y + 1)..bottom {
            self.set(rect.x, y, bcell(chars.vertical));
            self.set(right, y, bcell(chars.vertical));
        }

        if let Some(t) = title
            && rect.cols > 6
        {
            let avail = rect.cols.saturating_sub(4);
            let title_text = truncate_str(t, avail as usize);
            let flags = if bold_title { cell_flags::BOLD } else { 0 };
            self.draw_text(rect.x + 2, rect.y, avail, &title_text, title_fg, bg, flags);
        }
    }
}

pub fn compose_frame(ctx: ComposeContext<'_>) -> ComposedFrame {
    let cols = ctx.screen_size.cols.max(1);
    let rows = ctx.screen_size.rows.max(1);
    let theme = &ctx.config.theme;
    let border_chars = ctx.config.general.border_style.chars();
    let pane_frames = ctx.config.general.pane_frames;

    let mut canvas = Canvas::new(cols, rows);
    let mut cursor = CursorState {
        x: 0,
        y: 0,
        shape: CursorShape::Block,
        visible: false,
    };

    // 1. Draw tiled panes (edge-to-edge by default, or boxed when pane_frames = "boxes").
    let active_tiled_rect = ctx
        .tiled_panes
        .iter()
        .find(|p| p.is_active)
        .map(|p| p.rect);

    for pane in &ctx.tiled_panes {
        match pane_frames {
            PaneFrames::Boxes => {
                draw_pane_boxed(&mut canvas, pane, border_chars, theme, false, &mut cursor);
            }
            PaneFrames::Dividers | PaneFrames::None => {
                draw_pane_frameless(&mut canvas, pane, theme, &mut cursor);
            }
        }
    }

    // 2. Draw shared 1-cell hairline dividers with connected box-drawing junctions.
    if pane_frames == PaneFrames::Dividers && !ctx.dividers.is_empty() {
        draw_shared_dividers(
            &mut canvas,
            &ctx.dividers,
            active_tiled_rect,
            ctx.config.general.border_style,
            theme,
        );
    }

    // 2.5. Draw Hyprland-style tiled pane drag-and-drop preview overlay.
    if let Some(preview) = ctx.pane_drop_preview {
        draw_pane_drop_preview(&mut canvas, preview, border_chars, theme);
    }

    // 3. Floating scratchpad always renders with a crisp 1-cell border so it pops visually.
    if let Some(float_pane) = &ctx.floating_pane {
        canvas.fill_rect(float_pane.rect, theme.overlay_fg, Color::Default);
        draw_pane_boxed(
            &mut canvas,
            float_pane,
            border_chars,
            theme,
            ctx.dragging_float,
            &mut cursor,
        );
    }

    // 4. Draw status bar.
    let mut tab_hitboxes = Vec::new();
    let mut session_hitbox = None;
    if let Some(bar_y) = status_bar_row(ctx.screen_size, ctx.config.general.status_bar) {
        draw_status_bar(
            &mut canvas,
            bar_y,
            cols,
            theme,
            ctx.session_name,
            ctx.tabs,
            ctx.mode,
            ctx.previewing_session,
            ctx.toast,
            ctx.hovered_url,
            ctx.active_pane_label.as_deref(),
            &ctx.config.keys.leader_label,
            ctx.config.keys.leader_opens_palette,
            &ctx.config.keys.passthrough_lock_label,
            ctx.is_recording,
            &mut tab_hitboxes,
            &mut session_hitbox,
        );
    }

    // 5. Draw mode overlays (Which-Key, Command Palette, Session Switcher, Config Panel).
    let work = workspace_rect(ctx.screen_size, ctx.config.general.status_bar);
    let mut config_hitboxes = ConfigPanelHitboxes::default();
    let mut modal_hitboxes = ModalListHitboxes::default();
    match ctx.mode {
        ClientMode::Leader if ctx.config.keys.which_key_popup => {
            draw_which_key(&mut canvas, work, ctx.config, border_chars);
        }
        ClientMode::CommandPalette(palette) => {
            draw_command_palette(
                &mut canvas,
                work,
                palette,
                theme,
                border_chars,
                &mut cursor,
                &mut modal_hitboxes,
            );
        }
        ClientMode::SessionSwitcher(switcher) => {
            draw_session_switcher(
                &mut canvas,
                work,
                switcher,
                ctx.previewing_session,
                theme,
                border_chars,
                &mut cursor,
                &mut modal_hitboxes,
            );
        }
        ClientMode::RenameSession(rename) => {
            draw_rename_modal(
                &mut canvas,
                work,
                " Rename Session ",
                "◆ ",
                &rename.input,
                rename.error.as_deref(),
                "Enter rename · Ctrl+U clear · Esc cancel",
                theme,
                border_chars,
                &mut cursor,
                &mut modal_hitboxes,
            );
        }
        ClientMode::RenameTab(rename) => {
            draw_rename_modal(
                &mut canvas,
                work,
                " Rename Tab ",
                "◫ ",
                &rename.input,
                rename.error.as_deref(),
                "Enter rename · Ctrl+U clear · Esc cancel",
                theme,
                border_chars,
                &mut cursor,
                &mut modal_hitboxes,
            );
        }
        ClientMode::SetCwd(cwd_state) => {
            draw_cwd_modal(
                &mut canvas,
                work,
                cwd_state,
                theme,
                border_chars,
                &mut cursor,
                &mut modal_hitboxes,
            );
        }
        ClientMode::ConfigPanel(panel) => {
            draw_config_panel(
                &mut canvas,
                work,
                panel,
                theme,
                border_chars,
                &ctx.config.keys.leader_label,
                &mut cursor,
                &mut config_hitboxes,
            );
        }
        ClientMode::UpdatePrompt(prompt) => {
            draw_update_prompt(
                &mut canvas,
                work,
                prompt,
                theme,
                border_chars,
                &mut cursor,
                &mut modal_hitboxes,
            );
        }
        _ => {}
    }

    ComposedFrame {
        cols,
        rows,
        cells: canvas.cells,
        hyperlinks: canvas.hyperlinks,
        cursor,
        title: ctx.active_title,
        mouse_tracking: ctx.mouse_tracking,
        tab_hitboxes,
        session_hitbox,
        config_hitboxes,
        modal_hitboxes,
    }
}

fn draw_pane_frameless(
    canvas: &mut Canvas,
    pane: &PaneRenderInput<'_>,
    theme: &ResolvedTheme,
    cursor_out: &mut CursorState,
) {
    let rect = pane.rect;
    if rect.cols == 0 || rect.rows == 0 {
        return;
    }

    blit_pane_cells(canvas, rect, pane, theme);

    // Compact corner pill only when scrolled, in copy mode, or zoomed (zero permanent chrome).
    let pill = if pane.copy_state.is_some() {
        Some((
            format!(
                " COPY +{}/{} ",
                pane.snapshot.scroll_offset, pane.snapshot.history_lines
            ),
            theme.accent_fg,
            theme.mode_copy,
        ))
    } else if pane.snapshot.scroll_offset > 0 {
        Some((
            format!(" +{} ", pane.snapshot.scroll_offset),
            theme.accent_fg,
            theme.accent,
        ))
    } else if pane.is_zoomed {
        Some((" ZOOM ".to_string(), theme.accent_fg, theme.accent))
    } else {
        None
    };

    if let Some((text, fg, bg)) = pill {
        let w = display_width(&text) as u16;
        if rect.cols >= w {
            canvas.draw_text(
                rect.x + rect.cols - w,
                rect.y,
                w,
                &text,
                fg,
                bg,
                cell_flags::BOLD,
            );
        }
    }

    if let Some(cm) = pane.copy_state
        && let Some(query) = &cm.search_input
        && rect.cols > 4
    {
        let max_query_w = (rect.cols as usize).saturating_sub(3);
        let shown = tail_for_width(query, max_query_w);
        let prompt = format!(" /{shown} ");
        canvas.draw_text(
            rect.x,
            rect.y + rect.rows - 1,
            rect.cols,
            &prompt,
            theme.accent_fg,
            theme.mode_copy,
            cell_flags::BOLD,
        );
    }

    if pane.is_active {
        place_pane_cursor(canvas, rect, pane, cursor_out);
    }
}

fn draw_pane_boxed(
    canvas: &mut Canvas,
    pane: &PaneRenderInput<'_>,
    border_chars: BorderChars,
    theme: &ResolvedTheme,
    dragging: bool,
    cursor_out: &mut CursorState,
) {
    let rect = pane.rect;
    if rect.cols < 2 || rect.rows < 2 {
        return;
    }

    let inner = rect.inner(1);
    let snap = &pane.snapshot;
    blit_pane_cells(canvas, inner, pane, theme);

    let mut badges = String::new();
    if pane.is_floating {
        badges.push_str(if dragging { "✥ " } else { "◫ " });
    }
    badges.push_str(&pane.label);
    if pane.is_zoomed {
        badges.push_str(" [ZOOM]");
    }
    if pane.copy_state.is_some() {
        badges.push_str(&format!(" [COPY +{}/{}]", snap.scroll_offset, snap.history_lines));
    } else if snap.scroll_offset > 0 {
        badges.push_str(&format!(" [+{}]", snap.scroll_offset));
    }
    if pane.has_bell {
        badges.push_str(" ●");
    }
    if pane.exited {
        badges.push_str(" [EXITED]");
    }
    let formatted_title = format!(" {badges} ");

    let border_fg = if dragging {
        theme.mode_leader
    } else if pane.is_floating {
        theme.accent
    } else if pane.is_active {
        if pane.copy_state.is_some() {
            theme.mode_copy
        } else {
            theme.border_active
        }
    } else {
        theme.border_inactive
    };

    let title_fg = if pane.is_active {
        border_fg
    } else {
        theme.status_muted
    };

    canvas.draw_box(
        rect,
        border_chars,
        border_fg,
        Color::Default,
        Some(&formatted_title),
        title_fg,
        pane.is_active,
    );

    if let Some(cm) = pane.copy_state
        && let Some(query) = &cm.search_input
        && rect.cols > 6
    {
        let max_w = rect.cols.saturating_sub(4);
        let max_query_w = (max_w as usize).saturating_sub(3);
        let shown = tail_for_width(query, max_query_w);
        let prompt = format!(" /{shown} ");
        canvas.draw_text(
            rect.x + 2,
            rect.y + rect.rows - 1,
            max_w,
            &prompt,
            theme.accent_fg,
            theme.mode_copy,
            cell_flags::BOLD,
        );
    }

    if pane.is_active && inner.cols > 0 && inner.rows > 0 {
        place_pane_cursor(canvas, inner, pane, cursor_out);
    }
}

fn blit_pane_cells(
    canvas: &mut Canvas,
    target: Rect,
    pane: &PaneRenderInput<'_>,
    theme: &ResolvedTheme,
) {
    let snap = &pane.snapshot;
    let copy_rows = target
        .rows
        .min(snap.rows)
        .min(canvas.rows.saturating_sub(target.y));
    let copy_cols = target
        .cols
        .min(snap.cols)
        .min(canvas.cols.saturating_sub(target.x));
    for y in 0..copy_rows {
        for x in 0..copy_cols {
            let src_idx = (y as usize) * (snap.cols as usize) + (x as usize);
            let mut cell = snap.cells[src_idx];

            // Never copy a wide glyph whose trailing spacer is clipped off at the right edge of
            // the pane (or an orphaned spacer at col 0), or it will overwrite adjacent borders.
            if (x + 1 == copy_cols && (cell.flags & cell_flags::WIDE_CHAR) != 0)
                || (x == 0 && (cell.flags & cell_flags::WIDE_CHAR_SPACER) != 0)
            {
                cell = Cell::blank(cell.fg, cell.bg);
            }

            if cell.hyperlink != 0 {
                cell.hyperlink = snap
                    .hyperlinks
                    .get((cell.hyperlink - 1) as usize)
                    .map(|uri| canvas.intern_hyperlink(uri))
                    .unwrap_or(0);
            }

            if pane
                .hovered_link_spans
                .is_some_and(|spans| spans.iter().any(|&(r, c0, c1)| r == y && x >= c0 && x < c1))
            {
                cell.flags |= cell_flags::UNDERLINE;
            }

            let selected = pane
                .copy_state
                .is_some_and(|cm| is_in_copy_selection(cm, snap, x, y))
                || pane
                    .mouse_selection
                    .is_some_and(|(a, b)| is_in_abs_selection(a, b, snap, x, y));

            if selected {
                if theme.selection_bg == Color::Default {
                    cell.flags ^= cell_flags::INVERSE;
                } else {
                    cell.bg = theme.selection_bg;
                }
            }

            canvas.set(target.x + x, target.y + y, cell);
        }
    }
}

fn place_pane_cursor(
    canvas: &mut Canvas,
    target: Rect,
    pane: &PaneRenderInput<'_>,
    cursor_out: &mut CursorState,
) {
    if target.cols == 0 || target.rows == 0 {
        return;
    }
    if let Some(cm) = pane.copy_state {
        let cx = target.x + cm.cursor_col.min(target.cols - 1);
        let cy = target.y + cm.cursor_row.min(target.rows - 1);
        if let Some(cell) = canvas.get_mut(cx, cy) {
            cell.flags ^= cell_flags::INVERSE;
        }
        *cursor_out = CursorState {
            x: cx,
            y: cy,
            shape: CursorShape::Block,
            visible: true,
        };
    } else {
        let snap = &pane.snapshot;
        *cursor_out = CursorState {
            x: target.x + snap.cursor.x.min(target.cols - 1),
            y: target.y + snap.cursor.y.min(target.rows - 1),
            shape: snap.cursor.shape,
            visible: snap.cursor.visible,
        };
    }
}

/// Draw crisp 1-cell shared dividers with connected junctions (`┬ ┴ ├ ┤ ┼`)
/// and active-pane edge highlighting.
fn draw_shared_dividers(
    canvas: &mut Canvas,
    dividers: &[DividerHit],
    active_rect: Option<Rect>,
    style: BorderStyle,
    theme: &ResolvedTheme,
) {
    const UP: u8 = 1;
    const DOWN: u8 = 2;
    const LEFT: u8 = 4;
    const RIGHT: u8 = 8;

    let mut grid: HashMap<(u16, u16), u8> = HashMap::new();

    // First pass: mark every divider cell along its primary axis.
    for d in dividers {
        match d.axis {
            SplitAxis::Vertical => {
                for y in d.span_start..d.span_end {
                    *grid.entry((d.seam, y)).or_insert(0) |= UP | DOWN;
                }
            }
            SplitAxis::Horizontal => {
                for x in d.span_start..d.span_end {
                    *grid.entry((x, d.seam)).or_insert(0) |= LEFT | RIGHT;
                }
            }
        }
    }

    // Second pass: connect endpoints that meet an existing perpendicular divider.
    for d in dividers {
        match d.axis {
            SplitAxis::Vertical => {
                if d.span_start > 0
                    && let Some(mask) = grid.get_mut(&(d.seam, d.span_start - 1))
                {
                    *mask |= DOWN;
                }
                if let Some(mask) = grid.get_mut(&(d.seam, d.span_end)) {
                    *mask |= UP;
                }
            }
            SplitAxis::Horizontal => {
                if d.span_start > 0
                    && let Some(mask) = grid.get_mut(&(d.span_start - 1, d.seam))
                {
                    *mask |= RIGHT;
                }
                if let Some(mask) = grid.get_mut(&(d.span_end, d.seam)) {
                    *mask |= LEFT;
                }
            }
        }
    }

    let is_double = style == BorderStyle::Double;

    for ((x, y), mask) in grid {
        let ch = match (mask, is_double) {
            (m, false) if m == (UP | DOWN | LEFT | RIGHT) => '┼',
            (m, false) if m == (UP | DOWN | RIGHT) => '├',
            (m, false) if m == (UP | DOWN | LEFT) => '┤',
            (m, false) if m == (LEFT | RIGHT | DOWN) => '┬',
            (m, false) if m == (LEFT | RIGHT | UP) => '┴',
            (m, false) if (m & (UP | DOWN)) != 0 && (m & (LEFT | RIGHT)) == 0 => '│',
            (m, false) if (m & (LEFT | RIGHT)) != 0 && (m & (UP | DOWN)) == 0 => '─',
            (m, true) if m == (UP | DOWN | LEFT | RIGHT) => '╬',
            (m, true) if m == (UP | DOWN | RIGHT) => '╠',
            (m, true) if m == (UP | DOWN | LEFT) => '╣',
            (m, true) if m == (LEFT | RIGHT | DOWN) => '╦',
            (m, true) if m == (LEFT | RIGHT | UP) => '╩',
            (m, true) if (m & (UP | DOWN)) != 0 && (m & (LEFT | RIGHT)) == 0 => '║',
            (m, true) if (m & (LEFT | RIGHT)) != 0 && (m & (UP | DOWN)) == 0 => '═',
            _ => '┼',
        };

        let touches_active = active_rect.is_some_and(|r| cell_touches_rect(x, y, r));
        let fg = if touches_active {
            theme.border_active
        } else {
            theme.border_inactive
        };

        canvas.set(
            x,
            y,
            Cell {
                ch,
                fg,
                bg: Color::Default,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }
}

fn draw_pane_drop_preview(
    canvas: &mut Canvas,
    preview: PaneDropPreview,
    border_chars: BorderChars,
    theme: &ResolvedTheme,
) {
    let rect = preview.preview_rect;
    if rect.cols < 2 || rect.rows < 2 {
        return;
    }

    let (highlight, label) = match preview.zone {
        DropZone::Swap => (theme.mode_leader, " ⇄ Swap "),
        DropZone::Side(Direction::Left) => (theme.accent, " ← Move left "),
        DropZone::Side(Direction::Right) => (theme.accent, " → Move right "),
        DropZone::Side(Direction::Up) => (theme.accent, " ↑ Move top "),
        DropZone::Side(Direction::Down) => (theme.accent, " ↓ Move bottom "),
    };

    // Draw bold highlight border around the target drop area without obscuring pane content.
    let right = rect.x + rect.cols - 1;
    let bottom = rect.y + rect.rows - 1;
    let bcell = |ch: char| Cell {
        ch,
        fg: highlight,
        bg: theme.overlay_bg,
        underline_color: None,
        flags: cell_flags::BOLD,
        hyperlink: 0,
    };

    canvas.set(rect.x, rect.y, bcell(border_chars.top_left));
    canvas.set(right, rect.y, bcell(border_chars.top_right));
    canvas.set(rect.x, bottom, bcell(border_chars.bottom_left));
    canvas.set(right, bottom, bcell(border_chars.bottom_right));
    for x in (rect.x + 1)..right {
        canvas.set(x, rect.y, bcell(border_chars.horizontal));
        canvas.set(x, bottom, bcell(border_chars.horizontal));
    }
    for y in (rect.y + 1)..bottom {
        canvas.set(rect.x, y, bcell(border_chars.vertical));
        canvas.set(right, y, bcell(border_chars.vertical));
    }

    // Centered high-contrast action badge.
    let label_w = display_width(label) as u16;
    if rect.cols >= 4 && rect.rows >= 3 {
        let bx = rect.x + rect.cols.saturating_sub(label_w.min(rect.cols - 2)) / 2;
        let by = rect.y + rect.rows / 2;
        canvas.draw_text(
            bx,
            by,
            rect.cols.saturating_sub(2),
            label,
            theme.accent_fg,
            highlight,
            cell_flags::BOLD,
        );
    }
}

fn cell_touches_rect(x: u16, y: u16, r: Rect) -> bool {
    let r_right = r.x.saturating_add(r.cols);
    let r_bottom = r.y.saturating_add(r.rows);
    let beside_x = (x.saturating_add(1) == r.x || x == r_right) && y >= r.y && y < r_bottom;
    let beside_y = (y.saturating_add(1) == r.y || y == r_bottom) && x >= r.x && x < r_right;
    beside_x || beside_y
}

fn is_in_copy_selection(cm: &CopyModeState, snap: &TerminalSnapshot, col: u16, row: u16) -> bool {
    let Some((anchor_abs, anchor_col)) = cm.anchor else {
        return false;
    };
    let top_abs = snap.history_lines.saturating_sub(snap.scroll_offset);
    let cur_abs = top_abs + cm.cursor_row as usize;
    is_in_abs_selection((anchor_abs, anchor_col), (cur_abs, cm.cursor_col), snap, col, row)
}

fn is_in_abs_selection(
    a: (usize, u16),
    b: (usize, u16),
    snap: &TerminalSnapshot,
    col: u16,
    row: u16,
) -> bool {
    let top_abs = snap.history_lines.saturating_sub(snap.scroll_offset);
    let cell_abs = top_abs + row as usize;
    let (start, end) = if a <= b { (a, b) } else { (b, a) };
    let pos = (cell_abs, col);
    pos >= start && pos <= end
}

#[allow(clippy::too_many_arguments)]
fn draw_status_bar(
    canvas: &mut Canvas,
    y: u16,
    cols: u16,
    theme: &ResolvedTheme,
    session_name: &str,
    tabs: &[TabBarItem],
    mode: &ClientMode,
    previewing_session: bool,
    toast: Option<&str>,
    hovered_url: Option<&str>,
    active_pane_label: Option<&str>,
    leader_label: &str,
    leader_opens_palette: bool,
    passthrough_lock_label: &str,
    is_recording: bool,
    tab_hitboxes: &mut Vec<TabHitbox>,
    session_hitbox: &mut Option<Rect>,
) {
    canvas.fill_rect(
        Rect {
            x: 0,
            y,
            cols,
            rows: 1,
        },
        theme.status_fg,
        theme.status_bg,
    );

    let mut x = 0u16;

    // Mode pill.
    let (mode_label, mode_bg) = match mode {
        ClientMode::Normal => (mode.label(), theme.accent),
        ClientMode::Leader => (mode.label(), theme.mode_leader),
        ClientMode::CopyMode(_) => (mode.label(), theme.mode_copy),
        ClientMode::PassthroughLocked => (mode.label(), theme.mode_locked),
        ClientMode::SessionSwitcher(_) if previewing_session => ("PREVIEW", theme.mode_leader),
        ClientMode::CommandPalette(_)
        | ClientMode::SessionSwitcher(_)
        | ClientMode::RenameSession(_)
        | ClientMode::RenameTab(_)
        | ClientMode::SetCwd(_)
        | ClientMode::ConfigPanel(_)
        | ClientMode::UpdatePrompt(_) => (mode.label(), theme.accent),
    };
    let pill = format!(" {mode_label} ");
    x += canvas.draw_text(
        x,
        y,
        cols.saturating_sub(x),
        &pill,
        theme.accent_fg,
        mode_bg,
        cell_flags::BOLD,
    );

    if is_recording {
        x += canvas.draw_text(
            x,
            y,
            cols.saturating_sub(x),
            " ● REC ",
            theme.accent_fg,
            theme.mode_locked,
            cell_flags::BOLD,
        );
    }

    // Session badge (double-click to rename).
    let sess = format!(" ◆ {session_name} ");
    let sess_start = x;
    let sess_w = canvas.draw_text(
        x,
        y,
        cols.saturating_sub(x),
        &sess,
        theme.status_fg,
        theme.status_bg,
        cell_flags::BOLD,
    );
    if sess_w > 0 {
        *session_hitbox = Some(Rect {
            x: sess_start,
            y,
            cols: sess_w,
            rows: 1,
        });
    }
    x += sess_w;

    // Subtle separator.
    x += canvas.draw_text(
        x,
        y,
        cols.saturating_sub(x),
        "│ ",
        theme.status_muted,
        theme.status_bg,
        0,
    );

    // Draw tabs first, reserving a minimum right-hand lane so toasts and the command hint stay
    // visible even with many tabs, while giving the right-hand path/label all unused bar width.
    let min_right_reserve: u16 = if toast.is_some() || hovered_url.is_some() {
        (cols / 2).min(48)
    } else {
        let cmd_word = if leader_opens_palette {
            "commands"
        } else {
            "menu"
        };
        let hint_w = display_width(&format!(" {leader_label} {cmd_word} ")) as u16;
        hint_w.min(cols / 2)
    };
    let tab_budget = cols.saturating_sub(min_right_reserve + 1);

    for tab in tabs {
        if x >= tab_budget {
            break;
        }
        let bell = if tab.has_bell && !tab.active { "●" } else { "" };
        let label = format!(" {}: {}{} ", tab.index + 1, tab.name, bell);
        let (fg, bg, flags) = if tab.active {
            (theme.accent_fg, theme.accent, cell_flags::BOLD)
        } else {
            (theme.status_muted, theme.status_bg, 0)
        };
        let start = x;
        let drawn = canvas.draw_text(x, y, tab_budget.saturating_sub(x), &label, fg, bg, flags);
        x += drawn;
        tab_hitboxes.push(TabHitbox {
            tab_index: tab.index,
            x_start: start,
            x_end: x,
            row: y,
        });
        x += canvas.draw_text(
            x,
            y,
            tab_budget.saturating_sub(x),
            " ",
            theme.status_fg,
            theme.status_bg,
            0,
        );
    }

    // Right-hand section uses all remaining space after the tabs (no arbitrary 28-char cap).
    let avail_right = cols.saturating_sub(x.saturating_add(1)) as usize;
    let right_text = if let Some(msg) = toast {
        let full = format!(" {msg} ");
        if display_width(&full) <= avail_right {
            full
        } else {
            format!(" {} ", truncate_str(msg, avail_right.saturating_sub(2)))
        }
    } else if let Some(url) = hovered_url {
        let prefix = " ↗ ";
        let budget = avail_right.saturating_sub(display_width(prefix) + 1);
        if budget > 0 {
            format!("{prefix}{} ", truncate_str(url, budget))
        } else {
            String::new()
        }
    } else {
        match mode {
            ClientMode::PassthroughLocked => {
                format!(" LOCKED · {passthrough_lock_label} to unlock ")
            }
            ClientMode::CopyMode(_) => {
                " ↑↓←→ move · Space select · Enter copy · o open link · / search · Esc exit "
                    .to_string()
            }
            ClientMode::SessionSwitcher(_) => {
                let suffix = if previewing_session {
                    " · preview · Enter switch · Esc back "
                } else {
                    " · ↑↓/hover preview · Esc close "
                };
                let suffix_w = display_width(suffix);
                if let Some(label) = active_pane_label
                    && avail_right > suffix_w + 5
                {
                    let label_budget = avail_right - suffix_w - 1;
                    let shown = truncate_status_label(label, label_budget);
                    format!(" {shown}{suffix}")
                } else if previewing_session && avail_right >= 10 {
                    let compact = " preview · Enter switch ";
                    if display_width(compact) <= avail_right {
                        compact.to_string()
                    } else {
                        " preview ".to_string()
                    }
                } else {
                    String::new()
                }
            }
            _ => {
                let cmd_word = if leader_opens_palette {
                    "commands"
                } else {
                    "menu"
                };
                let suffix = format!(" · {leader_label} {cmd_word} ");
                let suffix_w = display_width(&suffix);
                if let Some(label) = active_pane_label
                    && avail_right > suffix_w + 5
                {
                    let label_budget = avail_right - suffix_w - 1;
                    let shown = truncate_status_label(label, label_budget);
                    format!(" {shown}{suffix}")
                } else if avail_right >= 6 {
                    format!(" {leader_label} {cmd_word} ")
                } else {
                    String::new()
                }
            }
        }
    };
    let right_w = display_width(&right_text).min(avail_right) as u16;

    // Draw right text.
    if right_w > 0 && cols >= right_w {
        let rx = cols - right_w;
        let (rfg, rbg, rflags) = if toast.is_some() {
            (theme.accent_fg, theme.mode_leader, cell_flags::BOLD)
        } else if hovered_url.is_some() {
            (theme.accent, theme.status_bg, 0)
        } else if matches!(mode, ClientMode::PassthroughLocked) {
            (theme.mode_locked, theme.status_bg, cell_flags::BOLD)
        } else {
            (theme.status_muted, theme.status_bg, 0)
        };
        canvas.draw_text(rx, y, right_w, &right_text, rfg, rbg, rflags);
    }
}

fn draw_which_key(
    canvas: &mut Canvas,
    work: Rect,
    config: &Config,
    border_chars: BorderChars,
) {
    if work.cols < 24 || work.rows < 5 {
        return;
    }
    let theme = &config.theme;
    let curated: [(Action, &str); 12] = [
        (Action::SplitRight, "split right"),
        (Action::SplitDown, "split down"),
        (Action::ToggleFloat, "float pane"),
        (Action::ToggleZoom, "zoom pane"),
        (Action::ToggleCommandPalette, "palette"),
        (Action::ToggleSessionSwitcher, "sessions"),
        (Action::ToggleConfigPanel, "config"),
        (Action::NewTab, "new tab"),
        (Action::EnterCopyMode, "copy mode"),
        (Action::YankLastCommandOutput, "yank last cmd"),
        (Action::TogglePassthroughLock, "lock keys"),
        (Action::Detach, "detach"),
    ];
    let hints: Vec<(&str, &str)> = curated
        .iter()
        .filter_map(|(act, desc)| config.keys.leader_key_for(act).map(|k| (k, *desc)))
        .collect();

    let card_cols = work.cols.min(76);
    let card_rows = 5u16.min(work.rows);
    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows);
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    let title = format!(" {} — Which Key (Esc to cancel) ", config.keys.leader_label);
    canvas.draw_box(
        rect,
        border_chars,
        theme.mode_leader,
        theme.overlay_bg,
        Some(&title),
        theme.mode_leader,
        true,
    );

    let inner = rect.inner(1);
    let col_count = (inner.cols / 18).clamp(2, 4) as usize;
    let col_w = inner.cols / (col_count as u16);

    for (idx, (k, desc)) in hints.iter().enumerate() {
        let r = (idx / col_count) as u16;
        let c = (idx % col_count) as u16;
        if r >= inner.rows {
            break;
        }
        let cx = inner.x + c * col_w;
        let cy = inner.y + r;
        let kw = canvas.draw_text(
            cx,
            cy,
            col_w,
            &format!(" {k} "),
            theme.accent_fg,
            theme.mode_leader,
            cell_flags::BOLD,
        );
        canvas.draw_text(
            cx + kw,
            cy,
            col_w.saturating_sub(kw),
            &format!(" {desc}"),
            theme.overlay_fg,
            theme.overlay_bg,
            0,
        );
    }
}

fn draw_command_palette(
    canvas: &mut Canvas,
    work: Rect,
    palette: &PaletteState,
    theme: &ResolvedTheme,
    border_chars: BorderChars,
    cursor_out: &mut CursorState,
    hitboxes: &mut ModalListHitboxes,
) {
    if work.cols < 24 || work.rows < 8 {
        return;
    }
    let card_cols = (work.cols * 7 / 10).clamp(42, 74).min(work.cols);
    let card_rows = (work.rows * 75 / 100).clamp(11, 19).min(work.rows);
    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows) / 2;
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };
    hitboxes.panel_rect = Some(rect);

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    canvas.draw_box(
        rect,
        border_chars,
        theme.accent,
        theme.overlay_bg,
        Some(" Command Palette "),
        theme.accent,
        true,
    );

    let inner = rect.inner(1);
    if inner.rows < 5 || inner.cols < 12 {
        return;
    }

    // Focused search input bar with muted placeholder when empty.
    let prompt_w = canvas.draw_text(
        inner.x,
        inner.y,
        inner.cols,
        "▸ ",
        theme.accent,
        theme.overlay_bg,
        cell_flags::BOLD,
    );
    let query_w = if palette.query.is_empty() {
        let placeholder = format!("Type to search all {} commands...", palette.total_commands());
        canvas.draw_text(
            inner.x + prompt_w,
            inner.y,
            inner.cols.saturating_sub(prompt_w),
            &placeholder,
            theme.status_muted,
            theme.overlay_bg,
            cell_flags::ITALIC,
        );
        0
    } else {
        let query_budget = inner.cols.saturating_sub(prompt_w + 1) as usize;
        let visible_query = tail_for_width(&palette.query, query_budget);
        canvas.draw_text(
            inner.x + prompt_w,
            inner.y,
            inner.cols.saturating_sub(prompt_w),
            &visible_query,
            theme.overlay_fg,
            theme.overlay_bg,
            0,
        )
    };

    // Divider under search bar.
    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            inner.y + 1,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }

    // Section header (Quick Actions vs Search Matches).
    let items = palette.filtered();
    let header_y = inner.y + 2;
    let (hdr_left, hdr_right) = if palette.is_searching() {
        (
            "COMMANDS".to_string(),
            format!("{} match(es)", items.len()),
        )
    } else {
        (
            "QUICK ACTIONS".to_string(),
            format!("{} of {} · type to search all", items.len(), palette.total_commands()),
        )
    };
    canvas.draw_text(
        inner.x + 1,
        header_y,
        inner.cols.saturating_sub(2),
        &hdr_left,
        theme.status_muted,
        theme.overlay_bg,
        cell_flags::BOLD,
    );
    let hr_w = display_width(&hdr_right) as u16;
    if inner.cols > hr_w + display_width(&hdr_left) as u16 + 3 {
        canvas.draw_text(
            inner.x + inner.cols - hr_w - 1,
            header_y,
            hr_w,
            &hdr_right,
            theme.status_muted,
            theme.overlay_bg,
            0,
        );
    }

    // Reserve top 3 rows (search, divider, header) and bottom 2 rows (divider, footer).
    let list_y = inner.y + 3;
    let list_rows = inner.rows.saturating_sub(5) as usize;
    let scroll_start = if palette.selected >= list_rows && list_rows > 0 {
        palette.selected + 1 - list_rows
    } else {
        0
    };

    for (row_offset, item) in items
        .iter()
        .skip(scroll_start)
        .take(list_rows)
        .enumerate()
    {
        let idx = scroll_start + row_offset;
        let ry = list_y + row_offset as u16;
        let selected = idx == palette.selected;
        let (fg, bg, flags, prefix_fg, hint_fg) = if selected {
            (
                theme.overlay_select_fg,
                theme.overlay_select_bg,
                cell_flags::BOLD,
                theme.overlay_select_accent,
                theme.overlay_select_muted,
            )
        } else {
            (
                theme.overlay_fg,
                theme.overlay_bg,
                0,
                theme.accent,
                theme.status_muted,
            )
        };
        canvas.fill_rect(
            Rect {
                x: inner.x,
                y: ry,
                cols: inner.cols,
                rows: 1,
            },
            fg,
            bg,
        );
        let prefix = if selected { "▸ " } else { "  " };
        let pw = canvas.draw_text(inner.x, ry, inner.cols, prefix, prefix_fg, bg, flags);
        let hint_len = display_width(&item.key_hint) as u16;
        let label_budget = inner.cols.saturating_sub(pw + hint_len + 2);
        canvas.draw_text(inner.x + pw, ry, label_budget, &item.label, fg, bg, flags);
        if hint_len > 0 && inner.cols > hint_len + 2 {
            let hx = inner.x + inner.cols - hint_len - 1;
            canvas.draw_text(hx, ry, hint_len, &item.key_hint, hint_fg, bg, 0);
        }
        hitboxes.rows.push(ModalRowHitbox {
            item_index: idx,
            row: ry,
            x_start: inner.x,
            x_end: inner.x + inner.cols,
        });
    }

    if items.is_empty() && list_rows > 0 {
        canvas.draw_text(
            inner.x + 2,
            list_y,
            inner.cols.saturating_sub(2),
            "No matching commands",
            theme.status_muted,
            theme.overlay_bg,
            cell_flags::ITALIC,
        );
    }

    // Bottom divider + arrow-first footer hints.
    let div_y = inner.y + inner.rows - 2;
    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            div_y,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }
    canvas.draw_text(
        inner.x + 1,
        inner.y + inner.rows - 1,
        inner.cols.saturating_sub(2),
        "↑↓ select · Enter run · Click item · Esc close",
        theme.status_muted,
        theme.overlay_bg,
        0,
    );

    *cursor_out = CursorState {
        x: (inner.x + prompt_w + query_w).min(inner.x + inner.cols - 1),
        y: inner.y,
        shape: CursorShape::Beam,
        visible: true,
    };
}

#[allow(clippy::too_many_arguments)]
fn draw_session_switcher(
    canvas: &mut Canvas,
    work: Rect,
    switcher: &SwitcherState,
    previewing_session: bool,
    theme: &ResolvedTheme,
    border_chars: BorderChars,
    cursor_out: &mut CursorState,
    hitboxes: &mut ModalListHitboxes,
) {
    if work.cols < 20 || work.rows < 7 {
        return;
    }
    // Keep the card compact and stationary while filtering so as much of the live background
    // session preview as possible remains visible around it.
    let card_cols = (work.cols * 55 / 100).clamp(38, 60).min(work.cols);
    let desired_list_rows = (switcher.sessions.len() + 1).clamp(3, 10) as u16;
    let card_rows = (desired_list_rows + 6).min(work.rows);
    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows) / 2;
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };
    hitboxes.panel_rect = Some(rect);

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    let title = if previewing_session {
        " Sessions · live preview "
    } else {
        " Sessions "
    };
    canvas.draw_box(
        rect,
        border_chars,
        theme.accent,
        theme.overlay_bg,
        Some(title),
        theme.accent,
        true,
    );

    let inner = rect.inner(1);
    if inner.rows < 5 || inner.cols < 8 {
        return;
    }

    let prompt_w = canvas.draw_text(
        inner.x,
        inner.y,
        inner.cols,
        "◆ ",
        theme.accent,
        theme.overlay_bg,
        cell_flags::BOLD,
    );
    let query_w = if switcher.query.is_empty() {
        canvas.draw_text(
            inner.x + prompt_w,
            inner.y,
            inner.cols.saturating_sub(prompt_w),
            "Filter or type new session...",
            theme.status_muted,
            theme.overlay_bg,
            cell_flags::ITALIC,
        );
        0
    } else {
        let query_budget = inner.cols.saturating_sub(prompt_w + 1) as usize;
        let visible_query = tail_for_width(&switcher.query, query_budget);
        canvas.draw_text(
            inner.x + prompt_w,
            inner.y,
            inner.cols.saturating_sub(prompt_w),
            &visible_query,
            theme.overlay_fg,
            theme.overlay_bg,
            0,
        )
    };

    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            inner.y + 1,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }

    let sessions = switcher.filtered();
    // Reserve top 2 rows (search, divider) and bottom 2 rows (divider, footer).
    let list_rows = inner.rows.saturating_sub(4) as usize;
    let has_create = !switcher.query.trim().is_empty()
        && !switcher
            .sessions
            .iter()
            .any(|s| s.name == switcher.query.trim());

    let mut rows_to_draw: Vec<(String, String)> = sessions
        .iter()
        .map(|s| {
            let meta = if s.id == switcher.current_session_id {
                if inner.cols >= 38 {
                    format!("current · {}t · {}p", s.tab_count, s.pane_count)
                } else {
                    format!("* {}t · {}p", s.tab_count, s.pane_count)
                }
            } else {
                format!("{}t · {}p", s.tab_count, s.pane_count)
            };
            (s.name.clone(), meta)
        })
        .collect();
    if has_create {
        rows_to_draw.push((
            format!("+ Create session \"{}\"", switcher.query.trim()),
            "new".to_string(),
        ));
    }

    // Keep scroll viewport sticky while hovering visible rows so the list never jumps under the pointer.
    let total = rows_to_draw.len();
    let max_scroll = total.saturating_sub(list_rows);
    let scroll_start = if list_rows > 0 {
        let mut s = switcher.scroll_offset.min(max_scroll);
        if switcher.selected < s {
            s = switcher.selected;
        } else if switcher.selected >= s + list_rows {
            s = switcher.selected + 1 - list_rows;
        }
        s.min(max_scroll)
    } else {
        0
    };
    hitboxes.scroll_offset = scroll_start;

    for (row_offset, (label, meta)) in rows_to_draw
        .iter()
        .skip(scroll_start)
        .take(list_rows)
        .enumerate()
    {
        let idx = scroll_start + row_offset;
        let ry = inner.y + 2 + row_offset as u16;
        let selected = idx == switcher.selected;
        let (fg, bg, flags, prefix_fg, meta_fg) = if selected {
            (
                theme.overlay_select_fg,
                theme.overlay_select_bg,
                cell_flags::BOLD,
                theme.overlay_select_accent,
                theme.overlay_select_muted,
            )
        } else {
            (
                theme.overlay_fg,
                theme.overlay_bg,
                0,
                theme.accent,
                theme.status_muted,
            )
        };
        canvas.fill_rect(
            Rect {
                x: inner.x,
                y: ry,
                cols: inner.cols,
                rows: 1,
            },
            fg,
            bg,
        );
        let prefix = if selected { "▸ " } else { "  " };
        let pw = canvas.draw_text(inner.x, ry, inner.cols, prefix, prefix_fg, bg, flags);
        let meta_w = display_width(meta) as u16;
        canvas.draw_text(
            inner.x + pw,
            ry,
            inner.cols.saturating_sub(pw + meta_w + 2),
            label,
            fg,
            bg,
            flags,
        );
        if inner.cols > meta_w + 2 {
            let mx = inner.x + inner.cols - meta_w - 1;
            canvas.draw_text(mx, ry, meta_w, meta, meta_fg, bg, 0);
        }
        hitboxes.rows.push(ModalRowHitbox {
            item_index: idx,
            row: ry,
            x_start: inner.x,
            x_end: inner.x + inner.cols,
        });
    }

    let div_y = inner.y + inner.rows - 2;
    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            div_y,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }
    canvas.draw_text(
        inner.x + 1,
        inner.y + inner.rows - 1,
        inner.cols.saturating_sub(2),
        "↑↓/hover preview · Enter switch · Esc",
        theme.status_muted,
        theme.overlay_bg,
        0,
    );

    *cursor_out = CursorState {
        x: (inner.x + prompt_w + query_w).min(inner.x + inner.cols - 1),
        y: inner.y,
        shape: CursorShape::Beam,
        visible: true,
    };
}

#[allow(clippy::too_many_arguments)]
fn draw_rename_modal(
    canvas: &mut Canvas,
    work: Rect,
    title: &str,
    icon: &str,
    input: &str,
    error: Option<&str>,
    default_hint: &str,
    theme: &ResolvedTheme,
    border_chars: BorderChars,
    cursor_out: &mut CursorState,
    hitboxes: &mut ModalListHitboxes,
) {
    if work.cols < 24 || work.rows < 6 {
        return;
    }
    let card_cols = (work.cols * 6 / 10).clamp(40, 68).min(work.cols);
    let card_rows = 5u16.min(work.rows);
    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows) / 2;
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };
    hitboxes.panel_rect = Some(rect);

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    canvas.draw_box(
        rect,
        border_chars,
        theme.accent,
        theme.overlay_bg,
        Some(title),
        theme.accent,
        true,
    );

    let inner = rect.inner(1);
    if inner.rows < 3 || inner.cols < 8 {
        return;
    }

    let prompt_w = canvas.draw_text(
        inner.x,
        inner.y,
        inner.cols,
        icon,
        theme.accent,
        theme.overlay_bg,
        cell_flags::BOLD,
    );
    let input_budget = inner.cols.saturating_sub(prompt_w + 1) as usize;
    let visible_input = tail_for_width(input, input_budget);
    let input_w = canvas.draw_text(
        inner.x + prompt_w,
        inner.y,
        inner.cols.saturating_sub(prompt_w),
        &visible_input,
        theme.overlay_fg,
        theme.overlay_bg,
        cell_flags::BOLD,
    );

    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            inner.y + 1,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }

    let (foot_text, foot_fg, foot_flags) = if let Some(err) = error {
        (err, theme.mode_locked, cell_flags::BOLD)
    } else {
        (default_hint, theme.status_muted, 0)
    };
    canvas.draw_text(
        inner.x + 1,
        inner.y + 2,
        inner.cols.saturating_sub(2),
        foot_text,
        foot_fg,
        theme.overlay_bg,
        foot_flags,
    );

    *cursor_out = CursorState {
        x: (inner.x + prompt_w + input_w).min(inner.x + inner.cols - 1),
        y: inner.y,
        shape: CursorShape::Beam,
        visible: true,
    };
}

fn draw_cwd_modal(
    canvas: &mut Canvas,
    work: Rect,
    cwd_state: &SetCwdState,
    theme: &ResolvedTheme,
    border_chars: BorderChars,
    cursor_out: &mut CursorState,
    hitboxes: &mut ModalListHitboxes,
) {
    if work.cols < 24 || work.rows < 7 {
        return;
    }

    let card_cols = (work.cols * 65 / 100).clamp(44, 74).min(work.cols);
    let card_rows = (work.rows * 6 / 10).clamp(10, 14).min(work.rows);
    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows) / 2;
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };
    hitboxes.panel_rect = Some(rect);

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    canvas.draw_box(
        rect,
        border_chars,
        theme.accent,
        theme.overlay_bg,
        Some(" Set Working Directory "),
        theme.accent,
        true,
    );

    let inner = rect.inner(1);
    if inner.rows < 5 || inner.cols < 12 {
        return;
    }

    let prompt_w = canvas.draw_text(
        inner.x,
        inner.y,
        inner.cols,
        "◈ ",
        theme.accent,
        theme.overlay_bg,
        cell_flags::BOLD,
    );
    let input_budget = inner.cols.saturating_sub(prompt_w + 1) as usize;
    let (visible_input, show_ghost) =
        if display_width(&cwd_state.input) > input_budget && input_budget > 1 {
            (tail_for_width(&cwd_state.input, input_budget), false)
        } else {
            (cwd_state.input.clone(), true)
        };
    let input_w = canvas.draw_text(
        inner.x + prompt_w,
        inner.y,
        inner.cols.saturating_sub(prompt_w),
        &visible_input,
        theme.overlay_fg,
        theme.overlay_bg,
        cell_flags::BOLD,
    );
    if show_ghost
        && let Some(ghost) = cwd_state.ghost_suffix()
    {
        let ghost_x = inner.x + prompt_w + input_w;
        let ghost_avail = inner.cols.saturating_sub(prompt_w + input_w);
        if ghost_avail > 0 {
            let ghost_text = truncate_str(ghost, ghost_avail as usize);
            canvas.draw_text(
                ghost_x,
                inner.y,
                ghost_avail,
                &ghost_text,
                theme.status_muted,
                theme.overlay_bg,
                0,
            );
        }
    }

    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            inner.y + 1,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }

    let list_rows = inner.rows.saturating_sub(4) as usize;
    if cwd_state.suggestions.is_empty() {
        canvas.draw_text(
            inner.x + 2,
            inner.y + 2,
            inner.cols.saturating_sub(3),
            "No matching directories",
            theme.status_muted,
            theme.overlay_bg,
            0,
        );
    } else {
        let focus_idx = cwd_state.selected.unwrap_or(0);
        let scroll_start = if list_rows > 0 && focus_idx >= list_rows {
            focus_idx + 1 - list_rows
        } else {
            0
        };
        for (row_offset, item) in cwd_state
            .suggestions
            .iter()
            .skip(scroll_start)
            .take(list_rows)
            .enumerate()
        {
            let idx = scroll_start + row_offset;
            let ry = inner.y + 2 + row_offset as u16;
            let is_selected = cwd_state.selected == Some(idx);
            let is_top_hint = cwd_state.selected.is_none() && idx == 0;
            let (fg, bg, flags, prefix_fg, meta_fg) = if is_selected {
                (
                    theme.overlay_select_fg,
                    theme.overlay_select_bg,
                    cell_flags::BOLD,
                    theme.overlay_select_accent,
                    theme.overlay_select_muted,
                )
            } else {
                (
                    theme.overlay_fg,
                    theme.overlay_bg,
                    0,
                    theme.accent,
                    theme.status_muted,
                )
            };
            canvas.fill_rect(
                Rect {
                    x: inner.x,
                    y: ry,
                    cols: inner.cols,
                    rows: 1,
                },
                fg,
                bg,
            );
            let prefix = if is_selected {
                "▸ "
            } else if is_top_hint {
                "› "
            } else {
                "  "
            };
            let pw = canvas.draw_text(inner.x, ry, inner.cols, prefix, prefix_fg, bg, flags);
            let meta = match item.kind {
                CwdSuggestionKind::Dir => "dir".to_string(),
                CwdSuggestionKind::Session => match item.detail.as_deref() {
                    Some(name) if !name.is_empty() => {
                        format!("session · {}", truncate_str(name, 14))
                    }
                    _ => "session".to_string(),
                },
            };
            let meta_w = display_width(&meta) as u16;
            let path_budget = inner.cols.saturating_sub(pw + meta_w + 3);
            let display_path = truncate_status_label(&item.path, path_budget as usize);
            canvas.draw_text(
                inner.x + pw,
                ry,
                path_budget,
                &display_path,
                fg,
                bg,
                flags,
            );
            if inner.cols > meta_w + 2 {
                let mx = inner.x + inner.cols - meta_w - 1;
                canvas.draw_text(mx, ry, meta_w, &meta, meta_fg, bg, 0);
            }
            hitboxes.rows.push(ModalRowHitbox {
                item_index: idx,
                row: ry,
                x_start: inner.x,
                x_end: inner.x + inner.cols,
            });
        }
    }

    let bottom_sep_y = inner.y + inner.rows - 2;
    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            bottom_sep_y,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }

    let (foot_text, foot_fg, foot_flags) = if let Some(err) = cwd_state.error.as_deref() {
        (err, theme.mode_locked, cell_flags::BOLD)
    } else {
        (
            "Tab complete · ↑↓ pick · Enter apply · Ctrl+U clear",
            theme.status_muted,
            0,
        )
    };
    canvas.draw_text(
        inner.x + 1,
        inner.y + inner.rows - 1,
        inner.cols.saturating_sub(2),
        foot_text,
        foot_fg,
        theme.overlay_bg,
        foot_flags,
    );

    *cursor_out = CursorState {
        x: (inner.x + prompt_w + input_w).min(inner.x + inner.cols - 1),
        y: inner.y,
        shape: CursorShape::Beam,
        visible: true,
    };
}

enum PanelRow {
    Section(ConfigSection),
    Field(usize, ConfigField),
}

#[allow(clippy::too_many_arguments)]
fn draw_config_panel(
    canvas: &mut Canvas,
    work: Rect,
    panel: &ConfigPanelState,
    theme: &ResolvedTheme,
    border_chars: BorderChars,
    leader_label: &str,
    cursor_out: &mut CursorState,
    hitboxes: &mut ConfigPanelHitboxes,
) {
    if work.cols < 28 || work.rows < 9 {
        return;
    }

    let card_cols = (work.cols * 7 / 10).clamp(48, 74).min(work.cols);
    let max_rows = if panel.first_launch_wizard { 27 } else { 24 };
    let min_rows = if panel.first_launch_wizard { 13 } else { 11 };
    let card_rows = (work.rows * 85 / 100).clamp(min_rows, max_rows).min(work.rows);
    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows) / 2;
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };
    hitboxes.panel_rect = Some(rect);

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    let title = if panel.first_launch_wizard {
        if panel.dirty {
            " Welcome to paneo · Quick Setup ● customized "
        } else {
            " Welcome to paneo · Quick Setup "
        }
    } else if panel.dirty {
        " Config · ~/.config/paneo/config.toml ● unsaved "
    } else {
        " Config · ~/.config/paneo/config.toml "
    };
    canvas.draw_box(
        rect,
        border_chars,
        theme.accent,
        theme.overlay_bg,
        Some(title),
        theme.accent,
        true,
    );

    let inner = rect.inner(1);
    if inner.rows < 4 || inner.cols < 16 {
        return;
    }

    // Optional welcoming banner at top when opened as the first-launch wizard.
    let header_rows: u16 = if panel.first_launch_wizard && inner.rows >= 8 {
        canvas.draw_text(
            inner.x + 1,
            inner.y,
            inner.cols.saturating_sub(2),
            "Pick your defaults (changes preview live behind this card).",
            theme.accent,
            theme.overlay_bg,
            cell_flags::BOLD,
        );
        let wizard_keys_hint =
            format!("{leader_label} opens Command Palette · Alt+Shift+, reopens Config");
        canvas.draw_text(
            inner.x + 1,
            inner.y + 1,
            inner.cols.saturating_sub(2),
            &wizard_keys_hint,
            theme.status_muted,
            theme.overlay_bg,
            0,
        );
        for dx in 0..inner.cols {
            canvas.set(
                inner.x + dx,
                inner.y + 2,
                Cell {
                    ch: '─',
                    fg: theme.border_inactive,
                    bg: theme.overlay_bg,
                    underline_color: None,
                    flags: 0,
                    hyperlink: 0,
                },
            );
        }
        3
    } else {
        0
    };

    // Build flat display rows with section headers.
    let mut rows: Vec<PanelRow> = Vec::with_capacity(ConfigField::ALL.len() + 3);
    let mut last_section: Option<ConfigSection> = None;
    let mut selected_display_row = 0usize;
    for (idx, &field) in ConfigField::ALL.iter().enumerate() {
        let sec = field.section();
        if last_section != Some(sec) {
            rows.push(PanelRow::Section(sec));
            last_section = Some(sec);
        }
        if idx == panel.selected {
            selected_display_row = rows.len();
        }
        rows.push(PanelRow::Field(idx, field));
    }

    // Reserve optional wizard header + bottom 2 rows inside panel: divider + footer/status.
    let list_y = inner.y + header_rows;
    let list_rows = inner.rows.saturating_sub(header_rows + 2) as usize;
    let scroll_start = if selected_display_row >= list_rows && list_rows > 0 {
        selected_display_row + 1 - list_rows
    } else {
        0
    };

    cursor_out.visible = false;

    for (vis_idx, entry) in rows
        .iter()
        .skip(scroll_start)
        .take(list_rows)
        .enumerate()
    {
        let ry = list_y + vis_idx as u16;
        match entry {
            PanelRow::Section(sec) => {
                canvas.draw_text(
                    inner.x + 1,
                    ry,
                    inner.cols.saturating_sub(2),
                    sec.title(),
                    theme.status_muted,
                    theme.overlay_bg,
                    cell_flags::BOLD,
                );
            }
            PanelRow::Field(field_idx, field) => {
                let is_sel = *field_idx == panel.selected;
                let (row_fg, row_bg, prefix_fg, label_flags) = if is_sel {
                    (
                        theme.overlay_select_fg,
                        theme.overlay_select_bg,
                        theme.overlay_select_accent,
                        cell_flags::BOLD,
                    )
                } else {
                    (theme.overlay_fg, theme.overlay_bg, theme.accent, 0)
                };

                canvas.fill_rect(
                    Rect {
                        x: inner.x,
                        y: ry,
                        cols: inner.cols,
                        rows: 1,
                    },
                    row_fg,
                    row_bg,
                );

                let prefix = if is_sel { "▸ " } else { "  " };
                let pw = canvas.draw_text(
                    inner.x,
                    ry,
                    inner.cols,
                    prefix,
                    prefix_fg,
                    row_bg,
                    label_flags,
                );

                // Format right-hand interactive value pill/control.
                let is_editing = is_sel && panel.editing_text.is_some();
                let formatted = panel.format_value(*field);
                let bool_is_on = field.is_bool() && formatted.starts_with('●');
                let max_val_cols = (inner.cols / 2) as usize;
                let value_text = if let Some(buf) = panel.editing_text.as_ref().filter(|_| is_sel) {
                    let vis_buf = tail_for_width(buf, max_val_cols.saturating_sub(2));
                    format!(" {vis_buf} ")
                } else if field.is_bool() || field.is_text() {
                    formatted
                } else if is_sel {
                    format!("‹ {formatted} ›")
                } else {
                    formatted
                };

                let (val_fg, val_bg, val_flags) = if is_editing {
                    (theme.accent_fg, theme.mode_leader, cell_flags::BOLD)
                } else if is_sel {
                    if field.is_bool() {
                        if bool_is_on {
                            (theme.overlay_select_ok, row_bg, cell_flags::BOLD)
                        } else {
                            (theme.overlay_select_muted, row_bg, 0)
                        }
                    } else {
                        (theme.overlay_select_accent, row_bg, cell_flags::BOLD)
                    }
                } else if field.is_bool() {
                    if bool_is_on {
                        (theme.mode_copy, row_bg, 0)
                    } else {
                        (theme.status_muted, row_bg, 0)
                    }
                } else {
                    (theme.overlay_fg, row_bg, 0)
                };

                let val_w = display_width(&value_text).min((inner.cols / 2) as usize) as u16;
                let label_budget = inner.cols.saturating_sub(pw + val_w + 3);
                canvas.draw_text(
                    inner.x + pw,
                    ry,
                    label_budget,
                    field.label(),
                    row_fg,
                    row_bg,
                    label_flags,
                );

                let vx = inner.x + inner.cols.saturating_sub(val_w + 1);
                let drawn_val_w = canvas.draw_text(
                    vx,
                    ry,
                    val_w,
                    &value_text,
                    val_fg,
                    val_bg,
                    val_flags,
                );

                if is_editing {
                    *cursor_out = CursorState {
                        x: (vx + drawn_val_w.saturating_sub(1)).min(inner.x + inner.cols - 1),
                        y: ry,
                        shape: CursorShape::Beam,
                        visible: true,
                    };
                }

                hitboxes.rows.push(ConfigRowHitbox {
                    field_index: *field_idx,
                    row: ry,
                    x_start: inner.x,
                    x_end: inner.x + inner.cols,
                });
            }
        }
    }

    // Bottom divider + footer hints (or inline status/error).
    let div_y = inner.y + inner.rows - 2;
    for dx in 0..inner.cols {
        canvas.set(
            inner.x + dx,
            div_y,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }

    let foot_y = inner.y + inner.rows - 1;
    if let Some((msg, is_err)) = &panel.status {
        let fg = if *is_err {
            theme.mode_locked
        } else {
            theme.mode_copy
        };
        canvas.draw_text(
            inner.x + 1,
            foot_y,
            inner.cols.saturating_sub(2),
            msg,
            fg,
            theme.overlay_bg,
            cell_flags::BOLD,
        );
    } else {
        let hint = if panel.editing_text.is_some() {
            "Enter apply · Esc cancel edit"
        } else if panel.first_launch_wizard {
            if panel.current_field().is_text() {
                "↑↓ move · Enter edit · s/Ctrl+S save & start · Esc finish"
            } else {
                "↑↓ move · ←→/Space change · s/Ctrl+S save & start · Esc finish"
            }
        } else if panel.current_field().is_text() {
            "↑↓ move · Enter edit text · s/Ctrl+S save · u undo · Esc close"
        } else {
            "↑↓ move · ←→/Space change · s/Ctrl+S save · u undo · Esc close"
        };
        canvas.draw_text(
            inner.x + 1,
            foot_y,
            inner.cols.saturating_sub(2),
            hint,
            theme.status_muted,
            theme.overlay_bg,
            0,
        );
    }
}

fn draw_update_prompt(
    canvas: &mut Canvas,
    work: Rect,
    prompt: &UpdatePromptState,
    theme: &ResolvedTheme,
    border_chars: BorderChars,
    cursor_out: &mut CursorState,
    hitboxes: &mut ModalListHitboxes,
) {
    if work.cols < 28 || work.rows < 8 {
        return;
    }

    let card_cols = (work.cols * 64 / 100).clamp(44, 66).min(work.cols);
    let inner_cols = card_cols.saturating_sub(2);

    // Keep the changelog short and digestible so the popup never dominates the terminal.
    let shown_notes = match &prompt.phase {
        UpdatePromptPhase::Confirm { .. } => {
            let cap = if work.rows >= 20 {
                4
            } else if work.rows >= 15 {
                3
            } else if work.rows >= 12 {
                2
            } else {
                0
            };
            prompt.info.notes.len().min(cap)
        }
        _ => 0,
    };
    let extra_notes = prompt.info.notes.len().saturating_sub(shown_notes);
    let show_more_line = shown_notes > 0 && extra_notes > 0 && work.rows >= 15;

    let desired_inner_rows: u16 = match &prompt.phase {
        UpdatePromptPhase::Confirm { .. } => {
            // Version row + optional changelog block + preserve hint + divider + buttons + footer
            let notes_block = if shown_notes > 0 {
                2 + shown_notes as u16 + u16::from(show_more_line) + 1
            } else {
                1
            };
            5 + notes_block
        }
        UpdatePromptPhase::Installing => 7,
        UpdatePromptPhase::Error { .. } => 8,
    };
    let card_rows = (desired_inner_rows + 2).min(work.rows).max(8.min(work.rows));

    let x = work.x + work.cols.saturating_sub(card_cols) / 2;
    let y = work.y + work.rows.saturating_sub(card_rows) / 2;
    let rect = Rect {
        x,
        y,
        cols: card_cols,
        rows: card_rows,
    };
    hitboxes.panel_rect = Some(rect);

    canvas.fill_rect(rect, theme.overlay_fg, theme.overlay_bg);
    let (title, border_fg) = match &prompt.phase {
        UpdatePromptPhase::Confirm { .. } => (" Update Available ", theme.accent),
        UpdatePromptPhase::Installing => (" Updating paneo ", theme.accent),
        UpdatePromptPhase::Error { .. } => (" Update Failed ", theme.mode_locked),
    };
    canvas.draw_box(
        rect,
        border_chars,
        border_fg,
        theme.overlay_bg,
        Some(title),
        border_fg,
        true,
    );

    let inner = rect.inner(1);
    if inner.rows < 5 || inner_cols < 16 {
        return;
    }

    cursor_out.visible = false;

    let pad_x = inner.x + 1;
    let content_w = inner.cols.saturating_sub(2);
    let mut row = inner.y;
    let div_y = inner.y + inner.rows - 3;
    let btn_y = inner.y + inner.rows - 2;
    let foot_y = inner.y + inner.rows - 1;

    match &prompt.phase {
        UpdatePromptPhase::Confirm { selected_button } => {
            let mut vx = pad_x;
            vx += canvas.draw_text(
                vx,
                row,
                content_w.saturating_sub(vx - pad_x),
                "paneo ",
                theme.status_muted,
                theme.overlay_bg,
                0,
            );
            vx += canvas.draw_text(
                vx,
                row,
                content_w.saturating_sub(vx - pad_x),
                &format!("v{}", prompt.info.current_version),
                theme.overlay_fg,
                theme.overlay_bg,
                cell_flags::BOLD,
            );
            vx += canvas.draw_text(
                vx,
                row,
                content_w.saturating_sub(vx - pad_x),
                "  →  ",
                theme.status_muted,
                theme.overlay_bg,
                0,
            );
            canvas.draw_text(
                vx,
                row,
                content_w.saturating_sub(vx - pad_x),
                &format!("v{}", prompt.info.latest_version),
                theme.mode_copy,
                theme.overlay_bg,
                cell_flags::BOLD,
            );
            row += 1;

            if shown_notes > 0 && row + 2 < div_y {
                row += 1; // blank spacer
                canvas.draw_text(
                    pad_x,
                    row,
                    content_w,
                    "Changelog",
                    theme.status_muted,
                    theme.overlay_bg,
                    cell_flags::BOLD,
                );
                row += 1;
                let max_item_chars = content_w.saturating_sub(2) as usize;
                for note in prompt.info.notes.iter().take(shown_notes) {
                    if row >= div_y.saturating_sub(1) {
                        break;
                    }
                    let line = format!("• {}", condense_changelog_item(note, max_item_chars));
                    canvas.draw_text(
                        pad_x,
                        row,
                        content_w,
                        &line,
                        theme.overlay_fg,
                        theme.overlay_bg,
                        0,
                    );
                    row += 1;
                }
                if show_more_line && row < div_y.saturating_sub(1) {
                    let noun = if extra_notes == 1 { "change" } else { "changes" };
                    let more = format!("  + {extra_notes} more {noun} on GitHub");
                    canvas.draw_text(
                        pad_x,
                        row,
                        content_w,
                        &more,
                        theme.status_muted,
                        theme.overlay_bg,
                        cell_flags::ITALIC,
                    );
                    row += 1;
                }
            }

            if row < div_y {
                let info_y = div_y.saturating_sub(1);
                canvas.draw_text(
                    pad_x,
                    info_y,
                    content_w,
                    "Running sessions and shells stay alive during update.",
                    theme.status_muted,
                    theme.overlay_bg,
                    0,
                );
            }

            draw_horizontal_divider(canvas, inner.x, div_y, inner.cols, theme);
            draw_modal_buttons(
                canvas,
                inner.x,
                btn_y,
                inner.cols,
                &["Update now", "Later", "Skip version"],
                *selected_button,
                theme,
                hitboxes,
            );
            canvas.draw_text(
                pad_x,
                foot_y,
                content_w,
                "←→ choose · Enter/y update · Esc later · s skip",
                theme.status_muted,
                theme.overlay_bg,
                0,
            );
        }
        UpdatePromptPhase::Installing => {
            canvas.draw_text(
                pad_x,
                row,
                content_w,
                &format!("Downloading & verifying v{}...", prompt.info.latest_version),
                theme.accent,
                theme.overlay_bg,
                cell_flags::BOLD,
            );
            row += 1;
            if row < div_y {
                canvas.draw_text(
                    pad_x,
                    row,
                    content_w,
                    "Running sessions and shells will be preserved automatically.",
                    theme.overlay_fg,
                    theme.overlay_bg,
                    0,
                );
                row += 1;
            }
            if row < div_y {
                canvas.draw_text(
                    pad_x,
                    row,
                    content_w,
                    "Press Esc to hide while the update finishes in the background.",
                    theme.status_muted,
                    theme.overlay_bg,
                    0,
                );
            }

            draw_horizontal_divider(canvas, inner.x, div_y, inner.cols, theme);
            draw_modal_buttons(
                canvas,
                inner.x,
                btn_y,
                inner.cols,
                &["Hide to background"],
                0,
                theme,
                hitboxes,
            );
            canvas.draw_text(
                pad_x,
                foot_y,
                content_w,
                "Esc hide · paneo will hot-reload automatically when ready",
                theme.status_muted,
                theme.overlay_bg,
                0,
            );
        }
        UpdatePromptPhase::Error {
            message,
            selected_button,
        } => {
            canvas.draw_text(
                pad_x,
                row,
                content_w,
                &format!("Could not install v{}:", prompt.info.latest_version),
                theme.mode_locked,
                theme.overlay_bg,
                cell_flags::BOLD,
            );
            row += 1;

            // Wrap error text across available lines by display width, respecting newlines.
            let max_w = content_w.max(1) as usize;
            'wrap_err: for raw_line in message.lines() {
                let mut remaining = raw_line;
                if remaining.is_empty() {
                    if row >= div_y {
                        break 'wrap_err;
                    }
                    row += 1;
                    continue;
                }
                while !remaining.is_empty() && row < div_y {
                    let take = take_prefix_bytes_for_width(remaining, max_w);
                    let chunk = &remaining[..take];
                    canvas.draw_text(
                        pad_x,
                        row,
                        content_w,
                        chunk,
                        theme.overlay_fg,
                        theme.overlay_bg,
                        0,
                    );
                    remaining = &remaining[take..];
                    row += 1;
                }
                if row >= div_y {
                    break 'wrap_err;
                }
            }

            draw_horizontal_divider(canvas, inner.x, div_y, inner.cols, theme);
            draw_modal_buttons(
                canvas,
                inner.x,
                btn_y,
                inner.cols,
                &["Retry", "Close"],
                *selected_button,
                theme,
                hitboxes,
            );
            canvas.draw_text(
                pad_x,
                foot_y,
                content_w,
                "←→ choose · Enter confirm · Esc close",
                theme.status_muted,
                theme.overlay_bg,
                0,
            );
        }
    }
}

fn draw_horizontal_divider(canvas: &mut Canvas, x: u16, y: u16, cols: u16, theme: &ResolvedTheme) {
    for dx in 0..cols {
        canvas.set(
            x + dx,
            y,
            Cell {
                ch: '─',
                fg: theme.border_inactive,
                bg: theme.overlay_bg,
                underline_color: None,
                flags: 0,
                hyperlink: 0,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_modal_buttons(
    canvas: &mut Canvas,
    x: u16,
    y: u16,
    cols: u16,
    labels: &[&str],
    selected: usize,
    theme: &ResolvedTheme,
    hitboxes: &mut ModalListHitboxes,
) {
    let mut bx = x + 1;
    let max_x = x + cols;
    for (idx, label) in labels.iter().enumerate() {
        let is_selected = idx == selected;
        let text = if is_selected {
            format!(" ▸ {label} ")
        } else {
            format!(" [ {label} ] ")
        };
        let (fg, bg, flags) = if is_selected {
            (theme.accent_fg, theme.accent, cell_flags::BOLD)
        } else {
            (theme.overlay_fg, theme.overlay_bg, 0)
        };
        let avail = max_x.saturating_sub(bx);
        if avail < 4 {
            break;
        }
        let start = bx;
        let drawn = canvas.draw_text(bx, y, avail, &text, fg, bg, flags);
        hitboxes.rows.push(ModalRowHitbox {
            item_index: idx,
            row: y,
            x_start: start,
            x_end: start + drawn,
        });
        bx += drawn + 2;
    }
}

fn condense_changelog_item(s: &str, max_cols: usize) -> String {
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols <= 3 {
        return truncate_str(s, max_cols);
    }
    // If a release bullet has a "Headline: long explanation" shape and only a tiny stub of the
    // explanation would fit, show the clean headline without a dangling fragment.
    if let Some((head, _rest)) = s.split_once(": ") {
        let head_w = display_width(head);
        if head_w >= 12 && head_w <= max_cols && max_cols.saturating_sub(head_w + 2) < 14 {
            return head.to_string();
        }
    }
    // Prefer truncating on a clean word boundary rather than slicing mid-word.
    let limit = max_cols - 1;
    let take_bytes = take_prefix_bytes_for_width(s, limit);
    let prefix = &s[..take_bytes];
    let trimmed = match prefix.rfind(' ') {
        Some(idx) if display_width(&prefix[..idx]) >= limit / 2 => &prefix[..idx],
        _ => prefix,
    };
    let clean = trimmed.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ':' | ';' | '-' | '(' | '/')
    });
    if clean.is_empty() {
        truncate_str(s, max_cols)
    } else {
        format!("{clean}…")
    }
}

fn take_prefix_bytes_for_width(s: &str, max_cols: usize) -> usize {
    let mut width = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + w > max_cols {
            if end == 0 {
                // Always advance at least one character to guarantee progress.
                return idx + ch.len_utf8();
            }
            break;
        }
        width += w;
        end = idx + ch.len_utf8();
    }
    end
}

fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

fn tail_for_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut width = 0usize;
    let mut rev_chars = Vec::new();
    for ch in s.chars().rev() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + w > budget {
            break;
        }
        width += w;
        rev_chars.push(ch);
    }
    rev_chars.reverse();
    let mut out = String::with_capacity(s.len().min(max_cols * 4));
    out.push('…');
    for ch in rev_chars {
        out.push(ch);
    }
    out
}

/// Truncate a status bar label only when it exceeds available width; for paths (or titles
/// containing paths), preserve the trailing directory segments so the current folder stays visible.
fn truncate_status_label(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    if s.contains('/') {
        return tail_for_width(s, max_cols);
    }
    truncate_str(s, max_cols)
}

fn truncate_str(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut width = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + w > budget {
            break;
        }
        width += w;
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_no_orphaned_wide_cells(cells: &[Cell], cols: u16, rows: u16) {
        let cols_u = cols as usize;
        for y in 0..(rows as usize) {
            for x in 0..cols_u {
                let c = cells[y * cols_u + x];
                if (c.flags & cell_flags::WIDE_CHAR) != 0 {
                    assert!(
                        x + 1 < cols_u,
                        "orphaned WIDE_CHAR {:?} at right edge ({x},{y})",
                        c.ch
                    );
                    assert_ne!(
                        cells[y * cols_u + x + 1].flags & cell_flags::WIDE_CHAR_SPACER,
                        0,
                        "WIDE_CHAR {:?} at ({x},{y}) missing trailing spacer",
                        c.ch
                    );
                }
                if (c.flags & cell_flags::WIDE_CHAR_SPACER) != 0 {
                    assert!(x > 0, "orphaned WIDE_CHAR_SPACER at col 0 row {y}");
                    assert_ne!(
                        cells[y * cols_u + x - 1].flags & cell_flags::WIDE_CHAR,
                        0,
                        "WIDE_CHAR_SPACER at ({x},{y}) missing leading WIDE_CHAR"
                    );
                }
            }
        }
    }

    #[test]
    fn blit_pane_cells_clips_right_edge_wide_chars_and_status_bar_handles_cjk() {
        let config = Config::default();
        // Build a 6-col snapshot whose wide glyph sits at cols 4..6, plus an orphaned spacer at col 0.
        let mut snap_cells = vec![Cell::default(); 6 * 2];
        snap_cells[0] = Cell {
            ch: ' ',
            flags: cell_flags::WIDE_CHAR_SPACER,
            ..Cell::default()
        };
        snap_cells[4] = Cell {
            ch: '中',
            flags: cell_flags::WIDE_CHAR,
            ..Cell::default()
        };
        snap_cells[5] = Cell {
            ch: ' ',
            flags: cell_flags::WIDE_CHAR_SPACER,
            ..Cell::default()
        };

        let pane = PaneRenderInput {
            id: 1,
            // Target pane is narrower (5 cols), so col 4 ('中') loses its spacer at col 5!
            rect: Rect {
                x: 0,
                y: 1,
                cols: 5,
                rows: 2,
            },
            is_active: true,
            is_floating: false,
            is_zoomed: false,
            has_bell: false,
            exited: false,
            label: "中文路径/项目".into(),
            snapshot: TerminalSnapshot {
                cols: 6,
                rows: 2,
                cells: snap_cells,
                hyperlinks: Vec::new(),
                cursor: CursorState::default(),
                scroll_offset: 0,
                history_lines: 0,
            },
            copy_state: None,
            mouse_selection: None,
            hovered_link_spans: None,
        };

        let tabs = vec![TabBarItem {
            index: 0,
            name: "开发🔥".into(),
            active: true,
            has_bell: false,
            pane_count: 1,
        }];

        let frame = compose_frame(ComposeContext {
            screen_size: Size { cols: 24, rows: 4 },
            config: &config,
            session_name: "工作🚀",
            tabs: &tabs,
            tiled_panes: vec![pane],
            dividers: Vec::new(),
            floating_pane: None,
            dragging_float: false,
            pane_drop_preview: None,
            mode: &ClientMode::Normal,
            previewing_session: false,
            toast: Some("已复制 🎉 很长的提示信息"),
            hovered_url: None,
            active_title: None,
            active_pane_label: Some("~/中文/目录".into()),
            mouse_tracking: true,
            is_recording: false,
        });

        assert_no_orphaned_wide_cells(&frame.cells, frame.cols, frame.rows);
        // Col 4 on pane row 0 (screen row 1) must have been blanked instead of leaving '中'.
        assert_eq!(frame.cells[24 + 4].ch, ' ');
        assert_eq!(frame.cells[24 + 4].flags & cell_flags::WIDE_CHAR, 0);
        // Col 0 on pane row 0 must have had its orphaned spacer blanked.
        assert_eq!(frame.cells[24].flags & cell_flags::WIDE_CHAR_SPACER, 0);
    }

    #[test]
    fn truncation_and_changelog_condense_respect_display_width_and_zero_budget() {
        assert_eq!(truncate_str("hello", 0), "");
        assert_eq!(tail_for_width("hello", 0), "");
        assert_eq!(truncate_status_label("/a/b", 0), "");
        assert_eq!(truncate_str("hello", 1), "…");

        let cjk = "修复中文渲染问题: 非常长的说明文字在这里继续";
        let condensed = condense_changelog_item(cjk, 18);
        assert!(
            display_width(&condensed) <= 18,
            "condensed width {} exceeded 18: {condensed:?}",
            display_width(&condensed)
        );
    }

    #[test]
    fn copy_mode_search_prompt_tail_scrolls_long_queries_in_frameless_and_boxed_panes() {
        let long_query = "abcdefghijklmnopqrstuvwxyz_end";
        let cm = CopyModeState {
            cursor_col: 0,
            cursor_row: 0,
            anchor: None,
            search_input: Some(long_query.to_string()),
            last_search: None,
        };
        let row_text = |frame: &ComposedFrame, y: u16| -> String {
            let start = (y as usize) * (frame.cols as usize);
            frame.cells[start..start + (frame.cols as usize)]
                .iter()
                .map(|c| c.ch)
                .collect()
        };

        for pane_frames in [PaneFrames::Dividers, PaneFrames::Boxes] {
            let mut config = Config::default();
            config.general.pane_frames = pane_frames;
            config.general.status_bar = StatusBarPosition::Hidden;
            let pane = PaneRenderInput {
                id: 1,
                rect: Rect {
                    x: 0,
                    y: 0,
                    cols: 16,
                    rows: 4,
                },
                is_active: true,
                is_floating: false,
                is_zoomed: false,
                has_bell: false,
                exited: false,
                label: "sh".into(),
                snapshot: TerminalSnapshot {
                    cols: 16,
                    rows: 4,
                    cells: vec![Cell::default(); 16 * 4],
                    hyperlinks: Vec::new(),
                    cursor: CursorState::default(),
                    scroll_offset: 0,
                    history_lines: 0,
                },
                copy_state: Some(&cm),
                mouse_selection: None,
                hovered_link_spans: None,
            };
            let frame = compose_frame(ComposeContext {
                screen_size: Size { cols: 16, rows: 4 },
                config: &config,
                session_name: "main",
                tabs: &[],
                tiled_panes: vec![pane],
                dividers: Vec::new(),
                floating_pane: None,
                dragging_float: false,
                pane_drop_preview: None,
                mode: &ClientMode::CopyMode(cm.clone()),
                previewing_session: false,
                toast: None,
                hovered_url: None,
                active_title: None,
                active_pane_label: None,
                mouse_tracking: true,
                is_recording: false,
            });
            let bottom = row_text(&frame, 3);
            assert!(
                bottom.contains("/…") && bottom.contains("_end"),
                "pane_frames={pane_frames:?} should tail-scroll search prompt, got {bottom:?}"
            );
            assert_no_orphaned_wide_cells(&frame.cells, frame.cols, frame.rows);
        }
    }
}
