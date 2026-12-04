use std::collections::HashMap;

use paneo_protocol::{Action, Direction, KeyCode, KeyEvent, KeyModifiers};
use serde::{Deserialize, Serialize};

use crate::{ConfigError, KeysConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeyPreset {
    #[default]
    Paneo,
    LeaderOnly,
    Tmux,
}

#[derive(Debug, Clone)]
pub struct KeyMapEntry {
    pub key_label: String,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub struct KeyBindings {
    pub leader: KeyEvent,
    pub leader_label: String,
    pub leader_opens_palette: bool,
    pub passthrough_lock: KeyEvent,
    pub passthrough_lock_label: String,
    pub direct_chords_enabled: bool,
    pub which_key_popup: bool,
    direct: HashMap<KeyEvent, Action>,
    leader_map: HashMap<KeyEvent, Action>,
    /// Ordered entries for the Which-Key bar and Command Palette hints.
    pub leader_entries: Vec<KeyMapEntry>,
    pub direct_entries: Vec<KeyMapEntry>,
}

impl KeyBindings {
    pub fn from_config(cfg: &KeysConfig) -> Result<Self, ConfigError> {
        let leader = parse_key(&cfg.leader)?;
        let passthrough_lock = parse_key(&cfg.passthrough_lock)?;
        let direct_enabled = cfg.direct_chords;
        let leader_opens_palette = cfg.leader_opens_palette;

        let mut direct: HashMap<KeyEvent, Action> = HashMap::new();
        let mut leader_map: HashMap<KeyEvent, Action> = HashMap::new();

        // Populate arrow-first direct shortcuts (with optional letter aliases where helpful).
        if direct_enabled {
            let defaults = [
                ("alt+shift+left", Action::FocusDirection(Direction::Left)),
                ("alt+shift+down", Action::FocusDirection(Direction::Down)),
                ("alt+shift+up", Action::FocusDirection(Direction::Up)),
                ("alt+shift+right", Action::FocusDirection(Direction::Right)),
                (
                    "ctrl+alt+left",
                    Action::ResizePane {
                        direction: Direction::Left,
                        delta: 4,
                    },
                ),
                (
                    "ctrl+alt+down",
                    Action::ResizePane {
                        direction: Direction::Down,
                        delta: 2,
                    },
                ),
                (
                    "ctrl+alt+up",
                    Action::ResizePane {
                        direction: Direction::Up,
                        delta: 2,
                    },
                ),
                (
                    "ctrl+alt+right",
                    Action::ResizePane {
                        direction: Direction::Right,
                        delta: 4,
                    },
                ),
                ("alt+shift+pageup", Action::PrevTab),
                ("alt+shift+pagedown", Action::NextTab),
                ("alt+shift+[", Action::PrevTab),
                ("alt+shift+]", Action::NextTab),
                ("alt+shift+enter", Action::SplitRight),
                ("alt+shift+\\", Action::SplitDown),
                ("alt+shift+f", Action::ToggleFloat),
                ("alt+shift+p", Action::ToggleCommandPalette),
                ("alt+shift+s", Action::ToggleSessionSwitcher),
                ("alt+shift+,", Action::ToggleConfigPanel),
                ("alt+shift+t", Action::NewTab),
                ("alt+shift+x", Action::CloseTab),
                ("alt+shift+r", Action::RenameTabPrompt),
                ("alt+shift+w", Action::ClosePane),
                ("alt+shift+z", Action::ToggleZoom),
                ("alt+shift+o", Action::FocusNextPane),
                ("alt+shift+d", Action::Detach),
                ("alt+shift+n", Action::NewSession(None)),
                ("alt+shift+e", Action::RenameSession),
                ("alt+shift+c", Action::EnterCopyMode),
                ("alt+shift+y", Action::YankLastCommandOutput),
                ("alt+1", Action::SelectTab(0)),
                ("alt+2", Action::SelectTab(1)),
                ("alt+3", Action::SelectTab(2)),
                ("alt+4", Action::SelectTab(3)),
                ("alt+5", Action::SelectTab(4)),
                ("alt+6", Action::SelectTab(5)),
                ("alt+7", Action::SelectTab(6)),
                ("alt+8", Action::SelectTab(7)),
                ("alt+9", Action::SelectTab(8)),
            ];
            for (k, act) in defaults {
                direct.insert(parse_key(k)?, act);
            }
        }

        let default_leader: Vec<(&str, Action)> = match cfg.preset {
            KeyPreset::Tmux => vec![
                ("%", Action::SplitRight),
                ("\"", Action::SplitDown),
                ("x", Action::ClosePane),
                ("h", Action::FocusDirection(Direction::Left)),
                ("j", Action::FocusDirection(Direction::Down)),
                ("k", Action::FocusDirection(Direction::Up)),
                ("l", Action::FocusDirection(Direction::Right)),
                ("left", Action::FocusDirection(Direction::Left)),
                ("down", Action::FocusDirection(Direction::Down)),
                ("up", Action::FocusDirection(Direction::Up)),
                ("right", Action::FocusDirection(Direction::Right)),
                ("z", Action::ToggleZoom),
                ("f", Action::ToggleFloat),
                ("c", Action::NewTab),
                ("&", Action::CloseTab),
                ("n", Action::NextTab),
                ("p", Action::PrevTab),
                ("e", Action::RenameTabPrompt),
                ("shift+r", Action::RenameTabPrompt),
                ("s", Action::ToggleSessionSwitcher),
                ("$", Action::RenameSession),
                ("o", Action::FocusNextPane),
                (":", Action::ToggleCommandPalette),
                (",", Action::ToggleConfigPanel),
                ("[", Action::EnterCopyMode),
                ("y", Action::YankLastCommandOutput),
                ("g", Action::TogglePassthroughLock),
                ("r", Action::ReloadConfig),
                ("d", Action::Detach),
                ("1", Action::SelectTab(0)),
                ("2", Action::SelectTab(1)),
                ("3", Action::SelectTab(2)),
                ("4", Action::SelectTab(3)),
                ("5", Action::SelectTab(4)),
                ("6", Action::SelectTab(5)),
                ("7", Action::SelectTab(6)),
                ("8", Action::SelectTab(7)),
                ("9", Action::SelectTab(8)),
            ],
            KeyPreset::Paneo | KeyPreset::LeaderOnly => vec![
                ("v", Action::SplitRight),
                ("|", Action::SplitRight),
                ("s", Action::SplitDown),
                ("-", Action::SplitDown),
                ("x", Action::ClosePane),
                ("h", Action::FocusDirection(Direction::Left)),
                ("j", Action::FocusDirection(Direction::Down)),
                ("k", Action::FocusDirection(Direction::Up)),
                ("l", Action::FocusDirection(Direction::Right)),
                ("left", Action::FocusDirection(Direction::Left)),
                ("down", Action::FocusDirection(Direction::Down)),
                ("up", Action::FocusDirection(Direction::Up)),
                ("right", Action::FocusDirection(Direction::Right)),
                (
                    "shift+left",
                    Action::ResizePane {
                        direction: Direction::Left,
                        delta: 4,
                    },
                ),
                (
                    "shift+down",
                    Action::ResizePane {
                        direction: Direction::Down,
                        delta: 2,
                    },
                ),
                (
                    "shift+up",
                    Action::ResizePane {
                        direction: Direction::Up,
                        delta: 2,
                    },
                ),
                (
                    "shift+right",
                    Action::ResizePane {
                        direction: Direction::Right,
                        delta: 4,
                    },
                ),
                (
                    "shift+h",
                    Action::ResizePane {
                        direction: Direction::Left,
                        delta: 4,
                    },
                ),
                (
                    "shift+j",
                    Action::ResizePane {
                        direction: Direction::Down,
                        delta: 2,
                    },
                ),
                (
                    "shift+k",
                    Action::ResizePane {
                        direction: Direction::Up,
                        delta: 2,
                    },
                ),
                (
                    "shift+l",
                    Action::ResizePane {
                        direction: Direction::Right,
                        delta: 4,
                    },
                ),
                ("z", Action::ToggleZoom),
                ("f", Action::ToggleFloat),
                ("t", Action::NewTab),
                ("shift+x", Action::CloseTab),
                ("e", Action::RenameTabPrompt),
                ("shift+r", Action::RenameTabPrompt),
                ("n", Action::NextTab),
                ("b", Action::PrevTab),
                ("o", Action::FocusNextPane),
                ("p", Action::ToggleCommandPalette),
                ("w", Action::ToggleSessionSwitcher),
                ("shift+n", Action::NewSession(None)),
                ("$", Action::RenameSession),
                (",", Action::ToggleConfigPanel),
                ("[", Action::EnterCopyMode),
                ("y", Action::YankLastCommandOutput),
                ("g", Action::TogglePassthroughLock),
                ("r", Action::ReloadConfig),
                ("d", Action::Detach),
                ("q", Action::QuitServer),
                ("1", Action::SelectTab(0)),
                ("2", Action::SelectTab(1)),
                ("3", Action::SelectTab(2)),
                ("4", Action::SelectTab(3)),
                ("5", Action::SelectTab(4)),
                ("6", Action::SelectTab(5)),
                ("7", Action::SelectTab(6)),
                ("8", Action::SelectTab(7)),
                ("9", Action::SelectTab(8)),
            ],
        };

        for (k, act) in default_leader {
            leader_map.insert(parse_key(k)?, act);
        }

        // Apply user overrides.
        for (k_str, act_str) in &cfg.direct {
            let key = parse_key(k_str)?;
            let action = parse_action(act_str)?;
            if action == Action::Noop {
                direct.remove(&key);
            } else {
                direct.insert(key, action);
            }
        }
        for (k_str, act_str) in &cfg.leader_map {
            let key = parse_key(k_str)?;
            let action = parse_action(act_str)?;
            if action == Action::Noop {
                leader_map.remove(&key);
            } else {
                leader_map.insert(key, action);
            }
        }

        let mut leader_entries: Vec<KeyMapEntry> = leader_map
            .iter()
            .map(|(k, a)| KeyMapEntry {
                key_label: format_key(k),
                action: a.clone(),
            })
            .collect();
        leader_entries.sort_by(|a, b| a.key_label.cmp(&b.key_label));

        let mut direct_entries: Vec<KeyMapEntry> = direct
            .iter()
            .map(|(k, a)| KeyMapEntry {
                key_label: format_key(k),
                action: a.clone(),
            })
            .collect();
        direct_entries.sort_by(|a, b| a.key_label.cmp(&b.key_label));

        Ok(Self {
            leader_label: format_key(&leader),
            leader,
            leader_opens_palette,
            passthrough_lock_label: format_key(&passthrough_lock),
            passthrough_lock,
            direct_chords_enabled: direct_enabled,
            which_key_popup: cfg.which_key_popup,
            direct,
            leader_map,
            leader_entries,
            direct_entries,
        })
    }

    pub fn lookup_direct(&self, key: &KeyEvent) -> Option<&Action> {
        if !self.direct_chords_enabled {
            return None;
        }
        let norm = normalize_key(key);
        self.direct.get(&norm)
    }

    pub fn lookup_leader(&self, key: &KeyEvent) -> Option<&Action> {
        let norm = normalize_key(key);
        self.leader_map.get(&norm)
    }

    pub fn is_leader(&self, key: &KeyEvent) -> bool {
        normalize_key(key) == self.leader
    }

    pub fn is_passthrough_lock(&self, key: &KeyEvent) -> bool {
        normalize_key(key) == self.passthrough_lock
    }

    /// Returns the cleanest human-readable keybinding hint for a given action,
    /// preferring arrow keys over letter aliases and showing `Ctrl+Space` for the palette.
    pub fn hint_for(&self, action: &Action) -> Option<String> {
        if *action == Action::ToggleCommandPalette && self.leader_opens_palette {
            return Some(self.leader_label.clone());
        }
        if *action == Action::TogglePassthroughLock {
            return Some(self.passthrough_lock_label.clone());
        }
        if let Some(e) = pick_preferred_entry(&self.direct_entries, action) {
            return Some(e.key_label.clone());
        }
        if !self.leader_opens_palette
            && let Some(e) = pick_preferred_entry(&self.leader_entries, action)
        {
            return Some(format!("{} {}", self.leader_label, e.key_label));
        }
        None
    }

    /// Returns the shortest human-readable leader-map key label bound to `action`, if any.
    pub fn leader_key_for(&self, action: &Action) -> Option<&str> {
        self.leader_entries
            .iter()
            .filter(|e| &e.action == action)
            .min_by_key(|e| (e.key_label.chars().count(), &e.key_label))
            .map(|e| e.key_label.as_str())
    }
}

fn pick_preferred_entry<'a>(entries: &'a [KeyMapEntry], action: &Action) -> Option<&'a KeyMapEntry> {
    let mut matches = entries.iter().filter(|e| &e.action == action);
    let first = matches.next()?;
    let is_arrow_like = |label: &str| {
        label.contains('←')
            || label.contains('→')
            || label.contains('↑')
            || label.contains('↓')
            || label.contains("PgUp")
            || label.contains("PgDn")
    };
    if is_arrow_like(&first.key_label) {
        return Some(first);
    }
    matches.find(|e| is_arrow_like(&e.key_label)).or(Some(first))
}

