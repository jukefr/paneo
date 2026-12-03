use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use paneo_config::{
    BorderStyle, ConfigFile, KeyBindings, KeyPreset, PaneFrames, StatusBarPosition, parse_key,
};
use paneo_protocol::{Action, Direction, SessionSummary};

#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub label: String,
    pub key_hint: String,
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
        let catalog = vec![
            Action::SplitRight,
            Action::SplitDown,
            Action::ClosePane,
            Action::ToggleFloat,
            Action::ToggleZoom,
            Action::NewTab,
            Action::NextTab,
            Action::PrevTab,
            Action::CloseTab,
            Action::ToggleSessionSwitcher,
            Action::ToggleConfigPanel,
            Action::EnterCopyMode,
            Action::YankLastCommandOutput,
            Action::TogglePassthroughLock,
            Action::FocusDirection(Direction::Left),
            Action::FocusDirection(Direction::Down),
            Action::FocusDirection(Direction::Up),
            Action::FocusDirection(Direction::Right),
            Action::ResizePane {
                direction: Direction::Left,
                delta: 4,
            },
            Action::ResizePane {
                direction: Direction::Down,
                delta: 2,
            },
            Action::ResizePane {
                direction: Direction::Up,
                delta: 2,
            },
            Action::ResizePane {
                direction: Direction::Right,
                delta: 4,
            },
            Action::ReloadConfig,
            Action::Detach,
            Action::QuitServer,
        ];

        let items = catalog
            .into_iter()
            .map(|action| {
                let key_hint = keys.hint_for(&action).unwrap_or_default();
                PaletteItem {
                    label: action.display_name().to_string(),
                    key_hint,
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

    pub fn filtered(&self) -> Vec<&PaletteItem> {
        if self.query.trim().is_empty() {
            return self.items.iter().collect();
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
                let haystack = Utf32Str::new(&item.label, &mut buf);
                pattern
                    .score(haystack, &mut matcher)
                    .map(|score| (score, item))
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
    pub sessions: Vec<SessionSummary>,
}

impl SwitcherState {
    pub fn new(sessions: Vec<SessionSummary>) -> Self {
        Self {
            query: String::new(),
            selected: 0,
            sessions,
        }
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
    TrimCopiedWhitespace,
    ScrollbackLines,
    Shell,
    KeyPreset,
    LeaderKey,
    PassthroughLock,
    DirectChords,
    WhichKeyPopup,
}

impl ConfigField {
    pub const ALL: [ConfigField; 15] = [
        ConfigField::ThemePreset,
        ConfigField::PaneFrames,
        ConfigField::BorderStyle,
        ConfigField::StatusBar,
        ConfigField::FloatWidth,
        ConfigField::FloatHeight,
        ConfigField::Mouse,
        ConfigField::TrimCopiedWhitespace,
        ConfigField::ScrollbackLines,
        ConfigField::Shell,
        ConfigField::KeyPreset,
        ConfigField::LeaderKey,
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
            | ConfigField::TrimCopiedWhitespace
            | ConfigField::ScrollbackLines
            | ConfigField::Shell => ConfigSection::Behavior,
            ConfigField::KeyPreset
            | ConfigField::LeaderKey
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
            ConfigField::TrimCopiedWhitespace => "Trim copied whitespace",
            ConfigField::ScrollbackLines => "Scrollback lines",
            ConfigField::Shell => "Default shell",
            ConfigField::KeyPreset => "Keybinding preset",
            ConfigField::LeaderKey => "Leader key",
            ConfigField::PassthroughLock => "Passthrough lock key",
            ConfigField::DirectChords => "Direct Alt+Shift chords",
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
                | ConfigField::TrimCopiedWhitespace
                | ConfigField::DirectChords
                | ConfigField::WhichKeyPopup
        )
    }
}

const THEME_PRESETS: [&str; 5] = [
    "adaptive",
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
            status: None,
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
                    StatusBarPosition::Bottom,
                    StatusBarPosition::Top,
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
            ConfigField::TrimCopiedWhitespace => {
                self.draft.general.trim_copied_whitespace =
                    !self.draft.general.trim_copied_whitespace;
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
                        if self.draft.keys.leader == "ctrl+b" {
                            self.draft.keys.leader = "ctrl+space".to_string();
                        }
                    }
                    KeyPreset::LeaderOnly => {
                        self.draft.keys.direct_chords = false;
                    }
                    KeyPreset::Tmux => {
                        self.draft.keys.direct_chords = false;
                        if self.draft.keys.leader == "ctrl+space" {
                            self.draft.keys.leader = "ctrl+b".to_string();
                        }
                    }
                }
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
            ConfigField::TrimCopiedWhitespace => {
                bool_badge(self.draft.general.trim_copied_whitespace)
            }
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
pub enum ClientMode {
    Normal,
    Leader,
    PassthroughLocked,
    CommandPalette(PaletteState),
    SessionSwitcher(SwitcherState),
    ConfigPanel(Box<ConfigPanelState>),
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
            ClientMode::ConfigPanel(_) => "CONFIG",
            ClientMode::CopyMode(_) => "COPY",
        }
    }
}
