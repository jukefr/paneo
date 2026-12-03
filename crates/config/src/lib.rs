pub mod keys;
pub mod theme;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use keys::{KeyBindings, KeyMapEntry, KeyPreset, format_key, normalize_key, parse_action, parse_key};
pub use theme::{BorderChars, BorderStyle, ResolvedTheme, ThemeConfig};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid keybinding '{key}': {reason}")]
    InvalidKey { key: String, reason: String },
    #[error("invalid action '{0}'")]
    InvalidAction(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StatusBarPosition {
    #[default]
    Bottom,
    Top,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PaneFrames {
    /// Edge-to-edge panes separated by a single shared 1-cell divider line.
    #[default]
    Dividers,
    /// Individual 4-sided box frame around every pane.
    Boxes,
    /// No borders or dividers between tiled panes.
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub shell: String,
    pub scrollback_lines: usize,
    pub mouse: bool,
    /// Trim leading and trailing whitespace on each line when copying text.
    pub trim_copied_whitespace: bool,
    pub status_bar: StatusBarPosition,
    pub pane_frames: PaneFrames,
    pub border_style: BorderStyle,
    /// Floating scratchpad width as percentage of terminal width (30..=95).
    pub float_width_percent: u16,
    /// Floating scratchpad height as percentage of terminal height (30..=95).
    pub float_height_percent: u16,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            shell: String::new(),
            scrollback_lines: 10_000,
            mouse: true,
            trim_copied_whitespace: true,
            status_bar: StatusBarPosition::Bottom,
            pane_frames: PaneFrames::Dividers,
            border_style: BorderStyle::Rounded,
            float_width_percent: 80,
            float_height_percent: 78,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KeysConfig {
    pub preset: KeyPreset,
    pub leader: String,
    pub passthrough_lock: String,
    pub direct_chords: bool,
    pub which_key_popup: bool,
    pub direct: BTreeMap<String, String>,
    pub leader_map: BTreeMap<String, String>,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            preset: KeyPreset::Paneo,
            leader: "ctrl+space".to_string(),
            passthrough_lock: "f12".to_string(),
            direct_chords: true,
            which_key_popup: true,
            direct: BTreeMap::new(),
            leader_map: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ConfigFile {
    pub general: GeneralConfig,
    pub theme: ThemeConfig,
    pub keys: KeysConfig,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub general: GeneralConfig,
    pub theme: ResolvedTheme,
    pub keys: KeyBindings,
    pub source_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self::from_file_struct(ConfigFile::default(), None).expect("default config is valid")
    }
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("paneo").join("config.toml"))
    }

    pub fn load_default() -> Result<Self, ConfigError> {
        if let Some(path) = Self::default_path()
            && path.exists()
        {
            return Self::load_from_path(&path);
        }
        Ok(Self::default())
    }

    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        let parsed: ConfigFile = toml::from_str(&raw)?;
        Self::from_file_struct(parsed, Some(path.to_path_buf()))
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, ConfigError> {
        let parsed: ConfigFile = toml::from_str(raw)?;
        Self::from_file_struct(parsed, None)
    }

    fn from_file_struct(
        mut file: ConfigFile,
        source_path: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        file.general.float_width_percent = file.general.float_width_percent.clamp(30, 95);
        file.general.float_height_percent = file.general.float_height_percent.clamp(30, 95);
        file.general.scrollback_lines = file.general.scrollback_lines.clamp(200, 200_000);

        let theme = file.theme.resolve();
        let keys = KeyBindings::from_config(&file.keys)?;

        Ok(Self {
            general: file.general,
            theme,
            keys,
            source_path,
        })
    }

    pub fn resolve_shell(&self) -> String {
        if !self.general.shell.trim().is_empty() {
            return self.general.shell.clone();
        }
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_string())
    }
}

pub fn default_config_toml() -> &'static str {
    r##"# paneo configuration (~/.config/paneo/config.toml)
# Edits reload live across attached clients.

[general]
# Leave empty to use $SHELL (fallback: /bin/sh)
shell = ""
scrollback_lines = 10000
mouse = true
# Trim leading and trailing whitespace on each line when copying
trim_copied_whitespace = true
# "bottom", "top", or "hidden"
status_bar = "bottom"
# "dividers" (edge-to-edge with 1-cell shared splits), "boxes", or "none"
pane_frames = "dividers"
# "rounded", "sharp", "double", or "minimal" (applies to floating panes, overlays, and "boxes" mode)
border_style = "rounded"
float_width_percent = 80
float_height_percent = 78

[theme]
# Built-in presets: "adaptive" (inherits terminal ANSI palette),
# "catppuccin-mocha", "tokyo-night", "gruvbox-dark", "rose-pine"
preset = "adaptive"

# Optional "#rrggbb" overrides for any slot:
# border_active = "#89b4fa"
# border_inactive = "#45475a"
# status_bg = "#1e1e2e"
# status_fg = "#cdd6f4"
# accent = "#89b4fa"
# mode_leader = "#f9e2af"
# mode_copy = "#a6e3a1"
# mode_locked = "#f38ba8"

[keys]
# Presets:
#   "paneo"       - Ctrl+Space leader + Alt+Shift direct chords (collision-safe)
#   "leader_only" - Ctrl+Space leader only, no direct shortcuts
#   "tmux"        - Ctrl+b leader with classic tmux bindings
preset = "paneo"
leader = "ctrl+space"
passthrough_lock = "f12"
direct_chords = true
which_key_popup = true

# Override or add direct shortcuts (set value to "noop" to unbind):
[keys.direct]
# "alt+shift+h" = "focus_left"
# "alt+shift+j" = "focus_down"
# "alt+shift+k" = "focus_up"
# "alt+shift+l" = "focus_right"
# "alt+shift+enter" = "split_right"
# "alt+shift+backslash" = "split_down"
# "alt+shift+f" = "toggle_float"
# "alt+shift+p" = "command_palette"
# "alt+shift+t" = "new_tab"

# Override or add leader bindings (pressed after leader key):
[keys.leader_map]
# "v" = "split_right"
# "s" = "split_down"
# "f" = "toggle_float"
# "p" = "command_palette"
# "w" = "session_switcher"
# "d" = "detach"
"##
}

#[cfg(test)]
mod tests {
    use super::*;
    use paneo_protocol::Action;

    #[test]
    fn default_config_template_parses() {
        let cfg = Config::from_toml_str(default_config_toml()).unwrap();
        assert_eq!(cfg.general.scrollback_lines, 10_000);
        assert!(cfg.keys.direct_chords_enabled);
    }

    #[test]
    fn custom_key_overrides_work() {
        let raw = r#"
[keys]
leader = "alt+space"
direct_chords = true

[keys.direct]
"alt+shift+h" = "noop"
"alt+shift+n" = "new_tab"

[keys.leader_map]
"x" = "close_pane"
"#;
        let cfg = Config::from_toml_str(raw).unwrap();
        assert_eq!(cfg.keys.leader, parse_key("alt+space").unwrap());
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+h").unwrap()),
            None
        );
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+n").unwrap()),
            Some(&Action::NewTab)
        );
        assert_eq!(
            cfg.keys.lookup_leader(&parse_key("x").unwrap()),
            Some(&Action::ClosePane)
        );
    }
}
