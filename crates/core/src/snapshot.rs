use paneo_protocol::{CursorState, PaneId, SessionId, Size, TabId};
use serde::{Deserialize, Serialize};

use crate::layout::LayoutNode;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub id: PaneId,
    pub size: Size,
    pub title: Option<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub cwd_pinned: bool,
    #[serde(default)]
    pub pinned_proc_cwd: Option<String>,
    pub has_bell: bool,
    pub exited: bool,
    /// Base64-encoded ANSI replay stream restoring scrollback, screen cells, and cursor.
    pub ansi_replay_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSnapshot {
    pub id: TabId,
    pub name: String,
    pub layout: LayoutNode,
    pub active_pane: PaneId,
    pub zoomed_pane: Option<PaneId>,
    pub floating_pane: Option<PaneId>,
    pub floating_visible: bool,
    #[serde(default)]
    pub float_offset: (i16, i16),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: SessionId,
    pub name: String,
    pub tabs: Vec<TabSnapshot>,
    pub active_tab: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneoSnapshot {
    pub next_session_id: SessionId,
    pub next_tab_id: TabId,
    pub next_pane_id: PaneId,
    pub next_client_id: u64,
    pub session_order: Vec<SessionId>,
    pub sessions: Vec<SessionSnapshot>,
    pub panes: Vec<PaneSnapshot>,
    #[serde(default)]
    pub last_focused_session: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaneModesDiagnostic {
    pub alt_screen: bool,
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub mouse_mode: bool,
    pub mouse_report_click: bool,
    pub mouse_sgr: bool,
    pub mouse_drag: bool,
    pub mouse_motion: bool,
    pub line_wrap: bool,
    pub show_cursor: bool,
    pub focus_in_out: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneDiagnostic {
    pub id: PaneId,
    pub vt_size: Size,
    #[serde(default)]
    pub pty_winsize: Option<Size>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub cwd_pinned: bool,
    pub has_bell: bool,
    pub exited: bool,
    pub history_lines: usize,
    pub display_offset: usize,
    pub cursor: CursorState,
    pub modes: PaneModesDiagnostic,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub screen_lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabDiagnostic {
    pub id: TabId,
    pub name: String,
    pub active_pane: PaneId,
    pub zoomed_pane: Option<PaneId>,
    pub floating_pane: Option<PaneId>,
    pub floating_visible: bool,
    pub float_offset: (i16, i16),
    pub layout: LayoutNode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientDiagnostic {
    pub id: u64,
    pub size: Size,
    pub active_tab: usize,
    pub focused: bool,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDiagnostic {
    pub session_id: SessionId,
    pub session_name: String,
    pub active_tab: usize,
    pub tabs: Vec<TabDiagnostic>,
    pub panes: Vec<PaneDiagnostic>,
    pub clients: Vec<ClientDiagnostic>,
}
