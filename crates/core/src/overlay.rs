use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use paneo_config::{
    BorderStyle, ConfigFile, KeyBindings, KeyPreset, PaneFrames, StatusBarPosition, parse_key,
};
use paneo_protocol::{Action, Direction, SessionId, SessionSummary};

#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub label: String,
    pub keywords: &'static str,
    pub key_hint: String,
    pub featured: bool,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub struct PaletteState {
    pub query: String,
    pub selected: usize,
    pub items: Vec<PaletteItem>,
}

impl PaletteState {
    pub fn new(keys: &KeyBindings) -> Self {
        // (action, featured_in_quick_actions, search_keywords)
        let catalog: Vec<(Action, bool, &'static str)> = vec![
            (Action::SplitRight, true, "split right vertical pane side column"),
            (Action::SplitDown, true, "split down horizontal pane bottom stack"),
            (Action::ToggleFloat, true, "float floating scratchpad popup overlay terminal"),
            (Action::NewTab, true, "new tab window create open"),
            (Action::ToggleSessionSwitcher, true, "session switch project workspace list create"),
            (Action::NewSession(None), false, "new create session workspace"),
            (Action::RenameSession, false, "rename session name title label current"),
            (Action::SetCwdPrompt, false, "set change working directory cwd folder path cd"),
            (Action::ToggleConfigPanel, true, "config settings preferences theme colors border keys"),
            (Action::ToggleZoom, true, "zoom fullscreen maximize pane"),
            (Action::EnterCopyMode, true, "copy scrollback history search select yank"),
            (Action::ClosePane, true, "close kill exit pane"),
            (Action::Detach, true, "detach disconnect background leave session"),
            (Action::RenameTabPrompt, false, "rename tab name title label window current"),
            (Action::NextTab, false, "next tab right switch window"),
            (Action::PrevTab, false, "previous prev tab left switch window"),
            (Action::CloseTab, false, "close kill tab window"),
            (Action::FocusDirection(Direction::Left), false, "focus move pane left arrow"),
            (Action::FocusDirection(Direction::Down), false, "focus move pane down arrow"),
            (Action::FocusDirection(Direction::Up), false, "focus move pane up arrow"),
            (Action::FocusDirection(Direction::Right), false, "focus move pane right arrow"),
            (Action::FocusNextPane, false, "focus next cycle pane"),
            (Action::FocusPrevPane, false, "focus previous cycle pane"),
            (
                Action::ResizePane {
                    direction: Direction::Left,
                    delta: 4,
                },
                false,
                "resize shrink grow width pane left arrow",
            ),
            (
                Action::ResizePane {
                    direction: Direction::Down,
                    delta: 2,
                },
                false,
                "resize shrink grow height pane down arrow",
            ),
            (
                Action::ResizePane {
                    direction: Direction::Up,
                    delta: 2,
                },
                false,
                "resize shrink grow height pane up arrow",
            ),
            (
                Action::ResizePane {
                    direction: Direction::Right,
                    delta: 4,
                },
                false,
                "resize shrink grow width pane right arrow",
            ),
            (Action::YankLastCommandOutput, false, "yank copy clipboard last command output osc133"),
            (Action::TogglePassthroughLock, false, "lock unlock passthrough nested ssh keys f12"),
            (Action::ReloadConfig, false, "reload refresh config toml"),
            (Action::ReloadServer, false, "hot reload upgrade update server daemon restart keep sessions"),
            (Action::CheckForUpdates, false, "check updates upgrade release github version latest download"),
            (Action::ToggleRecord, false, "record session bug report issue log debug trace capture"),
            (Action::QuitServer, false, "quit stop kill shutdown server daemon all"),
        ];

        let items = catalog
            .into_iter()
            .map(|(action, featured, keywords)| {
                let key_hint = keys.hint_for(&action).unwrap_or_default();
                PaletteItem {
                    label: action.display_name().to_string(),
                    keywords,
                    key_hint,
                    featured,
                    action,
                }
            })
            .collect();

        Self {
            query: String::new(),
            selected: 0,
            items,
        }
    }

    pub fn is_searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    pub fn total_commands(&self) -> usize {
        self.items.len()
    }

