use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use paneo_config::KeyBindings;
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

#[derive(Debug, Clone)]
pub enum ClientMode {
    Normal,
    Leader,
    PassthroughLocked,
    CommandPalette(PaletteState),
    SessionSwitcher(SwitcherState),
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
            ClientMode::CopyMode(_) => "COPY",
        }
    }
}
