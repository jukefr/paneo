use serde::{Deserialize, Serialize};

pub type SessionId = u64;
pub type TabId = u64;
pub type PaneId = u64;
pub type ClientId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

impl Rect {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.x
            && col < self.x.saturating_add(self.cols)
            && row >= self.y
            && row < self.y.saturating_add(self.rows)
    }

    pub fn inner(&self, pad: u16) -> Rect {
        let double = pad.saturating_mul(2);
        Rect {
            x: self.x.saturating_add(pad),
            y: self.y.saturating_add(pad),
            cols: self.cols.saturating_sub(double),
            rows: self.rows.saturating_sub(double),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Down,
    Up,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// Side-by-side panes (split along a vertical divider).
    Vertical,
    /// Top-and-bottom panes (split along a horizontal divider).
    Horizontal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

pub mod cell_flags {
    pub const BOLD: u16 = 1 << 0;
    pub const DIM: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const UNDERLINE: u16 = 1 << 3;
    pub const DOUBLE_UNDERLINE: u16 = 1 << 4;
    pub const UNDERCURL: u16 = 1 << 5;
    pub const BLINK: u16 = 1 << 6;
    pub const INVERSE: u16 = 1 << 7;
    pub const HIDDEN: u16 = 1 << 8;
    pub const STRIKETHROUGH: u16 = 1 << 9;
    pub const WIDE_CHAR: u16 = 1 << 10;
    pub const WIDE_CHAR_SPACER: u16 = 1 << 11;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Option<Color>,
    pub flags: u16,
    /// 1-based index into `RenderFrame::hyperlinks` (0 = no hyperlink).
    #[serde(default)]
    pub hyperlink: u16,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Color::Default,
            bg: Color::Default,
            underline_color: None,
            flags: 0,
            hyperlink: 0,
        }
    }
}

impl Cell {
    pub fn blank(fg: Color, bg: Color) -> Self {
        Self {
            ch: ' ',
            fg,
            bg,
            underline_color: None,
            flags: 0,
            hyperlink: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CursorState {
    pub x: u16,
    pub y: u16,
    pub shape: CursorShape,
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRow {
    pub y: u16,
    pub cells: Vec<Cell>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderFrame {
    pub cols: u16,
    pub rows: u16,
    pub full: bool,
    pub dirty_rows: Vec<DirtyRow>,
    pub cursor: CursorState,
    pub title: Option<String>,
    pub mouse_tracking: bool,
    /// Deduplicated OSC 8 hyperlink URIs referenced by 1-based `Cell::hyperlink` indices.
    #[serde(default)]
    pub hyperlinks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PassthroughEvent {
    Osc52Clipboard {
        selection: String,
        data_base64: String,
    },
    Bell,
    Title(String),
    Cwd(String),
    OpenUrl(String),
    Raw(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl KeyModifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
    };

    pub fn is_empty(&self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.super_key
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Esc,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseEventKind {
    Down(MouseButton),
    Up(MouseButton),
    Drag(MouseButton),
    Moved,
    ScrollUp,
    ScrollDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseEvent {
    pub kind: MouseEventKind,
    pub col: u16,
    pub row: u16,
    pub modifiers: KeyModifiers,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "args", rename_all = "snake_case")]
pub enum Action {
    SplitRight,
    SplitDown,
    ClosePane,
    FocusDirection(Direction),
    FocusNextPane,
    FocusPrevPane,
    ResizePane { direction: Direction, delta: i16 },
    ToggleZoom,
    ToggleFloat,
    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    SelectTab(usize),
    RenameTab(String),
    RenameTabPrompt,
    NewSession(Option<String>),
    SwitchSession(String),
    RenameSession,
    SetCwdPrompt,
    Detach,
    ToggleCommandPalette,
    ToggleSessionSwitcher,
    ToggleConfigPanel,
    EnterCopyMode,
    TogglePassthroughLock,
    YankLastCommandOutput,
    ReloadConfig,
    ReloadServer,
    CheckForUpdates,
    ToggleRecord,
    QuitServer,
    SendKeys(String),
    Noop,
}

impl Action {
    pub fn display_name(&self) -> &'static str {
        match self {
            Action::SplitRight => "Split pane right",
            Action::SplitDown => "Split pane down",
            Action::ClosePane => "Close active pane",
            Action::FocusDirection(Direction::Left) => "Focus pane left",
            Action::FocusDirection(Direction::Down) => "Focus pane down",
            Action::FocusDirection(Direction::Up) => "Focus pane up",
            Action::FocusDirection(Direction::Right) => "Focus pane right",
            Action::FocusNextPane => "Focus next pane",
            Action::FocusPrevPane => "Focus previous pane",
            Action::ResizePane {
                direction: Direction::Left,
                ..
            } => "Resize pane left",
            Action::ResizePane {
                direction: Direction::Down,
                ..
            } => "Resize pane down",
            Action::ResizePane {
                direction: Direction::Up,
                ..
            } => "Resize pane up",
            Action::ResizePane {
                direction: Direction::Right,
                ..
            } => "Resize pane right",
            Action::ToggleZoom => "Toggle pane zoom",
            Action::ToggleFloat => "Toggle floating scratchpad pane",
            Action::NewTab => "Create new tab",
            Action::CloseTab => "Close current tab",
            Action::NextTab => "Switch to next tab",
            Action::PrevTab => "Switch to previous tab",
            Action::SelectTab(_) => "Select tab by number",
            Action::RenameTab(_) | Action::RenameTabPrompt => "Rename active tab",
            Action::NewSession(_) => "Create new session",
            Action::SwitchSession(_) => "Switch session",
            Action::RenameSession => "Rename current session",
            Action::SetCwdPrompt => "Set working directory (CWD)",
            Action::Detach => "Detach from session",
            Action::ToggleCommandPalette => "Open command palette",
            Action::ToggleSessionSwitcher => "Open session switcher",
            Action::ToggleConfigPanel => "Open config panel",
            Action::EnterCopyMode => "Enter copy / scrollback mode",
            Action::TogglePassthroughLock => "Toggle passthrough lock mode",
            Action::YankLastCommandOutput => "Yank last command output (OSC 133)",
            Action::ReloadConfig => "Reload configuration",
            Action::ReloadServer => "Hot-reload paneo server (keep sessions)",
            Action::CheckForUpdates => "Check for updates (GitHub)",
            Action::ToggleRecord => "Record session (bug report)",
            Action::QuitServer => "Stop paneo server",
            Action::SendKeys(_) => "Send keys to active pane",
            Action::Noop => "No-op",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub name: String,
    pub tab_count: usize,
    pub pane_count: usize,
    pub attached_clients: usize,
    pub active_tab_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMessage {
    Attach {
        session: Option<String>,
        create_if_missing: bool,
        size: Size,
        cwd: Option<String>,
    },
    Resize(Size),
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    FocusChanged(bool),
    Action(Action),
    Detach,
    Ping,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMessage {
    Attached {
        client_id: ClientId,
        session_id: SessionId,
        session_name: String,
    },
    Render(RenderFrame),
    Passthrough(PassthroughEvent),
    Detached {
        reason: String,
    },
    ServerReloading {
        binary_path: String,
        session_name: String,
    },
    Toast {
        message: String,
    },
    Error {
        message: String,
    },
    Pong,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub id: Option<serde_json::Value>,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub id: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
}

impl JsonRpcResponse {
    pub fn ok(id: Option<serde_json::Value>, result: serde_json::Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<serde_json::Value>, code: i32, message: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}