/// Normalize terminal key variations (legacy xterm vs Kitty CSI u) into a canonical form.
pub fn normalize_key(key: &KeyEvent) -> KeyEvent {
    let mut modifiers = key.modifiers;
    let code = match key.code {
        KeyCode::Char(c) if c.is_ascii_uppercase() => {
            modifiers.shift = true;
            KeyCode::Char(c.to_ascii_lowercase())
        }
        // Terminals often report shifted punctuation differently (e.g. `|` with or without SHIFT).
        // When no ctrl/alt is pressed, strip shift on non-alphabetic punctuation (except space)
        // so `|` or `[` match cleanly without collapsing Shift+Space into plain Space.
        KeyCode::Char(c)
            if !c.is_ascii_alphabetic() && c != ' ' && !modifiers.ctrl && !modifiers.alt =>
        {
            modifiers.shift = false;
            KeyCode::Char(c)
        }
        // Handle shifted punctuation under alt+shift (e.g., alt+shift+[ arrives as alt+{ or alt+shift+{).
        KeyCode::Char('{') if modifiers.alt => {
            modifiers.shift = true;
            KeyCode::Char('[')
        }
        KeyCode::Char('}') if modifiers.alt => {
            modifiers.shift = true;
            KeyCode::Char(']')
        }
        KeyCode::Char('|') if modifiers.alt => {
            modifiers.shift = true;
            KeyCode::Char('\\')
        }
        KeyCode::Char('<') if modifiers.alt => {
            modifiers.shift = true;
            KeyCode::Char(',')
        }
        // On layouts like AZERTY where digits require Shift, Alt+Shift+<digit> produces a digit
        // char with shift=true, whereas on QWERTY Shift+1 produces '!'. Strip shift on Alt+<digit>
        // so Alt+1..9 tab switching works uniformly across keyboard layouts.
        KeyCode::Char(c) if c.is_ascii_digit() && modifiers.alt && !modifiers.ctrl => {
            modifiers.shift = false;
            KeyCode::Char(c)
        }
        other => other,
    };
    KeyEvent { code, modifiers }
}

