pub mod compositor;
pub mod layout;
pub mod overlay;
pub mod snapshot;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use paneo_config::{Config, ConfigFile, PaneFrames};
use paneo_protocol::{
    Action, Cell, ClientId, CursorState, Direction, DirtyRow, KeyCode, KeyEvent, MouseButton,
    MouseEvent, MouseEventKind, PaneId, PassthroughEvent, Rect, RenderFrame, SessionId,
    SessionSummary, Size, SplitAxis, TabId,
};
use paneo_vt::{
    AlacrittyBackend, GridCharSpan, TerminalBackend, VtEvent, encode_key_to_pty,
    encode_mouse_to_pty, encode_paste_to_pty,
};

use crate::compositor::{
    ComposeContext, ConfigPanelHitboxes, DropZone, ModalListHitboxes, PaneDropPreview,
    PaneRenderInput, TabBarItem, TabHitbox, compose_frame, workspace_rect,
};
use crate::layout::{DividerHit, LayoutNode, centered_float_rect, positioned_float_rect};
use crate::overlay::{
    ClientMode, ConfigPanelState, CopyModeState, PaletteState, RenameSessionState, RenameTabState,
    SetCwdState, SwitcherState, UpdatePromptPhase, UpdatePromptState,
};
pub use crate::overlay::{CwdSuggestion, CwdSuggestionKind, UpdateInfo};
use crate::snapshot::{
    ClientDiagnostic, PaneDiagnostic, PaneModesDiagnostic, PaneSnapshot, PaneoSnapshot,
    SessionDiagnostic, SessionSnapshot, TabDiagnostic, TabSnapshot,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptTarget {
    /// Create a brand-new session containing only the adopted process pane.
    NewSession { name: Option<String> },
    /// Replace an existing pane in place (used when `paneo grab` runs in a fresh single-pane tab).
    ReplacePane { pane_id: PaneId },
    /// Split the active pane in an existing session (creating the session if missing).
    SplitSession { session: String, axis: SplitAxis },
    /// Open a new tab in an existing session (creating the session if missing).
    NewTabInSession {
        session: String,
        tab_name: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEffect {
    SpawnPane {
        pane_id: PaneId,
        size: Size,
        cwd: Option<String>,
    },
    KillPane {
        pane_id: PaneId,
    },
    ResizePty {
        pane_id: PaneId,
        size: Size,
    },
    WritePty {
        pane_id: PaneId,
        bytes: Vec<u8>,
    },
    Passthrough {
        client_id: ClientId,
        event: PassthroughEvent,
    },
    DetachClient {
        client_id: ClientId,
        reason: String,
    },
    ReloadConfig,
    SaveConfig(Box<ConfigFile>),
    ReloadServer {
        binary_path: Option<String>,
    },
    CheckForUpdates {
        client_id: Option<ClientId>,
        manual: bool,
    },
    InstallUpdate {
        info: Box<UpdateInfo>,
    },
    SkipUpdateVersion {
        tag: String,
    },
    SetPaneCwd {
        client_id: ClientId,
        pane_id: PaneId,
        path: String,
    },
    QueryCwdSuggestions {
        client_id: ClientId,
        pane_id: PaneId,
        input: String,
    },
    ToggleRecord {
        client_id: Option<ClientId>,
        session_id: SessionId,
    },
    ShutdownServer,
}

pub struct Pane {
    pub id: PaneId,
    pub backend: Box<dyn TerminalBackend>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    /// True when the user manually pinned this pane's CWD (e.g. via palette or `paneo cwd`).
    pub cwd_pinned: bool,
    /// Process `/proc` / OSC 7 CWD observed when the manual pin was applied; unchanged polls are
    /// ignored until the process actually moves to a different directory.
    pub pinned_proc_cwd: Option<String>,
    pub has_bell: bool,
    pub exited: bool,
}

impl Pane {
    pub fn display_label(&self) -> String {
        if let Some(t) = &self.title
            && !t.trim().is_empty()
        {
            return t.clone();
        }
        if let Some(cwd) = &self.cwd {
            return shorten_path(cwd);
        }
        format!("pane {}", self.id)
    }

    fn update_tracked_cwd(&mut self, cwd: String) -> bool {
        if self.cwd_pinned {
            match self.pinned_proc_cwd.as_deref() {
                Some(baseline) if baseline == cwd.as_str() => return false,
                None => {
                    self.pinned_proc_cwd = Some(cwd);
                    return false;
                }
                Some(_) => {
                    self.cwd_pinned = false;
                    self.pinned_proc_cwd = None;
                }
            }
        }
        if self.cwd.as_deref() != Some(cwd.as_str()) {
            self.cwd = Some(cwd);
            true
        } else {
            false
        }
    }
}

pub struct Tab {
    pub id: TabId,
    pub name: String,
    pub layout: LayoutNode,
    pub active_pane: PaneId,
    pub zoomed_pane: Option<PaneId>,
    pub floating_pane: Option<PaneId>,
    pub floating_visible: bool,
    pub float_offset: (i16, i16),
}

impl Tab {
    pub fn focused_pane(&self) -> PaneId {
        if self.floating_visible
            && let Some(fp) = self.floating_pane
        {
            return fp;
        }
        self.active_pane
    }

    pub fn all_pane_ids(&self) -> Vec<PaneId> {
        let mut ids = self.layout.pane_ids();
        if let Some(fp) = self.floating_pane {
            ids.push(fp);
        }
        ids
    }
}

pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HoveredLink {
    pane_id: PaneId,
    url: String,
    spans: Vec<(u16, u16, u16)>,
}

#[derive(Debug, Clone)]
enum DragState {
    ResizeDivider {
        path: Vec<bool>,
        axis: SplitAxis,
        container: Rect,
    },
    MoveFloat {
        grab_col: u16,
        grab_row: u16,
        start_offset: (i16, i16),
        moved: bool,
        pending_link: Option<String>,
    },
    MovePane {
        source_pane: PaneId,
        start_col: u16,
        start_row: u16,
        cursor_col: u16,
        cursor_row: u16,
        moved: bool,
        pending_link: Option<String>,
    },
    ClickLink {
        start_col: u16,
        start_row: u16,
        url: String,
    },
}

#[derive(Debug, Clone)]
pub struct MouseSelection {
    pub pane_id: PaneId,
    pub inner_rect: Rect,
    pub start: (usize, u16),
    pub end: (usize, u16),
    pub active_drag: bool,
    pub multi_click: bool,
}

#[derive(Debug, Clone)]
struct ClickTracker {
    at: Instant,
    pane_id: PaneId,
    abs_line: usize,
    col: u16,
    count: u8,
}

pub struct ClientView {
    pub id: ClientId,
    pub session_id: SessionId,
    /// Stack of previously visited sessions so switching to another session and exiting it
    /// (`Ctrl+D`) returns cleanly to the previous live session instead of closing the window.
    session_history: Vec<SessionId>,
    pub active_tab: usize,
    pub size: Size,
    pub mode: ClientMode,
    pub toast: Option<String>,
    prev_size: Size,
    prev_cells: Vec<Cell>,
    prev_hyperlinks: Vec<String>,
    last_sent_cursor: Option<CursorState>,
    last_sent_title: Option<String>,
    last_sent_mouse_tracking: Option<bool>,
    tab_hitboxes: Vec<TabHitbox>,
    session_hitbox: Option<Rect>,
    config_hitboxes: ConfigPanelHitboxes,
    modal_hitboxes: ModalListHitboxes,
    drag: Option<DragState>,
    hovered_link: Option<HoveredLink>,
    selection: Option<MouseSelection>,
    last_click: Option<ClickTracker>,
    last_tab_click: Option<(usize, Instant)>,
    last_session_click: Option<Instant>,
    /// Original outer-shell working directory the client process was launched from.
    launch_cwd: Option<String>,
    /// Last active-pane CWD pushed to this client via `PassthroughEvent::Cwd`.
    last_reported_cwd: Option<String>,
    /// Whether this client's outer terminal window currently has WM focus.
    focused: bool,
    /// Timestamp when this client last received `FocusLost`.
    last_focus_lost: Option<Instant>,
}

pub struct PaneoState {
    pub config: Config,
    next_session_id: SessionId,
    next_tab_id: TabId,
    next_pane_id: PaneId,
    next_client_id: ClientId,
    pub sessions: HashMap<SessionId, Session>,
    pub session_order: Vec<SessionId>,
    pub panes: HashMap<PaneId, Pane>,
    pub clients: HashMap<ClientId, ClientView>,
    last_active_client: Option<ClientId>,
    restore_focused_session: Option<SessionId>,
    restore_until: Option<Instant>,
    available_update: Option<UpdateInfo>,
    prompted_update_tag: Option<String>,
    update_installing: bool,
    recording_session: Option<SessionId>,
    dirty: bool,
}

impl PaneoState {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            next_session_id: 1,
            next_tab_id: 1,
            next_pane_id: 1,
            next_client_id: 1,
            sessions: HashMap::new(),
            session_order: Vec::new(),
            panes: HashMap::new(),
            clients: HashMap::new(),
            last_active_client: None,
            restore_focused_session: None,
            restore_until: None,
            available_update: None,
            prompted_update_tag: None,
            update_installing: false,
            recording_session: None,
            dirty: true,
        }
    }

    pub fn client_session_name(&self, client_id: ClientId) -> Option<String> {
        let sid = self.clients.get(&client_id)?.session_id;
        self.sessions.get(&sid).map(|s| s.name.clone())
    }

    pub fn client_session_id(&self, client_id: ClientId) -> Option<SessionId> {
        self.clients.get(&client_id).map(|c| c.session_id)
    }

    pub fn set_recording_session(&mut self, session_id: Option<SessionId>) {
        if self.recording_session != session_id {
            self.recording_session = session_id;
            self.dirty = true;
        }
    }

    pub fn recording_session(&self) -> Option<SessionId> {
        self.recording_session
    }

    pub fn export_snapshot(&self) -> PaneoSnapshot {
        let sessions = self
            .session_order
            .iter()
            .filter_map(|sid| self.sessions.get(sid))
            .map(|s| SessionSnapshot {
                id: s.id,
                name: s.name.clone(),
                active_tab: s.active_tab,
                tabs: s
                    .tabs
                    .iter()
                    .map(|t| TabSnapshot {
                        id: t.id,
                        name: t.name.clone(),
                        layout: t.layout.clone(),
                        active_pane: t.active_pane,
                        zoomed_pane: t.zoomed_pane,
                        floating_pane: t.floating_pane,
                        floating_visible: t.floating_visible,
                        float_offset: t.float_offset,
                    })
                    .collect(),
            })
            .collect();

        let panes = self
            .panes
            .values()
            .map(|p| PaneSnapshot {
                id: p.id,
                size: p.backend.size(),
                title: p.title.clone(),
                cwd: p.cwd.clone(),
                cwd_pinned: p.cwd_pinned,
                pinned_proc_cwd: p.pinned_proc_cwd.clone(),
                has_bell: p.has_bell,
                exited: p.exited,
                ansi_replay_b64: base64_encode(&p.backend.export_ansi_replay()),
            })
            .collect();

        let last_focused_session = self
            .clients
            .values()
            .find(|c| c.focused)
            .or_else(|| {
                self.last_active_client
                    .and_then(|cid| self.clients.get(&cid))
            })
            .map(|c| c.session_id);

        PaneoSnapshot {
            next_session_id: self.next_session_id,
            next_tab_id: self.next_tab_id,
            next_pane_id: self.next_pane_id,
            next_client_id: self.next_client_id,
            session_order: self.session_order.clone(),
            sessions,
            panes,
            last_focused_session,
        }
    }

    pub fn from_snapshot(config: Config, snap: PaneoSnapshot) -> Self {
        let mut sessions = HashMap::new();
        for s in snap.sessions {
            let tabs: Vec<Tab> = s
                .tabs
                .into_iter()
                .map(|t| Tab {
                    id: t.id,
                    name: t.name,
                    layout: t.layout,
                    active_pane: t.active_pane,
                    zoomed_pane: t.zoomed_pane,
                    floating_pane: t.floating_pane,
                    floating_visible: t.floating_visible,
                    float_offset: t.float_offset,
                })
                .collect();
            if tabs.is_empty() {
                continue;
            }
            let active_tab = s.active_tab.min(tabs.len() - 1);
            sessions.insert(
                s.id,
                Session {
                    id: s.id,
                    name: s.name,
                    tabs,
                    active_tab,
                },
            );
        }
        let mut seen_sessions = HashSet::new();
        let mut session_order: Vec<SessionId> = snap
            .session_order
            .into_iter()
            .filter(|id| sessions.contains_key(id) && seen_sessions.insert(*id))
            .collect();
        let mut missing_sids: Vec<SessionId> = sessions
            .keys()
            .copied()
            .filter(|id| !seen_sessions.contains(id))
            .collect();
        missing_sids.sort_unstable();
        session_order.extend(missing_sids);

        let mut panes = HashMap::new();
        for p in snap.panes {
            let mut backend = Box::new(AlacrittyBackend::new(
                p.size,
                config.general.scrollback_lines,
            ));
            if let Some(bytes) = base64_decode(&p.ansi_replay_b64) {
                let _ = backend.feed(&bytes);
            }
            panes.insert(
                p.id,
                Pane {
                    id: p.id,
                    backend,
                    title: p.title,
                    cwd: p.cwd,
                    cwd_pinned: p.cwd_pinned,
                    pinned_proc_cwd: p.pinned_proc_cwd,
                    has_bell: p.has_bell,
                    exited: p.exited,
                },
            );
        }

        let max_session_id = sessions.keys().copied().max().unwrap_or(0);
        let max_tab_id = sessions
            .values()
            .flat_map(|s| s.tabs.iter().map(|t| t.id))
            .max()
            .unwrap_or(0);
        let max_pane_id = panes
            .keys()
            .copied()
            .chain(sessions.values().flat_map(|s| {
                s.tabs.iter().flat_map(|t| {
                    t.layout
                        .pane_ids()
                        .into_iter()
                        .chain(t.floating_pane)
                        .chain(t.zoomed_pane)
                        .chain(std::iter::once(t.active_pane))
                })
            }))
            .max()
            .unwrap_or(0);

        let next_session_id = snap
            .next_session_id
            .max(max_session_id.saturating_add(1))
            .max(1);
        let next_tab_id = snap.next_tab_id.max(max_tab_id.saturating_add(1)).max(1);
        let next_pane_id = snap.next_pane_id.max(max_pane_id.saturating_add(1)).max(1);
        let next_client_id = snap.next_client_id.max(1);

        Self {
            config,
            next_session_id,
            next_tab_id,
            next_pane_id,
            next_client_id,
            sessions,
            session_order,
            panes,
            clients: HashMap::new(),
            last_active_client: None,
            restore_focused_session: snap.last_focused_session,
            restore_until: Some(Instant::now() + Duration::from_millis(1500)),
            available_update: None,
            prompted_update_tag: None,
            update_installing: false,
            recording_session: None,
            dirty: true,
        }
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.dirty, false)
    }

    pub fn update_config(&mut self, config: Config) -> Vec<CoreEffect> {
        self.config = config;
        for client in self.clients.values_mut() {
            client.prev_cells.clear();
        }
        let targets: Vec<(SessionId, usize, Size)> = self
            .clients
            .values()
            .map(|c| (c.session_id, c.active_tab, c.size))
            .collect();
        let mut effects = Vec::new();
        for (sid, tab_idx, size) in targets {
            effects.extend(self.sync_layout_sizes(sid, tab_idx, size));
        }
        self.dirty = true;
        effects
    }

    fn tiled_gap(&self) -> u16 {
        match self.config.general.pane_frames {
            PaneFrames::Dividers => 1,
            PaneFrames::Boxes | PaneFrames::None => 0,
        }
    }

    fn tiled_inner_rect(&self, outer: Rect) -> Rect {
        match self.config.general.pane_frames {
            PaneFrames::Boxes => outer.inner(1),
            PaneFrames::Dividers | PaneFrames::None => outer,
        }
    }

    fn tiled_inner_size(&self, outer: Rect) -> Size {
        let inner = self.tiled_inner_rect(outer);
        Size {
            cols: inner.cols.max(2),
            rows: inner.rows.max(1),
        }
    }

    pub fn list_sessions(&self) -> Vec<SessionSummary> {
        self.session_order
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .map(|s| {
                let pane_count: usize = s.tabs.iter().map(|t| t.all_pane_ids().len()).sum();
                let attached_clients = self
                    .clients
                    .values()
                    .filter(|c| c.session_id == s.id)
                    .count();
                let active_tab_name = s
                    .tabs
                    .get(s.active_tab)
                    .map(|t| t.name.clone())
                    .unwrap_or_default();
                SessionSummary {
                    id: s.id,
                    name: s.name.clone(),
                    tab_count: s.tabs.len(),
                    pane_count,
                    attached_clients,
                    active_tab_name,
                }
            })
            .collect()
    }

    pub fn find_session_by_name(&self, name: &str) -> Option<SessionId> {
        self.sessions
            .values()
            .find(|s| s.name == name)
            .map(|s| s.id)
    }

    pub fn session_id_for_pane(&self, pane_id: PaneId) -> Option<SessionId> {
        self.sessions.values().find_map(|s| {
            let has_pane = s.tabs.iter().any(|t| t.all_pane_ids().contains(&pane_id));
            has_pane.then_some(s.id)
        })
    }

    pub fn session_name_for_pane(&self, pane_id: PaneId) -> Option<String> {
        self.sessions.values().find_map(|s| {
            let has_pane = s
                .tabs
                .iter()
                .any(|t| t.all_pane_ids().contains(&pane_id));
            has_pane.then(|| s.name.clone())
        })
    }

    /// Returns true if `pane_id` is the sole tiled pane in its tab (e.g. a fresh empty session).
    pub fn is_sole_tiled_pane(&self, pane_id: PaneId) -> bool {
        self.sessions.values().any(|s| {
            s.tabs
                .iter()
                .any(|t| t.layout.pane_count() == 1 && t.layout.contains(pane_id))
        })
    }

    pub fn update_adopted_pane_meta(
        &mut self,
        pane_id: PaneId,
        title: Option<String>,
        cwd: Option<String>,
    ) {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
                pane.title = Some(t);
            }
            if let Some(c) = cwd.filter(|s| !s.trim().is_empty()) {
                pane.cwd = Some(c);
            }
            self.dirty = true;
        }
    }

    pub fn toast_session(&mut self, session_id: SessionId, msg: &str) {
        for c in self.clients.values_mut() {
            if c.session_id == session_id {
                c.toast = Some(msg.to_string());
            }
        }
        self.dirty = true;
    }

    fn allocate_adopted_pane(
        &mut self,
        size: Size,
        title: Option<String>,
        cwd: Option<String>,
    ) -> PaneId {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;
        let inner = Size {
            cols: size.cols.max(2),
            rows: size.rows.max(1),
        };
        let backend = Box::new(AlacrittyBackend::new(
            inner,
            self.config.general.scrollback_lines,
        ));
        let pane = Pane {
            id: pane_id,
            backend,
            title,
            cwd,
            cwd_pinned: false,
            pinned_proc_cwd: None,
            has_bell: false,
            exited: false,
        };
        self.panes.insert(pane_id, pane);
        pane_id
    }

    fn unique_session_name(&self, requested: Option<String>, fallback_base: &str) -> String {
        let base = requested
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_base.to_string());
        if self.find_session_by_name(&base).is_none() {
            return base;
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if self.find_session_by_name(&candidate).is_none() {
                return candidate;
            }
            n += 1;
        }
    }

    /// Allocate a pane backed by an externally opened PTY (used by `paneo grab` to adopt
    /// an already-running process without spawning a new shell).
    pub fn create_adopted_pane(
        &mut self,
        target: AdoptTarget,
        fallback_viewport: Size,
        title: Option<String>,
        cwd: Option<String>,
    ) -> (SessionId, String, PaneId, Size, Vec<CoreEffect>) {
        let mut effects = Vec::new();
        let clean_title = title.filter(|s| !s.trim().is_empty());

        match target {
            AdoptTarget::NewSession { name } => {
                let fallback_base = clean_title
                    .as_deref()
                    .map(|t| {
                        let clean: String = t
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                            .take(24)
                            .collect();
                        if clean.is_empty() {
                            default_session_base_name(cwd.as_deref())
                        } else {
                            clean
                        }
                    })
                    .unwrap_or_else(|| default_session_base_name(cwd.as_deref()));
                let session_name = self.unique_session_name(name, &fallback_base);
                let session_id = self.next_session_id;
                self.next_session_id += 1;

                let work = workspace_rect(fallback_viewport, self.config.general.status_bar);
                let pty_size = self.tiled_inner_size(work);
                let pane_id = self.allocate_adopted_pane(pty_size, clean_title.clone(), cwd);

                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                let tab_name = clean_title.unwrap_or_else(|| "adopted".to_string());
                let tab = Tab {
                    id: tab_id,
                    name: tab_name,
                    layout: LayoutNode::single(pane_id),
                    active_pane: pane_id,
                    zoomed_pane: None,
                    floating_pane: None,
                    floating_visible: false,
                    float_offset: (0, 0),
                };
                self.sessions.insert(
                    session_id,
                    Session {
                        id: session_id,
                        name: session_name.clone(),
                        tabs: vec![tab],
                        active_tab: 0,
                    },
                );
                self.session_order.push(session_id);
                self.dirty = true;
                (session_id, session_name, pane_id, pty_size, effects)
            }
            AdoptTarget::ReplacePane { pane_id: old_pid } => {
                let owner = self.sessions.values().find_map(|s| {
                    s.tabs.iter().enumerate().find_map(|(tidx, t)| {
                        t.layout
                            .contains(old_pid)
                            .then(|| (s.id, s.name.clone(), tidx))
                    })
                });
                let Some((session_id, session_name, tab_idx)) = owner else {
                    return self.create_adopted_pane(
                        AdoptTarget::NewSession { name: None },
                        fallback_viewport,
                        clean_title,
                        cwd,
                    );
                };
                let viewport = self
                    .clients
                    .values()
                    .find(|c| c.session_id == session_id)
                    .map(|c| c.size)
                    .unwrap_or(fallback_viewport);
                let work = workspace_rect(viewport, self.config.general.status_bar);
                let pane_id = self.allocate_adopted_pane(
                    self.tiled_inner_size(work),
                    clean_title.clone(),
                    cwd,
                );
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.layout.replace_pane(old_pid, pane_id);
                    if t.active_pane == old_pid {
                        t.active_pane = pane_id;
                    }
                    if t.zoomed_pane == Some(old_pid) {
                        t.zoomed_pane = Some(pane_id);
                    }
                    if t.layout.pane_count() == 1
                        && let Some(ref title) = clean_title
                    {
                        t.name = title.clone();
                    }
                }
                self.clear_pane_client_refs(old_pid);
                self.panes.remove(&old_pid);
                effects.push(CoreEffect::KillPane { pane_id: old_pid });
                effects.extend(self.sync_layout_sizes(session_id, tab_idx, viewport));
                let actual_size = self
                    .panes
                    .get(&pane_id)
                    .map(|p| p.backend.size())
                    .unwrap_or_else(|| self.tiled_inner_size(work));
                for c in self.clients.values_mut() {
                    if c.session_id == session_id {
                        c.prev_cells.clear();
                    }
                }
                self.dirty = true;
                (session_id, session_name, pane_id, actual_size, effects)
            }
            AdoptTarget::SplitSession { session, axis } => {
                let Some(session_id) = self.find_session_by_name(&session) else {
                    return self.create_adopted_pane(
                        AdoptTarget::NewSession {
                            name: Some(session),
                        },
                        fallback_viewport,
                        clean_title,
                        cwd,
                    );
                };
                let viewport = self
                    .clients
                    .values()
                    .find(|c| c.session_id == session_id)
                    .map(|c| c.size)
                    .unwrap_or(fallback_viewport);
                let tab_idx = self
                    .sessions
                    .get(&session_id)
                    .map(|s| s.active_tab)
                    .unwrap_or(0);
                let work = workspace_rect(viewport, self.config.general.status_bar);
                let pane_id = self.allocate_adopted_pane(
                    self.tiled_inner_size(work),
                    clean_title,
                    cwd,
                );
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    let target_pid = t.active_pane;
                    t.zoomed_pane = None;
                    t.floating_visible = false;
                    t.layout.split_pane(target_pid, axis, pane_id);
                    t.active_pane = pane_id;
                }
                effects.extend(self.sync_layout_sizes(session_id, tab_idx, viewport));
                let actual_size = self
                    .panes
                    .get(&pane_id)
                    .map(|p| p.backend.size())
                    .unwrap_or_else(|| self.tiled_inner_size(work));
                self.dirty = true;
                (session_id, session, pane_id, actual_size, effects)
            }
            AdoptTarget::NewTabInSession { session, tab_name } => {
                let Some(session_id) = self.find_session_by_name(&session) else {
                    return self.create_adopted_pane(
                        AdoptTarget::NewSession {
                            name: Some(session),
                        },
                        fallback_viewport,
                        clean_title,
                        cwd,
                    );
                };
                let viewport = self
                    .clients
                    .values()
                    .find(|c| c.session_id == session_id)
                    .map(|c| c.size)
                    .unwrap_or(fallback_viewport);
                let work = workspace_rect(viewport, self.config.general.status_bar);
                let pty_size = self.tiled_inner_size(work);
                let pane_id = self.allocate_adopted_pane(pty_size, clean_title.clone(), cwd);
                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                let mut new_tab_idx = 0usize;
                if let Some(s) = self.sessions.get_mut(&session_id) {
                    let name = tab_name
                        .or(clean_title)
                        .unwrap_or_else(|| format!("tab-{}", s.tabs.len() + 1));
                    s.tabs.push(Tab {
                        id: tab_id,
                        name,
                        layout: LayoutNode::single(pane_id),
                        active_pane: pane_id,
                        zoomed_pane: None,
                        floating_pane: None,
                        floating_visible: false,
                        float_offset: (0, 0),
                    });
                    new_tab_idx = s.tabs.len() - 1;
                    s.active_tab = new_tab_idx;
                }
                for c in self.clients.values_mut() {
                    if c.session_id == session_id {
                        c.active_tab = new_tab_idx;
                    }
                }
                self.dirty = true;
                (session_id, session, pane_id, pty_size, effects)
            }
        }
    }

    fn allocate_pane(&mut self, size: Size, cwd: Option<String>) -> (PaneId, CoreEffect) {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;
        let inner = Size {
            cols: size.cols.max(2),
            rows: size.rows.max(1),
        };
        let backend = Box::new(AlacrittyBackend::new(
            inner,
            self.config.general.scrollback_lines,
        ));
        let pane = Pane {
            id: pane_id,
            backend,
            title: None,
            cwd: cwd.clone(),
            cwd_pinned: false,
            pinned_proc_cwd: None,
            has_bell: false,
            exited: false,
        };
        self.panes.insert(pane_id, pane);
        (
            pane_id,
            CoreEffect::SpawnPane {
                pane_id,
                size: inner,
                cwd,
            },
        )
    }

    pub fn create_session(
        &mut self,
        requested_name: Option<String>,
        viewport: Size,
        cwd: Option<String>,
    ) -> (SessionId, Vec<CoreEffect>) {
        let session_id = self.next_session_id;
        self.next_session_id += 1;

        let name = requested_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let base = default_session_base_name(cwd.as_deref());
                if self.find_session_by_name(&base).is_none() {
                    base
                } else {
                    let mut n = 2usize;
                    loop {
                        let candidate = format!("{base}-{n}");
                        if self.find_session_by_name(&candidate).is_none() {
                            break candidate;
                        }
                        n += 1;
                    }
                }
            });

        let work = workspace_rect(viewport, self.config.general.status_bar);
        let pty_size = self.tiled_inner_size(work);
        let (pane_id, spawn_effect) = self.allocate_pane(pty_size, cwd);

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = Tab {
            id: tab_id,
            name: "shell".to_string(),
            layout: LayoutNode::single(pane_id),
            active_pane: pane_id,
            zoomed_pane: None,
            floating_pane: None,
            floating_visible: false,
            float_offset: (0, 0),
        };

        let session = Session {
            id: session_id,
            name,
            tabs: vec![tab],
            active_tab: 0,
        };
        self.sessions.insert(session_id, session);
        self.session_order.push(session_id);
        self.dirty = true;
        (session_id, vec![spawn_effect])
    }

    pub fn kill_session(&mut self, name_or_id: &str) -> Result<Vec<CoreEffect>, String> {
        let target_id = self
            .find_session_by_name(name_or_id)
            .or_else(|| name_or_id.parse::<SessionId>().ok().filter(|id| self.sessions.contains_key(id)))
            .ok_or_else(|| format!("session '{name_or_id}' not found"))?;

        let session = self.sessions.remove(&target_id).unwrap();
        self.session_order.retain(|&id| id != target_id);

        let mut effects = Vec::new();
        for tab in session.tabs {
            for pid in tab.all_pane_ids() {
                self.panes.remove(&pid);
                effects.push(CoreEffect::KillPane { pane_id: pid });
            }
        }

        effects.extend(self.handle_clients_of_ended_session(
            target_id,
            &format!("session '{}' killed", session.name),
        ));
        self.dirty = true;
        Ok(effects)
    }

    fn handle_clients_of_ended_session(
        &mut self,
        ended_sid: SessionId,
        detach_reason: &str,
    ) -> Vec<CoreEffect> {
        // Purge the ended session from every client's history stack.
        for c in self.clients.values_mut() {
            c.session_history.retain(|&s| s != ended_sid);
        }

        let affected: Vec<ClientId> = self
            .clients
            .values()
            .filter(|c| c.session_id == ended_sid)
            .map(|c| c.id)
            .collect();

        let mut effects = Vec::new();
        for cid in affected {
            let fallback_sid = self.clients.get_mut(&cid).and_then(|c| {
                while let Some(prev) = c.session_history.pop() {
                    if self.sessions.contains_key(&prev) {
                        return Some(prev);
                    }
                }
                None
            });

            if let Some(prev_sid) = fallback_sid {
                let (prev_tab, prev_name) = self
                    .sessions
                    .get(&prev_sid)
                    .map(|s| (s.active_tab, s.name.clone()))
                    .unwrap_or((0, String::new()));
                let c_size = if let Some(c) = self.clients.get_mut(&cid) {
                    c.session_id = prev_sid;
                    c.active_tab = prev_tab;
                    c.mode = ClientMode::Normal;
                    c.drag = None;
                    c.selection = None;
                    c.hovered_link = None;
                    c.prev_cells.clear();
                    c.toast = Some(format!("Returned to '{prev_name}'"));
                    Some(c.size)
                } else {
                    None
                };
                if let Some(sz) = c_size {
                    effects.extend(self.sync_layout_sizes(prev_sid, prev_tab, sz));
                }
            } else {
                self.clients.remove(&cid);
                if self.last_active_client == Some(cid) {
                    self.last_active_client = None;
                }
                effects.push(CoreEffect::DetachClient {
                    client_id: cid,
                    reason: detach_reason.to_string(),
                });
            }
        }
        effects
    }

    pub fn attach_client(
        &mut self,
        requested_session: Option<String>,
        create_if_missing: bool,
        size: Size,
        cwd: Option<String>,
    ) -> Result<(ClientId, SessionId, String, Vec<CoreEffect>), String> {
        let launch_cwd = cwd.clone();
        let mut effects = Vec::new();
        let session_id = match requested_session {
            Some(name) => {
                if let Some(id) = self.find_session_by_name(&name) {
                    id
                } else if create_if_missing {
                    let (id, eff) = self.create_session(Some(name), size, cwd);
                    effects.extend(eff);
                    id
                } else {
                    return Err(format!("session '{name}' does not exist"));
                }
            }
            None => {
                if let Some(&id) = self.session_order.first() {
                    id
                } else if create_if_missing {
                    let (id, eff) = self.create_session(None, size, cwd);
                    effects.extend(eff);
                    id
                } else {
                    return Err("no active sessions".to_string());
                }
            }
        };

        let client_id = self.next_client_id;
        self.next_client_id += 1;

        let active_tab = self
            .sessions
            .get(&session_id)
            .map(|s| s.active_tab)
            .unwrap_or(0);
        let session_name = self
            .sessions
            .get(&session_id)
            .map(|s| s.name.clone())
            .unwrap_or_default();

        let in_restore_window = self.restore_until.is_some_and(|t| Instant::now() < t);
        let starts_focused = if in_restore_window {
            // During hot-reload, multiple background windows reconnect simultaneously in arbitrary
            // order. Only grant initial focus to the session that was actually focused before reload.
            self.restore_focused_session == Some(session_id)
        } else {
            self.restore_until = None;
            true
        };

        if starts_focused {
            for other in self.clients.values_mut() {
                if other.focused {
                    other.focused = false;
                    other.last_focus_lost = Some(Instant::now());
                }
            }
        }

        self.clients.insert(
            client_id,
            ClientView {
                id: client_id,
                session_id,
                session_history: Vec::new(),
                active_tab,
                size,
                mode: ClientMode::Normal,
                toast: None,
                prev_size: Size::default(),
                prev_cells: Vec::new(),
                prev_hyperlinks: Vec::new(),
                last_sent_cursor: None,
                last_sent_title: None,
                last_sent_mouse_tracking: None,
                tab_hitboxes: Vec::new(),
                session_hitbox: None,
                config_hitboxes: ConfigPanelHitboxes::default(),
                modal_hitboxes: ModalListHitboxes::default(),
                drag: None,
                hovered_link: None,
                selection: None,
                last_click: None,
                last_tab_click: None,
                last_session_click: None,
                launch_cwd,
                last_reported_cwd: None,
                focused: starts_focused,
                last_focus_lost: None,
            },
        );

        if starts_focused {
            self.last_active_client = Some(client_id);
        }
        effects.extend(self.sync_layout_sizes(session_id, active_tab, size));
        effects.extend(self.sync_client_cwds());
        self.dirty = true;
        Ok((client_id, session_id, session_name, effects))
    }

    pub fn disconnect_client(&mut self, client_id: ClientId) {
        self.clients.remove(&client_id);
        if self.last_active_client == Some(client_id) {
            self.last_active_client = None;
        }
        self.dirty = true;
    }

    pub fn resize_client(&mut self, client_id: ClientId, size: Size) -> Vec<CoreEffect> {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return Vec::new();
        };
        client.size = size;
        client.prev_cells.clear();
        client.prev_hyperlinks.clear();
        client.last_sent_cursor = None;
        client.last_sent_mouse_tracking = None;
        let session_id = client.session_id;
        let tab_idx = client.active_tab;
        self.dirty = true;
        self.sync_layout_sizes(session_id, tab_idx, size)
    }

    /// Force the next `render_client` call for `client_id` to emit a full-screen resync frame.
    pub fn invalidate_client_frame(&mut self, client_id: ClientId) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.prev_cells.clear();
            client.prev_hyperlinks.clear();
            client.last_sent_cursor = None;
            client.last_sent_mouse_tracking = None;
            self.dirty = true;
        }
    }

    /// Resolve which session and tab should be visually rendered for `client_id`.
    /// When the Session Switcher is open on another live session, returns that session's active
    /// tab with `previewing_session = true` so the workspace renders a live background preview
    /// without mutating the client's attached session or resizing background PTYs.
    fn visible_session_and_tab(&self, client_id: ClientId) -> Option<(SessionId, usize, bool)> {
        let client = self.clients.get(&client_id)?;
        if let ClientMode::SessionSwitcher(ref switcher) = client.mode
            && let Some(preview_sid) = switcher.selected_session_id()
            && preview_sid != client.session_id
            && let Some(preview_session) = self.sessions.get(&preview_sid)
        {
            let preview_tab = preview_session
                .active_tab
                .min(preview_session.tabs.len().saturating_sub(1));
            return Some((preview_sid, preview_tab, true));
        }
        let session = self.sessions.get(&client.session_id)?;
        let active_tab = client.active_tab.min(session.tabs.len().saturating_sub(1));
        Some((client.session_id, active_tab, false))
    }

    /// True if any pane currently visible to `client_id` is inside a DEC 2026 synchronized update.
    pub fn client_has_sync_update(&self, client_id: ClientId) -> bool {
        let Some((session_id, active_tab_idx, _)) = self.visible_session_and_tab(client_id) else {
            return false;
        };
        let Some(session) = self.sessions.get(&session_id) else {
            return false;
        };
        let Some(tab) = session.tabs.get(active_tab_idx) else {
            return false;
        };
        if tab.floating_visible
            && let Some(fp) = tab.floating_pane
            && self.panes.get(&fp).is_some_and(|p| p.backend.is_sync_updating())
        {
            return true;
        }
        if let Some(zpid) = tab.zoomed_pane {
            return self
                .panes
                .get(&zpid)
                .is_some_and(|p| p.backend.is_sync_updating());
        }
        tab.layout
            .pane_ids()
            .into_iter()
            .any(|pid| self.panes.get(&pid).is_some_and(|p| p.backend.is_sync_updating()))
    }

    pub fn feed_pty_output(&mut self, pane_id: PaneId, bytes: &[u8]) -> Vec<CoreEffect> {
        let owner_sid = self.session_id_for_pane(pane_id);
        let target_client = owner_sid.and_then(|sid| {
            self.last_active_client
                .filter(|cid| self.clients.get(cid).is_some_and(|c| c.session_id == sid))
                .or_else(|| {
                    self.clients
                        .values()
                        .find(|c| c.session_id == sid)
                        .map(|c| c.id)
                })
        });

        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return Vec::new();
        };
        let events = pane.backend.feed(bytes);
        let mut effects = Vec::new();
        let mut cwd_changed = false;

        for ev in events {
            match ev {
                VtEvent::TitleChanged(t) => pane.title = t,
                VtEvent::CwdChanged(cwd) => {
                    if pane.update_tracked_cwd(cwd) {
                        cwd_changed = true;
                    }
                }
                VtEvent::Bell => {
                    pane.has_bell = true;
                    // Only forward BEL to the active client of the session owning this pane;
                    // broadcasting BEL to other windows causes Wayland/Hyprland (focus_on_activate)
                    // to yank focus to another terminal window on every Tab-completion bell.
                    if let Some(cid) = target_client {
                        effects.push(CoreEffect::Passthrough {
                            client_id: cid,
                            event: PassthroughEvent::Bell,
                        });
                    }
                }
                VtEvent::ClipboardCopy(text) => {
                    if let Some(cid) = target_client {
                        let formatted =
                            format_copied_text(text, self.config.general.trim_copied_whitespace);
                        let b64 = base64_encode(formatted.as_bytes());
                        effects.push(CoreEffect::Passthrough {
                            client_id: cid,
                            event: PassthroughEvent::Osc52Clipboard {
                                selection: "c".to_string(),
                                data_base64: b64,
                            },
                        });
                    }
                }
                VtEvent::PtyWrite(reply) => {
                    effects.push(CoreEffect::WritePty {
                        pane_id,
                        bytes: reply,
                    });
                }
                VtEvent::CommandFinished { .. } => {}
            }
        }
        if cwd_changed {
            effects.extend(self.sync_client_cwds());
        }
        self.dirty = true;
        effects
    }

    /// Update a pane's working directory (e.g. polled from Linux `/proc/<pid>/cwd`) and notify
    /// any attached clients focused on that pane.
    pub fn set_pane_cwd(&mut self, pane_id: PaneId, cwd: String) -> Vec<CoreEffect> {
        let changed = self
            .panes
            .get_mut(&pane_id)
            .is_some_and(|pane| pane.update_tracked_cwd(cwd));
        if changed {
            self.dirty = true;
            return self.sync_client_cwds();
        }
        Vec::new()
    }

    /// Manually set and pin a pane's working directory (from the in-app modal, CLI, or JSON-RPC).
    ///
    /// Keeps the manual path sticky while the pane's process stays at `current_proc_cwd` (for
    /// example when running a TUI), and automatically resumes live tracking if the process later
    /// moves to a different directory.
    pub fn set_pane_cwd_manual(
        &mut self,
        client_id: Option<ClientId>,
        pane_id: PaneId,
        dir: String,
        current_proc_cwd: Option<String>,
    ) -> Vec<CoreEffect> {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return Vec::new();
        };
        pane.cwd = Some(dir.clone());
        pane.cwd_pinned = true;
        pane.pinned_proc_cwd = current_proc_cwd;
        pane.title = None;

        let toast = format!("CWD set to {}", shorten_path(&dir));
        if let Some(cid) = client_id {
            if let Some(c) = self.clients.get_mut(&cid) {
                if matches!(c.mode, ClientMode::SetCwd(_)) {
                    c.mode = ClientMode::Normal;
                }
                c.toast = Some(toast);
            }
        } else if let Some(sid) = self.session_id_for_pane(pane_id) {
            self.toast_session(sid, &toast);
        }

        self.dirty = true;
        self.sync_client_cwds()
    }

    /// Surface an inline directory validation error inside the `Set Working Directory` modal.
    pub fn set_cwd_prompt_error(&mut self, client_id: ClientId, message: String) {
        if let Some(c) = self.clients.get_mut(&client_id)
            && let ClientMode::SetCwd(prompt) = &mut c.mode
        {
            prompt.error = Some(message);
            self.dirty = true;
        }
    }

    /// Populate autocomplete/autosuggestion candidates for an open `Set Working Directory` modal.
    pub fn set_cwd_suggestions(
        &mut self,
        client_id: ClientId,
        for_input: &str,
        suggestions: Vec<CwdSuggestion>,
    ) {
        if let Some(c) = self.clients.get_mut(&client_id)
            && let ClientMode::SetCwd(prompt) = &mut c.mode
            && prompt.input == for_input
        {
            prompt.suggestions = suggestions;
            prompt.clamp_selection();
            self.dirty = true;
        }
    }

    /// Return `(session_name, cwd)` pairs for active panes across all sessions (for CWD suggestions).
    pub fn known_session_cwds(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for &sid in &self.session_order {
            if let Some(s) = self.sessions.get(&sid) {
                if let Some(tab) = s.tabs.get(s.active_tab)
                    && let Some(cwd) = self
                        .panes
                        .get(&tab.focused_pane())
                        .and_then(|p| p.cwd.clone())
                {
                    out.push((s.name.clone(), cwd));
                }
                for tab in &s.tabs {
                    for pid in tab.all_pane_ids() {
                        if let Some(cwd) = self.panes.get(&pid).and_then(|p| p.cwd.clone())
                            && !out.iter().any(|(_, existing)| existing == &cwd)
                        {
                            out.push((s.name.clone(), cwd));
                        }
                    }
                }
            }
        }
        out
    }

    /// Resolve a target pane for external CLI / JSON-RPC commands (`pane.set_cwd`, `pane.get_cwd`).
    pub fn resolve_pane_for_ctl(
        &self,
        session_name: Option<&str>,
        pane_id: Option<PaneId>,
    ) -> Result<PaneId, String> {
        if let Some(name) = session_name {
            let sid = self
                .find_session_by_name(name)
                .ok_or_else(|| format!("session '{name}' not found"))?;
            return self
                .sessions
                .get(&sid)
                .and_then(|s| s.tabs.get(s.active_tab))
                .map(Tab::focused_pane)
                .ok_or_else(|| format!("session '{name}' has no active pane"));
        }

        if let Some(pid) = pane_id
            && self.panes.contains_key(&pid)
        {
            return Ok(pid);
        }

        let preferred_client = self
            .clients
            .values()
            .find(|c| c.focused)
            .map(|c| c.id)
            .or_else(|| {
                self.last_active_client
                    .filter(|cid| self.clients.contains_key(cid))
            })
            .or_else(|| self.clients.keys().copied().min());
        if let Some(cid) = preferred_client
            && let Some(pid) = self.focused_pane_for_client(cid)
        {
            return Ok(pid);
        }

        let sid = *self
            .session_order
            .first()
            .ok_or_else(|| "no active sessions".to_string())?;
        self.sessions
            .get(&sid)
            .and_then(|s| s.tabs.get(s.active_tab))
            .map(Tab::focused_pane)
            .ok_or_else(|| "active pane not found".to_string())
    }

    /// Resolve a target session for external CLI / JSON-RPC commands (e.g. `record.start`).
    pub fn resolve_session_for_ctl(
        &self,
        session_name: Option<&str>,
        pane_id: Option<PaneId>,
    ) -> Result<SessionId, String> {
        if let Some(name) = session_name {
            return self
                .find_session_by_name(name)
                .ok_or_else(|| format!("session '{name}' not found"));
        }
        if let Some(pid) = pane_id
            && let Some(sid) = self.session_id_for_pane(pid)
        {
            return Ok(sid);
        }
        let preferred_client = self
            .clients
            .values()
            .find(|c| c.focused)
            .or_else(|| {
                self.last_active_client
                    .and_then(|cid| self.clients.get(&cid))
            })
            .or_else(|| self.clients.values().min_by_key(|c| c.id));
        if let Some(c) = preferred_client
            && self.sessions.contains_key(&c.session_id)
        {
            return Ok(c.session_id);
        }
        self.session_order
            .first()
            .copied()
            .ok_or_else(|| "no active sessions".to_string())
    }

    /// Capture a structured diagnostic snapshot of a session for bug-report recordings.
    pub fn capture_session_diagnostic(
        &self,
        session_id: SessionId,
        include_screen_text: bool,
    ) -> Option<SessionDiagnostic> {
        let session = self.sessions.get(&session_id)?;
        let tabs: Vec<TabDiagnostic> = session
            .tabs
            .iter()
            .map(|t| TabDiagnostic {
                id: t.id,
                name: t.name.clone(),
                active_pane: t.active_pane,
                zoomed_pane: t.zoomed_pane,
                floating_pane: t.floating_pane,
                floating_visible: t.floating_visible,
                float_offset: t.float_offset,
                layout: t.layout.clone(),
            })
            .collect();

        let mut pane_ids = Vec::new();
        for t in &session.tabs {
            for pid in t.all_pane_ids() {
                if !pane_ids.contains(&pid) {
                    pane_ids.push(pid);
                }
            }
        }

        let mut panes = Vec::new();
        for pid in pane_ids {
            if let Some(pane) = self.panes.get(&pid) {
                let snap = pane.backend.snapshot();
                let m = pane.backend.modes();
                let screen_lines = if include_screen_text {
                    (0..snap.rows as i32)
                        .map(|r| pane.backend.line_text(r))
                        .collect()
                } else {
                    Vec::new()
                };
                panes.push(PaneDiagnostic {
                    id: pid,
                    vt_size: pane.backend.size(),
                    pty_winsize: None,
                    title: pane.title.clone(),
                    cwd: pane.cwd.clone(),
                    cwd_pinned: pane.cwd_pinned,
                    has_bell: pane.has_bell,
                    exited: pane.exited,
                    history_lines: snap.history_lines,
                    display_offset: snap.scroll_offset,
                    cursor: snap.cursor,
                    modes: PaneModesDiagnostic {
                        alt_screen: m.alt_screen,
                        app_cursor: m.app_cursor,
                        bracketed_paste: m.bracketed_paste,
                        mouse_mode: m.mouse_mode,
                        mouse_report_click: m.mouse_report_click,
                        mouse_sgr: m.mouse_sgr,
                        mouse_drag: m.mouse_drag,
                        mouse_motion: m.mouse_motion,
                        line_wrap: m.line_wrap,
                        show_cursor: m.show_cursor,
                        focus_in_out: m.focus_in_out,
                    },
                    screen_lines,
                });
            }
        }

        let mut clients: Vec<ClientDiagnostic> = self
            .clients
            .values()
            .filter(|c| c.session_id == session_id)
            .map(|c| ClientDiagnostic {
                id: c.id,
                size: c.size,
                active_tab: c.active_tab,
                focused: c.focused,
                mode: c.mode.label().to_string(),
            })
            .collect();
        clients.sort_by_key(|c| c.id);

        Some(SessionDiagnostic {
            session_id: session.id,
            session_name: session.name.clone(),
            active_tab: session.active_tab,
            tabs,
            panes,
            clients,
        })
    }

    /// Return all pane IDs currently focused by at least one attached client (plus the active
    /// pane of the first session if no client is attached).
    pub fn active_pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        for &cid in self.clients.keys() {
            if let Some(pid) = self.focused_pane_for_client(cid)
                && !ids.contains(&pid)
            {
                ids.push(pid);
            }
        }
        if ids.is_empty()
            && let Some(&sid) = self.session_order.first()
            && let Some(s) = self.sessions.get(&sid)
            && let Some(t) = s.tabs.get(s.active_tab)
        {
            ids.push(t.focused_pane());
        }
        ids
    }

    fn mark_client_focused(&mut self, client_id: ClientId) {
        self.last_active_client = Some(client_id);
        self.restore_until = None;
        let already_focused = self.clients.get(&client_id).is_some_and(|c| c.focused);
        if !already_focused {
            let now = Instant::now();
            for (&cid, c) in self.clients.iter_mut() {
                if cid == client_id {
                    c.focused = true;
                    c.last_focus_lost = None;
                } else if c.focused {
                    c.focused = false;
                    c.last_focus_lost = Some(now);
                }
            }
        }
    }

    /// Record outer-terminal window focus gain/loss (from DECSET 1004 focus events).
    pub fn handle_focus_changed(&mut self, client_id: ClientId, focused: bool) -> Vec<CoreEffect> {
        if !self.clients.contains_key(&client_id) {
            return Vec::new();
        }
        self.restore_until = None;
        if focused {
            let now = Instant::now();
            for (&cid, c) in self.clients.iter_mut() {
                if cid == client_id {
                    c.focused = true;
                    c.last_focus_lost = None;
                } else if c.focused {
                    c.focused = false;
                    c.last_focus_lost = Some(now);
                }
            }
            self.last_active_client = Some(client_id);
            return self.sync_client_cwds();
        } else {
            // A real WM FocusLost proves `client_id` was the focused window right up to now.
            // Clear any stale `focused = true` flags on other clients (e.g. from reconnect races)
            // without stamping their `last_focus_lost`, so `client_id` is unambiguously identified.
            let now = Instant::now();
            for (&cid, c) in self.clients.iter_mut() {
                c.focused = false;
                if cid == client_id {
                    c.last_focus_lost = Some(now);
                }
            }
        }
        Vec::new()
    }

    /// Push `PassthroughEvent::Cwd` to any attached client whose focused pane CWD changed.
    pub fn sync_client_cwds(&mut self) -> Vec<CoreEffect> {
        let client_ids: Vec<ClientId> = self.clients.keys().copied().collect();
        let mut effects = Vec::new();
        for cid in client_ids {
            let live_cwd = self
                .focused_pane_for_client(cid)
                .and_then(|pid| self.panes.get(&pid))
                .and_then(|p| p.cwd.clone());
            if let Some(dir) = live_cwd
                && let Some(c) = self.clients.get_mut(&cid)
                && c.last_reported_cwd.as_deref() != Some(dir.as_str())
            {
                c.last_reported_cwd = Some(dir.clone());
                effects.push(CoreEffect::Passthrough {
                    client_id: cid,
                    event: PassthroughEvent::Cwd(dir),
                });
            }
        }
        effects
    }

    /// Resolve the starting directory for a newly created session (`paneo new`).
    ///
    /// On tiling WMs like Hyprland/Omarchy, launching a new terminal while a `paneo` window is
    /// focused reads the frozen outer shell's CWD (`launch_cwd`) instead of the active inner
    /// pane's live CWD. When a `paneo` client was focused right before the new terminal opened
    /// (still focused, or lost focus within 1.5s as the new window mapped) and `requested_cwd`
    /// matches that client's stale `launch_cwd`, inherit that window's live active-pane CWD.
    pub fn resolve_new_session_cwd(&self, requested_cwd: Option<String>) -> Option<String> {
        let focus_grace = Duration::from_millis(800);
        let candidate_id = self
            .clients
            .values()
            .find(|c| c.focused)
            .map(|c| c.id)
            .or_else(|| {
                self.clients
                    .values()
                    .filter_map(|c| {
                        let lost = c.last_focus_lost?;
                        (lost.elapsed() <= focus_grace).then_some((lost, c.id))
                    })
                    .max_by_key(|(lost, _)| *lost)
                    .map(|(_, cid)| cid)
            });

        if let Some(cid) = candidate_id
            && let Some(client) = self.clients.get(&cid)
            && let Some(live_cwd) = self
                .focused_pane_for_client(cid)
                .and_then(|pid| self.panes.get(&pid))
                .and_then(|p| p.cwd.clone())
        {
            let matches_stale_launch = match (&requested_cwd, &client.launch_cwd) {
                (None, _) => true,
                (Some(req), Some(launch)) => req == launch,
                (Some(_), None) => false,
            };
            if matches_stale_launch {
                return Some(live_cwd);
            }
        }

        requested_cwd
    }

    pub fn handle_pane_exited(&mut self, pane_id: PaneId) -> Vec<CoreEffect> {
        if let Some(p) = self.panes.get_mut(&pane_id) {
            p.exited = true;
        }
        self.close_pane_by_id(pane_id)
    }

    pub fn handle_paste(&mut self, client_id: ClientId, text: String) -> Vec<CoreEffect> {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return Vec::new();
        };
        let single_line = sanitize_single_line_paste(&text);
        match &mut client.mode {
            ClientMode::CommandPalette(p) => {
                p.query.push_str(&single_line);
                p.selected = 0;
                p.clamp_selection();
                self.dirty = true;
                Vec::new()
            }
            ClientMode::SessionSwitcher(s) => {
                s.query.push_str(&single_line);
                s.selected = 0;
                s.scroll_offset = 0;
                s.clamp_selection();
                self.dirty = true;
                Vec::new()
            }
            ClientMode::RenameSession(r) => {
                r.input.push_str(&single_line);
                r.error = None;
                self.dirty = true;
                Vec::new()
            }
            ClientMode::RenameTab(r) => {
                r.input.push_str(&single_line);
                r.error = None;
                self.dirty = true;
                Vec::new()
            }
            ClientMode::SetCwd(prompt) => {
                prompt.input.push_str(&single_line);
                prompt.selected = None;
                prompt.error = None;
                let updated = prompt.input.clone();
                self.dirty = true;
                if let Some(pane_id) = self.focused_pane_for_client(client_id) {
                    vec![CoreEffect::QueryCwdSuggestions {
                        client_id,
                        pane_id,
                        input: updated,
                    }]
                } else {
                    Vec::new()
                }
            }
            ClientMode::ConfigPanel(panel) => {
                if let Some(buf) = &mut panel.editing_text {
                    buf.push_str(&single_line);
                    self.dirty = true;
                }
                Vec::new()
            }
            ClientMode::CopyMode(cm) => {
                if let Some(query) = &mut cm.search_input {
                    query.push_str(&single_line);
                    self.dirty = true;
                }
                Vec::new()
            }
            ClientMode::UpdatePrompt(_) => Vec::new(),
            ClientMode::Normal | ClientMode::Leader | ClientMode::PassthroughLocked => {
                client.mode = if matches!(client.mode, ClientMode::PassthroughLocked) {
                    ClientMode::PassthroughLocked
                } else {
                    ClientMode::Normal
                };
                if let Some(pid) = self.focused_pane_for_client(client_id)
                    && let Some(pane) = self.panes.get_mut(&pid)
                {
                    pane.backend.reset_scroll();
                    let modes = pane.backend.modes();
                    let bytes = encode_paste_to_pty(&text, modes);
                    return vec![CoreEffect::WritePty {
                        pane_id: pid,
                        bytes,
                    }];
                }
                Vec::new()
            }
        }
    }

    pub fn handle_key(&mut self, client_id: ClientId, key: KeyEvent) -> Vec<CoreEffect> {
        let Some(mode) = self.clients.get(&client_id).map(|c| c.mode.clone()) else {
            return Vec::new();
        };
        self.mark_client_focused(client_id);
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.toast = None;
            if key.code == KeyCode::Esc && c.drag.take().is_some() {
                self.dirty = true;
                return Vec::new();
            }
            if c.selection.take().is_some() {
                self.dirty = true;
            }
            if c.hovered_link.take().is_some() {
                self.dirty = true;
            }
        }

        // Passthrough lock toggle works from Normal/Leader/Locked, but never interrupts modals
        // or CopyMode (which would leak unsaved ConfigPanel previews or leave scrollback stuck).
        if matches!(
            mode,
            ClientMode::Normal | ClientMode::Leader | ClientMode::PassthroughLocked
        ) && self.config.keys.is_passthrough_lock(&key)
        {
            return self.execute_action(client_id, Action::TogglePassthroughLock);
        }

        match mode {
            ClientMode::PassthroughLocked => self.forward_key_to_focused_pane(client_id, &key),
            ClientMode::Leader => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                if key.code == KeyCode::Esc {
                    return Vec::new();
                }
                // Pressing leader twice sends the literal leader key to the active pane.
                if self.config.keys.is_leader(&key) {
                    return self.forward_key_to_focused_pane(client_id, &key);
                }
                if let Some(action) = self.config.keys.lookup_leader(&key).cloned() {
                    return self.execute_action(client_id, action);
                }
                Vec::new()
            }
            ClientMode::CommandPalette(palette) => {
                self.handle_palette_key(client_id, palette, key)
            }
            ClientMode::SessionSwitcher(switcher) => {
                self.handle_switcher_key(client_id, switcher, key)
            }
            ClientMode::RenameSession(rename) => {
                self.handle_rename_session_key(client_id, rename, key)
            }
            ClientMode::RenameTab(rename) => self.handle_rename_tab_key(client_id, rename, key),
            ClientMode::SetCwd(prompt) => self.handle_set_cwd_key(client_id, prompt, key),
            ClientMode::ConfigPanel(panel) => {
                self.handle_config_panel_key(client_id, *panel, key)
            }
            ClientMode::UpdatePrompt(prompt) => {
                self.handle_update_prompt_key(client_id, *prompt, key)
            }
            ClientMode::CopyMode(cm) => self.handle_copy_mode_key(client_id, cm, key),
            ClientMode::Normal => {
                if self.config.keys.is_leader(&key) {
                    if self.config.keys.leader_opens_palette {
                        let palette = PaletteState::new(&self.config.keys);
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.mode = ClientMode::CommandPalette(palette);
                        }
                    } else if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Leader;
                    }
                    self.dirty = true;
                    return Vec::new();
                }
                if let Some(action) = self.config.keys.lookup_direct(&key).cloned() {
                    return self.execute_action(client_id, action);
                }
                self.forward_key_to_focused_pane(client_id, &key)
            }
        }
    }

    pub fn handle_mouse(&mut self, client_id: ClientId, ev: MouseEvent) -> Vec<CoreEffect> {
        if !self.config.general.mouse {
            return Vec::new();
        }
        if !matches!(ev.kind, MouseEventKind::Moved) {
            self.mark_client_focused(client_id);
        }
        let Some((session_id, tab_idx, screen_size, mode, hitboxes, session_hitbox)) =
            self.clients.get(&client_id).map(|c| {
                (
                    c.session_id,
                    c.active_tab,
                    c.size,
                    c.mode.clone(),
                    c.tab_hitboxes.clone(),
                    c.session_hitbox,
                )
            })
        else {
            return Vec::new();
        };

        // Handle mouse inside Config Panel, Command Palette, and Session Switcher.
        match mode {
            ClientMode::ConfigPanel(panel) => {
                self.clear_hovered_link(client_id);
                return self.handle_config_panel_mouse(client_id, *panel, ev);
            }
            ClientMode::UpdatePrompt(prompt) => {
                self.clear_hovered_link(client_id);
                return self.handle_update_prompt_mouse(client_id, *prompt, ev);
            }
            ClientMode::CommandPalette(palette) => {
                self.clear_hovered_link(client_id);
                return self.handle_palette_mouse(client_id, palette, ev);
            }
            ClientMode::SessionSwitcher(switcher) => {
                self.clear_hovered_link(client_id);
                return self.handle_switcher_mouse(client_id, switcher, ev);
            }
            ClientMode::SetCwd(prompt) => {
                self.clear_hovered_link(client_id);
                return self.handle_set_cwd_mouse(client_id, prompt, ev);
            }
            ClientMode::RenameSession(_) | ClientMode::RenameTab(_) => {
                self.clear_hovered_link(client_id);
                if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left))
                    && self
                        .clients
                        .get(&client_id)
                        .and_then(|c| c.modal_hitboxes.panel_rect)
                        .is_some_and(|r| !r.contains(ev.col, ev.row))
                {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                }
                return Vec::new();
            }
            ClientMode::CopyMode(_) => {
                match ev.kind {
                    MouseEventKind::ScrollUp => {
                        if let Some(pid) = self.focused_pane_for_client(client_id)
                            && let Some(pane) = self.panes.get_mut(&pid)
                        {
                            pane.backend.scroll_display(3);
                            self.dirty = true;
                        }
                        return Vec::new();
                    }
                    MouseEventKind::ScrollDown => {
                        if let Some(pid) = self.focused_pane_for_client(client_id)
                            && let Some(pane) = self.panes.get_mut(&pid)
                        {
                            pane.backend.scroll_display(-3);
                            self.dirty = true;
                        }
                        return Vec::new();
                    }
                    MouseEventKind::Down(_) => {
                        // Any mouse click exits CopyMode cleanly (resetting scroll) before
                        // letting tab clicks, focus changes, or selections run.
                        self.exit_copy_mode_if_active(client_id);
                    }
                    _ => return Vec::new(),
                }
            }
            ClientMode::Leader => {
                if matches!(ev.kind, MouseEventKind::Down(_)) {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                }
            }
            ClientMode::PassthroughLocked => {
                self.clear_hovered_link(client_id);
            }
            ClientMode::Normal => {}
        }

        let locked = matches!(
            self.clients.get(&client_id).map(|c| &c.mode),
            Some(ClientMode::PassthroughLocked)
        );
        let work = workspace_rect(screen_size, self.config.general.status_bar);

        // 0. Update Ctrl+Hover link underline preview on mouse motion (never blocks inner app motion).
        if !locked
            && matches!(ev.kind, MouseEventKind::Moved)
            && self.clients.get(&client_id).is_some_and(|c| c.drag.is_none())
        {
            let next_hover = if self.config.general.open_links
                && ev.modifiers.ctrl
                && !ev.modifiers.shift
                && !ev.modifiers.alt
            {
                self.link_at_screen_pos(session_id, tab_idx, work, ev.col, ev.row)
            } else {
                None
            };
            if let Some(c) = self.clients.get_mut(&client_id)
                && c.hovered_link != next_hover
            {
                c.hovered_link = next_hover;
                self.dirty = true;
            }
        }

        // 1. Handle active drag (divider resize, floating pane move, tiled pane reorder, or text selection).
        match ev.kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                if !locked
                    && let Some(drag) = self.clients.get(&client_id).and_then(|c| c.drag.clone())
                {
                    match drag {
                        DragState::ResizeDivider {
                            path,
                            axis,
                            container,
                        } => {
                            let ratio = match axis {
                                SplitAxis::Vertical => {
                                    let rel = ev.col.saturating_sub(container.x) as f32;
                                    rel / container.cols.max(1) as f32
                                }
                                SplitAxis::Horizontal => {
                                    let rel = ev.row.saturating_sub(container.y) as f32;
                                    rel / container.rows.max(1) as f32
                                }
                            };
                            if let Some(session) = self.sessions.get_mut(&session_id)
                                && let Some(tab) = session.tabs.get_mut(tab_idx)
                            {
                                tab.layout.set_ratio_at_path(&path, ratio);
                            }
                            self.dirty = true;
                            return self.sync_layout_sizes(session_id, tab_idx, screen_size);
                        }
                        DragState::MoveFloat {
                            grab_col,
                            grab_row,
                            start_offset,
                            moved,
                            ..
                        } => {
                            if !moved && ev.col == grab_col && ev.row == grab_row {
                                return Vec::new();
                            }
                            let dx = ev.col as i16 - grab_col as i16;
                            let dy = ev.row as i16 - grab_row as i16;
                            let raw_offset = (
                                start_offset.0.saturating_add(dx),
                                start_offset.1.saturating_add(dy),
                            );
                            let centered = centered_float_rect(
                                work,
                                self.config.general.float_width_percent,
                                self.config.general.float_height_percent,
                            );
                            let clamped = positioned_float_rect(
                                work,
                                self.config.general.float_width_percent,
                                self.config.general.float_height_percent,
                                raw_offset,
                            );
                            let effective_offset = (
                                clamped.x as i16 - centered.x as i16,
                                clamped.y as i16 - centered.y as i16,
                            );
                            if let Some(session) = self.sessions.get_mut(&session_id)
                                && let Some(tab) = session.tabs.get_mut(tab_idx)
                            {
                                tab.float_offset = effective_offset;
                            }
                            if let Some(c) = self.clients.get_mut(&client_id) {
                                c.hovered_link = None;
                                c.drag = Some(DragState::MoveFloat {
                                    grab_col,
                                    grab_row,
                                    start_offset,
                                    moved: true,
                                    pending_link: None,
                                });
                            }
                            self.dirty = true;
                            return Vec::new();
                        }
                        DragState::MovePane {
                            source_pane,
                            start_col,
                            start_row,
                            moved,
                            ..
                        } => {
                            if !moved && ev.col == start_col && ev.row == start_row {
                                return Vec::new();
                            }
                            if let Some(c) = self.clients.get_mut(&client_id) {
                                c.hovered_link = None;
                                c.drag = Some(DragState::MovePane {
                                    source_pane,
                                    start_col,
                                    start_row,
                                    cursor_col: ev.col,
                                    cursor_row: ev.row,
                                    moved: true,
                                    pending_link: None,
                                });
                            }
                            self.dirty = true;
                            return Vec::new();
                        }
                        DragState::ClickLink { .. } => {
                            return Vec::new();
                        }
                    }
                }

                if let Some((sel_pane_id, inner_rect)) = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.selection.as_ref())
                    .filter(|s| s.active_drag)
                    .map(|s| (s.pane_id, s.inner_rect))
                {
                    self.update_mouse_selection_drag(client_id, sel_pane_id, inner_rect, ev);
                    return Vec::new();
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if !locked
                    && let Some(drag) = self.clients.get_mut(&client_id).and_then(|c| c.drag.take())
                {
                    match drag {
                        DragState::ResizeDivider { .. } => {
                            self.dirty = true;
                            return Vec::new();
                        }
                        DragState::MoveFloat {
                            moved,
                            pending_link,
                            ..
                        } => {
                            if !moved
                                && let Some(url) = pending_link
                            {
                                return self.open_link_for_client(client_id, url);
                            }
                            self.dirty = true;
                            return Vec::new();
                        }
                        DragState::MovePane {
                            source_pane,
                            moved,
                            pending_link,
                            ..
                        } => {
                            if !moved {
                                if let Some(url) = pending_link {
                                    return self.open_link_for_client(client_id, url);
                                }
                                self.dirty = true;
                                return Vec::new();
                            }
                            let gap = self.tiled_gap();
                            let preview = self
                                .sessions
                                .get(&session_id)
                                .and_then(|s| s.tabs.get(tab_idx))
                                .and_then(|t| {
                                    compute_pane_drop_preview(
                                        work,
                                        gap,
                                        &t.layout,
                                        source_pane,
                                        ev.col,
                                        ev.row,
                                    )
                                });
                            if let Some(p) = preview {
                                let toast_msg = match p.zone {
                                    DropZone::Swap => {
                                        if let Some(s) = self.sessions.get_mut(&session_id)
                                            && let Some(t) = s.tabs.get_mut(tab_idx)
                                        {
                                            t.layout.swap_panes(source_pane, p.target_pane);
                                            t.active_pane = source_pane;
                                            t.zoomed_pane = None;
                                        }
                                        "Swapped panes"
                                    }
                                    DropZone::Side(dir) => {
                                        if let Some(s) = self.sessions.get_mut(&session_id)
                                            && let Some(t) = s.tabs.get_mut(tab_idx)
                                        {
                                            let old = std::mem::replace(
                                                &mut t.layout,
                                                LayoutNode::single(source_pane),
                                            );
                                            t.layout =
                                                old.move_pane_beside(source_pane, p.target_pane, dir);
                                            t.active_pane = source_pane;
                                            t.zoomed_pane = None;
                                        }
                                        match dir {
                                            Direction::Left => "Moved pane left",
                                            Direction::Right => "Moved pane right",
                                            Direction::Up => "Moved pane top",
                                            Direction::Down => "Moved pane bottom",
                                        }
                                    }
                                };
                                if let Some(c) = self.clients.get_mut(&client_id) {
                                    c.toast = Some(toast_msg.to_string());
                                }
                                self.dirty = true;
                                return self.sync_layout_sizes(session_id, tab_idx, screen_size);
                            }
                            self.dirty = true;
                            return Vec::new();
                        }
                        DragState::ClickLink {
                            start_col,
                            start_row,
                            url,
                        } => {
                            if ev.col.abs_diff(start_col) <= 1 && ev.row.abs_diff(start_row) <= 1 {
                                return self.open_link_for_client(client_id, url);
                            }
                            self.dirty = true;
                            return Vec::new();
                        }
                    }
                }
                if self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.selection.as_ref())
                    .is_some_and(|s| s.active_drag)
                {
                    return self.finish_mouse_selection(client_id);
                }
            }
            _ => {}
        }

        // 2. Status bar hits: double-click session title to rename, click/double-click tab.
        if !locked && matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
            if session_hitbox.is_some_and(|r| r.contains(ev.col, ev.row)) {
                let is_double = self.clients.get_mut(&client_id).is_some_and(|c| {
                    let now = Instant::now();
                    let matched = c
                        .last_session_click
                        .is_some_and(|at| now.duration_since(at) <= Duration::from_millis(450));
                    c.last_session_click = if matched { None } else { Some(now) };
                    matched
                });
                if is_double {
                    return self.execute_action(client_id, Action::RenameSession);
                }
                return Vec::new();
            }
            for hb in &hitboxes {
                if ev.row == hb.row && ev.col >= hb.x_start && ev.col < hb.x_end {
                    let is_double = self.clients.get_mut(&client_id).is_some_and(|c| {
                        let now = Instant::now();
                        let matched = c.last_tab_click.is_some_and(|(prev_idx, at)| {
                            prev_idx == hb.tab_index
                                && now.duration_since(at) <= Duration::from_millis(450)
                        });
                        c.last_tab_click = if matched {
                            None
                        } else {
                            Some((hb.tab_index, now))
                        };
                        matched
                    });
                    if is_double {
                        let mut eff =
                            self.execute_action(client_id, Action::SelectTab(hb.tab_index));
                        eff.extend(self.execute_action(client_id, Action::RenameTabPrompt));
                        return eff;
                    }
                    return self.execute_action(client_id, Action::SelectTab(hb.tab_index));
                }
            }
        }

        // 3. Check floating pane hit first if visible.
        let float_rect_and_id = self
            .sessions
            .get(&session_id)
            .and_then(|s| s.tabs.get(tab_idx))
            .and_then(|t| {
                if t.floating_visible {
                    t.floating_pane.map(|pid| {
                        (
                            pid,
                            positioned_float_rect(
                                work,
                                self.config.general.float_width_percent,
                                self.config.general.float_height_percent,
                                t.float_offset,
                            ),
                            t.float_offset,
                        )
                    })
                } else {
                    None
                }
            });

        if let Some((fp_id, frect, float_offset)) = float_rect_and_id {
            if frect.contains(ev.col, ev.row) {
                let inner = frect.inner(1);
                if !locked
                    && matches!(ev.kind, MouseEventKind::Down(MouseButton::Left))
                    && ev.modifiers.ctrl
                {
                    let pending_link = if self.config.general.open_links
                        && !ev.modifiers.shift
                        && !ev.modifiers.alt
                        && inner.contains(ev.col, ev.row)
                    {
                        self.panes
                            .get(&fp_id)
                            .and_then(|p| p.backend.link_at(ev.col - inner.x, ev.row - inner.y))
                            .map(|m| m.url)
                    } else {
                        None
                    };
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.drag = Some(DragState::MoveFloat {
                            grab_col: ev.col,
                            grab_row: ev.row,
                            start_offset: float_offset,
                            moved: false,
                            pending_link,
                        });
                    }
                    return Vec::new();
                }
                return self.dispatch_mouse_to_pane(client_id, fp_id, inner, ev);
            } else if locked {
                return Vec::new();
            } else if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
                // Clicking outside the floating pane dismisses it.
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.floating_visible = false;
                }
                self.dirty = true;
            }
        }

        // 4. Check tiled pane divider grab.
        if !locked
            && matches!(ev.kind, MouseEventKind::Down(MouseButton::Left))
            && !ev.modifiers.ctrl
            && let Some(hit) = self.find_divider_hit(session_id, tab_idx, work, ev.col, ev.row)
        {
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.drag = Some(DragState::ResizeDivider {
                    path: hit.path,
                    axis: hit.axis,
                    container: hit.container,
                });
            }
            return Vec::new();
        }

        // 5. Hit test tiled panes (Ctrl + Left-click & drag reorders/swaps tiled panes).
        let pane_rects = self.visible_tiled_rects(session_id, tab_idx, work);
        let can_reorder = pane_rects.len() > 1;
        for (pid, rect) in pane_rects {
            if rect.contains(ev.col, ev.row) {
                if matches!(ev.kind, MouseEventKind::Down(_)) {
                    if let Some(s) = self.sessions.get_mut(&session_id)
                        && let Some(t) = s.tabs.get_mut(tab_idx)
                    {
                        t.active_pane = pid;
                    }
                    if let Some(p) = self.panes.get_mut(&pid) {
                        p.has_bell = false;
                    }
                    self.dirty = true;
                }
                let inner = self.tiled_inner_rect(rect);
                if !locked
                    && matches!(ev.kind, MouseEventKind::Down(MouseButton::Left))
                    && ev.modifiers.ctrl
                {
                    let pending_link = if self.config.general.open_links
                        && !ev.modifiers.shift
                        && !ev.modifiers.alt
                        && inner.contains(ev.col, ev.row)
                    {
                        self.panes
                            .get(&pid)
                            .and_then(|p| p.backend.link_at(ev.col - inner.x, ev.row - inner.y))
                            .map(|m| m.url)
                    } else {
                        None
                    };
                    if can_reorder {
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.drag = Some(DragState::MovePane {
                                source_pane: pid,
                                start_col: ev.col,
                                start_row: ev.row,
                                cursor_col: ev.col,
                                cursor_row: ev.row,
                                moved: false,
                                pending_link,
                            });
                        }
                        return Vec::new();
                    } else if let Some(url) = pending_link {
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.drag = Some(DragState::ClickLink {
                                start_col: ev.col,
                                start_row: ev.row,
                                url,
                            });
                        }
                        return Vec::new();
                    }
                }
                return self.dispatch_mouse_to_pane(client_id, pid, inner, ev);
            }
        }

        Vec::new()
    }

    fn clear_hovered_link(&mut self, client_id: ClientId) {
        if let Some(c) = self.clients.get_mut(&client_id)
            && c.hovered_link.take().is_some()
        {
            self.dirty = true;
        }
    }

    fn link_at_screen_pos(
        &self,
        session_id: SessionId,
        tab_idx: usize,
        work: Rect,
        col: u16,
        row: u16,
    ) -> Option<HoveredLink> {
        if let Some(tab) = self
            .sessions
            .get(&session_id)
            .and_then(|s| s.tabs.get(tab_idx))
            && tab.floating_visible
            && let Some(fp_id) = tab.floating_pane
        {
            let frect = positioned_float_rect(
                work,
                self.config.general.float_width_percent,
                self.config.general.float_height_percent,
                tab.float_offset,
            );
            if frect.contains(col, row) {
                let inner = frect.inner(1);
                if inner.contains(col, row) {
                    let m = self
                        .panes
                        .get(&fp_id)?
                        .backend
                        .link_at(col - inner.x, row - inner.y)?;
                    return Some(HoveredLink {
                        pane_id: fp_id,
                        url: m.url,
                        spans: m.spans,
                    });
                }
                return None;
            }
        }

        for (pid, rect) in self.visible_tiled_rects(session_id, tab_idx, work) {
            if rect.contains(col, row) {
                let inner = self.tiled_inner_rect(rect);
                if inner.contains(col, row) {
                    let m = self
                        .panes
                        .get(&pid)?
                        .backend
                        .link_at(col - inner.x, row - inner.y)?;
                    return Some(HoveredLink {
                        pane_id: pid,
                        url: m.url,
                        spans: m.spans,
                    });
                }
                return None;
            }
        }
        None
    }

    fn open_link_for_client(&mut self, client_id: ClientId, url: String) -> Vec<CoreEffect> {
        let preview = if url.chars().count() > 48 {
            let mut s: String = url.chars().take(47).collect();
            s.push('…');
            s
        } else {
            url.clone()
        };
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.hovered_link = None;
            c.toast = Some(format!("Opening {preview}"));
        }
        self.dirty = true;
        vec![CoreEffect::Passthrough {
            client_id,
            event: PassthroughEvent::OpenUrl(url),
        }]
    }

    fn dispatch_mouse_to_pane(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        inner: Rect,
        ev: MouseEvent,
    ) -> Vec<CoreEffect> {
        if !inner.contains(ev.col, ev.row) {
            return Vec::new();
        }
        let local_col = ev.col - inner.x;
        let local_row = ev.row - inner.y;

        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return Vec::new();
        };
        let modes = pane.backend.modes();
        if let Some(bytes) = encode_mouse_to_pty(ev, local_col, local_row, modes) {
            return vec![CoreEffect::WritePty { pane_id, bytes }];
        }

        // Native pane-aware text selection and scrollback when the inner app does not capture mouse.
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let top_abs = pane
                    .backend
                    .history_lines()
                    .saturating_sub(pane.backend.display_offset());
                let abs_line = top_abs + local_row as usize;
                let now = Instant::now();
                let click_count = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.last_click.as_ref())
                    .filter(|prev| {
                        prev.pane_id == pane_id
                            && prev.abs_line == abs_line
                            && prev.col.abs_diff(local_col) <= 1
                            && now.duration_since(prev.at) <= Duration::from_millis(400)
                    })
                    .map(|prev| (prev.count % 3) + 1)
                    .unwrap_or(1);

                let (start, end, multi_click) = match click_count {
                    2 => {
                        let grid_line =
                            abs_line as i32 - pane.backend.history_lines() as i32;
                        let spans = pane.backend.line_char_spans(grid_line);
                        let (w0, w1) = word_bounds_at(&spans, local_col);
                        ((abs_line, w0), (abs_line, w1), true)
                    }
                    3 => {
                        let max_col = pane.backend.size().cols.saturating_sub(1);
                        ((abs_line, 0), (abs_line, max_col), true)
                    }
                    _ => ((abs_line, local_col), (abs_line, local_col), false),
                };

                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.last_click = Some(ClickTracker {
                        at: now,
                        pane_id,
                        abs_line,
                        col: local_col,
                        count: click_count,
                    });
                    c.selection = Some(MouseSelection {
                        pane_id,
                        inner_rect: inner,
                        start,
                        end,
                        active_drag: !multi_click,
                        multi_click,
                    });
                }
                self.dirty = true;
                if multi_click {
                    return self.copy_active_mouse_selection(client_id);
                }
            }
            MouseEventKind::ScrollUp => {
                pane.backend.scroll_display(3);
                self.dirty = true;
            }
            MouseEventKind::ScrollDown => {
                pane.backend.scroll_display(-3);
                self.dirty = true;
            }
            _ => {}
        }
        Vec::new()
    }

    fn update_mouse_selection_drag(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        inner: Rect,
        ev: MouseEvent,
    ) {
        if inner.cols == 0 || inner.rows == 0 {
            return;
        }
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };

        // Auto-scroll when dragging past the top or bottom edge of the pane.
        let bottom_row = inner.y + inner.rows - 1;
        if ev.row < inner.y {
            pane.backend.scroll_display(1);
        } else if ev.row > bottom_row {
            pane.backend.scroll_display(-1);
        }

        let clamped_col = ev
            .col
            .clamp(inner.x, inner.x + inner.cols - 1)
            .saturating_sub(inner.x);
        let clamped_row = ev
            .row
            .clamp(inner.y, bottom_row)
            .saturating_sub(inner.y);

        let top_abs = pane
            .backend
            .history_lines()
            .saturating_sub(pane.backend.display_offset());
        let abs_line = top_abs + clamped_row as usize;

        if let Some(c) = self.clients.get_mut(&client_id)
            && let Some(sel) = c.selection.as_mut()
        {
            sel.end = (abs_line, clamped_col);
        }
        self.dirty = true;
    }

    fn finish_mouse_selection(&mut self, client_id: ClientId) -> Vec<CoreEffect> {
        let should_copy = if let Some(c) = self.clients.get_mut(&client_id)
            && let Some(sel) = c.selection.as_mut()
        {
            sel.active_drag = false;
            if sel.start == sel.end && !sel.multi_click {
                c.selection = None;
                false
            } else {
                // A completed drag should not combine with the next press as a double-click.
                c.last_click = None;
                true
            }
        } else {
            false
        };
        self.dirty = true;
        if should_copy {
            self.copy_active_mouse_selection(client_id)
        } else {
            Vec::new()
        }
    }

    fn copy_active_mouse_selection(&mut self, client_id: ClientId) -> Vec<CoreEffect> {
        let Some((pane_id, start, end)) = self
            .clients
            .get(&client_id)
            .and_then(|c| c.selection.as_ref())
            .map(|s| (s.pane_id, s.start, s.end))
        else {
            return Vec::new();
        };
        let Some(pane) = self.panes.get(&pane_id) else {
            return Vec::new();
        };
        let raw = extract_abs_range(pane, start, end);
        let text = format_copied_text(raw, self.config.general.trim_copied_whitespace);
        if text.is_empty() {
            return Vec::new();
        }
        let line_count = text.lines().count();
        let summary = if line_count > 1 {
            format!("Copied {line_count} lines")
        } else {
            format!("Copied {} chars", text.chars().count())
        };
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.toast = Some(summary);
        }
        self.dirty = true;
        vec![CoreEffect::Passthrough {
            client_id,
            event: PassthroughEvent::Osc52Clipboard {
                selection: "c".to_string(),
                data_base64: base64_encode(text.as_bytes()),
            },
        }]
    }

    pub fn execute_action(&mut self, client_id: ClientId, action: Action) -> Vec<CoreEffect> {
        let Some((session_id, tab_idx, screen_size)) = self
            .clients
            .get(&client_id)
            .map(|c| (c.session_id, c.active_tab, c.size))
        else {
            return Vec::new();
        };

        let work = workspace_rect(screen_size, self.config.general.status_bar);
        let mut effects = Vec::new();

        match action {
            Action::SplitRight | Action::SplitDown => {
                let axis = if matches!(action, Action::SplitRight) {
                    SplitAxis::Vertical
                } else {
                    SplitAxis::Horizontal
                };
                let target_and_cwd = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(|t| {
                        let pid = t.active_pane;
                        let cwd = self.panes.get(&pid).and_then(|p| p.cwd.clone());
                        (pid, cwd)
                    });
                if let Some((target_pid, cwd)) = target_and_cwd {
                    let (new_pid, spawn) = self.allocate_pane(self.tiled_inner_size(work), cwd);
                    effects.push(spawn);
                    if let Some(s) = self.sessions.get_mut(&session_id)
                        && let Some(t) = s.tabs.get_mut(tab_idx)
                    {
                        t.zoomed_pane = None;
                        t.floating_visible = false;
                        t.layout.split_pane(target_pid, axis, new_pid);
                        t.active_pane = new_pid;
                    }
                    effects.extend(self.sync_layout_sizes(session_id, tab_idx, screen_size));
                    self.dirty = true;
                }
            }
            Action::ClosePane => {
                if let Some(pid) = self.focused_pane_for_client(client_id) {
                    effects.extend(self.close_pane_by_id(pid));
                }
            }
            Action::FocusDirection(dir) => {
                let gap = self.tiled_gap();
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    if t.floating_visible {
                        t.floating_visible = false;
                    } else if t.zoomed_pane.is_none()
                        && let Some(next) = t.layout.find_neighbor(work, t.active_pane, dir, gap)
                    {
                        t.active_pane = next;
                        if let Some(p) = self.panes.get_mut(&next) {
                            p.has_bell = false;
                        }
                    }
                }
                self.dirty = true;
            }
            Action::FocusNextPane | Action::FocusPrevPane => {
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    let ids = t.layout.pane_ids();
                    if let Some(pos) = ids.iter().position(|&id| id == t.active_pane)
                        && !ids.is_empty()
                    {
                        let next_pos = if matches!(action, Action::FocusNextPane) {
                            (pos + 1) % ids.len()
                        } else {
                            (pos + ids.len() - 1) % ids.len()
                        };
                        t.active_pane = ids[next_pos];
                        t.floating_visible = false;
                    }
                }
                self.dirty = true;
            }
            Action::ResizePane { direction, delta } => {
                let gap = self.tiled_gap();
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                    && t.zoomed_pane.is_none()
                    && !t.floating_visible
                {
                    t.layout
                        .resize_pane(t.active_pane, direction, delta, work, gap);
                }
                effects.extend(self.sync_layout_sizes(session_id, tab_idx, screen_size));
                self.dirty = true;
            }
            Action::ToggleZoom => {
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.floating_visible = false;
                    if t.zoomed_pane.is_some() {
                        t.zoomed_pane = None;
                    } else {
                        t.zoomed_pane = Some(t.active_pane);
                    }
                }
                effects.extend(self.sync_layout_sizes(session_id, tab_idx, screen_size));
                self.dirty = true;
            }
            Action::ToggleFloat => {
                let float_rect = centered_float_rect(
                    work,
                    self.config.general.float_width_percent,
                    self.config.general.float_height_percent,
                );
                let needs_spawn = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(|t| (t.floating_pane.is_none(), t.active_pane));

                if let Some((true, active_pid)) = needs_spawn {
                    let cwd = self.panes.get(&active_pid).and_then(|p| p.cwd.clone());
                    let (fp_id, spawn) = self.allocate_pane(pane_inner_size(float_rect), cwd);
                    effects.push(spawn);
                    if let Some(s) = self.sessions.get_mut(&session_id)
                        && let Some(t) = s.tabs.get_mut(tab_idx)
                    {
                        t.floating_pane = Some(fp_id);
                        t.floating_visible = true;
                    }
                } else if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.floating_visible = !t.floating_visible;
                }
                effects.extend(self.sync_layout_sizes(session_id, tab_idx, screen_size));
                self.dirty = true;
            }
            Action::NewTab => {
                let cwd = self
                    .focused_pane_for_client(client_id)
                    .and_then(|pid| self.panes.get(&pid))
                    .and_then(|p| p.cwd.clone());
                let (pane_id, spawn) = self.allocate_pane(self.tiled_inner_size(work), cwd);
                effects.push(spawn);
                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                let mut new_idx = 0;
                if let Some(s) = self.sessions.get_mut(&session_id) {
                    let label = format!("tab-{}", s.tabs.len() + 1);
                    s.tabs.push(Tab {
                        id: tab_id,
                        name: label,
                        layout: LayoutNode::single(pane_id),
                        active_pane: pane_id,
                        zoomed_pane: None,
                        floating_pane: None,
                        floating_visible: false,
                        float_offset: (0, 0),
                    });
                    new_idx = s.tabs.len() - 1;
                    s.active_tab = new_idx;
                }
                self.exit_copy_mode_if_active(client_id);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.active_tab = new_idx;
                    c.drag = None;
                    c.selection = None;
                    c.hovered_link = None;
                    c.prev_cells.clear();
                }
                effects.extend(self.sync_layout_sizes(session_id, new_idx, screen_size));
                self.dirty = true;
            }
            Action::CloseTab => {
                let pane_ids: Vec<PaneId> = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(|t| t.all_pane_ids())
                    .unwrap_or_default();
                for pid in pane_ids {
                    effects.extend(self.close_pane_by_id(pid));
                }
            }
            Action::NextTab | Action::PrevTab => {
                if let Some(tab_count) = self.sessions.get(&session_id).map(|s| s.tabs.len())
                    && tab_count > 1
                {
                    self.exit_copy_mode_if_active(client_id);
                    let next_idx = if matches!(action, Action::NextTab) {
                        (tab_idx + 1) % tab_count
                    } else {
                        (tab_idx + tab_count - 1) % tab_count
                    };
                    if let Some(s) = self.sessions.get_mut(&session_id) {
                        s.active_tab = next_idx;
                    }
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.active_tab = next_idx;
                        c.drag = None;
                        c.selection = None;
                        c.hovered_link = None;
                        c.prev_cells.clear();
                    }
                    effects.extend(self.sync_layout_sizes(session_id, next_idx, screen_size));
                    self.dirty = true;
                }
            }
            Action::SelectTab(target_idx) => {
                if let Some(tab_count) = self.sessions.get(&session_id).map(|s| s.tabs.len())
                    && target_idx < tab_count
                {
                    if target_idx != tab_idx {
                        self.exit_copy_mode_if_active(client_id);
                    }
                    if let Some(s) = self.sessions.get_mut(&session_id) {
                        s.active_tab = target_idx;
                    }
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.active_tab = target_idx;
                        if target_idx != tab_idx {
                            c.drag = None;
                            c.selection = None;
                            c.hovered_link = None;
                        }
                        c.prev_cells.clear();
                    }
                    effects.extend(self.sync_layout_sizes(session_id, target_idx, screen_size));
                    self.dirty = true;
                }
            }
            Action::RenameTab(name) => {
                let trimmed = name.trim();
                if !trimmed.is_empty()
                    && let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.name = trimmed.to_string();
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.toast = Some(format!("Renamed tab to '{trimmed}'"));
                    }
                    self.dirty = true;
                }
            }
            Action::RenameTabPrompt => {
                let cur_name = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(|t| t.name.clone())
                    .unwrap_or_default();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::RenameTab(RenameTabState::new(cur_name));
                }
                self.dirty = true;
            }
            Action::NewSession(name) => {
                self.exit_copy_mode_if_active(client_id);
                let cwd = self
                    .focused_pane_for_client(client_id)
                    .and_then(|pid| self.panes.get(&pid))
                    .and_then(|p| p.cwd.clone());
                let (new_sid, eff) = self.create_session(name, screen_size, cwd);
                effects.extend(eff);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    let prev_sid = c.session_id;
                    if prev_sid != new_sid {
                        c.session_history.retain(|&s| s != prev_sid);
                        c.session_history.push(prev_sid);
                    }
                    c.session_id = new_sid;
                    c.active_tab = 0;
                    c.mode = ClientMode::Normal;
                    c.drag = None;
                    c.selection = None;
                    c.hovered_link = None;
                    c.prev_cells.clear();
                }
                self.dirty = true;
            }
            Action::SwitchSession(name) => {
                if let Some(target_sid) = self.find_session_by_name(&name) {
                    self.exit_copy_mode_if_active(client_id);
                    let target_tab = self
                        .sessions
                        .get(&target_sid)
                        .map(|s| s.active_tab)
                        .unwrap_or(0);
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        let prev_sid = c.session_id;
                        if prev_sid != target_sid {
                            c.session_history.retain(|&s| s != prev_sid);
                            c.session_history.push(prev_sid);
                        }
                        c.session_id = target_sid;
                        c.active_tab = target_tab;
                        c.mode = ClientMode::Normal;
                        c.drag = None;
                        c.selection = None;
                        c.hovered_link = None;
                        c.prev_cells.clear();
                    }
                    effects.extend(self.sync_layout_sizes(target_sid, target_tab, screen_size));
                    self.dirty = true;
                }
            }
            Action::RenameSession => {
                let cur_name = self
                    .sessions
                    .get(&session_id)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::RenameSession(RenameSessionState::new(cur_name));
                }
                self.dirty = true;
            }
            Action::SetCwdPrompt => {
                let focused_pane = self.focused_pane_for_client(client_id);
                let prefill = focused_pane
                    .and_then(|pid| self.panes.get(&pid))
                    .and_then(|p| p.cwd.as_deref())
                    .map(shorten_path)
                    .unwrap_or_default();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SetCwd(SetCwdState::new(prefill.clone()));
                }
                if let Some(pane_id) = focused_pane {
                    effects.push(CoreEffect::QueryCwdSuggestions {
                        client_id,
                        pane_id,
                        input: prefill,
                    });
                }
                self.dirty = true;
            }
            Action::Detach => {
                self.clients.remove(&client_id);
                if self.last_active_client == Some(client_id) {
                    self.last_active_client = None;
                }
                effects.push(CoreEffect::DetachClient {
                    client_id,
                    reason: "detached".to_string(),
                });
                self.dirty = true;
            }
            Action::ToggleCommandPalette => {
                let palette = PaletteState::new(&self.config.keys);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = if matches!(c.mode, ClientMode::CommandPalette(_)) {
                        ClientMode::Normal
                    } else {
                        ClientMode::CommandPalette(palette)
                    };
                }
                self.dirty = true;
            }
            Action::ToggleSessionSwitcher => {
                let switcher = SwitcherState::new(self.list_sessions(), session_id);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = if matches!(c.mode, ClientMode::SessionSwitcher(_)) {
                        ClientMode::Normal
                    } else {
                        ClientMode::SessionSwitcher(switcher)
                    };
                }
                self.dirty = true;
            }
            Action::ToggleConfigPanel => {
                let existing_dirty = self.clients.get(&client_id).and_then(|c| match &c.mode {
                    ClientMode::ConfigPanel(p) => Some((p.dirty, p.draft.clone())),
                    _ => None,
                });
                if let Some((dirty, draft)) = existing_dirty {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        if dirty {
                            c.toast = Some("Config saved".to_string());
                        }
                    }
                    if dirty {
                        effects.push(CoreEffect::SaveConfig(Box::new(draft)));
                    }
                } else {
                    let panel = ConfigPanelState::new(self.config.file.clone());
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::ConfigPanel(Box::new(panel));
                    }
                }
                self.dirty = true;
            }
            Action::EnterCopyMode => {
                if let Some(pid) = self.focused_pane_for_client(client_id)
                    && let Some(pane) = self.panes.get(&pid)
                {
                    let snap = pane.backend.snapshot();
                    let cm = CopyModeState::new(snap.cursor.x, snap.cursor.y);
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::CopyMode(cm);
                    }
                    self.dirty = true;
                }
            }
            Action::TogglePassthroughLock => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    if matches!(c.mode, ClientMode::PassthroughLocked) {
                        c.mode = ClientMode::Normal;
                        c.toast = Some("Passthrough unlocked".to_string());
                    } else {
                        c.mode = ClientMode::PassthroughLocked;
                        c.drag = None;
                        c.selection = None;
                        c.hovered_link = None;
                        c.toast = Some(format!(
                            "Passthrough locked ({} to unlock)",
                            self.config.keys.passthrough_lock_label
                        ));
                    }
                }
                self.dirty = true;
            }
            Action::YankLastCommandOutput => {
                let text = self
                    .focused_pane_for_client(client_id)
                    .and_then(|pid| self.panes.get(&pid))
                    .and_then(|p| p.backend.last_command_output().map(str::to_string))
                    .map(|s| format_copied_text(s, self.config.general.trim_copied_whitespace));
                match text {
                    Some(output) => {
                        let b64 = base64_encode(output.as_bytes());
                        effects.push(CoreEffect::Passthrough {
                            client_id,
                            event: PassthroughEvent::Osc52Clipboard {
                                selection: "c".to_string(),
                                data_base64: b64,
                            },
                        });
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            let lines = output.lines().count();
                            c.toast = Some(format!("Yanked {lines} line(s) from last command"));
                        }
                    }
                    None => {
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.toast = Some(
                                "No OSC 133 command output captured yet in this pane".to_string(),
                            );
                        }
                    }
                }
                self.dirty = true;
            }
            Action::ReloadConfig => {
                effects.push(CoreEffect::ReloadConfig);
            }
            Action::ReloadServer => {
                effects.push(CoreEffect::ReloadServer { binary_path: None });
            }
            Action::CheckForUpdates => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.toast = Some("Checking GitHub for updates...".to_string());
                }
                self.dirty = true;
                effects.push(CoreEffect::CheckForUpdates {
                    client_id: Some(client_id),
                    manual: true,
                });
            }
            Action::ToggleRecord => {
                effects.push(CoreEffect::ToggleRecord {
                    client_id: Some(client_id),
                    session_id,
                });
            }
            Action::QuitServer => {
                effects.push(CoreEffect::ShutdownServer);
            }
            Action::SendKeys(text) => {
                if let Some(pid) = self.focused_pane_for_client(client_id) {
                    effects.push(CoreEffect::WritePty {
                        pane_id: pid,
                        bytes: text.into_bytes(),
                    });
                }
            }
            Action::Noop => {}
        }

        effects.extend(self.sync_client_cwds());
        effects
    }

    /// Execute an external CLI/JSON-RPC control action against a named or first session.
    pub fn execute_ctl_action(
        &mut self,
        session_name: Option<&str>,
        action: Action,
    ) -> Result<Vec<CoreEffect>, String> {
        let session_id = match session_name {
            Some(name) => self
                .find_session_by_name(name)
                .ok_or_else(|| format!("session '{name}' not found"))?,
            None => *self
                .session_order
                .first()
                .ok_or_else(|| "no active sessions".to_string())?,
        };

        // Reuse an attached client on that session if one exists, otherwise operate headlessly.
        if let Some(cid) = self
            .clients
            .values()
            .find(|c| c.session_id == session_id)
            .map(|c| c.id)
        {
            return Ok(self.execute_action(cid, action));
        }

        let default_size = Size { cols: 120, rows: 40 };
        let tab_idx = self
            .sessions
            .get(&session_id)
            .map(|s| s.active_tab)
            .unwrap_or(0);
        let work = workspace_rect(default_size, self.config.general.status_bar);

        match action {
            Action::SplitRight | Action::SplitDown => {
                let axis = if matches!(action, Action::SplitRight) {
                    SplitAxis::Vertical
                } else {
                    SplitAxis::Horizontal
                };
                let (target_pid, cwd) = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(|t| {
                        let pid = t.active_pane;
                        (pid, self.panes.get(&pid).and_then(|p| p.cwd.clone()))
                    })
                    .ok_or_else(|| "active tab not found".to_string())?;
                let (new_pid, spawn) = self.allocate_pane(self.tiled_inner_size(work), cwd);
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.layout.split_pane(target_pid, axis, new_pid);
                    t.active_pane = new_pid;
                }
                let mut eff = vec![spawn];
                eff.extend(self.sync_layout_sizes(session_id, tab_idx, default_size));
                self.dirty = true;
                Ok(eff)
            }
            Action::SendKeys(text) => {
                let pid = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(|t| t.focused_pane())
                    .ok_or_else(|| "active pane not found".to_string())?;
                Ok(vec![CoreEffect::WritePty {
                    pane_id: pid,
                    bytes: text.into_bytes(),
                }])
            }
            Action::NewTab => {
                let cwd = self
                    .sessions
                    .get(&session_id)
                    .and_then(|s| s.tabs.get(tab_idx))
                    .map(Tab::focused_pane)
                    .and_then(|pid| self.panes.get(&pid))
                    .and_then(|p| p.cwd.clone());
                let (pid, spawn) = self.allocate_pane(self.tiled_inner_size(work), cwd);
                let tab_id = self.next_tab_id;
                self.next_tab_id += 1;
                if let Some(s) = self.sessions.get_mut(&session_id) {
                    let name = format!("tab-{}", s.tabs.len() + 1);
                    s.tabs.push(Tab {
                        id: tab_id,
                        name,
                        layout: LayoutNode::single(pid),
                        active_pane: pid,
                        zoomed_pane: None,
                        floating_pane: None,
                        floating_visible: false,
                        float_offset: (0, 0),
                    });
                    s.active_tab = s.tabs.len() - 1;
                }
                self.dirty = true;
                Ok(vec![spawn])
            }
            Action::RenameTab(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err("tab name cannot be empty".to_string());
                }
                if let Some(s) = self.sessions.get_mut(&session_id)
                    && let Some(t) = s.tabs.get_mut(tab_idx)
                {
                    t.name = trimmed.to_string();
                    self.dirty = true;
                }
                Ok(Vec::new())
            }
            Action::ReloadConfig => Ok(vec![CoreEffect::ReloadConfig]),
            Action::ReloadServer => Ok(vec![CoreEffect::ReloadServer { binary_path: None }]),
            Action::CheckForUpdates => Ok(vec![CoreEffect::CheckForUpdates {
                client_id: None,
                manual: true,
            }]),
            Action::ToggleRecord => Ok(vec![CoreEffect::ToggleRecord {
                client_id: None,
                session_id,
            }]),
            Action::QuitServer => Ok(vec![CoreEffect::ShutdownServer]),
            other => Err(format!(
                "action '{}' requires an attached client",
                other.display_name()
            )),
        }
    }

    pub fn render_client(&mut self, client_id: ClientId) -> Option<RenderFrame> {
        let (render_session_id, active_tab_idx, previewing_session) =
            self.visible_session_and_tab(client_id)?;
        let client = self.clients.get(&client_id)?;
        let attached_session_id = client.session_id;
        let attached_tab_idx = client.active_tab;
        let screen_size = client.size;
        let mode = client.mode.clone();
        let toast = client.toast.clone();

        let session = self.sessions.get(&render_session_id)?;
        let tab = session.tabs.get(active_tab_idx)?;

        let work = workspace_rect(screen_size, self.config.general.status_bar);
        let gap = self.tiled_gap();
        let (tiled_rects, dividers) = if let Some(zoom_pid) = tab.zoomed_pane {
            (vec![(zoom_pid, work)], Vec::new())
        } else {
            (
                tab.layout.compute_rects(work, gap),
                tab.layout.compute_dividers(work, gap),
            )
        };

        let copy_state = match &mode {
            ClientMode::CopyMode(cm) => Some(cm),
            _ => None,
        };
        let active_mouse_sel = if previewing_session {
            None
        } else {
            client.selection.as_ref().and_then(|s| {
                if s.start == s.end && !s.multi_click {
                    None
                } else {
                    Some((s.pane_id, (s.start, s.end)))
                }
            })
        };

        let hovered_link = if previewing_session {
            None
        } else {
            client.hovered_link.as_ref()
        };
        let focused_id = tab.focused_pane();
        let mut tiled_panes = Vec::with_capacity(tiled_rects.len());
        for (pid, rect) in tiled_rects {
            if let Some(pane) = self.panes.get(&pid) {
                let is_active = !tab.floating_visible && pid == tab.active_pane;
                let mouse_selection = active_mouse_sel
                    .filter(|(sel_pid, _)| *sel_pid == pid)
                    .map(|(_, range)| range);
                let hovered_link_spans = hovered_link
                    .filter(|hl| hl.pane_id == pid)
                    .map(|hl| hl.spans.as_slice());
                tiled_panes.push(PaneRenderInput {
                    id: pid,
                    rect,
                    is_active,
                    is_floating: false,
                    is_zoomed: tab.zoomed_pane == Some(pid),
                    has_bell: pane.has_bell,
                    exited: pane.exited,
                    label: pane.display_label(),
                    snapshot: pane.backend.snapshot(),
                    copy_state: if is_active { copy_state } else { None },
                    mouse_selection,
                    hovered_link_spans,
                });
            }
        }

        let floating_pane = if tab.floating_visible
            && let Some(fp_id) = tab.floating_pane
            && let Some(pane) = self.panes.get(&fp_id)
        {
            let rect = positioned_float_rect(
                work,
                self.config.general.float_width_percent,
                self.config.general.float_height_percent,
                tab.float_offset,
            );
            let mouse_selection = active_mouse_sel
                .filter(|(sel_pid, _)| *sel_pid == fp_id)
                .map(|(_, range)| range);
            let hovered_link_spans = hovered_link
                .filter(|hl| hl.pane_id == fp_id)
                .map(|hl| hl.spans.as_slice());
            Some(PaneRenderInput {
                id: fp_id,
                rect,
                is_active: true,
                is_floating: true,
                is_zoomed: false,
                has_bell: pane.has_bell,
                exited: pane.exited,
                label: pane.display_label(),
                snapshot: pane.backend.snapshot(),
                copy_state,
                mouse_selection,
                hovered_link_spans,
            })
        } else {
            None
        };

        let dragging_float = !previewing_session
            && matches!(client.drag, Some(DragState::MoveFloat { moved: true, .. }));
        let (pane_drop_preview, drag_hint) = if previewing_session {
            (None, None)
        } else {
            match client.drag {
                Some(DragState::MovePane {
                    source_pane,
                    cursor_col,
                    cursor_row,
                    moved: true,
                    ..
                }) if tab.zoomed_pane.is_none() => {
                    let preview = compute_pane_drop_preview(
                        work,
                        gap,
                        &tab.layout,
                        source_pane,
                        cursor_col,
                        cursor_row,
                    );
                    let hint = if preview.is_some() {
                        Some("Release to drop · Esc cancel".to_string())
                    } else {
                        Some("Drag onto another pane to swap or dock · Esc cancel".to_string())
                    };
                    (preview, hint)
                }
                Some(DragState::MoveFloat { moved: true, .. }) => (
                    None,
                    Some("Moving floating pane · release to place · Esc cancel".to_string()),
                ),
                _ => (None, None),
            }
        };
        let effective_toast = drag_hint.or(toast);
        let hovered_url = hovered_link.map(|h| h.url.clone());

        let tab_items: Vec<TabBarItem> = session
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let has_bell = t
                    .all_pane_ids()
                    .iter()
                    .any(|pid| self.panes.get(pid).is_some_and(|p| p.has_bell));
                TabBarItem {
                    index: i,
                    name: t.name.clone(),
                    active: i == active_tab_idx,
                    has_bell,
                    pane_count: t.all_pane_ids().len(),
                }
            })
            .collect();

        let active_pane_label = self.panes.get(&focused_id).map(Pane::display_label);
        let active_title = if previewing_session {
            self.sessions.get(&attached_session_id).and_then(|s| {
                let idx = attached_tab_idx.min(s.tabs.len().saturating_sub(1));
                let pid = s.tabs.get(idx)?.focused_pane();
                let lbl = self.panes.get(&pid)?.display_label();
                Some(format!("paneo · {} — {}", s.name, lbl))
            })
        } else {
            active_pane_label
                .as_ref()
                .map(|lbl| format!("paneo · {} — {}", session.name, lbl))
        };

        let mouse_tracking = self.config.general.mouse;

        let composed = compose_frame(ComposeContext {
            screen_size,
            config: &self.config,
            session_name: &session.name,
            tabs: &tab_items,
            tiled_panes,
            dividers,
            floating_pane,
            dragging_float,
            pane_drop_preview,
            mode: &mode,
            previewing_session,
            toast: effective_toast.as_deref(),
            hovered_url: hovered_url.as_deref(),
            active_title,
            active_pane_label,
            mouse_tracking,
            is_recording: self.recording_session == Some(attached_session_id),
        });

        let client = self.clients.get_mut(&client_id)?;
        let synced_scroll = composed.modal_hitboxes.scroll_offset;
        client.tab_hitboxes = composed.tab_hitboxes;
        client.session_hitbox = composed.session_hitbox;
        client.config_hitboxes = composed.config_hitboxes;
        client.modal_hitboxes = composed.modal_hitboxes;
        if let ClientMode::SessionSwitcher(ref mut switcher) = client.mode {
            switcher.scroll_offset = synced_scroll;
        }

        let new_size = Size {
            cols: composed.cols,
            rows: composed.rows,
        };
        let full = client.prev_size != new_size
            || client.prev_cells.len() != composed.cells.len();

        let cols = composed.cols as usize;
        let rows = composed.rows as usize;
        let mut dirty_rows = Vec::new();

        let hyperlinks_changed = client.prev_hyperlinks != composed.hyperlinks;
        if full {
            for y in 0..rows {
                let start = y * cols;
                dirty_rows.push(DirtyRow {
                    y: y as u16,
                    cells: composed.cells[start..start + cols].to_vec(),
                });
            }
        } else {
            for y in 0..rows {
                let start = y * cols;
                let end = start + cols;
                let row_cells = &composed.cells[start..end];
                let prev_row = &client.prev_cells[start..end];
                let row_links_affected = hyperlinks_changed
                    && (row_cells.iter().any(|c| c.hyperlink != 0)
                        || prev_row.iter().any(|c| c.hyperlink != 0));
                if row_cells != prev_row || row_links_affected {
                    dirty_rows.push(DirtyRow {
                        y: y as u16,
                        cells: row_cells.to_vec(),
                    });
                }
            }
        }

        client.prev_size = new_size;
        client.prev_cells = composed.cells;
        client.prev_hyperlinks = composed.hyperlinks.clone();

        Some(RenderFrame {
            cols: composed.cols,
            rows: composed.rows,
            full,
            dirty_rows,
            hyperlinks: composed.hyperlinks,
            cursor: composed.cursor,
            title: composed.title,
            mouse_tracking: composed.mouse_tracking,
        })
    }

    /// Render a frame only when visual state, cursor, title, or mouse tracking actually changed,
    /// avoiding redundant empty IPC frames to idle clients on other sessions.
    pub fn render_client_if_changed(&mut self, client_id: ClientId) -> Option<RenderFrame> {
        let frame = self.render_client(client_id)?;
        let client = self.clients.get_mut(&client_id)?;
        let unchanged = !frame.full
            && frame.dirty_rows.is_empty()
            && client.last_sent_cursor == Some(frame.cursor)
            && client.last_sent_title == frame.title
            && client.last_sent_mouse_tracking == Some(frame.mouse_tracking);
        if unchanged {
            return None;
        }
        client.last_sent_cursor = Some(frame.cursor);
        client.last_sent_title = frame.title.clone();
        client.last_sent_mouse_tracking = Some(frame.mouse_tracking);
        Some(frame)
    }

    pub fn open_config_wizard(&mut self, client_id: ClientId) {
        let panel = ConfigPanelState::new_wizard(self.config.file.clone());
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::ConfigPanel(Box::new(panel));
        }
        self.dirty = true;
    }

    /// Record a newly discovered GitHub release and open the confirmation popup on the active
    /// client if it is free (or always when `force_prompt` is true, such as a manual check).
    pub fn notify_update_available(
        &mut self,
        info: UpdateInfo,
        force_prompt: bool,
        target_client: Option<ClientId>,
    ) -> bool {
        let tag = info.tag.clone();
        self.available_update = Some(info.clone());

        if !force_prompt && self.prompted_update_tag.as_deref() == Some(tag.as_str()) {
            return false;
        }

        let candidate = target_client
            .filter(|cid| self.clients.contains_key(cid))
            .or_else(|| {
                self.last_active_client
                    .filter(|cid| self.clients.contains_key(cid))
            })
            .or_else(|| self.clients.keys().copied().min());

        let Some(cid) = candidate else {
            return false;
        };

        let is_eligible = self.clients.get(&cid).is_some_and(|c| {
            force_prompt
                || (matches!(c.mode, ClientMode::Normal)
                    && c.drag.is_none()
                    && c.selection.is_none())
        });
        if !is_eligible {
            return false;
        }

        let prompt = if self.update_installing {
            UpdatePromptState::new_installing(info)
        } else {
            UpdatePromptState::new(info)
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            c.mode = ClientMode::UpdatePrompt(Box::new(prompt));
            c.toast = None;
        }
        self.prompted_update_tag = Some(tag);
        self.dirty = true;
        true
    }

    /// Show a previously discovered update popup to a newly attached client if it has not been
    /// shown for this release yet.
    pub fn maybe_show_pending_update(&mut self, client_id: ClientId) -> bool {
        let Some(info) = self.available_update.clone() else {
            return false;
        };
        if self.prompted_update_tag.as_deref() == Some(info.tag.as_str()) {
            return false;
        }
        self.notify_update_available(info, false, Some(client_id))
    }

    pub fn notify_update_error(&mut self, message: String) {
        self.update_installing = false;
        let mut updated_prompt = false;
        for c in self.clients.values_mut() {
            if let ClientMode::UpdatePrompt(prompt) = &mut c.mode {
                prompt.phase = UpdatePromptPhase::Error {
                    message: message.clone(),
                    selected_button: 0,
                };
                updated_prompt = true;
            }
        }
        if !updated_prompt {
            self.broadcast_toast(&format!("Update failed: {message}"));
        }
        self.dirty = true;
    }

    pub fn notify_up_to_date(&mut self, client_id: Option<ClientId>, current_version: &str) {
        let msg = format!("paneo v{current_version} is up to date");
        if let Some(cid) = client_id {
            self.set_client_toast(cid, msg);
        } else {
            self.broadcast_toast(&msg);
        }
    }

    fn handle_update_prompt_key(
        &mut self,
        client_id: ClientId,
        mut prompt: UpdatePromptState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        let plain = !key.modifiers.ctrl && !key.modifiers.alt;
        match &mut prompt.phase {
            UpdatePromptPhase::Confirm { selected_button } => match key.code {
                KeyCode::Esc => {
                    return self.activate_update_prompt_button(client_id, prompt, 1);
                }
                KeyCode::Char('c') if key.modifiers.ctrl => {
                    return self.activate_update_prompt_button(client_id, prompt, 1);
                }
                KeyCode::Char('n') | KeyCode::Char('N') if plain => {
                    return self.activate_update_prompt_button(client_id, prompt, 1);
                }
                KeyCode::Char('y') | KeyCode::Char('Y') if plain => {
                    return self.activate_update_prompt_button(client_id, prompt, 0);
                }
                KeyCode::Char('s') | KeyCode::Char('S') if plain => {
                    return self.activate_update_prompt_button(client_id, prompt, 2);
                }
                KeyCode::Left | KeyCode::BackTab => {
                    *selected_button = (*selected_button + 2) % 3;
                }
                KeyCode::Char('h') if plain => {
                    *selected_button = (*selected_button + 2) % 3;
                }
                KeyCode::Right | KeyCode::Tab => {
                    *selected_button = (*selected_button + 1) % 3;
                }
                KeyCode::Char('l') if plain => {
                    *selected_button = (*selected_button + 1) % 3;
                }
                KeyCode::Enter if plain => {
                    let chosen = *selected_button;
                    return self.activate_update_prompt_button(client_id, prompt, chosen);
                }
                _ => {}
            },
            UpdatePromptPhase::Installing => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Enter)
                    || (key.code == KeyCode::Char('c') && key.modifiers.ctrl)
                {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        c.toast = Some(format!(
                            "Updating to v{} in background...",
                            prompt.info.latest_version
                        ));
                    }
                    self.dirty = true;
                    return Vec::new();
                }
            }
            UpdatePromptPhase::Error {
                selected_button, ..
            } => match key.code {
                KeyCode::Esc => {
                    return self.activate_update_prompt_button(client_id, prompt, 1);
                }
                KeyCode::Char('c') if key.modifiers.ctrl => {
                    return self.activate_update_prompt_button(client_id, prompt, 1);
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    *selected_button = 1 - (*selected_button).min(1);
                }
                KeyCode::Char('h') | KeyCode::Char('l') if plain => {
                    *selected_button = 1 - (*selected_button).min(1);
                }
                KeyCode::Char('r') | KeyCode::Char('R') if plain => {
                    return self.activate_update_prompt_button(client_id, prompt, 0);
                }
                KeyCode::Enter if plain => {
                    let chosen = *selected_button;
                    return self.activate_update_prompt_button(client_id, prompt, chosen);
                }
                _ => {}
            },
        }

        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::UpdatePrompt(Box::new(prompt));
        }
        self.dirty = true;
        Vec::new()
    }

    fn handle_update_prompt_mouse(
        &mut self,
        client_id: ClientId,
        prompt: UpdatePromptState,
        ev: MouseEvent,
    ) -> Vec<CoreEffect> {
        let hitboxes = self
            .clients
            .get(&client_id)
            .map(|c| c.modal_hitboxes.clone())
            .unwrap_or_default();
        if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
            if let Some(hit) = hitboxes
                .rows
                .iter()
                .find(|r| ev.row == r.row && ev.col >= r.x_start && ev.col < r.x_end)
            {
                return self.activate_update_prompt_button(client_id, prompt, hit.item_index);
            }
            if hitboxes
                .panel_rect
                .is_some_and(|r| !r.contains(ev.col, ev.row))
            {
                return match prompt.phase {
                    UpdatePromptPhase::Confirm { .. } => {
                        self.activate_update_prompt_button(client_id, prompt, 1)
                    }
                    UpdatePromptPhase::Installing => {
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.mode = ClientMode::Normal;
                            c.toast = Some(format!(
                                "Updating to v{} in background...",
                                prompt.info.latest_version
                            ));
                        }
                        self.dirty = true;
                        Vec::new()
                    }
                    UpdatePromptPhase::Error { .. } => {
                        self.activate_update_prompt_button(client_id, prompt, 1)
                    }
                };
            }
        }
        Vec::new()
    }

    fn activate_update_prompt_button(
        &mut self,
        client_id: ClientId,
        mut prompt: UpdatePromptState,
        button_index: usize,
    ) -> Vec<CoreEffect> {
        match prompt.phase {
            UpdatePromptPhase::Confirm { .. } => match button_index {
                // 0 = Update now
                0 => {
                    let info = prompt.info.clone();
                    prompt.phase = UpdatePromptPhase::Installing;
                    self.update_installing = true;
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::UpdatePrompt(Box::new(prompt));
                    }
                    self.dirty = true;
                    vec![CoreEffect::InstallUpdate {
                        info: Box::new(info),
                    }]
                }
                // 1 = Later
                1 => {
                    let leader = self.config.keys.leader_label.clone();
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        c.toast = Some(format!(
                            "Update v{} deferred · {leader} → Check for updates",
                            prompt.info.latest_version
                        ));
                    }
                    self.dirty = true;
                    Vec::new()
                }
                // 2 = Skip this version
                _ => {
                    let tag = prompt.info.tag.clone();
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        c.toast = Some(format!("Skipped update {tag}"));
                    }
                    self.dirty = true;
                    vec![CoreEffect::SkipUpdateVersion { tag }]
                }
            },
            UpdatePromptPhase::Installing => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                    c.toast = Some(format!(
                        "Updating to v{} in background...",
                        prompt.info.latest_version
                    ));
                }
                self.dirty = true;
                Vec::new()
            }
            UpdatePromptPhase::Error { .. } => match button_index {
                // 0 = Retry
                0 => {
                    let info = prompt.info.clone();
                    prompt.phase = UpdatePromptPhase::Installing;
                    self.update_installing = true;
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::UpdatePrompt(Box::new(prompt));
                    }
                    self.dirty = true;
                    vec![CoreEffect::InstallUpdate {
                        info: Box::new(info),
                    }]
                }
                // 1 = Close
                _ => {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                    Vec::new()
                }
            },
        }
    }

    pub fn set_client_toast(&mut self, client_id: ClientId, msg: String) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.toast = Some(msg);
            self.dirty = true;
        }
    }

    pub fn broadcast_toast(&mut self, msg: &str) {
        for c in self.clients.values_mut() {
            c.toast = Some(msg.to_string());
        }
        self.dirty = true;
    }

    fn focused_pane_for_client(&self, client_id: ClientId) -> Option<PaneId> {
        let client = self.clients.get(&client_id)?;
        let session = self.sessions.get(&client.session_id)?;
        let tab = session.tabs.get(client.active_tab)?;
        Some(tab.focused_pane())
    }

    fn forward_key_to_focused_pane(
        &mut self,
        client_id: ClientId,
        key: &KeyEvent,
    ) -> Vec<CoreEffect> {
        let Some(pid) = self.focused_pane_for_client(client_id) else {
            return Vec::new();
        };
        let Some(pane) = self.panes.get_mut(&pid) else {
            return Vec::new();
        };
        if pane.backend.display_offset() > 0 {
            pane.backend.reset_scroll();
            self.dirty = true;
        }
        pane.has_bell = false;
        let modes = pane.backend.modes();
        let bytes = encode_key_to_pty(key, modes);
        if bytes.is_empty() {
            Vec::new()
        } else {
            vec![CoreEffect::WritePty {
                pane_id: pid,
                bytes,
            }]
        }
    }

    fn handle_palette_key(
        &mut self,
        client_id: ClientId,
        mut palette: PaletteState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        // Pressing Ctrl+Space again toggles the palette closed cleanly.
        if self.config.keys.leader_opens_palette && self.config.keys.is_leader(&key) {
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.mode = ClientMode::Normal;
            }
            self.dirty = true;
            return Vec::new();
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('c') if key.modifiers.ctrl => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('u') if key.modifiers.ctrl => {
                palette.query.clear();
                palette.selected = 0;
                palette.clamp_selection();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Up => {
                let len = palette.filtered().len();
                if len > 0 {
                    palette.selected = if palette.selected == 0 {
                        len - 1
                    } else {
                        palette.selected - 1
                    };
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Down => {
                let len = palette.filtered().len();
                if len > 0 {
                    palette.selected = (palette.selected + 1) % len;
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::PageUp => {
                palette.selected = palette.selected.saturating_sub(6);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::PageDown => {
                let len = palette.filtered().len();
                if len > 0 {
                    palette.selected = (palette.selected + 6).min(len - 1);
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Home => {
                palette.selected = 0;
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::End => {
                let len = palette.filtered().len();
                if len > 0 {
                    palette.selected = len - 1;
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('p') if key.modifiers.ctrl => {
                palette.selected = palette.selected.saturating_sub(1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('n') if key.modifiers.ctrl => {
                let len = palette.filtered().len();
                if len > 0 {
                    palette.selected = (palette.selected + 1).min(len - 1);
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Enter => {
                let chosen = palette.filtered().get(palette.selected).map(|i| i.action.clone());
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                if let Some(action) = chosen {
                    self.execute_action(client_id, action)
                } else {
                    Vec::new()
                }
            }
            KeyCode::Backspace => {
                palette.query.pop();
                palette.clamp_selection();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                let c_out = if key.modifiers.shift {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                palette.query.push(c_out);
                palette.selected = 0;
                palette.clamp_selection();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_rename_session_key(
        &mut self,
        client_id: ClientId,
        mut rename: RenameSessionState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        match key.code {
            KeyCode::Esc => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Char('c') if key.modifiers.ctrl => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Enter => {
                let trimmed = rename.input.trim().to_string();
                let Some(sid) = self.clients.get(&client_id).map(|c| c.session_id) else {
                    return Vec::new();
                };
                if trimmed.is_empty() {
                    rename.error = Some("Session name cannot be empty".to_string());
                } else if self
                    .sessions
                    .values()
                    .any(|s| s.id != sid && s.name == trimmed)
                {
                    rename.error = Some(format!("Session '{trimmed}' already exists"));
                } else {
                    if let Some(s) = self.sessions.get_mut(&sid) {
                        s.name = trimmed.clone();
                    }
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        c.toast = Some(format!("Renamed session to '{trimmed}'"));
                    }
                    self.dirty = true;
                    return Vec::new();
                }
            }
            KeyCode::Backspace => {
                rename.input.pop();
                rename.error = None;
            }
            KeyCode::Char('u') if key.modifiers.ctrl => {
                rename.input.clear();
                rename.error = None;
            }
            KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                let c_out = if key.modifiers.shift {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                rename.input.push(c_out);
                rename.error = None;
            }
            _ => {}
        }

        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::RenameSession(rename);
        }
        self.dirty = true;
        Vec::new()
    }

    fn handle_rename_tab_key(
        &mut self,
        client_id: ClientId,
        mut rename: RenameTabState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        match key.code {
            KeyCode::Esc => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Char('c') if key.modifiers.ctrl => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Enter => {
                let trimmed = rename.input.trim().to_string();
                let Some((sid, tab_idx)) = self
                    .clients
                    .get(&client_id)
                    .map(|c| (c.session_id, c.active_tab))
                else {
                    return Vec::new();
                };
                if trimmed.is_empty() {
                    rename.error = Some("Tab name cannot be empty".to_string());
                } else {
                    if let Some(s) = self.sessions.get_mut(&sid)
                        && let Some(t) = s.tabs.get_mut(tab_idx)
                    {
                        t.name = trimmed.clone();
                    }
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        c.toast = Some(format!("Renamed tab to '{trimmed}'"));
                    }
                    self.dirty = true;
                    return Vec::new();
                }
            }
            KeyCode::Backspace => {
                rename.input.pop();
                rename.error = None;
            }
            KeyCode::Char('u') if key.modifiers.ctrl => {
                rename.input.clear();
                rename.error = None;
            }
            KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                let c_out = if key.modifiers.shift {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                rename.input.push(c_out);
                rename.error = None;
            }
            _ => {}
        }

        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::RenameTab(rename);
        }
        self.dirty = true;
        Vec::new()
    }

    fn handle_set_cwd_key(
        &mut self,
        client_id: ClientId,
        mut prompt: SetCwdState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        let mut input_changed = false;
        match key.code {
            KeyCode::Esc => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Char('c') if key.modifiers.ctrl => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Up | KeyCode::BackTab => {
                prompt.move_selection(-1);
            }
            KeyCode::Down => {
                prompt.move_selection(1);
            }
            KeyCode::Char('p') if key.modifiers.ctrl => {
                prompt.move_selection(-1);
            }
            KeyCode::Char('n') if key.modifiers.ctrl => {
                prompt.move_selection(1);
            }
            KeyCode::Tab => {
                if let Some(completed) = prompt.tab_completion() {
                    prompt.input = completed;
                    prompt.selected = None;
                    prompt.error = None;
                    input_changed = true;
                }
            }
            KeyCode::Right => {
                if let Some(full) = prompt.ghost_full_path() {
                    prompt.input = full;
                    prompt.selected = None;
                    prompt.error = None;
                    input_changed = true;
                }
            }
            KeyCode::Enter => {
                let chosen = prompt
                    .selected
                    .and_then(|i| prompt.suggestions.get(i))
                    .map(|s| s.path.clone())
                    .unwrap_or_else(|| prompt.input.trim().to_string());
                if chosen.is_empty() {
                    prompt.error = Some("Directory path cannot be empty".to_string());
                } else if let Some(pane_id) = self.focused_pane_for_client(client_id) {
                    prompt.error = None;
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::SetCwd(prompt);
                    }
                    self.dirty = true;
                    return vec![CoreEffect::SetPaneCwd {
                        client_id,
                        pane_id,
                        path: chosen,
                    }];
                } else {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                    return Vec::new();
                }
            }
            KeyCode::Backspace => {
                if prompt.input.pop().is_some() {
                    input_changed = true;
                }
                prompt.selected = None;
                prompt.error = None;
            }
            KeyCode::Char('u') if key.modifiers.ctrl => {
                if !prompt.input.is_empty() {
                    prompt.input.clear();
                    input_changed = true;
                }
                prompt.selected = None;
                prompt.error = None;
            }
            KeyCode::Char('w') if key.modifiers.ctrl => {
                let prev_len = prompt.input.len();
                while prompt.input.ends_with('/') {
                    prompt.input.pop();
                }
                while let Some(ch) = prompt.input.chars().last() {
                    if ch == '/' {
                        break;
                    }
                    prompt.input.pop();
                }
                if prompt.input.len() != prev_len {
                    input_changed = true;
                }
                prompt.selected = None;
                prompt.error = None;
            }
            KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                let c_out = if key.modifiers.shift {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                prompt.input.push(c_out);
                prompt.selected = None;
                prompt.error = None;
                input_changed = true;
            }
            _ => {}
        }

        let updated_input = prompt.input.clone();
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::SetCwd(prompt);
        }
        self.dirty = true;
        if input_changed
            && let Some(pane_id) = self.focused_pane_for_client(client_id)
        {
            return vec![CoreEffect::QueryCwdSuggestions {
                client_id,
                pane_id,
                input: updated_input,
            }];
        }
        Vec::new()
    }

    fn handle_set_cwd_mouse(
        &mut self,
        client_id: ClientId,
        mut prompt: SetCwdState,
        ev: MouseEvent,
    ) -> Vec<CoreEffect> {
        let hitboxes = self
            .clients
            .get(&client_id)
            .map(|c| c.modal_hitboxes.clone())
            .unwrap_or_default();
        match ev.kind {
            MouseEventKind::ScrollUp => {
                prompt.move_selection(-1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SetCwd(prompt);
                }
                self.dirty = true;
            }
            MouseEventKind::ScrollDown => {
                prompt.move_selection(1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SetCwd(prompt);
                }
                self.dirty = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = hitboxes
                    .rows
                    .iter()
                    .find(|r| ev.row == r.row && ev.col >= r.x_start && ev.col < r.x_end)
                {
                    if let Some(item) = prompt.suggestions.get(hit.item_index)
                        && let Some(pane_id) = self.focused_pane_for_client(client_id)
                    {
                        let chosen = item.path.clone();
                        prompt.input = chosen.clone();
                        prompt.selected = None;
                        prompt.error = None;
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.mode = ClientMode::SetCwd(prompt);
                        }
                        self.dirty = true;
                        return vec![CoreEffect::SetPaneCwd {
                            client_id,
                            pane_id,
                            path: chosen,
                        }];
                    }
                } else if hitboxes
                    .panel_rect
                    .is_some_and(|r| !r.contains(ev.col, ev.row))
                {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_switcher_key(
        &mut self,
        client_id: ClientId,
        mut switcher: SwitcherState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        if self.config.keys.lookup_direct(&key) == Some(&Action::ToggleSessionSwitcher) {
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.mode = ClientMode::Normal;
            }
            self.dirty = true;
            return Vec::new();
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('c') if key.modifiers.ctrl => {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('u') if key.modifiers.ctrl => {
                switcher.query.clear();
                switcher.selected = 0;
                switcher.scroll_offset = 0;
                switcher.clamp_selection();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Up | KeyCode::BackTab => {
                let total = switcher.total_rows();
                if total > 0 {
                    switcher.selected = if switcher.selected == 0 {
                        total - 1
                    } else {
                        switcher.selected - 1
                    };
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('p') if key.modifiers.ctrl => {
                let total = switcher.total_rows();
                if total > 0 {
                    switcher.selected = if switcher.selected == 0 {
                        total - 1
                    } else {
                        switcher.selected - 1
                    };
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Down | KeyCode::Tab => {
                let total = switcher.total_rows();
                if total > 0 {
                    switcher.selected = (switcher.selected + 1) % total;
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char('n') if key.modifiers.ctrl => {
                let total = switcher.total_rows();
                if total > 0 {
                    switcher.selected = (switcher.selected + 1) % total;
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Home => {
                switcher.selected = 0;
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::End => {
                let total = switcher.total_rows();
                if total > 0 {
                    switcher.selected = total - 1;
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Enter => {
                let matched = switcher.filtered();
                let action = if let Some(s) = matched.get(switcher.selected) {
                    Some(Action::SwitchSession(s.name.clone()))
                } else if !switcher.query.trim().is_empty() {
                    Some(Action::NewSession(Some(switcher.query.trim().to_string())))
                } else {
                    None
                };
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                if let Some(act) = action {
                    self.execute_action(client_id, act)
                } else {
                    Vec::new()
                }
            }
            KeyCode::Backspace => {
                switcher.query.pop();
                switcher.scroll_offset = 0;
                switcher.clamp_selection();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                let c_out = if key.modifiers.shift {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                switcher.query.push(c_out);
                switcher.selected = 0;
                switcher.scroll_offset = 0;
                switcher.clamp_selection();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_palette_mouse(
        &mut self,
        client_id: ClientId,
        mut palette: PaletteState,
        ev: MouseEvent,
    ) -> Vec<CoreEffect> {
        let hitboxes = self
            .clients
            .get(&client_id)
            .map(|c| c.modal_hitboxes.clone())
            .unwrap_or_default();
        match ev.kind {
            MouseEventKind::ScrollUp => {
                palette.selected = palette.selected.saturating_sub(1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
            }
            MouseEventKind::ScrollDown => {
                let len = palette.filtered().len();
                if len > 0 {
                    palette.selected = (palette.selected + 1).min(len - 1);
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::CommandPalette(palette);
                }
                self.dirty = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = hitboxes
                    .rows
                    .iter()
                    .find(|r| ev.row == r.row && ev.col >= r.x_start && ev.col < r.x_end)
                {
                    let chosen = palette
                        .filtered()
                        .get(hit.item_index)
                        .map(|i| i.action.clone());
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                    if let Some(action) = chosen {
                        return self.execute_action(client_id, action);
                    }
                } else if hitboxes
                    .panel_rect
                    .is_some_and(|r| !r.contains(ev.col, ev.row))
                {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_switcher_mouse(
        &mut self,
        client_id: ClientId,
        mut switcher: SwitcherState,
        ev: MouseEvent,
    ) -> Vec<CoreEffect> {
        let hitboxes = self
            .clients
            .get(&client_id)
            .map(|c| c.modal_hitboxes.clone())
            .unwrap_or_default();
        match ev.kind {
            MouseEventKind::Moved => {
                if let Some(hit) = hitboxes
                    .rows
                    .iter()
                    .find(|r| ev.row == r.row && ev.col >= r.x_start && ev.col < r.x_end)
                    && switcher.selected != hit.item_index
                {
                    switcher.selected = hit.item_index;
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::SessionSwitcher(switcher);
                    }
                    self.dirty = true;
                }
            }
            MouseEventKind::ScrollUp => {
                switcher.selected = switcher.selected.saturating_sub(1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
            }
            MouseEventKind::ScrollDown => {
                let total = switcher.total_rows();
                if total > 0 {
                    switcher.selected = (switcher.selected + 1).min(total - 1);
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::SessionSwitcher(switcher);
                }
                self.dirty = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = hitboxes
                    .rows
                    .iter()
                    .find(|r| ev.row == r.row && ev.col >= r.x_start && ev.col < r.x_end)
                {
                    let matched = switcher.filtered();
                    let action = if let Some(s) = matched.get(hit.item_index) {
                        Some(Action::SwitchSession(s.name.clone()))
                    } else if !switcher.query.trim().is_empty() {
                        Some(Action::NewSession(Some(switcher.query.trim().to_string())))
                    } else {
                        None
                    };
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                    if let Some(act) = action {
                        return self.execute_action(client_id, act);
                    }
                } else if hitboxes
                    .panel_rect
                    .is_some_and(|r| !r.contains(ev.col, ev.row))
                {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                    }
                    self.dirty = true;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn apply_config_draft(&mut self, draft: &ConfigFile) -> Result<Vec<CoreEffect>, String> {
        let new_cfg = Config::from_file(draft.clone(), self.config.source_path.clone())
            .map_err(|e| e.to_string())?;
        Ok(self.update_config(new_cfg))
    }

    fn handle_config_panel_key(
        &mut self,
        client_id: ClientId,
        mut panel: ConfigPanelState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        let mut effects = Vec::new();

        // Inline text input mode for Shell / LeaderKey / PassthroughLock.
        if panel.editing_text.is_some() {
            match key.code {
                KeyCode::Esc => {
                    panel.editing_text = None;
                    panel.status = None;
                }
                KeyCode::Enter => match panel.commit_text_edit() {
                    Ok(true) => match self.apply_config_draft(&panel.draft) {
                        Ok(eff) => effects.extend(eff),
                        Err(msg) => panel.status = Some((msg, true)),
                    },
                    Ok(false) => {}
                    Err(msg) => {
                        panel.status = Some((msg, true));
                    }
                },
                KeyCode::Backspace => {
                    if let Some(buf) = &mut panel.editing_text {
                        buf.pop();
                    }
                }
                KeyCode::Char('u') if key.modifiers.ctrl => {
                    if let Some(buf) = &mut panel.editing_text {
                        buf.clear();
                    }
                }
                KeyCode::Char('c') if key.modifiers.ctrl => {
                    panel.editing_text = None;
                    panel.status = None;
                }
                KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                    let c_out = if key.modifiers.shift {
                        ch.to_ascii_uppercase()
                    } else {
                        ch
                    };
                    if let Some(buf) = &mut panel.editing_text {
                        buf.push(c_out);
                    }
                }
                _ => {}
            }
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.mode = ClientMode::ConfigPanel(Box::new(panel));
            }
            self.dirty = true;
            return effects;
        }

        match key.code {
            KeyCode::Char('c') if key.modifiers.ctrl => {
                if panel.dirty
                    && let Ok(eff) = self.apply_config_draft(&panel.original)
                {
                    effects.extend(eff);
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                    if panel.dirty {
                        c.toast = Some("Config changes discarded".to_string());
                    }
                }
                self.dirty = true;
                return effects;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                let is_wizard = panel.first_launch_wizard;
                let save = (panel.dirty || is_wizard).then_some(panel.draft);
                let leader = self.config.keys.leader_label.clone();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                    if is_wizard {
                        c.toast = Some(format!("Setup saved! Press {leader} for commands"));
                    } else if save.is_some() {
                        c.toast = Some("Config saved".to_string());
                    }
                }
                if let Some(file) = save {
                    effects.push(CoreEffect::SaveConfig(Box::new(file)));
                }
                self.dirty = true;
                return effects;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                panel.move_selection(-1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                panel.move_selection(1);
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if panel.step_field(-1) {
                    match self.apply_config_draft(&panel.draft) {
                        Ok(eff) => effects.extend(eff),
                        Err(msg) => panel.status = Some((msg, true)),
                    }
                }
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => {
                if panel.step_field(1) {
                    match self.apply_config_draft(&panel.draft) {
                        Ok(eff) => effects.extend(eff),
                        Err(msg) => panel.status = Some((msg, true)),
                    }
                }
            }
            KeyCode::Enter => {
                if panel.current_field().is_text() {
                    panel.begin_text_edit();
                } else if panel.step_field(1) {
                    match self.apply_config_draft(&panel.draft) {
                        Ok(eff) => effects.extend(eff),
                        Err(msg) => panel.status = Some((msg, true)),
                    }
                }
            }
            KeyCode::Char('s') => {
                match self.apply_config_draft(&panel.draft) {
                    Ok(eff) => {
                        effects.extend(eff);
                        effects.push(CoreEffect::SaveConfig(Box::new(panel.draft.clone())));
                        if panel.first_launch_wizard {
                            let leader = self.config.keys.leader_label.clone();
                            if let Some(c) = self.clients.get_mut(&client_id) {
                                c.mode = ClientMode::Normal;
                                c.toast = Some(format!(
                                    "Setup saved! Press {leader} for commands"
                                ));
                            }
                            self.dirty = true;
                            return effects;
                        }
                        panel.original = panel.draft.clone();
                        panel.dirty = false;
                        panel.status = Some(("Saved to ~/.config/paneo/config.toml".into(), false));
                    }
                    Err(msg) => {
                        panel.status = Some((msg, true));
                    }
                }
            }
            KeyCode::Char('u') | KeyCode::Char('r') => {
                panel.draft = panel.original.clone();
                panel.dirty = false;
                if let Ok(eff) = self.apply_config_draft(&panel.draft) {
                    effects.extend(eff);
                }
                panel.status = Some(("Reverted unsaved changes".into(), false));
            }
            _ => {}
        }

        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::ConfigPanel(Box::new(panel));
        }
        self.dirty = true;
        effects
    }

    fn handle_config_panel_mouse(
        &mut self,
        client_id: ClientId,
        mut panel: ConfigPanelState,
        ev: MouseEvent,
    ) -> Vec<CoreEffect> {
        let hitboxes = self
            .clients
            .get(&client_id)
            .map(|c| c.config_hitboxes.clone())
            .unwrap_or_default();
        let mut effects = Vec::new();

        match ev.kind {
            MouseEventKind::ScrollUp => {
                panel.editing_text = None;
                panel.move_selection(-1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::ConfigPanel(Box::new(panel));
                }
                self.dirty = true;
            }
            MouseEventKind::ScrollDown => {
                panel.editing_text = None;
                panel.move_selection(1);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::ConfigPanel(Box::new(panel));
                }
                self.dirty = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(row_hit) = hitboxes
                    .rows
                    .iter()
                    .find(|r| ev.row == r.row && ev.col >= r.x_start && ev.col < r.x_end)
                {
                    let was_selected = panel.selected == row_hit.field_index;
                    panel.editing_text = None;
                    panel.selected = row_hit.field_index;
                    if panel.current_field().is_text() {
                        if was_selected {
                            panel.begin_text_edit();
                        }
                    } else if panel.step_field(1) {
                        match self.apply_config_draft(&panel.draft) {
                            Ok(eff) => effects.extend(eff),
                            Err(msg) => panel.status = Some((msg, true)),
                        }
                    }
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::ConfigPanel(Box::new(panel));
                    }
                    self.dirty = true;
                } else if hitboxes
                    .panel_rect
                    .is_some_and(|r| !r.contains(ev.col, ev.row))
                {
                    // Click outside panel closes and auto-saves any unsaved changes (or first-launch wizard).
                    let is_wizard = panel.first_launch_wizard;
                    let save = (panel.dirty || is_wizard).then_some(panel.draft);
                    let leader = self.config.keys.leader_label.clone();
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::Normal;
                        if is_wizard {
                            c.toast =
                                Some(format!("Setup saved! Press {leader} for commands"));
                        } else if save.is_some() {
                            c.toast = Some("Config saved".to_string());
                        }
                    }
                    if let Some(file) = save {
                        effects.push(CoreEffect::SaveConfig(Box::new(file)));
                    }
                    self.dirty = true;
                }
            }
            _ => {}
        }
        effects
    }

    fn handle_copy_mode_key(
        &mut self,
        client_id: ClientId,
        mut cm: CopyModeState,
        key: KeyEvent,
    ) -> Vec<CoreEffect> {
        let Some(pid) = self.focused_pane_for_client(client_id) else {
            return Vec::new();
        };
        let Some(pane) = self.panes.get_mut(&pid) else {
            return Vec::new();
        };
        let size = pane.backend.size();
        let max_col = size.cols.saturating_sub(1);
        let max_row = size.rows.saturating_sub(1);
        cm.cursor_col = cm.cursor_col.min(max_col);
        cm.cursor_row = cm.cursor_row.min(max_row);

        // Search input sub-mode inside copy mode.
        if let Some(mut query) = cm.search_input.take() {
            match key.code {
                KeyCode::Esc => {
                    cm.search_input = None;
                }
                KeyCode::Enter => {
                    if !query.is_empty() {
                        jump_to_search_match(pane, &mut cm, &query, true);
                        cm.last_search = Some(query);
                    }
                }
                KeyCode::Backspace => {
                    query.pop();
                    cm.search_input = Some(query);
                }
                KeyCode::Char('u') if key.modifiers.ctrl => {
                    query.clear();
                    cm.search_input = Some(query);
                }
                KeyCode::Char('c') if key.modifiers.ctrl => {
                    cm.search_input = None;
                }
                KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
                    let c_out = if key.modifiers.shift {
                        ch.to_ascii_uppercase()
                    } else {
                        ch
                    };
                    query.push(c_out);
                    cm.search_input = Some(query);
                }
                _ => {
                    cm.search_input = Some(query);
                }
            }
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.mode = ClientMode::CopyMode(cm);
            }
            self.dirty = true;
            return Vec::new();
        }

        let plain = !key.modifiers.ctrl && !key.modifiers.alt;
        let mut effects = Vec::new();
        match key.code {
            KeyCode::Esc => {
                pane.backend.reset_scroll();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Char('q') if plain => {
                pane.backend.reset_scroll();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Char('c') if key.modifiers.ctrl => {
                pane.backend.reset_scroll();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                }
                self.dirty = true;
                return Vec::new();
            }
            KeyCode::Left => {
                cm.cursor_col = cm.cursor_col.saturating_sub(1);
            }
            KeyCode::Char('h') if plain => {
                cm.cursor_col = cm.cursor_col.saturating_sub(1);
            }
            KeyCode::Right => {
                cm.cursor_col = (cm.cursor_col + 1).min(max_col);
            }
            KeyCode::Char('l') if plain => {
                cm.cursor_col = (cm.cursor_col + 1).min(max_col);
            }
            KeyCode::Up => {
                if cm.cursor_row > 0 {
                    cm.cursor_row -= 1;
                } else {
                    pane.backend.scroll_display(1);
                }
            }
            KeyCode::Char('k') if plain => {
                if cm.cursor_row > 0 {
                    cm.cursor_row -= 1;
                } else {
                    pane.backend.scroll_display(1);
                }
            }
            KeyCode::Down => {
                if cm.cursor_row < max_row {
                    cm.cursor_row += 1;
                } else {
                    pane.backend.scroll_display(-1);
                }
            }
            KeyCode::Char('j') if plain => {
                if cm.cursor_row < max_row {
                    cm.cursor_row += 1;
                } else {
                    pane.backend.scroll_display(-1);
                }
            }
            KeyCode::Char('u') if key.modifiers.ctrl => {
                pane.backend.scroll_display((size.rows / 2).max(1) as i32);
            }
            KeyCode::Char('d') if key.modifiers.ctrl => {
                pane.backend.scroll_display(-((size.rows / 2).max(1) as i32));
            }
            KeyCode::PageUp => {
                pane.backend.scroll_display(size.rows.max(1) as i32);
            }
            KeyCode::PageDown => {
                pane.backend.scroll_display(-(size.rows.max(1) as i32));
            }
            KeyCode::Char('G') if plain => {
                pane.backend.reset_scroll();
                cm.cursor_row = max_row;
            }
            KeyCode::Char('g') if plain && key.modifiers.shift => {
                pane.backend.reset_scroll();
                cm.cursor_row = max_row;
            }
            KeyCode::Char('g') if plain => {
                let hist = pane.backend.history_lines() as i32;
                pane.backend.scroll_display(hist);
                cm.cursor_row = 0;
            }
            KeyCode::Home => {
                cm.cursor_col = 0;
            }
            KeyCode::Char('0') if plain => {
                cm.cursor_col = 0;
            }
            KeyCode::End => {
                cm.cursor_col = max_col;
            }
            KeyCode::Char('$') if plain => {
                cm.cursor_col = max_col;
            }
            KeyCode::Char('/') if plain => {
                cm.search_input = Some(String::new());
            }
            KeyCode::Char('N') if plain => {
                if let Some(q) = cm.last_search.clone() {
                    jump_to_search_match(pane, &mut cm, &q, false);
                }
            }
            KeyCode::Char('n') if plain && key.modifiers.shift => {
                if let Some(q) = cm.last_search.clone() {
                    jump_to_search_match(pane, &mut cm, &q, false);
                }
            }
            KeyCode::Char('n') if plain => {
                if let Some(q) = cm.last_search.clone() {
                    jump_to_search_match(pane, &mut cm, &q, true);
                }
            }
            KeyCode::Char('v') | KeyCode::Char(' ') if plain => {
                if cm.anchor.is_some() {
                    cm.anchor = None;
                } else {
                    let top_abs = pane
                        .backend
                        .history_lines()
                        .saturating_sub(pane.backend.display_offset());
                    cm.anchor = Some((top_abs + cm.cursor_row as usize, cm.cursor_col));
                }
            }
            KeyCode::Char('o') if plain => {
                let found = pane
                    .backend
                    .link_at(cm.cursor_col, cm.cursor_row)
                    .or_else(|| pane.backend.first_link_on_row(cm.cursor_row));
                if let Some(link) = found {
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        c.mode = ClientMode::CopyMode(cm);
                    }
                    return self.open_link_for_client(client_id, link.url);
                } else if let Some(c) = self.clients.get_mut(&client_id) {
                    c.toast = Some("No link on current line".to_string());
                }
            }
            KeyCode::Enter => {
                let trim = self.config.general.trim_copied_whitespace;
                let yanked = format_copied_text(extract_copy_selection(pane, &cm), trim);
                pane.backend.reset_scroll();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                    if !yanked.is_empty() {
                        c.toast = Some(format!(
                            "Copied {} chars to clipboard",
                            yanked.chars().count()
                        ));
                    }
                }
                if !yanked.is_empty() {
                    effects.push(CoreEffect::Passthrough {
                        client_id,
                        event: PassthroughEvent::Osc52Clipboard {
                            selection: "c".to_string(),
                            data_base64: base64_encode(yanked.as_bytes()),
                        },
                    });
                }
                self.dirty = true;
                return effects;
            }
            KeyCode::Char('y') if plain => {
                let trim = self.config.general.trim_copied_whitespace;
                let yanked = format_copied_text(extract_copy_selection(pane, &cm), trim);
                pane.backend.reset_scroll();
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.mode = ClientMode::Normal;
                    if !yanked.is_empty() {
                        c.toast = Some(format!(
                            "Copied {} chars to clipboard",
                            yanked.chars().count()
                        ));
                    }
                }
                if !yanked.is_empty() {
                    effects.push(CoreEffect::Passthrough {
                        client_id,
                        event: PassthroughEvent::Osc52Clipboard {
                            selection: "c".to_string(),
                            data_base64: base64_encode(yanked.as_bytes()),
                        },
                    });
                }
                self.dirty = true;
                return effects;
            }
            _ => {}
        }

        if let Some(c) = self.clients.get_mut(&client_id) {
            c.mode = ClientMode::CopyMode(cm);
        }
        self.dirty = true;
        effects
    }

    fn exit_copy_mode_if_active(&mut self, client_id: ClientId) {
        if self
            .clients
            .get(&client_id)
            .is_some_and(|c| matches!(c.mode, ClientMode::CopyMode(_)))
        {
            if let Some(pid) = self.focused_pane_for_client(client_id)
                && let Some(pane) = self.panes.get_mut(&pid)
            {
                pane.backend.reset_scroll();
            }
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.mode = ClientMode::Normal;
            }
            self.dirty = true;
        }
    }

    fn clear_pane_client_refs(&mut self, pane_id: PaneId) {
        let copy_clients_on_pane: Vec<ClientId> = self
            .clients
            .keys()
            .copied()
            .filter(|&cid| {
                self.focused_pane_for_client(cid) == Some(pane_id)
                    && matches!(self.clients[&cid].mode, ClientMode::CopyMode(_))
            })
            .collect();
        for cid in copy_clients_on_pane {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.mode = ClientMode::Normal;
            }
        }
        for c in self.clients.values_mut() {
            if c.selection.as_ref().is_some_and(|s| s.pane_id == pane_id) {
                c.selection = None;
            }
            if c.hovered_link
                .as_ref()
                .is_some_and(|hl| hl.pane_id == pane_id)
            {
                c.hovered_link = None;
            }
            if matches!(c.drag, Some(DragState::MovePane { source_pane, .. }) if source_pane == pane_id)
            {
                c.drag = None;
            }
        }
    }

    pub fn close_pane_by_id(&mut self, pane_id: PaneId) -> Vec<CoreEffect> {
        // Clear any client interaction state referencing the closing pane.
        self.clear_pane_client_refs(pane_id);

        self.panes.remove(&pane_id);
        let mut effects = vec![CoreEffect::KillPane { pane_id }];

        // Locate which session and tab owns this pane.
        let mut owner: Option<(SessionId, usize, bool)> = None;
        for (&sid, session) in &self.sessions {
            for (tidx, tab) in session.tabs.iter().enumerate() {
                if tab.floating_pane == Some(pane_id) {
                    owner = Some((sid, tidx, true));
                    break;
                }
                if tab.layout.contains(pane_id) {
                    owner = Some((sid, tidx, false));
                    break;
                }
            }
            if owner.is_some() {
                break;
            }
        }

        let Some((sid, tidx, is_floating)) = owner else {
            return effects;
        };

        let mut remove_tab = false;
        if let Some(session) = self.sessions.get_mut(&sid)
            && let Some(tab) = session.tabs.get_mut(tidx)
        {
            if is_floating {
                tab.floating_pane = None;
                tab.floating_visible = false;
                for c in self.clients.values_mut() {
                    if c.session_id == sid
                        && c.active_tab == tidx
                        && matches!(c.drag, Some(DragState::MoveFloat { .. }))
                    {
                        c.drag = None;
                    }
                }
            } else {
                if tab.zoomed_pane == Some(pane_id) {
                    tab.zoomed_pane = None;
                }
                let layout = std::mem::replace(&mut tab.layout, LayoutNode::single(0));
                let (remaining, replacement_focus) = layout.remove_pane(pane_id);
                match remaining {
                    Some(tree) => {
                        tab.layout = tree;
                        if tab.active_pane == pane_id {
                            tab.active_pane = replacement_focus
                                .or_else(|| tab.layout.pane_ids().into_iter().next())
                                .unwrap_or(0);
                        }
                    }
                    None => {
                        remove_tab = true;
                        if let Some(fp) = tab.floating_pane.take() {
                            self.panes.remove(&fp);
                            effects.push(CoreEffect::KillPane { pane_id: fp });
                        }
                    }
                }
            }
        }

        let mut remove_session = false;
        if remove_tab
            && let Some(session) = self.sessions.get_mut(&sid)
        {
            session.tabs.remove(tidx);
            if session.tabs.is_empty() {
                remove_session = true;
            } else {
                let last_idx = session.tabs.len() - 1;
                if session.active_tab > tidx {
                    session.active_tab -= 1;
                } else {
                    session.active_tab = session.active_tab.min(last_idx);
                }
                for c in self.clients.values_mut() {
                    if c.session_id == sid {
                        if c.active_tab > tidx {
                            c.active_tab -= 1;
                        } else {
                            c.active_tab = c.active_tab.min(last_idx);
                        }
                        c.prev_cells.clear();
                    }
                }
            }
        }

        if remove_session {
            self.sessions.remove(&sid);
            self.session_order.retain(|&id| id != sid);
            effects.extend(self.handle_clients_of_ended_session(sid, "session exited"));
        } else {
            // Re-sync PTY sizes for any attached client viewing this session.
            let resize_targets: Vec<(usize, Size)> = self
                .clients
                .values()
                .filter(|c| c.session_id == sid)
                .map(|c| (c.active_tab, c.size))
                .collect();
            for (c_tab, c_size) in resize_targets {
                effects.extend(self.sync_layout_sizes(sid, c_tab, c_size));
            }
        }

        self.dirty = true;
        effects
    }

    fn visible_tiled_rects(
        &self,
        session_id: SessionId,
        tab_idx: usize,
        work: Rect,
    ) -> Vec<(PaneId, Rect)> {
        let Some(tab) = self
            .sessions
            .get(&session_id)
            .and_then(|s| s.tabs.get(tab_idx))
        else {
            return Vec::new();
        };
        if let Some(zoom_pid) = tab.zoomed_pane {
            vec![(zoom_pid, work)]
        } else {
            tab.layout.compute_rects(work, self.tiled_gap())
        }
    }

    fn find_divider_hit(
        &self,
        session_id: SessionId,
        tab_idx: usize,
        work: Rect,
        col: u16,
        row: u16,
    ) -> Option<DividerHit> {
        let tab = self
            .sessions
            .get(&session_id)
            .and_then(|s| s.tabs.get(tab_idx))?;
        if tab.zoomed_pane.is_some() {
            return None;
        }
        let gap = self.tiled_gap();
        let tolerance = if gap > 0 { 0 } else { 1 };
        tab.layout
            .compute_dividers(work, gap)
            .into_iter()
            .find(|d| d.hits(col, row, tolerance))
    }

    fn sync_layout_sizes(
        &mut self,
        session_id: SessionId,
        tab_idx: usize,
        screen: Size,
    ) -> Vec<CoreEffect> {
        let work = workspace_rect(screen, self.config.general.status_bar);
        let gap = self.tiled_gap();
        let mut target_sizes: Vec<(PaneId, Size)> = Vec::new();

        if let Some(tab) = self
            .sessions
            .get(&session_id)
            .and_then(|s| s.tabs.get(tab_idx))
        {
            if let Some(zpid) = tab.zoomed_pane {
                target_sizes.push((zpid, self.tiled_inner_size(work)));
            } else {
                for (pid, rect) in tab.layout.compute_rects(work, gap) {
                    target_sizes.push((pid, self.tiled_inner_size(rect)));
                }
            }
            if let Some(fp_id) = tab.floating_pane {
                let frect = centered_float_rect(
                    work,
                    self.config.general.float_width_percent,
                    self.config.general.float_height_percent,
                );
                target_sizes.push((fp_id, pane_inner_size(frect)));
            }
        }

        let mut effects = Vec::new();
        for (pid, size) in target_sizes {
            if let Some(pane) = self.panes.get_mut(&pid)
                && pane.backend.size() != size
            {
                pane.backend.resize(size);
                effects.push(CoreEffect::ResizePty { pane_id: pid, size });
            }
        }
        effects
    }
}

fn pane_inner_size(outer: Rect) -> Size {
    let inner = outer.inner(1);
    Size {
        cols: inner.cols.max(2),
        rows: inner.rows.max(1),
    }
}

fn compute_pane_drop_preview(
    work: Rect,
    gap: u16,
    layout: &LayoutNode,
    source_pane: PaneId,
    col: u16,
    row: u16,
) -> Option<PaneDropPreview> {
    let rects = layout.compute_rects(work, gap);
    let (target_pane, rect) = rects
        .into_iter()
        .find(|&(pid, r)| pid != source_pane && r.contains(col, row))?;

    let (zone, preview_rect) = if rect.cols < 8 || rect.rows < 4 {
        (DropZone::Swap, rect)
    } else {
        let nx = (col.saturating_sub(rect.x) as f32 + 0.5) / rect.cols.max(1) as f32;
        let ny = (row.saturating_sub(rect.y) as f32 + 0.5) / rect.rows.max(1) as f32;
        let d_left = nx;
        let d_right = 1.0 - nx;
        let d_top = ny;
        let d_bottom = 1.0 - ny;
        let edge_threshold = 0.24;
        let min_d = d_left.min(d_right).min(d_top).min(d_bottom);

        if min_d >= edge_threshold {
            (DropZone::Swap, rect)
        } else if (min_d - d_left).abs() < f32::EPSILON {
            let half = (rect.cols / 2).max(2);
            (
                DropZone::Side(Direction::Left),
                Rect {
                    x: rect.x,
                    y: rect.y,
                    cols: half,
                    rows: rect.rows,
                },
            )
        } else if (min_d - d_right).abs() < f32::EPSILON {
            let half = (rect.cols / 2).max(2);
            (
                DropZone::Side(Direction::Right),
                Rect {
                    x: rect.x + rect.cols.saturating_sub(half),
                    y: rect.y,
                    cols: half,
                    rows: rect.rows,
                },
            )
        } else if (min_d - d_top).abs() < f32::EPSILON {
            let half = (rect.rows / 2).max(2);
            (
                DropZone::Side(Direction::Up),
                Rect {
                    x: rect.x,
                    y: rect.y,
                    cols: rect.cols,
                    rows: half,
                },
            )
        } else {
            let half = (rect.rows / 2).max(2);
            (
                DropZone::Side(Direction::Down),
                Rect {
                    x: rect.x,
                    y: rect.y + rect.rows.saturating_sub(half),
                    cols: rect.cols,
                    rows: half,
                },
            )
        }
    };

    Some(PaneDropPreview {
        source_pane,
        target_pane,
        zone,
        preview_rect,
    })
}

fn default_session_base_name(cwd: Option<&str>) -> String {
    if let Some(dir) = cwd {
        let home = std::env::var("HOME").ok();
        if home.as_deref() == Some(dir) {
            return "main".to_string();
        }
        if let Some(name) = Path::new(dir).file_name().and_then(|s| s.to_str()) {
            let clean: String = name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            if !clean.is_empty() && clean != "." && clean != ".." {
                return clean;
            }
        }
    }
    "main".to_string()
}

fn sanitize_single_line_paste(text: &str) -> String {
    text.chars().filter(|&c| !c.is_control()).collect()
}

fn shorten_path(path: &str) -> String {
    if let Ok(home_raw) = std::env::var("HOME") {
        let home = if home_raw == "/" {
            "/"
        } else {
            home_raw.trim_end_matches('/')
        };
        if !home.is_empty()
            && let Some(rest) = path.strip_prefix(home)
        {
            if rest.is_empty() {
                return "~".to_string();
            }
            if rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    path.to_string()
}

fn jump_to_search_match(pane: &mut Pane, cm: &mut CopyModeState, query: &str, backward: bool) {
    if query.is_empty() {
        return;
    }
    let history = pane.backend.history_lines();
    let rows = pane.backend.size().rows as usize;
    let total = history + rows;
    if total == 0 {
        return;
    }
    let needle = query.to_ascii_lowercase();
    let offset = pane.backend.display_offset();
    let cur_abs = (history.saturating_sub(offset) + cm.cursor_row as usize).min(total - 1);

    let find_col = |abs_idx: usize| -> Option<u16> {
        let grid_line = abs_idx as i32 - history as i32;
        let line = pane.backend.line_text(grid_line);
        if !line.to_ascii_lowercase().contains(&needle) {
            return None;
        }
        let spans = pane.backend.line_char_spans(grid_line);
        let span_lower: String = spans.iter().map(|s| s.ch.to_ascii_lowercase()).collect();
        let byte_idx = span_lower.find(&needle)?;
        let char_idx = span_lower[..byte_idx].chars().count();
        spans.get(char_idx).map(|s| s.col_start)
    };

    let found = if backward {
        (0..cur_abs)
            .rev()
            .chain((cur_abs..total).rev())
            .find_map(|idx| find_col(idx).map(|col| (idx, col)))
    } else {
        ((cur_abs + 1)..total)
            .chain(0..=cur_abs)
            .find_map(|idx| find_col(idx).map(|col| (idx, col)))
    };

    if let Some((target_abs, col)) = found {
        let desired_top = target_abs.saturating_sub(rows / 2).min(history);
        let desired_offset = history.saturating_sub(desired_top);
        let delta = desired_offset as i32 - offset as i32;
        if delta != 0 {
            pane.backend.scroll_display(delta);
        }
        let actual_top = history.saturating_sub(pane.backend.display_offset());
        cm.cursor_row = target_abs
            .saturating_sub(actual_top)
            .min(rows.saturating_sub(1)) as u16;
        cm.cursor_col = col.min(pane.backend.size().cols.saturating_sub(1));
    }
}

fn extract_copy_selection(pane: &Pane, cm: &CopyModeState) -> String {
    let history = pane.backend.history_lines();
    let total_lines = history + pane.backend.size().rows as usize;
    if total_lines == 0 {
        return String::new();
    }
    let top_abs = history.saturating_sub(pane.backend.display_offset());
    let cur_abs = (top_abs + cm.cursor_row as usize).min(total_lines - 1);

    let Some((anchor_abs, anchor_col)) = cm.anchor else {
        return pane.backend.line_text(cur_abs as i32 - history as i32);
    };

    extract_abs_range(pane, (anchor_abs, anchor_col), (cur_abs, cm.cursor_col))
}

fn extract_abs_range(pane: &Pane, a: (usize, u16), b: (usize, u16)) -> String {
    let history = pane.backend.history_lines();
    let total_lines = history + pane.backend.size().rows as usize;
    if total_lines == 0 {
        return String::new();
    }
    let last_line = total_lines - 1;
    let p1 = (a.0.min(last_line), a.1 as usize);
    let p2 = (b.0.min(last_line), b.1 as usize);
    let (start, end) = if p1 <= p2 { (p1, p2) } else { (p2, p1) };

    let grid_line_of = |abs_idx: usize| abs_idx as i32 - history as i32;

    if start.0 == end.0 {
        let spans = pane.backend.line_char_spans(grid_line_of(start.0));
        return slice_grid_spans(&spans, start.1, end.1 + 1);
    }

    let mut out = Vec::with_capacity(end.0 - start.0 + 1);
    let first_spans = pane.backend.line_char_spans(grid_line_of(start.0));
    out.push(slice_grid_spans(&first_spans, start.1, usize::MAX));
    for idx in (start.0 + 1)..end.0 {
        out.push(pane.backend.line_text(grid_line_of(idx)));
    }
    let last_spans = pane.backend.line_char_spans(grid_line_of(end.0));
    out.push(slice_grid_spans(&last_spans, 0, end.1 + 1));
    out.join("\n")
}

fn word_bounds_at(spans: &[GridCharSpan], col: u16) -> (u16, u16) {
    let Some(idx) = spans
        .iter()
        .position(|s| col >= s.col_start && col < s.col_end)
    else {
        return (col, col);
    };
    let is_word = |c: char| {
        !c.is_whitespace()
            && !matches!(
                c,
                '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | ',' | ';'
            )
    };
    let target_is_word = is_word(spans[idx].ch);
    let mut start = idx;
    while start > 0
        && spans[start - 1].col_end == spans[start].col_start
        && is_word(spans[start - 1].ch) == target_is_word
    {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < spans.len()
        && spans[end].col_end == spans[end + 1].col_start
        && is_word(spans[end + 1].ch) == target_is_word
    {
        end += 1;
    }
    (spans[start].col_start, spans[end].col_end.saturating_sub(1))
}

fn format_copied_text(text: String, trim_lines: bool) -> String {
    if !trim_lines {
        return text;
    }
    text.lines().map(str::trim).collect::<Vec<_>>().join("\n")
}

fn slice_grid_spans(spans: &[GridCharSpan], start_col: usize, end_col_excl: usize) -> String {
    if start_col >= end_col_excl {
        return String::new();
    }
    let mut out = String::new();
    for span in spans {
        if (span.col_start as usize) >= end_col_excl {
            break;
        }
        if (span.col_end as usize) > start_col {
            out.push(span.ch);
        }
    }
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use paneo_config::parse_key;

    #[test]
    fn session_split_float_palette_and_render() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (cid, sid, name, effects) = state
            .attach_client(Some("dev".into()), true, size, None)
            .unwrap();
        assert_eq!(name, "dev");
        assert!(effects.iter().any(|e| matches!(e, CoreEffect::SpawnPane { .. })));

        // Ctrl+Space opens Command Palette directly with Quick Actions (first item = Split right).
        assert!(state.handle_key(cid, parse_key("ctrl+space").unwrap()).is_empty());
        match &state.clients[&cid].mode {
            ClientMode::CommandPalette(p) => {
                assert_eq!(p.filtered().len(), 10);
                assert!(p.total_commands() > 20);
            }
            other => panic!("expected CommandPalette, got {other:?}"),
        }
        // Pressing Enter runs "Split pane right".
        let split_eff = state.handle_key(cid, parse_key("enter").unwrap());
        assert!(split_eff.iter().any(|e| matches!(e, CoreEffect::SpawnPane { .. })));
        assert_eq!(state.sessions[&sid].tabs[0].layout.pane_count(), 2);

        // Focus left pane with Alt+Shift+Left and resize with Ctrl+Alt+Right.
        state.handle_key(cid, parse_key("alt+shift+left").unwrap());
        state.handle_key(cid, parse_key("ctrl+alt+right").unwrap());

        // Toggle floating pane via direct chord Alt+Shift+F.
        let float_eff = state.handle_key(cid, parse_key("alt+shift+f").unwrap());
        assert!(float_eff.iter().any(|e| matches!(e, CoreEffect::SpawnPane { .. })));
        assert!(state.sessions[&sid].tabs[0].floating_visible);

        // Open command palette, type "settings" -> finds "Open config panel" via keywords.
        state.handle_key(cid, parse_key("ctrl+space").unwrap());
        for ch in "settings".chars() {
            state.handle_key(cid, parse_key(&ch.to_string()).unwrap());
        }
        if let ClientMode::CommandPalette(p) = &state.clients[&cid].mode {
            assert_eq!(p.filtered().first().map(|i| &i.action), Some(&Action::ToggleConfigPanel));
        } else {
            panic!("palette should still be open");
        }

        let frame = state.render_client(cid).unwrap();
        assert_eq!(frame.cols, 100);
        assert_eq!(frame.rows, 30);
        assert!(frame.full);
        assert_eq!(frame.dirty_rows.len(), 30);

        // Second render with no changes produces zero dirty rows!
        let frame2 = state.render_client(cid).unwrap();
        assert!(!frame2.full);
        assert!(frame2.dirty_rows.is_empty());
    }

    #[test]
    fn passthrough_lock_forwards_leader_to_pane() {
        let mut state = PaneoState::new(Config::default());
        let (cid, _sid, _name, _) = state
            .attach_client(None, true, Size { cols: 80, rows: 24 }, None)
            .unwrap();

        // Lock with F12.
        state.handle_key(cid, parse_key("f12").unwrap());
        // Pressing Ctrl+Space now goes straight to the PTY instead of entering Leader mode.
        let eff = state.handle_key(cid, parse_key("ctrl+space").unwrap());
        assert!(eff.iter().any(|e| matches!(e, CoreEffect::WritePty { bytes, .. } if bytes == &[0x00])));
        // Unlock with F12.
        state.handle_key(cid, parse_key("f12").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
    }

    #[test]
    fn default_dividers_have_zero_outer_padding_and_connected_junctions() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 101, rows: 31 };
        let (cid, sid, _, _) = state
            .attach_client(Some("tight".into()), true, size, None)
            .unwrap();

        // Single pane fills entire workspace (101 x 30 below top status bar).
        let p1 = state.sessions[&sid].tabs[0].active_pane;
        assert_eq!(state.panes[&p1].backend.size(), Size { cols: 101, rows: 30 });

        // Split right, then split the right pane down -> verify top bar on row 0 and ├ junction at (50, 16).
        state.execute_action(cid, Action::SplitRight);
        state.execute_action(cid, Action::SplitDown);
        let frame = state.render_client(cid).unwrap();
        let row1 = &frame.dirty_rows[1].cells;
        assert_eq!(row1[50].ch, '│');
        // Row 16 (workspace starts at row 1 below top status bar; horizontal divider after 15-row top pane).
        let row16 = &frame.dirty_rows[16].cells;
        assert_eq!(row16[50].ch, '├');
        assert_eq!(row16[51].ch, '─');
    }

    #[test]
    fn mouse_drag_selects_within_pane_and_copies_on_release() {
        use paneo_protocol::KeyModifiers;
        let mut state = PaneoState::new(Config::default());
        let (cid, sid, _, _) = state
            .attach_client(Some("sel".into()), true, Size { cols: 40, rows: 10 }, None)
            .unwrap();
        let pid = state.sessions[&sid].tabs[0].active_pane;
        state.feed_pty_output(pid, b"hello modern multiplexer\r\n");

        // Drag from col 6 ('m') to col 11 ('n') on screen row 1 (pane row 0 below top status bar) -> "modern"
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 11,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        let eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 11,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"modern")
        )));
    }

    #[test]
    fn trim_copied_whitespace_defaults_on_and_can_be_disabled() {
        use paneo_protocol::KeyModifiers;
        // Default config trims leading and trailing whitespace on each line.
        let mut state = PaneoState::new(Config::default());
        let (cid, sid, _, _) = state
            .attach_client(Some("trim".into()), true, Size { cols: 40, rows: 10 }, None)
            .unwrap();
        let pid = state.sessions[&sid].tabs[0].active_pane;
        state.feed_pty_output(pid, b"   first line   \r\n\t second line  \r\n");

        // Drag from (0, 1) to (20, 2) covering both indented lines (row 0 is top status bar).
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 20,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        );
        let eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 20,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"first line\nsecond line")
        )));

        // Disabling trim_copied_whitespace preserves leading indentation.
        let cfg = Config::from_toml_str("[general]\ntrim_copied_whitespace = false\n").unwrap();
        state.update_config(cfg);
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 20,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        let eff2 = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 20,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(eff2.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"   first line")
        )));

        // OSC 52 copies emitted by inner apps (like agy with mouse capture enabled) also respect
        // `trim_copied_whitespace`.
        let raw_osc52 = base64_encode(b"  indented line 1  \n    indented line 2  ");
        let osc52_seq = format!("\x1b]52;c;{raw_osc52}\x07");

        // With trim_copied_whitespace = false, indentation is preserved.
        let eff_osc_untrimmed = state.feed_pty_output(pid, osc52_seq.as_bytes());
        assert!(eff_osc_untrimmed.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"  indented line 1  \n    indented line 2  ")
        )));

        // Re-enable trim_copied_whitespace = true: leading & trailing spaces per line are trimmed.
        state.update_config(Config::default());
        let eff_osc_trimmed = state.feed_pty_output(pid, osc52_seq.as_bytes());
        assert!(eff_osc_trimmed.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"indented line 1\nindented line 2")
        )));
    }

    #[test]
    fn config_panel_live_previews_reverts_and_saves() {
        let mut state = PaneoState::new(Config::default());
        let (cid, _, _, _) = state
            .attach_client(Some("cfg".into()), true, Size { cols: 100, rows: 30 }, None)
            .unwrap();

        // Open via Alt+Shift+,.
        state.handle_key(cid, parse_key("alt+shift+,").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::ConfigPanel(_)));

        // Cycle theme preset (field 0): "adaptive" -> "dracula" live!
        state.handle_key(cid, parse_key("right").unwrap());
        assert_eq!(state.config.file.theme.preset, "dracula");

        // Move down to PaneFrames (field 1) and switch to "boxes" -> triggers PTY resize!
        state.handle_key(cid, parse_key("down").unwrap());
        let eff = state.handle_key(cid, parse_key("right").unwrap());
        assert_eq!(state.config.general.pane_frames, PaneFrames::Boxes);
        assert!(eff.iter().any(|e| matches!(e, CoreEffect::ResizePty { .. })));

        // Undo reverts both settings live.
        state.handle_key(cid, parse_key("u").unwrap());
        assert_eq!(state.config.file.theme.preset, "adaptive");
        assert_eq!(state.config.general.pane_frames, PaneFrames::Dividers);

        // Change again and press Esc -> closes panel and emits SaveConfig.
        state.handle_key(cid, parse_key("right").unwrap());
        let close_eff = state.handle_key(cid, parse_key("esc").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert!(close_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SaveConfig(f) if f.general.pane_frames == PaneFrames::Boxes
        )));
    }

    #[test]
    fn exiting_last_pane_detaches_its_client_instead_of_hijacking_other_sessions() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (c1, s1, _, _) = state
            .attach_client(Some("first".into()), true, size, None)
            .unwrap();
        let (c2, s2, _, _) = state
            .attach_client(Some("second".into()), true, size, None)
            .unwrap();
        let p2 = state.sessions[&s2].tabs[0].active_pane;

        // Simulate Ctrl+D exiting the last shell of session "second".
        let eff = state.handle_pane_exited(p2);
        assert!(eff.iter().any(|e| matches!(
            e,
            CoreEffect::DetachClient { client_id, .. } if *client_id == c2
        )));
        assert!(!state.clients.contains_key(&c2));
        // First session & client remain completely untouched.
        assert!(state.sessions.contains_key(&s1));
        assert_eq!(state.clients[&c1].session_id, s1);
    }

    #[test]
    fn first_launch_wizard_renders_welcome_and_saves_on_finish() {
        let mut state = PaneoState::new(Config::default());
        let (cid, _, _, _) = state
            .attach_client(Some("welcome".into()), true, Size { cols: 100, rows: 30 }, None)
            .unwrap();

        state.open_config_wizard(cid);
        let frame = state.render_client(cid).unwrap();
        let all_text: String = frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_text.contains("SETUP"));
        assert!(all_text.contains("Welcome to paneo"));
        assert!(all_text.contains("Pick your defaults"));

        // Pressing Esc in wizard mode saves defaults so the wizard won't reopen next launch.
        let esc_eff = state.handle_key(cid, parse_key("esc").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert!(esc_eff.iter().any(|e| matches!(e, CoreEffect::SaveConfig(_))));

        // Re-opening wizard, cycling theme, and pressing Ctrl+S saves and closes immediately.
        state.open_config_wizard(cid);
        state.handle_key(cid, parse_key("right").unwrap());
        let save_eff = state.handle_key(cid, parse_key("ctrl+s").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert!(save_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SaveConfig(f) if f.theme.preset == "dracula"
        )));
    }

    #[test]
    fn adopt_pane_supports_new_session_split_and_tab_without_spawning_shell() {
        let mut state = PaneoState::new(Config::default());
        let viewport = Size { cols: 100, rows: 30 };

        let (sid, sname, p1, _sz, eff) = state.create_adopted_pane(
            AdoptTarget::NewSession { name: None },
            viewport,
            Some("python3".into()),
            Some("/tmp".into()),
        );
        assert_eq!(sname, "python3");
        assert!(eff.is_empty());
        assert_eq!(state.session_name_for_pane(p1).as_deref(), Some("python3"));
        assert_eq!(state.panes[&p1].title.as_deref(), Some("python3"));

        let (_sid2, _sn2, p2, _sz2, eff2) = state.create_adopted_pane(
            AdoptTarget::SplitSession {
                session: sname.clone(),
                axis: SplitAxis::Vertical,
            },
            viewport,
            Some("htop".into()),
            None,
        );
        assert!(!eff2.iter().any(|e| matches!(e, CoreEffect::SpawnPane { .. })));
        assert_eq!(state.sessions[&sid].tabs[0].layout.pane_count(), 2);
        assert_eq!(state.session_name_for_pane(p2).as_deref(), Some("python3"));

        let (_sid3, _sn3, p3, _sz3, eff3) = state.create_adopted_pane(
            AdoptTarget::NewTabInSession {
                session: sname,
                tab_name: Some("logs".into()),
            },
            viewport,
            Some("tail".into()),
            None,
        );
        assert!(eff3.is_empty());
        assert_eq!(state.sessions[&sid].tabs.len(), 2);
        assert_eq!(state.sessions[&sid].tabs[1].name, "logs");
        assert_eq!(state.session_name_for_pane(p3).as_deref(), Some("python3"));
    }

    #[test]
    fn ctrl_drag_moves_floating_pane_and_reorders_tiled_panes() {
        use paneo_protocol::KeyModifiers;
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::NONE
        };
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 101, rows: 31 };
        let (cid, sid, _, _) = state
            .attach_client(Some("drag".into()), true, size, None)
            .unwrap();

        // Build 3-pane layout: Left (p1) | [TopRight (p2) / BottomRight (p3)].
        let p1 = state.sessions[&sid].tabs[0].active_pane;
        state.execute_action(cid, Action::SplitRight);
        let p2 = state.sessions[&sid].tabs[0].active_pane;
        state.execute_action(cid, Action::SplitDown);
        let p3 = state.sessions[&sid].tabs[0].active_pane;
        assert_eq!(state.sessions[&sid].tabs[0].layout.pane_ids(), vec![p1, p2, p3]);

        // 1. Ctrl + click & drag BottomRight (p3 at col 75, row 23) onto center of TopRight (p2 at col 75, row 8).
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 75,
                row: 23,
                modifiers: ctrl,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 75,
                row: 8,
                modifiers: ctrl,
            },
        );
        // Live preview frame must show the Swap badge.
        let preview_frame = state.render_client(cid).unwrap();
        let preview_text: String = preview_frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(preview_text.contains("⇄ Swap"), "expected Swap drop badge");

        let swap_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 75,
                row: 8,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(swap_eff.iter().any(|e| matches!(e, CoreEffect::ResizePty { .. })) || !swap_eff.is_empty() || state.sessions[&sid].tabs[0].layout.pane_ids() == vec![p1, p3, p2]);
        assert_eq!(state.sessions[&sid].tabs[0].layout.pane_ids(), vec![p1, p3, p2]);

        // 2. Ctrl + click & drag p3 (now TopRight at col 75, row 8) onto the left edge of p1 (col 2, row 15).
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 75,
                row: 8,
                modifiers: ctrl,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 2,
                row: 15,
                modifiers: ctrl,
            },
        );
        let dock_frame = state.render_client(cid).unwrap();
        let dock_text: String = dock_frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dock_text.contains("← Move left"), "expected Move left drop badge");

        let dock_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 2,
                row: 15,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(dock_eff.iter().any(|e| matches!(e, CoreEffect::ResizePty { .. })));
        assert_eq!(state.sessions[&sid].tabs[0].layout.pane_ids(), vec![p3, p1, p2]);

        // 3. Toggle floating scratchpad and Ctrl + drag it right/down.
        state.execute_action(cid, Action::ToggleFloat);
        assert!(state.sessions[&sid].tabs[0].floating_visible);
        assert_eq!(state.sessions[&sid].tabs[0].float_offset, (0, 0));

        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 50,
                row: 15,
                modifiers: ctrl,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 56,
                row: 18,
                modifiers: ctrl,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 56,
                row: 18,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(state.sessions[&sid].tabs[0].float_offset, (6, 3));
    }

    #[test]
    fn rename_session_via_command_palette_validates_and_updates_name() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (cid, s1, _, _) = state
            .attach_client(Some("alpha".into()), true, size, None)
            .unwrap();
        let (_s2, _) = state.create_session(Some("beta".into()), size, None);

        // Open Command Palette, search "rename", press Enter -> opens RenameSession modal.
        state.handle_key(cid, parse_key("ctrl+space").unwrap());
        for ch in "rename".chars() {
            state.handle_key(cid, parse_key(&ch.to_string()).unwrap());
        }
        state.handle_key(cid, parse_key("enter").unwrap());
        assert!(matches!(
            state.clients[&cid].mode,
            ClientMode::RenameSession(_)
        ));

        // Duplicate name shows validation error and stays in RenameSession mode.
        state.handle_key(cid, parse_key("ctrl+u").unwrap());
        for ch in "beta".chars() {
            state.handle_key(cid, parse_key(&ch.to_string()).unwrap());
        }
        state.handle_key(cid, parse_key("enter").unwrap());
        match &state.clients[&cid].mode {
            ClientMode::RenameSession(r) => assert!(r.error.is_some()),
            other => panic!("expected RenameSession with error, got {other:?}"),
        }

        // Valid unique name commits rename and exits modal.
        state.handle_key(cid, parse_key("ctrl+u").unwrap());
        for ch in "work".chars() {
            state.handle_key(cid, parse_key(&ch.to_string()).unwrap());
        }
        state.handle_key(cid, parse_key("enter").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(state.sessions[&s1].name, "work");
    }

    #[test]
    fn switching_session_and_exiting_returns_to_previous_session() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (cid, s1, _, _) = state
            .attach_client(Some("alpha".into()), true, size, None)
            .unwrap();
        let (s2, _) = state.create_session(Some("beta".into()), size, None);

        // Switch from alpha -> beta, then exit beta's last pane (Ctrl+D).
        state.execute_action(cid, Action::SwitchSession("beta".into()));
        assert_eq!(state.clients[&cid].session_id, s2);

        let p2 = state.sessions[&s2].tabs[0].active_pane;
        let eff = state.handle_pane_exited(p2);
        // Should return to alpha instead of detaching!
        assert!(!eff.iter().any(|e| matches!(e, CoreEffect::DetachClient { .. })));
        assert_eq!(state.clients[&cid].session_id, s1);

        // Now exiting alpha's last pane has no previous session left -> detaches cleanly.
        let p1 = state.sessions[&s1].tabs[0].active_pane;
        let eff2 = state.handle_pane_exited(p1);
        assert!(eff2.iter().any(|e| matches!(
            e,
            CoreEffect::DetachClient { client_id, .. } if *client_id == cid
        )));
    }

    #[test]
    fn adopt_replace_pane_replaces_fresh_single_pane_at_full_width() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 120, rows: 31 };
        let (_cid, sid, _, _) = state
            .attach_client(Some("fresh".into()), true, size, None)
            .unwrap();
        let old_pid = state.sessions[&sid].tabs[0].active_pane;
        assert!(state.is_sole_tiled_pane(old_pid));

        let (_sid2, sname, new_pid, new_size, eff) = state.create_adopted_pane(
            AdoptTarget::ReplacePane { pane_id: old_pid },
            size,
            Some("agy".into()),
            Some("/tmp".into()),
        );
        assert_eq!(sname, "fresh");
        assert_eq!(state.sessions[&sid].tabs[0].layout.pane_count(), 1);
        assert_eq!(state.sessions[&sid].tabs[0].active_pane, new_pid);
        assert_eq!(new_size, Size { cols: 120, rows: 30 });
        assert!(!state.panes.contains_key(&old_pid));
        assert!(eff.iter().any(|e| matches!(e, CoreEffect::KillPane { pane_id } if *pane_id == old_pid)));
    }

    #[test]
    fn bell_only_forwards_to_owning_session_client_not_other_windows() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (c1, s1, _, _) = state
            .attach_client(Some("win1".into()), true, size, None)
            .unwrap();
        let (c2, _s2, _, _) = state
            .attach_client(Some("win2".into()), true, size, None)
            .unwrap();
        let p1 = state.sessions[&s1].tabs[0].active_pane;

        // Ringing BEL (e.g. Tab completion in win1) must ONLY go to c1, never to c2!
        let eff = state.feed_pty_output(p1, b"\x07");
        let bell_clients: Vec<ClientId> = eff
            .iter()
            .filter_map(|e| match e {
                CoreEffect::Passthrough {
                    client_id,
                    event: PassthroughEvent::Bell,
                } => Some(*client_id),
                _ => None,
            })
            .collect();
        assert_eq!(bell_clients, vec![c1]);
        assert!(!bell_clients.contains(&c2));
    }

    #[test]
    fn update_prompt_confirms_defers_skips_and_handles_mouse_and_errors() {
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (cid, _, _, _) = state
            .attach_client(Some("main".into()), true, size, None)
            .unwrap();

        let info = UpdateInfo {
            current_version: "0.1.0-alpha.1".into(),
            latest_version: "0.1.0-alpha.2".into(),
            tag: "v0.1.0-alpha.2".into(),
            asset_url: "https://example.invalid/paneo.tar.gz".into(),
            asset_name: "paneo-v0.1.0-alpha.2-x86_64-unknown-linux-gnu.tar.gz".into(),
            sha256_url: Some("https://example.invalid/SHA256SUMS.txt".into()),
            release_url: "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.2".into(),
            notes: vec!["Fix Tab bell focus steal".into(), "Add update popup".into()],
        };

        // Never interrupt an active modal (like first-launch wizard) on background checks.
        state.open_config_wizard(cid);
        assert!(!state.notify_update_available(info.clone(), false, None));
        assert!(matches!(state.clients[&cid].mode, ClientMode::ConfigPanel(_)));

        // Close wizard -> now notify_update_available opens the confirmation popup.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(state.notify_update_available(info.clone(), false, None));
        assert!(matches!(state.clients[&cid].mode, ClientMode::UpdatePrompt(_)));

        // Render popup and verify text + 3 clickable buttons (Update now / Later / Skip version).
        let frame = state.render_client(cid).expect("frame");
        let rendered: String = frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Update Available"));
        assert!(rendered.contains("v0.1.0-alpha.2"));
        assert!(rendered.contains("Fix Tab bell focus steal"));
        assert_eq!(state.clients[&cid].modal_hitboxes.rows.len(), 3);

        // Esc defers ("Later"), and duplicate background notifications for same tag do not nag.
        let defer_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(defer_eff.is_empty());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert!(!state.notify_update_available(info.clone(), false, None));

        // Manual check (force_prompt = true) reopens popup; clicking "Skip version" emits SkipUpdateVersion.
        assert!(state.notify_update_available(info.clone(), true, Some(cid)));
        let _ = state.render_client(cid);
        let skip_btn = state.clients[&cid].modal_hitboxes.rows[2];
        let skip_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: skip_btn.x_start,
                row: skip_btn.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(skip_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SkipUpdateVersion { tag } if tag == "v0.1.0-alpha.2"
        )));
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));

        // Confirming with Enter starts install and emits CoreEffect::InstallUpdate.
        assert!(state.notify_update_available(info.clone(), true, Some(cid)));
        let install_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(install_eff.iter().any(|e| matches!(
            e,
            CoreEffect::InstallUpdate { info: i } if i.tag == "v0.1.0-alpha.2"
        )));
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::UpdatePrompt(p) if matches!(p.phase, UpdatePromptPhase::Installing)
        ));

        // Install error shows Retry / Close buttons; Enter retries cleanly.
        state.notify_update_error("network timeout".into());
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::UpdatePrompt(p)
                if matches!(&p.phase, UpdatePromptPhase::Error { message, .. } if message == "network timeout")
        ));
        let retry_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(retry_eff.iter().any(|e| matches!(
            e,
            CoreEffect::InstallUpdate { info: i } if i.tag == "v0.1.0-alpha.2"
        )));
    }

    #[test]
    fn rename_tab_and_new_direct_keybinds_work() {
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (cid, sid, _, _) = state
            .attach_client(Some("work".into()), true, size, None)
            .unwrap();

        // Create a second tab, jump back to tab 1 via Alt+1, then tab 2 via Alt+2.
        let _ = state.execute_action(cid, Action::NewTab);
        assert_eq!(state.clients[&cid].active_tab, 1);

        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('1'),
                modifiers: KeyModifiers {
                    alt: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        assert_eq!(state.clients[&cid].active_tab, 0);

        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('2'),
                modifiers: KeyModifiers {
                    alt: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        assert_eq!(state.clients[&cid].active_tab, 1);

        // Press Alt+Shift+R to open Rename Tab modal.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('R'),
                modifiers: KeyModifiers {
                    alt: true,
                    shift: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::RenameTab(_)));

        // Ctrl+U clears input; Enter rejects empty name.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('u'),
                modifiers: KeyModifiers {
                    ctrl: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::RenameTab(r) if r.error.is_some()
        ));

        // Type "api" and press Enter.
        for ch in "api".chars() {
            let _ = state.handle_key(
                cid,
                KeyEvent {
                    code: KeyCode::Char(ch),
                    modifiers: KeyModifiers::NONE,
                },
            );
        }
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(state.sessions[&sid].tabs[1].name, "api");

        // Render and double-click tab 1 in the status bar -> switches & opens Rename Tab modal.
        let _ = state.render_client(cid);
        let tab0_hb = state.clients[&cid].tab_hitboxes[0];
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            col: tab0_hb.x_start,
            row: tab0_hb.row,
            modifiers: KeyModifiers::NONE,
        };
        let _ = state.handle_mouse(cid, click);
        assert_eq!(state.clients[&cid].active_tab, 0);
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        let _ = state.handle_mouse(cid, click);
        assert!(matches!(state.clients[&cid].mode, ClientMode::RenameTab(_)));
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
            },
        );

        // Press Alt+Shift+D -> detaches cleanly.
        let detach_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('D'),
                modifiers: KeyModifiers {
                    alt: true,
                    shift: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        assert!(detach_eff.iter().any(|e| matches!(
            e,
            CoreEffect::DetachClient { client_id, .. } if *client_id == cid
        )));

        // Headless ctl rename-tab works too.
        let _ = state
            .execute_ctl_action(Some("work"), Action::RenameTab("logs".into()))
            .unwrap();
        assert_eq!(state.sessions[&sid].tabs[0].name, "logs");
    }

    #[test]
    fn double_clicking_session_title_opens_rename_session_and_update_changelog_stays_compact() {
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        let (cid, _, _, _) = state
            .attach_client(Some("backend".into()), true, size, None)
            .unwrap();

        let _ = state.render_client(cid);
        let sess_hb = state.clients[&cid]
            .session_hitbox
            .expect("session title hitbox should be populated");
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            col: sess_hb.x + 2,
            row: sess_hb.y,
            modifiers: KeyModifiers::NONE,
        };
        // Single click leaves normal mode; double click opens Rename Session modal.
        let _ = state.handle_mouse(cid, click);
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        let _ = state.handle_mouse(cid, click);
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::RenameSession(r) if r.input == "backend"
        ));
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
            },
        );

        // Update popup with many long changelog entries must stay compact and summarize overflow.
        let info = UpdateInfo {
            current_version: "0.1.0-alpha.1".into(),
            latest_version: "0.1.0-alpha.4".into(),
            tag: "v0.1.0-alpha.4".into(),
            asset_url: "https://example.invalid/paneo.tar.gz".into(),
            asset_name: "paneo-v0.1.0-alpha.4-x86_64-unknown-linux-gnu.tar.gz".into(),
            sha256_url: None,
            release_url: "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.4".into(),
            notes: vec![
                "Double-click session title to rename: click twice on the status bar badge".into(),
                "Direct keybindings for detach and essential daily actions: Alt+Shift+D, Alt+1..9, Alt+Shift+R".into(),
                "Interactive tab renaming via keyboard, double-click, or CLI".into(),
                "Fix Tab bell jumping focus across Hyprland windows".into(),
                "Extra bullet five that should fold into the + more line".into(),
                "Extra bullet six that should also fold into the + more line".into(),
            ],
        };
        assert!(state.notify_update_available(info, true, Some(cid)));
        let frame = state.render_client(cid).expect("frame");
        let panel_rect = state.clients[&cid]
            .modal_hitboxes
            .panel_rect
            .expect("update panel rect");
        // Compact card: never consumes the whole 30-row window.
        assert!(panel_rect.rows <= 16, "popup too tall: {}", panel_rect.rows);
        assert!(panel_rect.cols <= 66, "popup too wide: {}", panel_rect.cols);

        let rendered: String = frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Changelog"));
        assert!(rendered.contains("+ 2 more changes on GitHub"));
        assert!(!rendered.contains("Extra bullet five"));
    }

    #[test]
    fn cwd_tracking_propagates_to_splits_client_osc7_and_new_windows() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };

        // Window A launches from /home/user.
        let (c1, s1, _, attach_eff) = state
            .attach_client(Some("win1".into()), true, size, Some("/home/user".into()))
            .unwrap();
        assert!(attach_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                client_id,
                event: PassthroughEvent::Cwd(d),
            } if *client_id == c1 && d == "/home/user"
        )));

        // Shell inside Window A cds to /home/user/Projects/paneo (detected via /proc).
        let p1 = state.sessions[&s1].tabs[0].active_pane;
        let cwd_eff = state.set_pane_cwd(p1, "/home/user/Projects/paneo".into());
        assert!(cwd_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                client_id,
                event: PassthroughEvent::Cwd(d),
            } if *client_id == c1 && d == "/home/user/Projects/paneo"
        )));

        // Splitting inside Window A inherits the live CWD.
        let split_eff = state.execute_action(c1, Action::SplitRight);
        assert!(split_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SpawnPane { cwd: Some(d), .. } if d == "/home/user/Projects/paneo"
        )));

        // Pressing Super+Return on Hyprland while Window A is focused launches a new terminal
        // from Window A's stale outer bash CWD (/home/user), briefly sending FocusLost to Window A.
        let _ = state.handle_focus_changed(c1, false);
        assert_eq!(
            state.resolve_new_session_cwd(Some("/home/user".into())),
            Some("/home/user/Projects/paneo".into())
        );

        // Launching from a different explicit directory (e.g. Files/Folio) keeps that directory.
        assert_eq!(
            state.resolve_new_session_cwd(Some("/tmp/downloads".into())),
            Some("/tmp/downloads".into())
        );

        // Attach Window B in /etc, then switch focus back to Window A via WM focus event (no keys).
        let (c2, s2, _, _) = state
            .attach_client(Some("win2".into()), true, size, Some("/home/user".into()))
            .unwrap();
        let p2 = state.sessions[&s2].tabs[0].active_pane;
        let _ = state.set_pane_cwd(p2, "/etc".into());
        assert_eq!(
            state.resolve_new_session_cwd(Some("/home/user".into())),
            Some("/etc".into())
        );

        let _ = state.handle_focus_changed(c2, false);
        let _ = state.handle_focus_changed(c1, true);
        assert_eq!(
            state.resolve_new_session_cwd(Some("/home/user".into())),
            Some("/home/user/Projects/paneo".into())
        );

        // Long path on wide status bar renders completely untruncated when space permits.
        let active_p = state.sessions[&s1].tabs[0].active_pane;
        let long_path = "/srv/workspaces/acme/platform/services/billing-worker";
        let _ = state.resize_client(c1, Size { cols: 120, rows: 30 });
        let _ = state.set_pane_cwd(active_p, long_path.into());
        let wide_frame = state.render_client(c1).expect("frame");
        let top_bar: String = wide_frame.dirty_rows[0]
            .cells
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(
            top_bar.contains(long_path),
            "expected full path on 120-col bar, got: {top_bar}"
        );

        // On a narrow bar, tail-truncation keeps the current folder name visible.
        let _ = state.resize_client(c1, Size { cols: 72, rows: 20 });
        let narrow_frame = state.render_client(c1).expect("narrow frame");
        let narrow_bar: String = narrow_frame.dirty_rows[0]
            .cells
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(
            narrow_bar.contains("billing-worker"),
            "expected trailing folder to stay visible when truncated, got: {narrow_bar}"
        );
    }

    #[test]
    fn hot_reload_reconnect_preserves_focused_session_and_focus_lost_clears_ghost_focus() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };

        let (c_itsy, s_itsy, _, _) = state
            .attach_client(Some("itsy".into()), true, size, Some("/home/user/Projects".into()))
            .unwrap();
        let p_itsy = state.sessions[&s_itsy].tabs[0].active_pane;
        let _ = state.set_pane_cwd(p_itsy, "/home/user/Projects/tools/itsy".into());

        let (_c_grind, s_grind, _, _) = state
            .attach_client(Some("Grindset".into()), true, size, Some("/home/user/Projects".into()))
            .unwrap();
        let p_grind = state.sessions[&s_grind].tabs[0].active_pane;
        let _ = state.set_pane_cwd(p_grind, "/home/user/Projects/Grindset".into());

        // Focus itsy right before hot-reload.
        let _ = state.handle_focus_changed(c_itsy, true);
        let snap = state.export_snapshot();
        assert_eq!(snap.last_focused_session, Some(s_itsy));

        // After hot-reload, Grindset reconnects AFTER itsy in arbitrary order.
        let mut restored = PaneoState::from_snapshot(Config::default(), snap);
        let (r_itsy, _, _, _) = restored
            .attach_client(Some("itsy".into()), false, size, Some("/home/user/Projects".into()))
            .unwrap();
        let (_r_grind, _, _, _) = restored
            .attach_client(Some("Grindset".into()), false, size, Some("/home/user/Projects".into()))
            .unwrap();

        // Grindset reconnecting last must NOT steal focus from itsy!
        assert_eq!(
            restored.resolve_new_session_cwd(Some("/home/user/Projects".into())),
            Some("/home/user/Projects/tools/itsy".into())
        );

        // Even if a background client had ghost `focused = true`, a real WM FocusLost from itsy
        // clears ghost focus and resolves to itsy's live CWD.
        for c in restored.clients.values_mut() {
            c.focused = c.id != r_itsy;
        }
        let _ = restored.handle_focus_changed(r_itsy, false);
        assert_eq!(
            restored.resolve_new_session_cwd(Some("/home/user/Projects".into())),
            Some("/home/user/Projects/tools/itsy".into())
        );
    }

    #[test]
    fn manual_cwd_modal_and_proc_pinning_workflow() {
        use paneo_protocol::KeyModifiers;
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 110, rows: 30 };

        let (cid, sid, _, _) = state
            .attach_client(Some("work".into()), true, size, Some("/tmp/start".into()))
            .unwrap();
        let p1 = state.sessions[&sid].tabs[0].active_pane;
        state.panes.get_mut(&p1).unwrap().title = Some("user@host:/tmp/start".into());

        // Opening SetCwdPrompt prefills current CWD.
        let _ = state.execute_action(cid, Action::SetCwdPrompt);
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::SetCwd(s) if s.input == "/tmp/start"
        ));

        // Ctrl+U clears input; Enter on empty displays inline error without closing modal.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('u'),
                modifiers: KeyModifiers {
                    ctrl: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        let eff_empty = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(eff_empty.is_empty());
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::SetCwd(s) if s.error.is_some()
        ));

        // Paste a new path and press Enter -> emits CoreEffect::SetPaneCwd.
        let _ = state.handle_paste(cid, "/srv/custom\n".into());
        let eff_submit = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(eff_submit.iter().any(|e| matches!(
            e,
            CoreEffect::SetPaneCwd {
                client_id,
                pane_id,
                path,
            } if *client_id == cid && *pane_id == p1 && path == "/srv/custom"
        )));

        // Server validation error keeps modal open with inline error message.
        state.set_cwd_prompt_error(cid, "Directory not found: /srv/custom".into());
        assert!(matches!(
            &state.clients[&cid].mode,
            ClientMode::SetCwd(s) if s.error.as_deref() == Some("Directory not found: /srv/custom")
        ));

        // Applying manual CWD closes modal, clears stale title, pins CWD, and pushes PassthroughEvent::Cwd.
        let apply_eff = state.set_pane_cwd_manual(
            Some(cid),
            p1,
            "/srv/custom".into(),
            Some("/tmp/start".into()),
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(state.panes[&p1].cwd.as_deref(), Some("/srv/custom"));
        assert!(state.panes[&p1].cwd_pinned);
        assert_eq!(state.panes[&p1].title, None);
        assert!(apply_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                client_id,
                event: PassthroughEvent::Cwd(d),
            } if *client_id == cid && d == "/srv/custom"
        )));

        // Unchanged /proc poll and unchanged OSC 7 prompt redraw must NOT clobber manual CWD.
        assert!(state.set_pane_cwd(p1, "/tmp/start".into()).is_empty());
        let _ = state.feed_pty_output(p1, b"\x1b]7;file://localhost/tmp/start\x07");
        assert_eq!(state.panes[&p1].cwd.as_deref(), Some("/srv/custom"));
        assert!(state.panes[&p1].cwd_pinned);

        // Hot-reload snapshot preserves manual pin against unchanged /proc polls.
        let snap = state.export_snapshot();
        let mut restored = PaneoState::from_snapshot(Config::default(), snap);
        assert!(restored.set_pane_cwd(p1, "/tmp/start".into()).is_empty());
        assert_eq!(restored.panes[&p1].cwd.as_deref(), Some("/srv/custom"));
        assert!(restored.panes[&p1].cwd_pinned);

        // New splits and Hyprland new-terminal resolution inherit the manual CWD.
        assert_eq!(
            state.resolve_new_session_cwd(Some("/tmp/start".into())),
            Some("/srv/custom".into())
        );
        let split_eff = state.execute_action(cid, Action::SplitRight);
        assert!(split_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SpawnPane { cwd: Some(d), .. } if d == "/srv/custom"
        )));

        // When the process actually cds to a brand-new directory, pin automatically clears.
        let unpin_eff = state.set_pane_cwd(p1, "/var/log".into());
        assert_eq!(state.panes[&p1].cwd.as_deref(), Some("/var/log"));
        assert!(!state.panes[&p1].cwd_pinned);
        assert_eq!(state.panes[&p1].pinned_proc_cwd, None);
        let _ = unpin_eff;

        // resolve_pane_for_ctl respects explicit session, explicit pane_id, and focused client.
        assert_eq!(state.resolve_pane_for_ctl(None, Some(p1)), Ok(p1));
        assert_eq!(
            state.resolve_pane_for_ctl(Some("work"), None),
            Ok(state.sessions[&sid].tabs[0].active_pane)
        );
        assert!(state.resolve_pane_for_ctl(Some("missing"), None).is_err());
    }

    #[test]
    fn cwd_modal_autocomplete_ghost_suggestions_and_navigation() {
        use paneo_protocol::KeyModifiers;
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };

        let (cid, sid, _, _) = state
            .attach_client(Some("dev".into()), true, size, Some("/srv/work".into()))
            .unwrap();
        let p1 = state.sessions[&sid].tabs[0].active_pane;

        // Opening modal immediately requests suggestions for the prefilled path.
        let open_eff = state.execute_action(cid, Action::SetCwdPrompt);
        assert!(open_eff.iter().any(|e| matches!(
            e,
            CoreEffect::QueryCwdSuggestions {
                client_id,
                pane_id,
                input,
            } if *client_id == cid && *pane_id == p1 && input == "/srv/work"
        )));

        // When input is exact dir without trailing `/`, child suggestions don't show inline ghost.
        state.set_cwd_suggestions(
            cid,
            "/srv/work",
            vec![
                CwdSuggestion {
                    path: "/srv/work/api/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
                CwdSuggestion {
                    path: "/srv/work/web/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
            ],
        );
        if let ClientMode::SetCwd(ref prompt) = state.clients[&cid].mode {
            assert_eq!(prompt.ghost_suffix(), None);
        } else {
            panic!("expected SetCwd mode");
        }

        // Pressing Tab on `/srv/work` appends the shared `/` prefix (`LCP`).
        let tab_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Tab,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(tab_eff.iter().any(|e| matches!(
            e,
            CoreEffect::QueryCwdSuggestions { input, .. } if input == "/srv/work/"
        )));

        // Feed suggestions with shared prefix `paneo-` to verify LCP Tab completion and ghost text.
        state.set_cwd_suggestions(
            cid,
            "/srv/work/",
            vec![
                CwdSuggestion {
                    path: "/srv/work/paneo-cli/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
                CwdSuggestion {
                    path: "/srv/work/paneo-core/".into(),
                    kind: CwdSuggestionKind::Session,
                    detail: Some("core".into()),
                },
            ],
        );
        if let ClientMode::SetCwd(ref prompt) = state.clients[&cid].mode {
            assert_eq!(prompt.ghost_suffix(), Some("paneo-cli/"));
        } else {
            panic!("expected SetCwd mode");
        }

        // Render modal and confirm inline ghost text + suggestion rows appear with hitboxes.
        let frame = state.render_client(cid).expect("frame");
        let rect_with_two = state.clients[&cid]
            .modal_hitboxes
            .panel_rect
            .expect("cwd modal panel rect");
        let rendered: String = frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("/srv/work/paneo-cli/"));
        assert!(rendered.contains("session · core"));
        assert_eq!(state.clients[&cid].modal_hitboxes.rows.len(), 2);

        // Modal position and size must stay completely stationary regardless of suggestion count.
        state.set_cwd_suggestions(cid, "/srv/work/", Vec::new());
        let _ = state.render_client(cid);
        assert_eq!(
            state.clients[&cid].modal_hitboxes.panel_rect,
            Some(rect_with_two)
        );
        state.set_cwd_suggestions(
            cid,
            "/srv/work/",
            vec![
                CwdSuggestion {
                    path: "/srv/work/paneo-cli/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
                CwdSuggestion {
                    path: "/srv/work/paneo-core/".into(),
                    kind: CwdSuggestionKind::Session,
                    detail: Some("core".into()),
                },
            ],
        );

        // First Tab completes to longest common prefix `/srv/work/paneo-c`.
        let lcp_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Tab,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(lcp_eff.iter().any(|e| matches!(
            e,
            CoreEffect::QueryCwdSuggestions { input, .. } if input == "/srv/work/paneo-c"
        )));

        // Populate matching suggestions for `/srv/work/paneo-c`; Right accepts inline ghost text.
        state.set_cwd_suggestions(
            cid,
            "/srv/work/paneo-c",
            vec![
                CwdSuggestion {
                    path: "/srv/work/paneo-cli/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
                CwdSuggestion {
                    path: "/srv/work/paneo-core/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
            ],
        );
        let right_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Right,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(right_eff.iter().any(|e| matches!(
            e,
            CoreEffect::QueryCwdSuggestions { input, .. } if input == "/srv/work/paneo-cli/"
        )));

        // Arrow down selects suggestion 1 (`paneo-core/`) and Enter submits that picked suggestion.
        state.set_cwd_suggestions(
            cid,
            "/srv/work/paneo-cli/",
            vec![
                CwdSuggestion {
                    path: "/srv/work/paneo-cli/src/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
                CwdSuggestion {
                    path: "/srv/work/paneo-cli/tests/".into(),
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
            ],
        );
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Down,
                modifiers: KeyModifiers::NONE,
            },
        );
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Down,
                modifiers: KeyModifiers::NONE,
            },
        );
        let enter_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(enter_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SetPaneCwd { path, .. } if path == "/srv/work/paneo-cli/tests/"
        )));

        // Clicking a suggestion row directly emits SetPaneCwd for that row.
        let _ = state.render_client(cid);
        let row0 = state.clients[&cid].modal_hitboxes.rows[0];
        let click_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: row0.x_start + 2,
                row: row0.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(click_eff.iter().any(|e| matches!(
            e,
            CoreEffect::SetPaneCwd { path, .. } if path == "/srv/work/paneo-cli/src/"
        )));
    }

    #[test]
    fn toggle_record_emits_effect_draws_rec_pill_and_captures_diagnostics() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 80, rows: 20 };
        let (cid, sid, _, _) = state
            .attach_client(Some("bug".into()), true, size, Some("/tmp".into()))
            .unwrap();
        let p1 = state.sessions[&sid].tabs[0].active_pane;
        let _ = state.feed_pty_output(p1, b"\x1b[?1049h\x1b[1;1Hhello world");

        let eff = state.execute_action(cid, Action::ToggleRecord);
        assert!(eff.iter().any(|e| matches!(
            e,
            CoreEffect::ToggleRecord {
                client_id: Some(c),
                session_id: s,
            } if *c == cid && *s == sid
        )));

        state.set_recording_session(Some(sid));
        let frame = state.render_client(cid).expect("frame");
        let bar: String = frame.dirty_rows[0].cells.iter().map(|c| c.ch).collect();
        assert!(bar.contains("● REC"), "expected ● REC badge on status bar: {bar}");

        let diag = state
            .capture_session_diagnostic(sid, true)
            .expect("session diagnostic");
        assert_eq!(diag.session_name, "bug");
        assert_eq!(diag.panes.len(), 1);
        assert!(diag.panes[0].modes.alt_screen);
        assert_eq!(diag.panes[0].screen_lines[0], "hello world");
    }

    #[test]
    fn ctrl_click_opens_links_without_breaking_ctrl_drag_and_supports_hover_and_copy_mode() {
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 80, rows: 20 };
        let (cid, sid, _, _) = state
            .attach_client(Some("links".into()), true, size, Some("/tmp".into()))
            .unwrap();
        let p1 = state.sessions[&sid].tabs[0].active_pane;
        let _ = state.feed_pty_output(
            p1,
            b"Open \x1b]8;;https://paneo.dev/docs\x07Docs\x1b]8;;\x07 or https://example.org/test\r\n",
        );

        // Status bar is at row 0 (top), so pane row 0 is screen row 1.
        let frame0 = state.render_client(cid).expect("initial frame");
        assert!(
            frame0.hyperlinks.contains(&"https://paneo.dev/docs".to_string()),
            "OSC 8 hyperlink should pass through in RenderFrame: {:?}",
            frame0.hyperlinks
        );

        // Ctrl+Hover underlines the hovered link and shows URL preview on status bar.
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::NONE
        };
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Moved,
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        let frame_hover = state.render_client(cid).expect("hover frame");
        let bar: String = frame_hover.dirty_rows[0].cells.iter().map(|c| c.ch).collect();
        assert!(bar.contains("https://paneo.dev/docs"), "expected hover preview: {bar}");
        let row1 = frame_hover
            .dirty_rows
            .iter()
            .find(|r| r.y == 1)
            .expect("row 1 dirty");
        assert_ne!(
            row1.cells[6].flags & paneo_protocol::cell_flags::UNDERLINE,
            0,
            "hovered link cell should be underlined"
        );

        // Single-pane Ctrl+Click opens the link on mouse release.
        let down_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        assert!(down_eff.is_empty());
        let up_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        assert!(up_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::OpenUrl(u),
                ..
            } if u == "https://paneo.dev/docs"
        )));

        // Split into 2 panes: stationary Ctrl+Click opens link; Ctrl+Drag swaps panes without opening link.
        let _ = state.execute_action(cid, Action::SplitRight);
        let _ = state.render_client(cid);
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        let split_click_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        assert!(split_click_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::OpenUrl(u),
                ..
            } if u == "https://paneo.dev/docs"
        )));

        // Now Ctrl+Drag starting on the exact same link over to the right pane: swaps panes, does NOT open link.
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 60,
                row: 10,
                modifiers: ctrl,
            },
        );
        let drag_up_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 60,
                row: 10,
                modifiers: ctrl,
            },
        );
        assert!(
            !drag_up_eff.iter().any(|e| matches!(
                e,
                CoreEffect::Passthrough {
                    event: PassthroughEvent::OpenUrl(_),
                    ..
                }
            )),
            "Ctrl+Drag must reorder panes instead of opening a link"
        );
        assert_eq!(
            state.clients[&cid].toast.as_deref(),
            Some("Swapped panes")
        );

        // Copy Mode `o` opens link on current cursor row.
        let _ = state.execute_action(cid, Action::EnterCopyMode);
        if let ClientMode::CopyMode(ref mut cm) = state.clients.get_mut(&cid).unwrap().mode {
            cm.cursor_row = 0;
            cm.cursor_col = 0;
        }
        let copy_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('o'),
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(copy_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::OpenUrl(u),
                ..
            } if u == "https://paneo.dev/docs"
        )));

        // Disabling open_links turns off Ctrl+Click opening while keeping OSC 8 passthrough intact.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
            },
        );
        state.config.general.open_links = false;
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        let disabled_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 6,
                row: 1,
                modifiers: ctrl,
            },
        );
        assert!(!disabled_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::OpenUrl(_),
                ..
            }
        )));
        let frame_disabled = state.render_client(cid).expect("frame with open_links=false");
        assert!(
            frame_disabled
                .hyperlinks
                .contains(&"https://paneo.dev/docs".to_string()),
            "OSC 8 passthrough should remain enabled even when open_links = false"
        );
    }

    #[test]
    fn sync_update_defers_client_and_noop_frames_and_wide_char_overlays_stay_clean() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 40, rows: 10 };
        let (cid, sid, _, _) = state
            .attach_client(Some("sync".into()), true, size, Some("/tmp".into()))
            .unwrap();
        let p1 = state.sessions[&sid].tabs[0].active_pane;

        // Initial render succeeds; repeated no-op render is suppressed by render_client_if_changed.
        let first = state.render_client_if_changed(cid).expect("initial frame");
        assert!(first.full);
        assert!(state.render_client_if_changed(cid).is_none());

        // Invalidation forces a full resync frame.
        state.invalidate_client_frame(cid);
        let resync = state
            .render_client_if_changed(cid)
            .expect("full resync after invalidation");
        assert!(resync.full);

        // DEC 2026 sync update flag propagates to client_has_sync_update.
        let _ = state.feed_pty_output(p1, b"\x1b[?2026h\xE2\x9C\x85\xE2\x9C\x85\xE2\x9C\x85");
        assert!(state.client_has_sync_update(cid));
        let _ = state.feed_pty_output(p1, b"\x1b[?2026l");
        assert!(!state.client_has_sync_update(cid));

        // Opening an overlay over wide characters never leaves orphaned WIDE_CHAR / WIDE_CHAR_SPACER cells.
        let _ = state.execute_action(cid, Action::ToggleCommandPalette);
        let frame = state.render_client(cid).expect("palette frame");
        for row in &frame.dirty_rows {
            for (x, cell) in row.cells.iter().enumerate() {
                if (cell.flags & paneo_protocol::cell_flags::WIDE_CHAR) != 0 {
                    assert!(
                        x + 1 < row.cells.len()
                            && (row.cells[x + 1].flags
                                & paneo_protocol::cell_flags::WIDE_CHAR_SPACER)
                                != 0,
                        "orphaned WIDE_CHAR at ({x}, {})",
                        row.y
                    );
                }
                if (cell.flags & paneo_protocol::cell_flags::WIDE_CHAR_SPACER) != 0 {
                    assert!(
                        x > 0
                            && (row.cells[x - 1].flags & paneo_protocol::cell_flags::WIDE_CHAR)
                                != 0,
                        "orphaned WIDE_CHAR_SPACER at ({x}, {})",
                        row.y
                    );
                }
            }
        }
    }

    #[test]
    fn closing_earlier_tab_keeps_active_tab_focused_and_cleans_copy_mode() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 80, rows: 20 };
        let (cid, sid, _, _) = state
            .attach_client(Some("tabs".into()), true, size, None)
            .unwrap();
        let tab0_pane = state.sessions[&sid].tabs[0].active_pane;
        let _ = state.execute_action(cid, Action::NewTab);
        let _ = state.execute_action(cid, Action::NewTab);
        // Switch to tab 1 (middle tab of 3).
        let _ = state.execute_action(cid, Action::SelectTab(1));
        let tab1_id = state.sessions[&sid].tabs[1].id;
        assert_eq!(state.clients[&cid].active_tab, 1);

        // Tab 0's pane exits in background -> tab 0 is removed; client must STAY on tab1_id!
        let _ = state.handle_pane_exited(tab0_pane);
        let cur_idx = state.clients[&cid].active_tab;
        assert_eq!(cur_idx, 0);
        assert_eq!(state.sessions[&sid].tabs[cur_idx].id, tab1_id);
        assert_eq!(state.sessions[&sid].active_tab, 0);

        // Entering copy mode on a pane that then exits must reset client back to Normal.
        let tab1_pane = state.sessions[&sid].tabs[0].active_pane;
        let _ = state.execute_action(cid, Action::EnterCopyMode);
        assert!(matches!(state.clients[&cid].mode, ClientMode::CopyMode(_)));
        let _ = state.handle_pane_exited(tab1_pane);
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
    }

    #[test]
    fn wide_char_selection_copy_mode_search_and_dynamic_key_labels() {
        use paneo_protocol::KeyModifiers;

        // 1. Wide-char selection and double-click map display columns accurately.
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 40, rows: 10 };
        let (cid, sid, _, _) = state
            .attach_client(Some("wide".into()), true, size, None)
            .unwrap();
        let pid = state.sessions[&sid].tabs[0].active_pane;
        // "✅ hello" -> cols 0..2 = ✅, col 2 = ' ', cols 3..8 = "hello"
        state.feed_pty_output(pid, "✅ hello\r\n❯ target_word\r\n".as_bytes());

        // Drag cols 3..=7 on screen row 1 (pane row 0) -> must copy "hello", not "llo".
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 3,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: 7,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        let copy_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                col: 7,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(copy_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"hello")
        )));

        // Double-clicking col 5 ('l' in "hello" after wide "✅ ") copies "hello" with display-col bounds (3..=7).
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 5,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        let dbl_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 5,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(dbl_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Passthrough {
                event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                ..
            } if data_base64 == &base64_encode(b"hello")
        )));
        let sel = state.clients[&cid].selection.as_ref().expect("double-click selection");
        assert_eq!(sel.start.1, 3);
        assert_eq!(sel.end.1, 7);

        // Copy-mode search on UTF-8 prompt "❯ target_word" places cursor at visual col 2 (not byte 4)
        // and never panics if cursor_row was out of bounds after a shrink.
        let _ = state.execute_action(cid, Action::EnterCopyMode);
        if let ClientMode::CopyMode(ref mut cm) = state.clients.get_mut(&cid).unwrap().mode {
            cm.cursor_row = 50; // intentionally stale/oversized
        }
        let _ = state.handle_key(cid, parse_key("/").unwrap());
        for ch in "target".chars() {
            let _ = state.handle_key(cid, parse_key(&ch.to_string()).unwrap());
        }
        let _ = state.handle_key(cid, parse_key("enter").unwrap());
        match &state.clients[&cid].mode {
            ClientMode::CopyMode(cm) => {
                assert_eq!(cm.cursor_row, 1);
                assert_eq!(cm.cursor_col, 2, "expected display column 2 after '❯ '");
            }
            other => panic!("expected CopyMode, got {other:?}"),
        }

        // Kitty Shift+g (`Char('g')` + shift=true) jumps to bottom, and Ctrl+C exits copy mode.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Char('g'),
                modifiers: KeyModifiers {
                    shift: true,
                    ..KeyModifiers::NONE
                },
            },
        );
        if let ClientMode::CopyMode(cm) = &state.clients[&cid].mode {
            assert_eq!(cm.cursor_row, state.panes[&pid].backend.size().rows - 1);
        } else {
            panic!("expected CopyMode after Shift+g");
        }
        let _ = state.handle_key(cid, parse_key("ctrl+c").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));

        // 2. Config panel toggling DirectChords ON under Tmux preset works live.
        let tmux_cfg = Config::from_toml_str(
            "[keys]\npreset = \"tmux\"\npassthrough_lock = \"f11\"\n",
        )
        .unwrap();
        let mut tmux_state = PaneoState::new(tmux_cfg);
        let (tcid, _, _, _) = tmux_state
            .attach_client(Some("tm".into()), true, Size { cols: 90, rows: 20 }, None)
            .unwrap();
        assert!(!tmux_state.config.keys.direct_chords_enabled);
        let _ = tmux_state.execute_action(tcid, Action::ToggleConfigPanel);
        // Navigate to DirectChords and toggle it ON.
        let direct_idx = crate::overlay::ConfigField::ALL
            .iter()
            .position(|&f| f == crate::overlay::ConfigField::DirectChords)
            .unwrap();
        if let ClientMode::ConfigPanel(ref mut panel) = tmux_state.clients.get_mut(&tcid).unwrap().mode {
            panel.selected = direct_idx;
        }
        let _ = tmux_state.handle_key(tcid, parse_key("space").unwrap());
        assert!(
            tmux_state.config.keys.direct_chords_enabled,
            "toggling DirectChords in Config Panel under Tmux preset must enable direct shortcuts live"
        );
        let _ = tmux_state.handle_key(tcid, parse_key("esc").unwrap());

        // Lock with F11 -> status bar says F11, not F12.
        let _ = tmux_state.handle_key(tcid, parse_key("f11").unwrap());
        let lock_frame = tmux_state.render_client(tcid).unwrap();
        let lock_bar: String = lock_frame.dirty_rows[0].cells.iter().map(|c| c.ch).collect();
        assert!(lock_bar.contains("F11 to unlock"), "got: {lock_bar}");

        // Unlock with F11, press Ctrl+b -> Which-Key popup shows tmux '%' for split right.
        let _ = tmux_state.handle_key(tcid, parse_key("f11").unwrap());
        let _ = tmux_state.handle_key(tcid, parse_key("ctrl+b").unwrap());
        let wk_frame = tmux_state.render_client(tcid).unwrap();
        let wk_text: String = wk_frame
            .dirty_rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            wk_text.contains(" %  split right"),
            "expected tmux '%' hint in Which-Key: {wk_text}"
        );
    }

    #[test]
    fn modals_block_passthrough_lock_sanitize_paste_and_copymode_mouse_and_presets_behave() {
        use paneo_config::KeyPreset;
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 80, rows: 16 };
        let (cid, sid, _, _) = state
            .attach_client(Some("audit".into()), true, size, None)
            .unwrap();
        let pid0 = state.sessions[&sid].tabs[0].active_pane;
        for i in 0..30 {
            state.feed_pty_output(pid0, format!("line {i}\r\n").as_bytes());
        }
        let _ = state.execute_action(cid, Action::NewTab);
        let _ = state.execute_action(cid, Action::SelectTab(0));
        let _ = state.render_client(cid);

        // 1. F12 (passthrough lock) must NOT interrupt ConfigPanel and leak preview changes;
        //    Ctrl+C inside ConfigPanel reverts unsaved live preview edits and closes.
        let _ = state.execute_action(cid, Action::ToggleConfigPanel);
        let _ = state.handle_key(cid, parse_key("right").unwrap()); // theme -> dracula
        assert_eq!(state.config.file.theme.preset, "dracula");
        let _ = state.handle_key(cid, parse_key("f12").unwrap());
        assert!(
            matches!(state.clients[&cid].mode, ClientMode::ConfigPanel(_)),
            "passthrough lock must not destroy open ConfigPanel"
        );
        let _ = state.handle_key(cid, parse_key("ctrl+c").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(
            state.config.file.theme.preset, "adaptive",
            "Ctrl+C in ConfigPanel must revert unsaved preview changes"
        );

        // 2. ConfigPanel cycling KeyPreset with custom leader preserves custom leader, while
        //    default leader flips ctrl+space <-> ctrl+b cleanly across Paneo -> LeaderOnly -> Tmux -> Paneo.
        let custom_cfg = Config::from_toml_str("[keys]\nleader = \"alt+space\"\n").unwrap();
        let mut panel = ConfigPanelState::new(custom_cfg.file);
        let preset_idx = crate::overlay::ConfigField::ALL
            .iter()
            .position(|&f| f == crate::overlay::ConfigField::KeyPreset)
            .unwrap();
        panel.selected = preset_idx;
        panel.step_field(1); // LeaderOnly
        assert_eq!(panel.draft.keys.preset, KeyPreset::LeaderOnly);
        assert_eq!(panel.draft.keys.leader, "alt+space");
        panel.step_field(1); // Tmux
        assert_eq!(panel.draft.keys.preset, KeyPreset::Tmux);
        assert_eq!(panel.draft.keys.leader, "alt+space");
        panel.step_field(-1); // LeaderOnly
        assert_eq!(panel.draft.keys.preset, KeyPreset::LeaderOnly);
        assert_eq!(panel.draft.keys.leader, "alt+space");

        let mut default_panel = ConfigPanelState::new(ConfigFile::default());
        default_panel.selected = preset_idx;
        default_panel.step_field(1); // LeaderOnly
        assert_eq!(default_panel.draft.keys.leader, "ctrl+space");
        default_panel.step_field(1); // Tmux
        assert_eq!(default_panel.draft.keys.leader, "ctrl+b");
        default_panel.step_field(-1); // LeaderOnly
        assert_eq!(default_panel.draft.keys.leader, "ctrl+space");

        // 3. CopyMode: F12 does not hijack CopyMode, Ctrl+j does not move cursor, paste works in
        //    search without newlines, mouse scroll works, and clicking tab 2 exits CopyMode & resets scroll.
        let _ = state.execute_action(cid, Action::EnterCopyMode);
        let _ = state.handle_key(cid, parse_key("g").unwrap()); // top of history
        assert!(state.panes[&pid0].backend.display_offset() > 0);
        let _ = state.handle_key(cid, parse_key("f12").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::CopyMode(_)));

        let row_before = match &state.clients[&cid].mode {
            ClientMode::CopyMode(cm) => cm.cursor_row,
            _ => unreachable!(),
        };
        let _ = state.handle_key(cid, parse_key("ctrl+j").unwrap());
        if let ClientMode::CopyMode(cm) = &state.clients[&cid].mode {
            assert_eq!(cm.cursor_row, row_before, "Ctrl+j must not trigger plain 'j'");
        }

        // Paste into CopyMode search strips control chars / newlines.
        let _ = state.handle_key(cid, parse_key("/").unwrap());
        let _ = state.handle_paste(cid, "line\n 5\r\n".into());
        if let ClientMode::CopyMode(cm) = &state.clients[&cid].mode {
            assert_eq!(cm.search_input.as_deref(), Some("line 5"));
        }
        let _ = state.handle_key(cid, parse_key("esc").unwrap());

        // Mouse scroll in CopyMode scrolls pane without exiting CopyMode.
        let off_before = state.panes[&pid0].backend.display_offset();
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                col: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::CopyMode(_)));
        assert!(state.panes[&pid0].backend.display_offset() < off_before);

        // Clicking tab 2 in status bar exits CopyMode, resets tab 1 scroll, and switches to tab 2.
        let tab2_hb = state.clients[&cid]
            .tab_hitboxes
            .iter()
            .find(|h| h.tab_index == 1)
            .copied()
            .expect("tab 2 hitbox");
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: tab2_hb.x_start,
                row: tab2_hb.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(state.clients[&cid].active_tab, 1);
        assert_eq!(state.panes[&pid0].backend.display_offset(), 0);

        // 4. Pasting multi-line text into CommandPalette strips newlines.
        let _ = state.execute_action(cid, Action::ToggleCommandPalette);
        let _ = state.handle_paste(cid, "split\nright\r\n".into());
        if let ClientMode::CommandPalette(p) = &state.clients[&cid].mode {
            assert_eq!(p.query, "splitright");
        } else {
            panic!("expected CommandPalette");
        }
    }

    #[test]
    fn grid_exact_spans_drive_selection_word_bounds_and_copy_mode_search() {
        use paneo_vt::{LinkMatch, TerminalModes, TerminalSnapshot};

        // Custom backend whose grid assigns 2 columns to '★' (whereas unicode-width reports 1),
        // proving selection, word bounds, and search jumps obey TerminalBackend grid spans directly.
        struct CustomSpanBackend {
            size: Size,
            spans: Vec<GridCharSpan>,
        }

        impl TerminalBackend for CustomSpanBackend {
            fn feed(&mut self, _bytes: &[u8]) -> Vec<VtEvent> {
                Vec::new()
            }
            fn resize(&mut self, size: Size) {
                self.size = size;
            }
            fn size(&self) -> Size {
                self.size
            }
            fn snapshot(&self) -> TerminalSnapshot {
                TerminalSnapshot {
                    cols: self.size.cols,
                    rows: self.size.rows,
                    cells: vec![Cell::default(); (self.size.cols * self.size.rows) as usize],
                    hyperlinks: Vec::new(),
                    cursor: CursorState::default(),
                    scroll_offset: 0,
                    history_lines: 0,
                }
            }
            fn modes(&self) -> TerminalModes {
                TerminalModes::default()
            }
            fn scroll_display(&mut self, _delta: i32) {}
            fn reset_scroll(&mut self) {}
            fn history_lines(&self) -> usize {
                0
            }
            fn display_offset(&self) -> usize {
                0
            }
            fn title(&self) -> Option<&str> {
                None
            }
            fn cwd(&self) -> Option<&str> {
                None
            }
            fn last_command_output(&self) -> Option<&str> {
                None
            }
            fn prompt_history_lines(&self) -> &[i64] {
                &[]
            }
            fn line_text(&self, grid_line: i32) -> String {
                if grid_line == 0 {
                    self.spans.iter().map(|s| s.ch).collect()
                } else {
                    String::new()
                }
            }
            fn line_char_spans(&self, grid_line: i32) -> Vec<GridCharSpan> {
                if grid_line == 0 {
                    self.spans.clone()
                } else {
                    Vec::new()
                }
            }
            fn all_lines_text(&self) -> Vec<String> {
                (0..self.size.rows as i32)
                    .map(|l| self.line_text(l))
                    .collect()
            }
            fn link_at(&self, _col: u16, _row: u16) -> Option<LinkMatch> {
                None
            }
            fn first_link_on_row(&self, _row: u16) -> Option<LinkMatch> {
                None
            }
            fn export_ansi_replay(&self) -> Vec<u8> {
                Vec::new()
            }
        }

        // Row 0: "★" at cols 0..2, " " at col 2..3, "target" at cols 3..9.
        // unicode-width("★") == 1 would have wrongly put "target" at col 2..8!
        let spans = vec![
            GridCharSpan { ch: '★', col_start: 0, col_end: 2 },
            GridCharSpan { ch: ' ', col_start: 2, col_end: 3 },
            GridCharSpan { ch: 't', col_start: 3, col_end: 4 },
            GridCharSpan { ch: 'a', col_start: 4, col_end: 5 },
            GridCharSpan { ch: 'r', col_start: 5, col_end: 6 },
            GridCharSpan { ch: 'g', col_start: 6, col_end: 7 },
            GridCharSpan { ch: 'e', col_start: 7, col_end: 8 },
            GridCharSpan { ch: 't', col_start: 8, col_end: 9 },
        ];
        let mut pane = Pane {
            id: 1,
            backend: Box::new(CustomSpanBackend {
                size: Size { cols: 20, rows: 4 },
                spans: spans.clone(),
            }),
            title: None,
            cwd: None,
            cwd_pinned: false,
            pinned_proc_cwd: None,
            has_bell: false,
            exited: false,
        };

        // Selection starting at exact grid col 3..=8 extracts "target" (not "arget").
        assert_eq!(extract_abs_range(&pane, (0, 3), (0, 8)), "target");
        // Selection hitting spacer col 1 still includes '★'.
        assert_eq!(extract_abs_range(&pane, (0, 1), (0, 1)), "★");
        // Word bounds at col 5 land on exact grid cols (3, 8).
        assert_eq!(word_bounds_at(&spans, 5), (3, 8));
        // Word bounds on spacer col 1 land on '★' at cols (0, 1).
        assert_eq!(word_bounds_at(&spans, 1), (0, 1));
        // Copy-mode search for "target" jumps to exact grid col 3 (not unicode-width col 2).
        let mut cm = CopyModeState {
            cursor_col: 0,
            cursor_row: 1,
            anchor: None,
            search_input: None,
            last_search: None,
        };
        jump_to_search_match(&mut pane, &mut cm, "target", false);
        assert_eq!(cm.cursor_row, 0);
        assert_eq!(cm.cursor_col, 3);
    }

    #[test]
    fn mouse_in_leader_mode_cancels_leader_and_passthrough_locked_forwards_all_pane_mouse() {
        use paneo_protocol::KeyModifiers;

        // Use LeaderOnly config so leader key enters ClientMode::Leader (not CommandPalette).
        let mut cfg = Config::default();
        cfg.keys.leader_opens_palette = false;
        let mut state = PaneoState::new(cfg);
        let size = Size { cols: 80, rows: 24 };
        let (cid, sid, _, _) = state.attach_client(None, true, size, None).unwrap();

        // Split right and add a second tab so we have dividers, 2 panes, and 2 tabs in status bar.
        let _ = state.execute_action(cid, Action::SplitRight);
        let _ = state.execute_action(cid, Action::NewTab);
        let _ = state.execute_action(cid, Action::SelectTab(0));
        let _ = state.render_client_if_changed(cid);

        // 1. Clicking mouse while in ClientMode::Leader cancels Leader mode so next key goes to PTY.
        let _ = state.handle_key(cid, parse_key("ctrl+space").unwrap());
        assert!(matches!(state.clients[&cid].mode, ClientMode::Leader));
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        let key_eff = state.handle_key(cid, parse_key("d").unwrap());
        assert!(
            key_eff.iter().any(|e| matches!(e, CoreEffect::WritePty { bytes, .. } if bytes == b"d")),
            "after mouse click cancelled Leader mode, pressing 'd' must forward to PTY instead of Detach: {key_eff:?}"
        );

        // 2. Enable SGR mouse reporting + write a clickable URL inside the focused tiled pane, then lock.
        let pid1 = state.focused_pane_for_client(cid).unwrap();
        let _ = state.feed_pty_output(pid1, b"\x1b[?1000h\x1b[?1006hhttps://example.com\r\n");
        let work = workspace_rect(size, state.config.general.status_bar);
        let pid1_rect = state
            .visible_tiled_rects(sid, 0, work)
            .into_iter()
            .find(|(id, _)| *id == pid1)
            .map(|(_, r)| state.tiled_inner_rect(r))
            .expect("focused pane rect");
        let _ = state.execute_action(cid, Action::TogglePassthroughLock);
        assert!(matches!(
            state.clients[&cid].mode,
            ClientMode::PassthroughLocked
        ));

        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::NONE
        };

        // 2a. Ctrl+Hover over the URL must NOT set hovered_link while locked.
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Moved,
                col: pid1_rect.x + 5,
                row: pid1_rect.y,
                modifiers: ctrl,
            },
        );
        assert!(state.clients[&cid].hovered_link.is_none());

        // 2b. Ctrl+LeftClick on the tiled pane must forward to inner PTY, NOT start MovePane/ClickLink.
        let eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: pid1_rect.x + 5,
                row: pid1_rect.y,
                modifiers: ctrl,
            },
        );
        assert!(state.clients[&cid].drag.is_none());
        assert!(
            eff.iter().any(|e| matches!(e, CoreEffect::WritePty { pane_id, .. } if *pane_id == pid1)),
            "expected Ctrl+Click in PassthroughLocked to forward to PTY, got {eff:?}"
        );
        assert!(
            !eff.iter()
                .any(|e| matches!(e, CoreEffect::Passthrough { event: PassthroughEvent::OpenUrl(_), .. })),
            "must not open link externally while PassthroughLocked"
        );

        // 2c. Clicking the divider between tiled panes must NOT grab/resize it while locked.
        let divs = state.sessions[&sid].tabs[0]
            .layout
            .compute_dividers(work, state.tiled_gap());
        assert!(!divs.is_empty());
        let div = &divs[0];
        let (div_col, div_row) = match div.axis {
            SplitAxis::Vertical => (div.seam, div.span_start),
            SplitAxis::Horizontal => (div.span_start, div.seam),
        };
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: div_col,
                row: div_row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(
            state.clients[&cid].drag.is_none(),
            "divider click must not start ResizeDivider in PassthroughLocked"
        );

        // 2d. Clicking tab 2 or double-clicking session title in status bar must be ignored while locked.
        let tab2 = state.clients[&cid]
            .tab_hitboxes
            .iter()
            .find(|h| h.tab_index == 1)
            .copied()
            .expect("tab 2 hitbox");
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: tab2.x_start,
                row: tab2.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(
            state.clients[&cid].active_tab, 0,
            "status bar tab click must not switch tabs in PassthroughLocked"
        );
        if let Some(shb) = state.clients[&cid].session_hitbox {
            for _ in 0..2 {
                let _ = state.handle_mouse(
                    cid,
                    MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        col: shb.x,
                        row: shb.y,
                        modifiers: KeyModifiers::NONE,
                    },
                );
            }
            assert!(matches!(
                state.clients[&cid].mode,
                ClientMode::PassthroughLocked
            ));
        }

        // 2e. Floating pane Ctrl+Click in PassthroughLocked forwards to float PTY instead of MoveFloat.
        let _ = state.execute_action(cid, Action::TogglePassthroughLock);
        let _ = state.execute_action(cid, Action::ToggleFloat);
        let fp_id = state.focused_pane_for_client(cid).unwrap();
        let _ = state.feed_pty_output(fp_id, b"\x1b[?1002h\x1b[?1006h");
        // Simulate an active selection drag existing before locking passthrough.
        state.clients.get_mut(&cid).unwrap().selection = Some(MouseSelection {
            pane_id: fp_id,
            inner_rect: work,
            start: (0, 0),
            end: (0, 3),
            active_drag: true,
            multi_click: false,
        });
        let _ = state.execute_action(cid, Action::TogglePassthroughLock);
        assert!(
            state.clients[&cid].selection.is_none(),
            "entering PassthroughLocked must clear active mouse selection"
        );
        let frect = positioned_float_rect(
            work,
            state.config.general.float_width_percent,
            state.config.general.float_height_percent,
            (0, 0),
        );
        let inner = frect.inner(1);
        let float_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                col: inner.x + 1,
                row: inner.y + 1,
                modifiers: ctrl,
            },
        );
        assert!(state.clients[&cid].drag.is_none());
        assert!(
            float_eff
                .iter()
                .any(|e| matches!(e, CoreEffect::WritePty { pane_id, .. } if *pane_id == fp_id)),
            "expected Ctrl+Click on floating pane in PassthroughLocked to forward to float PTY, got {float_eff:?}"
        );
        let drag_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                col: inner.x + 3,
                row: inner.y + 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(
            drag_eff
                .iter()
                .any(|e| matches!(e, CoreEffect::WritePty { pane_id, .. } if *pane_id == fp_id)),
            "expected mouse drag on floating pane in PassthroughLocked to forward to float PTY, got {drag_eff:?}"
        );
    }

    #[test]
    fn double_click_word_selection_handles_cjk_wide_chars_and_wrapped_leading_spacers() {
        use paneo_protocol::KeyModifiers;

        let mut cfg = Config::default();
        cfg.general.status_bar = paneo_config::StatusBarPosition::Hidden;
        let mut state = PaneoState::new(cfg);
        let size = Size { cols: 12, rows: 4 };
        let (cid, _, _, _) = state.attach_client(None, true, size, None).unwrap();
        let pid = state.focused_pane_for_client(cid).unwrap();

        // Row 0: "hi 中文 ok" -> "hi" (0..2), ' ' (2..3), '中' (3..5), '文' (5..7), ' ' (7..8), "ok" (8..10)
        // Row 1: 11 ASCII chars + '字' -> '字' wraps to Row 2 col 0..2 with LEADING_WIDE_CHAR_SPACER at Row 1 col 11.
        let _ = state.feed_pty_output(pid, "hi 中文 ok\r\n12345678901字tail".as_bytes());

        let extract_clip = |effects: &[CoreEffect]| -> Option<String> {
            effects.iter().find_map(|e| match e {
                CoreEffect::Passthrough {
                    event: PassthroughEvent::Osc52Clipboard { data_base64, .. },
                    ..
                } => base64_decode(data_base64).and_then(|b| String::from_utf8(b).ok()),
                _ => None,
            })
        };

        // Double-click on the second cell (col 4, WIDE_CHAR_SPACER) of '中' selects the full CJK word "中文".
        let click = |col: u16, row: u16| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let _ = state.handle_mouse(cid, click(4, 0));
        let eff_cjk = state.handle_mouse(cid, click(4, 0));
        assert_eq!(extract_clip(&eff_cjk).as_deref(), Some("中文"));

        // Clear click tracker by clicking another row, then double-click col 1 (spacer half of wrapped '字') on row 2.
        let _ = state.handle_mouse(cid, click(1, 2));
        let eff_wrap = state.handle_mouse(cid, click(1, 2));
        assert_eq!(extract_clip(&eff_wrap).as_deref(), Some("字tail"));

        // Double-click row 1 col 9 selects "12345678901" cleanly without corrupting the trailing spacer col 11.
        let _ = state.handle_mouse(cid, click(9, 1));
        let eff_row1 = state.handle_mouse(cid, click(9, 1));
        assert_eq!(extract_clip(&eff_row1).as_deref(), Some("12345678901"));
    }

    #[test]
    fn from_snapshot_hardens_next_ids_strictly_above_restored_ids() {
        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 80, rows: 24 };
        let (cid, _, _, _) = state.attach_client(None, true, size, None).unwrap();
        let _ = state.execute_action(cid, Action::SplitRight);
        let _ = state.execute_action(cid, Action::NewTab);

        let mut snap = state.export_snapshot();
        // Simulate corrupt/stale snapshot counters lower than existing restored IDs,
        // plus duplicate session_order entries and a higher zoomed_pane ID.
        snap.next_session_id = 0;
        snap.next_tab_id = 1;
        snap.next_pane_id = 1;
        snap.next_client_id = 0;
        if let Some(&first_sid) = snap.session_order.first() {
            snap.session_order.push(first_sid);
        }
        if let Some(first_tab) = snap.sessions.first_mut().and_then(|s| s.tabs.first_mut()) {
            first_tab.zoomed_pane = Some(99);
        }
        let max_sid = snap.sessions.iter().map(|s| s.id).max().unwrap();
        let max_tid = snap
            .sessions
            .iter()
            .flat_map(|s| s.tabs.iter().map(|t| t.id))
            .max()
            .unwrap();
        let max_pid = snap.panes.iter().map(|p| p.id).max().unwrap().max(99);

        let mut restored = PaneoState::from_snapshot(Config::default(), snap);
        assert!(restored.next_session_id > max_sid);
        assert!(restored.next_tab_id > max_tid);
        assert!(restored.next_pane_id > max_pid);
        assert!(restored.next_client_id >= 1);
        assert_eq!(
            restored.session_order.len(),
            restored.sessions.len(),
            "duplicate session_order entries must be deduplicated"
        );

        let existing_panes = restored.panes.len();
        let (new_sid, _) = restored.create_session(Some("fresh".into()), size, None);
        assert!(new_sid > max_sid);
        assert_eq!(restored.panes.len(), existing_panes + 1);
    }

    #[test]
    fn session_switcher_previews_hovered_and_selected_session_in_background() {
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };

        let (alpha_sid, _) = state.create_session(Some("alpha".into()), size, None);
        let (beta_sid, _) = state.create_session(Some("beta".into()), size, None);
        let (gamma_sid, _) = state.create_session(Some("gamma".into()), size, None);

        state.sessions.get_mut(&alpha_sid).unwrap().tabs[0].name = "alpha-tab".into();
        state.sessions.get_mut(&beta_sid).unwrap().tabs[0].name = "beta-tab".into();
        state.sessions.get_mut(&gamma_sid).unwrap().tabs[0].name = "gamma-tab".into();

        let alpha_pid = state.sessions[&alpha_sid].tabs[0].active_pane;
        let beta_pid = state.sessions[&beta_sid].tabs[0].active_pane;
        let gamma_pid = state.sessions[&gamma_sid].tabs[0].active_pane;

        let _ = state.feed_pty_output(alpha_pid, b"ALPHA_BG_CONTENT");
        let _ = state.feed_pty_output(beta_pid, b"BETA_BG_CONTENT");
        let _ = state.feed_pty_output(gamma_pid, b"GAMMA_BG_CONTENT");

        // Attach to the middle session ("beta").
        let (cid, sid, _, _) = state
            .attach_client(Some("beta".into()), false, size, None)
            .unwrap();
        assert_eq!(sid, beta_sid);
        let _ = state.render_client(cid);

        let full_screen_text = |st: &mut PaneoState| -> String {
            let _ = st.render_client(cid).expect("frame");
            let c = &st.clients[&cid];
            let cols = c.prev_size.cols as usize;
            let rows = c.prev_size.rows as usize;
            (0..rows)
                .map(|y| {
                    c.prev_cells[y * cols..(y + 1) * cols]
                        .iter()
                        .map(|cell| cell.ch)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 1. Opening the switcher pre-selects the current session ("beta") without jumping.
        let _ = state.execute_action(cid, Action::ToggleSessionSwitcher);
        match &state.clients[&cid].mode {
            ClientMode::SessionSwitcher(s) => {
                assert_eq!(s.selected, 1);
                assert_eq!(s.selected_session_id(), Some(beta_sid));
                assert!(!s.is_previewing_other());
            }
            other => panic!("expected SessionSwitcher, got {other:?}"),
        }
        let open_screen = full_screen_text(&mut state);
        assert!(open_screen.contains("BETA_BG_CONTENT"));
        assert!(open_screen.contains("beta-tab"));
        assert!(open_screen.contains(" SESSIONS "));
        assert!(!open_screen.contains(" PREVIEW "));
        assert_eq!(state.clients[&cid].modal_hitboxes.rows.len(), 3);

        // 2. Pressing Down selects "gamma" and previews it live in the background without switching or resizing.
        let down_eff = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Down,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(
            down_eff.is_empty(),
            "previewing must not emit ResizePty or other side effects: {down_eff:?}"
        );
        assert_eq!(state.clients[&cid].session_id, beta_sid);
        let preview_gamma = full_screen_text(&mut state);
        assert!(preview_gamma.contains("GAMMA_BG_CONTENT"));
        assert!(preview_gamma.contains("gamma-tab"));
        assert!(preview_gamma.contains(" PREVIEW "));
        assert!(preview_gamma.contains("Sessions · live preview"));
        assert!(!preview_gamma.contains("BETA_BG_CONTENT"));
        // Outer terminal window title remains anchored to the attached session ("beta").
        let title_frame = state.render_client(cid).expect("frame");
        assert!(
            title_frame
                .title
                .as_deref()
                .is_some_and(|t| t.contains("beta")),
            "expected outer title to stay on attached session, got {:?}",
            title_frame.title
        );

        // 3. Mouse hover over row 0 ("alpha") immediately previews "alpha" in the background.
        let row0 = state.clients[&cid].modal_hitboxes.rows[0];
        let hover_eff = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Moved,
                col: row0.x_start + 2,
                row: row0.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(hover_eff.is_empty());
        assert_eq!(state.clients[&cid].session_id, beta_sid);
        let preview_alpha = full_screen_text(&mut state);
        assert!(preview_alpha.contains("ALPHA_BG_CONTENT"));
        assert!(preview_alpha.contains("alpha-tab"));

        // Horizontal hover within the same row is a no-op (does not re-dirty).
        let _ = state.take_dirty();
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Moved,
                col: row0.x_start + 5,
                row: row0.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(!state.take_dirty());

        // Live PTY output arriving in the previewed session updates the background immediately,
        // and DEC 2026 sync update tracking follows the previewed session's visible panes.
        let _ = state.feed_pty_output(alpha_pid, b"\r\nALPHA_LIVE_LINE");
        let live_alpha = full_screen_text(&mut state);
        assert!(live_alpha.contains("ALPHA_LIVE_LINE"));

        let _ = state.feed_pty_output(alpha_pid, b"\x1b[?2026h");
        assert!(state.client_has_sync_update(cid));
        let _ = state.feed_pty_output(alpha_pid, b"\x1b[?2026l");
        assert!(!state.client_has_sync_update(cid));

        // 4. Filtering to a brand-new session name selects "+ Create session" and falls back to attached session.
        for ch in "delta".chars() {
            let _ = state.handle_key(
                cid,
                KeyEvent {
                    code: KeyCode::Char(ch),
                    modifiers: KeyModifiers::NONE,
                },
            );
        }
        let create_screen = full_screen_text(&mut state);
        assert!(create_screen.contains("+ Create session \"delta\""));
        assert!(create_screen.contains("BETA_BG_CONTENT"));
        assert!(create_screen.contains(" SESSIONS "));
        assert!(!create_screen.contains(" PREVIEW "));

        // 5. Pressing Esc cancels cleanly back to attached session ("beta").
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(state.clients[&cid].session_id, beta_sid);
        let restored = full_screen_text(&mut state);
        assert!(restored.contains("BETA_BG_CONTENT"));
        assert!(restored.contains(" PANEO "));

        // 6. Re-open, hover "gamma", and press Enter to confirm switch.
        let _ = state.execute_action(cid, Action::ToggleSessionSwitcher);
        let _ = state.render_client(cid);
        let row2 = state.clients[&cid].modal_hitboxes.rows[2];
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Moved,
                col: row2.x_start + 1,
                row: row2.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(matches!(state.clients[&cid].mode, ClientMode::Normal));
        assert_eq!(state.clients[&cid].session_id, gamma_sid);
    }

    #[test]
    fn session_switcher_scroll_viewport_stays_sticky_on_mouse_hover() {
        use paneo_protocol::KeyModifiers;

        let mut state = PaneoState::new(Config::default());
        let size = Size { cols: 100, rows: 30 };
        for i in 0..14 {
            let _ = state.create_session(Some(format!("sess-{i:02}")), size, None);
        }
        let (cid, _, _, _) = state
            .attach_client(Some("sess-00".into()), false, size, None)
            .unwrap();
        let _ = state.execute_action(cid, Action::ToggleSessionSwitcher);
        let _ = state.render_client(cid);

        // Jump to the last item so the list scrolls down.
        let _ = state.handle_key(
            cid,
            KeyEvent {
                code: KeyCode::End,
                modifiers: KeyModifiers::NONE,
            },
        );
        let _ = state.render_client(cid);
        let scroll_after_end = match &state.clients[&cid].mode {
            ClientMode::SessionSwitcher(s) => {
                assert_eq!(s.selected, 13);
                assert!(s.scroll_offset > 0, "expected scrolled list");
                s.scroll_offset
            }
            other => panic!("expected SessionSwitcher, got {other:?}"),
        };

        // Hovering the top visible row inside the scrolled viewport must keep scroll_offset stable.
        let top_visible = state.clients[&cid].modal_hitboxes.rows[0];
        assert_eq!(top_visible.item_index, scroll_after_end);
        let _ = state.handle_mouse(
            cid,
            MouseEvent {
                kind: MouseEventKind::Moved,
                col: top_visible.x_start + 1,
                row: top_visible.row,
                modifiers: KeyModifiers::NONE,
            },
        );
        let _ = state.render_client(cid);
        match &state.clients[&cid].mode {
            ClientMode::SessionSwitcher(s) => {
                assert_eq!(s.selected, scroll_after_end);
                assert_eq!(
                    s.scroll_offset, scroll_after_end,
                    "hovering a visible row must not jump the scroll viewport"
                );
            }
            other => panic!("expected SessionSwitcher, got {other:?}"),
        }
    }
}