    pub fn filtered(&self) -> Vec<&PaletteItem> {
        if !self.is_searching() {
            return self.items.iter().filter(|i| i.featured).collect();
        }
        let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
        let pattern = Pattern::new(
            &self.query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
        );
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, &PaletteItem)> = self
            .items
            .iter()
            .filter_map(|item| {
                let label_score = pattern.score(Utf32Str::new(&item.label, &mut buf), &mut matcher);
                let kw_score = pattern
                    .score(Utf32Str::new(item.keywords, &mut buf), &mut matcher)
                    .map(|s| s / 2);
                let best = match (label_score, kw_score) {
                    (Some(a), Some(b)) => Some(a.saturating_add(100).max(b)),
                    (Some(a), None) => Some(a.saturating_add(100)),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                best.map(|score| (score, item))
            })
            .collect();
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        scored.into_iter().map(|(_, item)| item).collect()
    }

    pub fn clamp_selection(&mut self) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

#[derive(Debug, Clone)]
pub struct SwitcherState {
    pub query: String,
    pub selected: usize,
    pub scroll_offset: usize,
    pub current_session_id: SessionId,
    pub sessions: Vec<SessionSummary>,
}

impl SwitcherState {
    pub fn new(sessions: Vec<SessionSummary>, current_session_id: SessionId) -> Self {
        let selected = sessions
            .iter()
            .position(|s| s.id == current_session_id)
            .unwrap_or(0);
        Self {
            query: String::new(),
            selected,
            scroll_offset: 0,
            current_session_id,
            sessions,
        }
    }

    pub fn selected_session_id(&self) -> Option<SessionId> {
        self.filtered().get(self.selected).map(|s| s.id)
    }

    pub fn is_previewing_other(&self) -> bool {
        self.selected_session_id()
            .is_some_and(|sid| sid != self.current_session_id)
    }

    pub fn filtered(&self) -> Vec<&SessionSummary> {
        if self.query.trim().is_empty() {
            return self.sessions.iter().collect();
        }
        let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
        let pattern = Pattern::new(
            &self.query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
        );
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, &SessionSummary)> = self
            .sessions
            .iter()
            .filter_map(|s| {
                let haystack = Utf32Str::new(&s.name, &mut buf);
                pattern.score(haystack, &mut matcher).map(|score| (score, s))
            })
            .collect();
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        scored.into_iter().map(|(_, s)| s).collect()
    }

    pub fn total_rows(&self) -> usize {
        let matched = self.filtered().len();
        let create_row = if !self.query.trim().is_empty()
            && !self.sessions.iter().any(|s| s.name == self.query.trim())
        {
            1
        } else {
            0
        };
        matched + create_row
    }

    pub fn clamp_selection(&mut self) {
        let total = self.total_rows();
        if total == 0 {
            self.selected = 0;
        } else if self.selected >= total {
            self.selected = total - 1;
        }
    }
}

#[derive(Debug, Clone)]
pub struct CopyModeState {
    /// Cursor column within pane viewport.
    pub cursor_col: u16,
    /// Cursor row within pane viewport (0 = top of visible pane).
    pub cursor_row: u16,
    /// Visual selection anchor in `(absolute_line_from_top_of_history, col)`.
    pub anchor: Option<(usize, u16)>,
    /// Active incremental search query.
    pub search_input: Option<String>,
    pub last_search: Option<String>,
}