pub fn parse_key(spec: &str) -> Result<KeyEvent, ConfigError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidKey {
            key: spec.to_string(),
            reason: "empty key specification".to_string(),
        });
    }

    // Single literal character like "+" or "[" or "|" or "\""
    if trimmed.chars().count() == 1 {
        let ch = trimmed.chars().next().unwrap();
        return Ok(normalize_key(&KeyEvent {
            code: KeyCode::Char(ch),
            modifiers: KeyModifiers::NONE,
        }));
    }

    let mut modifiers = KeyModifiers::NONE;
    let parts: Vec<&str> = trimmed.split('+').collect();
    if parts.is_empty() {
        return Err(ConfigError::InvalidKey {
            key: spec.to_string(),
            reason: "missing key".to_string(),
        });
    }

    for &mod_part in &parts[..parts.len() - 1] {
        match mod_part.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "c" => modifiers.ctrl = true,
            "alt" | "meta" | "opt" | "m" => modifiers.alt = true,
            "shift" | "s" => modifiers.shift = true,
            "super" | "cmd" | "win" => modifiers.super_key = true,
            other => {
                return Err(ConfigError::InvalidKey {
                    key: spec.to_string(),
                    reason: format!("unknown modifier '{other}'"),
                });
            }
        }
    }

    let key_part = parts[parts.len() - 1].trim();
    let lower = key_part.to_ascii_lowercase();
    let code = match lower.as_str() {
        "space" => KeyCode::Char(' '),
        "enter" | "return" | "cr" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "backspace" | "bs" => KeyCode::Backspace,
        "esc" | "escape" => KeyCode::Esc,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "insert" | "ins" => KeyCode::Insert,
        "delete" | "del" => KeyCode::Delete,
        "plus" => KeyCode::Char('+'),
        "backslash" => KeyCode::Char('\\'),
        "slash" => KeyCode::Char('/'),
        "minus" => KeyCode::Char('-'),
        s if s.starts_with('f') && s.len() >= 2 && s[1..].chars().all(|c| c.is_ascii_digit()) => {
            let n: u8 = s[1..].parse().map_err(|_| ConfigError::InvalidKey {
                key: spec.to_string(),
                reason: "invalid function key".to_string(),
            })?;
            if !(1..=24).contains(&n) {
                return Err(ConfigError::InvalidKey {
                    key: spec.to_string(),
                    reason: format!("function key F{n} out of range (expected F1..=F24)"),
                });
            }
            KeyCode::F(n)
        }
        _ if key_part.chars().count() == 1 => KeyCode::Char(key_part.chars().next().unwrap()),
        _ => {
            return Err(ConfigError::InvalidKey {
                key: spec.to_string(),
                reason: format!("unknown key '{key_part}'"),
            });
        }
    };

    Ok(normalize_key(&KeyEvent { code, modifiers }))
}

