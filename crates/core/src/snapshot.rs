use paneo_protocol::{PaneId, SessionId, Size, TabId};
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