impl CopyModeState {
    pub fn new(cursor_col: u16, cursor_row: u16) -> Self {
        Self {
            cursor_col,
            cursor_row,
            anchor: None,
            search_input: None,
            last_search: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSection {
    Appearance,
    Behavior,
    Keybindings,
}

impl ConfigSection {
    pub fn title(self) -> &'static str {
        match self {
            ConfigSection::Appearance => "APPEARANCE",
            ConfigSection::Behavior => "BEHAVIOR",
            ConfigSection::Keybindings => "KEYBINDINGS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
    ThemePreset,
    PaneFrames,
    BorderStyle,
    StatusBar,
    FloatWidth,
    FloatHeight,
    Mouse,
    OpenLinks,
    TrimCopiedWhitespace,
    CheckForUpdates,
    AutoReloadBinary,
    ScrollbackLines,
    Shell,
    KeyPreset,
    LeaderKey,
    LeaderOpensPalette,
    PassthroughLock,
    DirectChords,
    WhichKeyPopup,
}

impl ConfigField {
    pub const ALL: [ConfigField; 19] = [
        ConfigField::ThemePreset,
        ConfigField::PaneFrames,
        ConfigField::BorderStyle,
        ConfigField::StatusBar,
        ConfigField::FloatWidth,
        ConfigField::FloatHeight,
        ConfigField::Mouse,
        ConfigField::OpenLinks,
        ConfigField::TrimCopiedWhitespace,
        ConfigField::CheckForUpdates,
        ConfigField::AutoReloadBinary,
        ConfigField::ScrollbackLines,
        ConfigField::Shell,
        ConfigField::KeyPreset,
        ConfigField::LeaderKey,
        ConfigField::LeaderOpensPalette,
        ConfigField::PassthroughLock,
        ConfigField::DirectChords,
        ConfigField::WhichKeyPopup,
    ];

    pub fn section(self) -> ConfigSection {
        match self {
            ConfigField::ThemePreset
            | ConfigField::PaneFrames
            | ConfigField::BorderStyle
            | ConfigField::StatusBar
            | ConfigField::FloatWidth
            | ConfigField::FloatHeight => ConfigSection::Appearance,
            ConfigField::Mouse
            | ConfigField::OpenLinks
            | ConfigField::TrimCopiedWhitespace
            | ConfigField::CheckForUpdates
            | ConfigField::AutoReloadBinary
            | ConfigField::ScrollbackLines
            | ConfigField::Shell => ConfigSection::Behavior,
            ConfigField::KeyPreset
            | ConfigField::LeaderKey
            | ConfigField::LeaderOpensPalette
            | ConfigField::PassthroughLock
            | ConfigField::DirectChords
            | ConfigField::WhichKeyPopup => ConfigSection::Keybindings,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ConfigField::ThemePreset => "Theme preset",
            ConfigField::PaneFrames => "Pane frames",
            ConfigField::BorderStyle => "Border style",
            ConfigField::StatusBar => "Status bar",
            ConfigField::FloatWidth => "Float width",
            ConfigField::FloatHeight => "Float height",
            ConfigField::Mouse => "Mouse support",
            ConfigField::OpenLinks => "Clickable links (Ctrl+Click)",
            ConfigField::TrimCopiedWhitespace => "Trim copied whitespace",
            ConfigField::CheckForUpdates => "Check for updates",
            ConfigField::AutoReloadBinary => "Auto-reload on update",
            ConfigField::ScrollbackLines => "Scrollback lines",
            ConfigField::Shell => "Default shell",
            ConfigField::KeyPreset => "Keybinding preset",
            ConfigField::LeaderKey => "Palette / leader key",
            ConfigField::LeaderOpensPalette => "Leader opens palette",
            ConfigField::PassthroughLock => "Passthrough lock key",
            ConfigField::DirectChords => "Direct arrow shortcuts",
            ConfigField::WhichKeyPopup => "Which-Key popup",
        }
    }

    pub fn is_text(self) -> bool {
        matches!(
            self,
            ConfigField::Shell | ConfigField::LeaderKey | ConfigField::PassthroughLock
        )
    }

    pub fn is_bool(self) -> bool {
        matches!(
            self,
            ConfigField::Mouse
                | ConfigField::OpenLinks
                | ConfigField::TrimCopiedWhitespace
                | ConfigField::CheckForUpdates
                | ConfigField::AutoReloadBinary
                | ConfigField::LeaderOpensPalette
                | ConfigField::DirectChords
                | ConfigField::WhichKeyPopup
        )
    }
}

const THEME_PRESETS: [&str; 6] = [
    "adaptive",
    "dracula",
    "catppuccin-mocha",
    "tokyo-night",
    "gruvbox-dark",
    "rose-pine",
];

const SCROLLBACK_PRESETS: [usize; 7] = [1_000, 2_000, 5_000, 10_000, 25_000, 50_000, 100_000];

#[derive(Debug, Clone)]
pub struct ConfigPanelState {
    pub original: ConfigFile,
    pub draft: ConfigFile,
    pub selected: usize,
    pub editing_text: Option<String>,
    pub dirty: bool,
    /// When true, renders and behaves as the welcoming first-launch setup wizard.
    pub first_launch_wizard: bool,
    /// Optional status feedback `(message, is_error)`.
    pub status: Option<(String, bool)>,
}

impl ConfigPanelState {
    pub fn new(current: ConfigFile) -> Self {
        Self {
            original: current.clone(),
            draft: current,
            selected: 0,
            editing_text: None,
            dirty: false,
            first_launch_wizard: false,
            status: None,
        }
    }

    pub fn new_wizard(current: ConfigFile) -> Self {
        Self {
            first_launch_wizard: true,
            ..Self::new(current)
        }
    }

    pub fn current_field(&self) -> ConfigField {
        ConfigField::ALL[self.selected.min(ConfigField::ALL.len() - 1)]
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = ConfigField::ALL.len() as isize;
        let next = (self.selected as isize + delta).rem_euclid(len) as usize;
        self.selected = next;
        self.status = None;
    }

    pub fn begin_text_edit(&mut self) {
        let current = match self.current_field() {
            ConfigField::Shell => self.draft.general.shell.clone(),
            ConfigField::LeaderKey => self.draft.keys.leader.clone(),
            ConfigField::PassthroughLock => self.draft.keys.passthrough_lock.clone(),
            _ => return,
        };
        self.editing_text = Some(current);
        self.status = None;
    }

    pub fn commit_text_edit(&mut self) -> Result<bool, String> {
        let Some(raw) = self.editing_text.take() else {
            return Ok(false);
        };
        let trimmed = raw.trim().to_string();
        match self.current_field() {
            ConfigField::Shell => {
                self.draft.general.shell = trimmed;
            }
            ConfigField::LeaderKey => {
                if let Err(e) = parse_key(&trimmed) {
                    self.editing_text = Some(raw);
                    return Err(format!("Invalid key: {e}"));
                }
                self.draft.keys.leader = trimmed;
            }
            ConfigField::PassthroughLock => {
                if let Err(e) = parse_key(&trimmed) {
                    self.editing_text = Some(raw);
                    return Err(format!("Invalid key: {e}"));
                }
                self.draft.keys.passthrough_lock = trimmed;
            }
            _ => return Ok(false),
        }
        self.dirty = self.draft != self.original;
        self.status = None;
        Ok(true)
    }

    /// Cycle enums, toggle booleans, or step numeric settings. Returns `true` if `draft` changed.
    pub fn step_field(&mut self, dir: i32) -> bool {
        let field = self.current_field();
        let step = if dir >= 0 { 1isize } else { -1isize };
        match field {
            ConfigField::ThemePreset => {
                let idx = THEME_PRESETS
                    .iter()
                    .position(|p| p.eq_ignore_ascii_case(&self.draft.theme.preset))
                    .unwrap_or(0) as isize;
                let next = (idx + step).rem_euclid(THEME_PRESETS.len() as isize) as usize;
                self.draft.theme.preset = THEME_PRESETS[next].to_string();
            }
            ConfigField::PaneFrames => {
                let all = [PaneFrames::Dividers, PaneFrames::Boxes, PaneFrames::None];
                let idx = all
                    .iter()
                    .position(|&v| v == self.draft.general.pane_frames)
                    .unwrap_or(0) as isize;
                let next = (idx + step).rem_euclid(all.len() as isize) as usize;
                self.draft.general.pane_frames = all[next];
            }
            ConfigField::BorderStyle => {
                let all = [
                    BorderStyle::Rounded,
                    BorderStyle::Sharp,
                    BorderStyle::Double,
                    BorderStyle::Minimal,
                ];
                let idx = all
                    .iter()
                    .position(|&v| v == self.draft.general.border_style)
                    .unwrap_or(0) as isize;
                let next = (idx + step).rem_euclid(all.len() as isize) as usize;
                self.draft.general.border_style = all[next];
            }
            ConfigField::StatusBar => {
                let all = [
                    StatusBarPosition::Top,
                    StatusBarPosition::Bottom,
                    StatusBarPosition::Hidden,
                ];
                let idx = all
                    .iter()
                    .position(|&v| v == self.draft.general.status_bar)
                    .unwrap_or(0) as isize;
                let next = (idx + step).rem_euclid(all.len() as isize) as usize;
                self.draft.general.status_bar = all[next];
            }
            ConfigField::FloatWidth => {
                let cur = self.draft.general.float_width_percent as i32;
                self.draft.general.float_width_percent = (cur + dir * 5).clamp(30, 95) as u16;
            }
            ConfigField::FloatHeight => {
                let cur = self.draft.general.float_height_percent as i32;
                self.draft.general.float_height_percent = (cur + dir * 5).clamp(30, 95) as u16;
            }
            ConfigField::Mouse => {
                self.draft.general.mouse = !self.draft.general.mouse;
            }
            ConfigField::OpenLinks => {
                self.draft.general.open_links = !self.draft.general.open_links;
            }
            ConfigField::TrimCopiedWhitespace => {
                self.draft.general.trim_copied_whitespace =
                    !self.draft.general.trim_copied_whitespace;
            }
            ConfigField::CheckForUpdates => {
                self.draft.general.check_for_updates = !self.draft.general.check_for_updates;
            }
            ConfigField::AutoReloadBinary => {
                self.draft.general.auto_reload_binary = !self.draft.general.auto_reload_binary;
            }
            ConfigField::ScrollbackLines => {
                let cur = self.draft.general.scrollback_lines;
                let idx = SCROLLBACK_PRESETS
                    .iter()
                    .position(|&v| v >= cur)
                    .unwrap_or(SCROLLBACK_PRESETS.len() - 1) as isize;
                let next = (idx + step).clamp(0, (SCROLLBACK_PRESETS.len() - 1) as isize) as usize;
                self.draft.general.scrollback_lines = SCROLLBACK_PRESETS[next];
            }
            ConfigField::KeyPreset => {
                let all = [KeyPreset::Paneo, KeyPreset::LeaderOnly, KeyPreset::Tmux];
                let idx = all
                    .iter()
                    .position(|&v| v == self.draft.keys.preset)
                    .unwrap_or(0) as isize;
                let next = (idx + step).rem_euclid(all.len() as isize) as usize;
                self.draft.keys.preset = all[next];
                match all[next] {
                    KeyPreset::Paneo => {
                        self.draft.keys.direct_chords = true;
                        self.draft.keys.leader_opens_palette = true;
                        if self.draft.keys.leader == "ctrl+b" {
                            self.draft.keys.leader = "ctrl+space".to_string();
                        }
                    }
                    KeyPreset::LeaderOnly => {
                        self.draft.keys.direct_chords = false;
                        self.draft.keys.leader_opens_palette = false;
                        if self.draft.keys.leader == "ctrl+b" {
                            self.draft.keys.leader = "ctrl+space".to_string();
                        }
                    }
                    KeyPreset::Tmux => {
                        self.draft.keys.direct_chords = false;
                        self.draft.keys.leader_opens_palette = false;
                        if self.draft.keys.leader == "ctrl+space" {
                            self.draft.keys.leader = "ctrl+b".to_string();
                        }
                    }
                }
            }
            ConfigField::LeaderOpensPalette => {
                self.draft.keys.leader_opens_palette = !self.draft.keys.leader_opens_palette;
            }
            ConfigField::DirectChords => {
                self.draft.keys.direct_chords = !self.draft.keys.direct_chords;
            }
            ConfigField::WhichKeyPopup => {
                self.draft.keys.which_key_popup = !self.draft.keys.which_key_popup;
            }
            ConfigField::Shell | ConfigField::LeaderKey | ConfigField::PassthroughLock => {
                return false;
            }
        }
        self.dirty = self.draft != self.original;
        self.status = None;
        true
    }

    pub fn format_value(&self, field: ConfigField) -> String {
        match field {
            ConfigField::ThemePreset => self.draft.theme.preset.clone(),
            ConfigField::PaneFrames => match self.draft.general.pane_frames {
                PaneFrames::Dividers => "dividers".to_string(),
                PaneFrames::Boxes => "boxes".to_string(),
                PaneFrames::None => "none".to_string(),
            },
            ConfigField::BorderStyle => match self.draft.general.border_style {
                BorderStyle::Rounded => "rounded".to_string(),
                BorderStyle::Sharp => "sharp".to_string(),
                BorderStyle::Double => "double".to_string(),
                BorderStyle::Minimal => "minimal".to_string(),
            },
            ConfigField::StatusBar => match self.draft.general.status_bar {
                StatusBarPosition::Bottom => "bottom".to_string(),
                StatusBarPosition::Top => "top".to_string(),
                StatusBarPosition::Hidden => "hidden".to_string(),
            },
            ConfigField::FloatWidth => format!("{}%", self.draft.general.float_width_percent),
            ConfigField::FloatHeight => format!("{}%", self.draft.general.float_height_percent),
            ConfigField::Mouse => bool_badge(self.draft.general.mouse),
            ConfigField::OpenLinks => bool_badge(self.draft.general.open_links),
            ConfigField::TrimCopiedWhitespace => {
                bool_badge(self.draft.general.trim_copied_whitespace)
            }
            ConfigField::CheckForUpdates => bool_badge(self.draft.general.check_for_updates),
            ConfigField::AutoReloadBinary => bool_badge(self.draft.general.auto_reload_binary),
            ConfigField::ScrollbackLines => self.draft.general.scrollback_lines.to_string(),
            ConfigField::Shell => {
                if self.draft.general.shell.is_empty() {
                    "auto ($SHELL)".to_string()
                } else {
                    self.draft.general.shell.clone()
                }
            }
            ConfigField::KeyPreset => match self.draft.keys.preset {
                KeyPreset::Paneo => "paneo".to_string(),
                KeyPreset::LeaderOnly => "leader_only".to_string(),
                KeyPreset::Tmux => "tmux".to_string(),
            },
            ConfigField::LeaderKey => self.draft.keys.leader.clone(),
            ConfigField::LeaderOpensPalette => bool_badge(self.draft.keys.leader_opens_palette),
            ConfigField::PassthroughLock => self.draft.keys.passthrough_lock.clone(),
            ConfigField::DirectChords => bool_badge(self.draft.keys.direct_chords),
            ConfigField::WhichKeyPopup => bool_badge(self.draft.keys.which_key_popup),
        }
    }
}

fn bool_badge(v: bool) -> String {
    if v {
        "● on".to_string()
    } else {
        "○ off".to_string()
    }
}

#[derive(Debug, Clone)]
pub struct RenameSessionState {
    pub input: String,
    pub error: Option<String>,
}

impl RenameSessionState {
    pub fn new(current_name: String) -> Self {
        Self {
            input: current_name,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RenameTabState {
    pub input: String,
    pub error: Option<String>,
}

impl RenameTabState {
    pub fn new(current_name: String) -> Self {
        Self {
            input: current_name,
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag: String,
    pub asset_url: String,
    pub asset_name: String,
    pub sha256_url: Option<String>,
    pub release_url: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePromptPhase {
    Confirm { selected_button: usize },
    Installing,
    Error { message: String, selected_button: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePromptState {
    pub info: UpdateInfo,
    pub phase: UpdatePromptPhase,
}

impl UpdatePromptState {
    pub fn new(info: UpdateInfo) -> Self {
        Self {
            info,
            phase: UpdatePromptPhase::Confirm { selected_button: 0 },
        }
    }

    pub fn new_installing(info: UpdateInfo) -> Self {
        Self {
            info,
            phase: UpdatePromptPhase::Installing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CwdSuggestionKind {
    Dir,
    Session,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdSuggestion {
    pub path: String,
    pub kind: CwdSuggestionKind,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SetCwdState {
    pub input: String,
    pub error: Option<String>,
    pub suggestions: Vec<CwdSuggestion>,
    pub selected: Option<usize>,
}

impl SetCwdState {
    pub fn new(current_cwd: String) -> Self {
        Self {
            input: current_cwd,
            error: None,
            suggestions: Vec::new(),
            selected: None,
        }
    }

    /// Inline ghost autosuggestion suffix extending `self.input`, if any.
    pub fn ghost_suffix(&self) -> Option<&str> {
        if self.input.is_empty() {
            return None;
        }
        let candidate = self
            .selected
            .and_then(|i| self.suggestions.get(i))
            .or_else(|| self.suggestions.first())?;
        let rest = candidate.path.strip_prefix(&self.input)?;
        if rest.is_empty() {
            return None;
        }
        // Avoid showing a child path like `/tools/` as inline ghost text when the user hasn't
        // typed a trailing `/` or navigated into the list yet.
        if self.selected.is_none() && rest.starts_with('/') {
            return None;
        }
        Some(rest)
    }

    pub fn ghost_full_path(&self) -> Option<String> {
        self.ghost_suffix()
            .map(|rest| format!("{}{rest}", self.input))
    }

    /// Compute the next input string when the user presses `Tab`.
    pub fn tab_completion(&self) -> Option<String> {
        if let Some(idx) = self.selected
            && let Some(item) = self.suggestions.get(idx)
        {
            return Some(item.path.clone());
        }
        if self.suggestions.is_empty() {
            return None;
        }
        let prefix_matches: Vec<&str> = self
            .suggestions
            .iter()
            .map(|s| s.path.as_str())
            .filter(|p| p.starts_with(&self.input))
            .collect();
        if prefix_matches.len() >= 2 {
            let lcp = longest_common_prefix(&prefix_matches);
            if lcp.len() > self.input.len() {
                return Some(lcp);
            }
            return Some(prefix_matches[0].to_string());
        }
        if let Some(&only) = prefix_matches.first() {
            return Some(only.to_string());
        }
        Some(self.suggestions[0].path.clone())
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.suggestions.len();
        if len == 0 {
            self.selected = None;
            return;
        }
        if delta > 0 {
            self.selected = Some(match self.selected {
                None => 0,
                Some(i) => (i + 1) % len,
            });
        } else if delta < 0 {
            self.selected = Some(match self.selected {
                None => len - 1,
                Some(0) => len - 1,
                Some(i) => i - 1,
            });
        }
    }

    pub fn clamp_selection(&mut self) {
        if self.suggestions.is_empty() {
            self.selected = None;
        } else if let Some(idx) = self.selected
            && idx >= self.suggestions.len()
        {
            self.selected = Some(self.suggestions.len() - 1);
        }
    }
}

fn longest_common_prefix(paths: &[&str]) -> String {
    let Some((first, rest)) = paths.split_first() else {
        return String::new();
    };
    let mut prefix: Vec<char> = first.chars().collect();
    for p in rest {
        let mut common = 0;
        for (a, b) in prefix.iter().zip(p.chars()) {
            if *a == b {
                common += 1;
            } else {
                break;
            }
        }
        prefix.truncate(common);
        if prefix.is_empty() {
            break;
        }
    }
    prefix.into_iter().collect()
}

#[derive(Debug, Clone)]
pub enum ClientMode {
    Normal,
    Leader,
    PassthroughLocked,
    CommandPalette(PaletteState),
    SessionSwitcher(SwitcherState),
    RenameSession(RenameSessionState),
    RenameTab(RenameTabState),
    SetCwd(SetCwdState),
    ConfigPanel(Box<ConfigPanelState>),
    UpdatePrompt(Box<UpdatePromptState>),
    CopyMode(CopyModeState),
}

impl ClientMode {
    pub fn label(&self) -> &'static str {
        match self {
            ClientMode::Normal => "PANEO",
            ClientMode::Leader => "LEADER",
            ClientMode::PassthroughLocked => "LOCKED",
            ClientMode::CommandPalette(_) => "PALETTE",
            ClientMode::SessionSwitcher(_) => "SESSIONS",
            ClientMode::RenameSession(_) => "RENAME",
            ClientMode::RenameTab(_) => "RENAME TAB",
            ClientMode::SetCwd(_) => "CWD",
            ClientMode::ConfigPanel(p) if p.first_launch_wizard => "SETUP",
            ClientMode::ConfigPanel(_) => "CONFIG",
            ClientMode::UpdatePrompt(_) => "UPDATE",
            ClientMode::CopyMode(_) => "COPY",
        }
    }
}