pub fn format_key(key: &KeyEvent) -> String {
    let mut parts = Vec::new();
    if key.modifiers.ctrl {
        parts.push("Ctrl".to_string());
    }
    if key.modifiers.alt {
        parts.push("Alt".to_string());
    }
    if key.modifiers.super_key {
        parts.push("Super".to_string());
    }
    if key.modifiers.shift {
        parts.push("Shift".to_string());
    }
    let key_str = match key.code {
        KeyCode::Char(' ') => "Space".to_string(),
        KeyCode::Char(c) => {
            if key.modifiers.shift && c.is_ascii_lowercase() {
                c.to_ascii_uppercase().to_string()
            } else {
                c.to_string()
            }
        }
        KeyCode::Enter => "Enter".to_string(),
        KeyCode::Tab => "Tab".to_string(),
        KeyCode::BackTab => "BackTab".to_string(),
        KeyCode::Backspace => "BS".to_string(),
        KeyCode::Esc => "Esc".to_string(),
        KeyCode::Left => "←".to_string(),
        KeyCode::Right => "→".to_string(),
        KeyCode::Up => "↑".to_string(),
        KeyCode::Down => "↓".to_string(),
        KeyCode::Home => "Home".to_string(),
        KeyCode::End => "End".to_string(),
        KeyCode::PageUp => "PgUp".to_string(),
        KeyCode::PageDown => "PgDn".to_string(),
        KeyCode::Insert => "Ins".to_string(),
        KeyCode::Delete => "Del".to_string(),
        KeyCode::F(n) => format!("F{n}"),
    };
    parts.push(key_str);
    parts.join("+")
}

pub const ALL_ACTION_NAMES: &[&str] = &[
    "split_right",
    "split_down",
    "close_pane",
    "focus_left",
    "focus_down",
    "focus_up",
    "focus_right",
    "focus_next",
    "focus_prev",
    "resize_left",
    "resize_down",
    "resize_up",
    "resize_right",
    "toggle_zoom",
    "toggle_float",
    "new_tab",
    "close_tab",
    "rename_tab",
    "next_tab",
    "prev_tab",
    "command_palette",
    "session_switcher",
    "new_session",
    "rename_session",
    "set_cwd",
    "config_panel",
    "copy_mode",
    "toggle_lock",
    "yank_last_output",
    "reload_config",
    "reload_server",
    "check_for_updates",
    "toggle_record",
    "detach",
    "quit_server",
];

pub fn parse_action(raw: &str) -> Result<Action, ConfigError> {
    let s = raw.trim().to_ascii_lowercase();
    let act = match s.as_str() {
        "split_right" | "split_vertical" => Action::SplitRight,
        "split_down" | "split_horizontal" => Action::SplitDown,
        "close_pane" => Action::ClosePane,
        "focus_left" => Action::FocusDirection(Direction::Left),
        "focus_down" => Action::FocusDirection(Direction::Down),
        "focus_up" => Action::FocusDirection(Direction::Up),
        "focus_right" => Action::FocusDirection(Direction::Right),
        "focus_next" | "focus_next_pane" => Action::FocusNextPane,
        "focus_prev" | "focus_prev_pane" => Action::FocusPrevPane,
        "resize_left" => Action::ResizePane {
            direction: Direction::Left,
            delta: 4,
        },
        "resize_down" => Action::ResizePane {
            direction: Direction::Down,
            delta: 2,
        },
        "resize_up" => Action::ResizePane {
            direction: Direction::Up,
            delta: 2,
        },
        "resize_right" => Action::ResizePane {
            direction: Direction::Right,
            delta: 4,
        },
        "toggle_zoom" | "zoom" => Action::ToggleZoom,
        "toggle_float" | "float" | "scratchpad" => Action::ToggleFloat,
        "new_tab" => Action::NewTab,
        "close_tab" => Action::CloseTab,
        "rename_tab" => Action::RenameTabPrompt,
        "next_tab" => Action::NextTab,
        "prev_tab" => Action::PrevTab,
        "detach" => Action::Detach,
        "command_palette" | "toggle_command_palette" => Action::ToggleCommandPalette,
        "session_switcher" | "toggle_session_switcher" => Action::ToggleSessionSwitcher,
        "new_session" => Action::NewSession(None),
        "rename_session" => Action::RenameSession,
        "set_cwd" | "change_cwd" | "cwd" => Action::SetCwdPrompt,
        "config_panel" | "settings" | "toggle_config_panel" => Action::ToggleConfigPanel,
        "copy_mode" | "enter_copy_mode" => Action::EnterCopyMode,
        "toggle_lock" | "toggle_passthrough_lock" | "lock" => Action::TogglePassthroughLock,
        "yank_last_output" | "yank_last_command_output" => Action::YankLastCommandOutput,
        "reload_config" => Action::ReloadConfig,
        "reload_server" | "hot_reload" | "upgrade_server" => Action::ReloadServer,
        "check_for_updates" | "check_updates" | "update" => Action::CheckForUpdates,
        "toggle_record" | "record" | "record_session" => Action::ToggleRecord,
        "quit_server" => Action::QuitServer,
        "noop" | "none" | "unbind" => Action::Noop,
        other if other.starts_with("tab_") => {
            let idx: usize = other[4..]
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or_else(|| ConfigError::InvalidAction(raw.to_string()))?;
            Action::SelectTab(idx)
        }
        _ => return Err(ConfigError::InvalidAction(raw.to_string())),
    };
    Ok(act)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_normalize_alt_shift() {
        let a = parse_key("alt+shift+h").unwrap();
        let b = normalize_key(&KeyEvent {
            code: KeyCode::Char('H'),
            modifiers: KeyModifiers {
                alt: true,
                shift: false,
                ctrl: false,
                super_key: false,
            },
        });
        assert_eq!(a, b);
    }

    #[test]
    fn parse_ctrl_space_and_f12() {
        let leader = parse_key("ctrl+space").unwrap();
        assert_eq!(leader.code, KeyCode::Char(' '));
        assert!(leader.modifiers.ctrl);

        let f12 = parse_key("f12").unwrap();
        assert_eq!(f12.code, KeyCode::F(12));

        assert_eq!(parse_key("f1").unwrap().code, KeyCode::F(1));
        assert_eq!(parse_key("f24").unwrap().code, KeyCode::F(24));
        assert_eq!(parse_key("ctrl+f24").unwrap().code, KeyCode::F(24));
        assert!(parse_key("f0").is_err(), "f0 must be rejected");
        assert!(parse_key("f25").is_err(), "f25 must be rejected");
        assert!(parse_key("f99").is_err(), "f99 must be rejected");
        assert!(parse_key("ctrl+f0").is_err(), "ctrl+f0 must be rejected");
        assert!(parse_key("alt+f99").is_err(), "alt+f99 must be rejected");
        assert_eq!(parse_key("f").unwrap().code, KeyCode::Char('f'));
    }

    #[test]
    fn default_direct_shortcuts_cover_detach_tabs_rename_and_copy() {
        let cfg = crate::Config::default();
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+d").unwrap()),
            Some(&Action::Detach)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+r").unwrap()),
            Some(&Action::RenameTabPrompt)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+x").unwrap()),
            Some(&Action::CloseTab)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+n").unwrap()),
            Some(&Action::NewSession(None))
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+e").unwrap()),
            Some(&Action::RenameSession)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+c").unwrap()),
            Some(&Action::EnterCopyMode)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+y").unwrap()),
            Some(&Action::YankLastCommandOutput)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+o").unwrap()),
            Some(&Action::FocusNextPane)
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+1").unwrap()),
            Some(&Action::SelectTab(0))
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+9").unwrap()),
            Some(&Action::SelectTab(8))
        );
        // AZERTY-style shifted digit with Alt still resolves to Alt+2.
        assert_eq!(
            cfg.keys.lookup_direct(&KeyEvent {
                code: KeyCode::Char('2'),
                modifiers: KeyModifiers {
                    alt: true,
                    shift: true,
                    ctrl: false,
                    super_key: false,
                },
            }),
            Some(&Action::SelectTab(1))
        );

        // Shift+Space must remain distinct from plain Space.
        assert_ne!(parse_key("shift+space").unwrap(), parse_key("space").unwrap());
    }
}
