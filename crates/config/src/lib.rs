pub mod keys;
pub mod theme;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use keys::{
    ALL_ACTION_NAMES, KeyBindings, KeyMapEntry, KeyPreset, format_key, normalize_key, parse_action,
    parse_key,
};
pub use theme::{BorderChars, BorderStyle, ResolvedTheme, ThemeConfig};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("toml serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("invalid keybinding '{key}': {reason}")]
    InvalidKey { key: String, reason: String },
    #[error("invalid action '{0}'")]
    InvalidAction(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StatusBarPosition {
    #[default]
    Top,
    Bottom,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub shell: String,
    pub scrollback_lines: usize,
    pub mouse: bool,
    /// Open clickable links (OSC 8 hyperlinks and plain-text URLs) in the default browser on Ctrl+Click.
    pub open_links: bool,
    /// Trim leading and trailing whitespace on each line when copying text.
    pub trim_copied_whitespace: bool,
    /// Check GitHub releases for newer versions and prompt with a confirmation popup before updating.
    pub check_for_updates: bool,
    /// Automatically hot-reload the daemon in place when the installed paneo binary changes.
    pub auto_reload_binary: bool,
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
            open_links: true,
            trim_copied_whitespace: true,
            check_for_updates: true,
            auto_reload_binary: true,
            status_bar: StatusBarPosition::Top,
            pane_frames: PaneFrames::Dividers,
            border_style: BorderStyle::Rounded,
            float_width_percent: 80,
            float_height_percent: 78,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeysConfig {
    pub preset: KeyPreset,
    pub leader: String,
    /// When true (default in "paneo" preset), pressing the leader key opens the
    /// searchable Command Palette directly instead of waiting for a single-letter chord.
    pub leader_opens_palette: bool,
    pub passthrough_lock: String,
    pub direct_chords: bool,
    pub which_key_popup: bool,
    pub direct: BTreeMap<String, String>,
    pub leader_map: BTreeMap<String, String>,
}

impl<'de> Deserialize<'de> for KeysConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct RawKeysConfig {
            preset: KeyPreset,
            leader: Option<String>,
            leader_opens_palette: Option<bool>,
            passthrough_lock: Option<String>,
            direct_chords: Option<bool>,
            which_key_popup: Option<bool>,
            direct: BTreeMap<String, String>,
            leader_map: BTreeMap<String, String>,
        }

        let raw = RawKeysConfig::deserialize(deserializer)?;
        let preset_default_leader = match raw.preset {
            KeyPreset::Tmux => "ctrl+b",
            KeyPreset::Paneo | KeyPreset::LeaderOnly => "ctrl+space",
        };
        let preset_is_paneo = matches!(raw.preset, KeyPreset::Paneo);

        Ok(Self {
            preset: raw.preset,
            leader: raw
                .leader
                .unwrap_or_else(|| preset_default_leader.to_string()),
            leader_opens_palette: raw.leader_opens_palette.unwrap_or(preset_is_paneo),
            passthrough_lock: raw.passthrough_lock.unwrap_or_else(|| "f12".to_string()),
            direct_chords: raw.direct_chords.unwrap_or(preset_is_paneo),
            which_key_popup: raw.which_key_popup.unwrap_or(true),
            direct: raw.direct,
            leader_map: raw.leader_map,
        })
    }
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            preset: KeyPreset::Paneo,
            leader: "ctrl+space".to_string(),
            leader_opens_palette: true,
            passthrough_lock: "f12".to_string(),
            direct_chords: true,
            which_key_popup: true,
            direct: BTreeMap::new(),
            leader_map: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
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
    pub file: ConfigFile,
    pub source_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self::from_file(ConfigFile::default(), None).expect("default config is valid")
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
        Self::from_file(parsed, Some(path.to_path_buf()))
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, ConfigError> {
        let parsed: ConfigFile = toml::from_str(raw)?;
        Self::from_file(parsed, None)
    }

    pub fn from_file(
        mut file: ConfigFile,
        source_path: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        file.general.float_width_percent = file.general.float_width_percent.clamp(30, 95);
        file.general.float_height_percent = file.general.float_height_percent.clamp(30, 95);
        file.general.scrollback_lines = file.general.scrollback_lines.clamp(200, 200_000);

        let theme = file.theme.resolve();
        let keys = KeyBindings::from_config(&file.keys)?;

        Ok(Self {
            general: file.general.clone(),
            theme,
            keys,
            file,
            source_path,
        })
    }

    pub fn save_file(file: &ConfigFile, target: Option<&Path>) -> Result<PathBuf, ConfigError> {
        let path = match target {
            Some(p) => p.to_path_buf(),
            None => Self::default_path().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "could not determine XDG config directory",
                )
            })?,
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = format!(
            "# paneo configuration (saved from config panel; edits reload live)\n\n{}",
            toml::to_string_pretty(file)?
        );
        // Atomic write via sibling temp file so hot-reload watchers never see partial reads.
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, body) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(path)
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
# Open OSC 8 hyperlinks and plain-text URLs in your default browser on Ctrl+Click
open_links = true
# Trim leading and trailing whitespace on each line when copying
trim_copied_whitespace = true
# Check GitHub releases for newer versions and ask via popup before updating
check_for_updates = true
# Automatically hot-reload in place when the paneo binary on disk is updated (keeps sessions alive)
auto_reload_binary = true
# "top", "bottom", or "hidden"
status_bar = "top"
# "dividers" (edge-to-edge with 1-cell shared splits), "boxes", or "none"
pane_frames = "dividers"
# "rounded", "sharp", "double", or "minimal" (applies to floating panes, overlays, and "boxes" mode)
border_style = "rounded"
float_width_percent = 80
float_height_percent = 78

[theme]
# Built-in presets: "adaptive" (inherits terminal ANSI palette),
# "dracula", "catppuccin-mocha", "tokyo-night", "gruvbox-dark", "rose-pine"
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
#   "paneo"       - Ctrl+Space opens Command Palette + Alt+Shift arrow shortcuts
#   "leader_only" - Ctrl+Space two-key leader menu, no direct shortcuts
#   "tmux"        - Ctrl+b leader with classic tmux bindings
preset = "paneo"
leader = "ctrl+space"
leader_opens_palette = true
passthrough_lock = "f12"
direct_chords = true
which_key_popup = true

# Override or add direct shortcuts (set value to "noop" to unbind):
[keys.direct]
# "alt+shift+left" = "focus_left"
# "alt+shift+down" = "focus_down"
# "alt+shift+up" = "focus_up"
# "alt+shift+right" = "focus_right"
# "ctrl+alt+left" = "resize_left"
# "ctrl+alt+down" = "resize_down"
# "ctrl+alt+up" = "resize_up"
# "ctrl+alt+right" = "resize_right"
# "alt+shift+enter" = "split_right"
# "alt+shift+backslash" = "split_down"
# "alt+shift+f" = "toggle_float"
# "alt+shift+," = "config_panel"
# "alt+shift+t" = "new_tab"
# "alt+shift+x" = "close_tab"
# "alt+shift+r" = "rename_tab"
# "alt+shift+d" = "detach"
# "alt+shift+n" = "new_session"
# "alt+shift+e" = "rename_session"
# "alt+shift+c" = "copy_mode"
# "alt+shift+y" = "yank_last_output"
# "alt+1" = "tab_1"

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
        assert_eq!(cfg.general.status_bar, StatusBarPosition::Top);
        assert!(cfg.general.check_for_updates);
        assert!(Config::default().general.check_for_updates);
        assert_eq!(Config::default().general.status_bar, StatusBarPosition::Top);
        assert!(cfg.keys.direct_chords_enabled);
    }

    #[test]
    fn overlay_themes_maintain_distinct_high_contrast_colors() {
        use paneo_protocol::Color;

        fn rel_luminance(r: u8, g: u8, b: u8) -> f64 {
            let chan = |c: u8| {
                let s = c as f64 / 255.0;
                if s <= 0.03928 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
        }

        fn contrast_ratio(a: Color, b: Color) -> f64 {
            let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (a, b) else {
                panic!("expected RGB colors");
            };
            let l1 = rel_luminance(r1, g1, b1);
            let l2 = rel_luminance(r2, g2, b2);
            let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        }

        // Adaptive must never paint muted/accent/text the same color as overlay_select_bg.
        let adaptive = ThemeConfig {
            preset: "adaptive".into(),
            ..Default::default()
        }
        .resolve();
        assert_ne!(adaptive.overlay_select_fg, adaptive.overlay_select_bg);
        assert_ne!(adaptive.overlay_select_accent, adaptive.overlay_select_bg);
        assert_ne!(adaptive.overlay_select_muted, adaptive.overlay_select_bg);
        assert_ne!(adaptive.overlay_select_ok, adaptive.overlay_select_bg);

        // Every built-in RGB theme must meet WCAG AA (>= 4.5:1) across overlay text & selected rows.
        for preset in [
            "dracula",
            "catppuccin-mocha",
            "tokyo-night",
            "gruvbox-dark",
            "rose-pine",
        ] {
            let t = ThemeConfig {
                preset: preset.into(),
                ..Default::default()
            }
            .resolve();
            assert!(
                contrast_ratio(t.overlay_fg, t.overlay_bg) >= 4.5,
                "{preset}: overlay_fg/overlay_bg contrast too low"
            );
            assert!(
                contrast_ratio(t.status_muted, t.overlay_bg) >= 4.5,
                "{preset}: status_muted/overlay_bg contrast too low"
            );
            assert!(
                contrast_ratio(t.overlay_select_fg, t.overlay_select_bg) >= 4.5,
                "{preset}: overlay_select_fg contrast too low"
            );
            assert!(
                contrast_ratio(t.overlay_select_accent, t.overlay_select_bg) >= 4.5,
                "{preset}: overlay_select_accent contrast too low"
            );
            assert!(
                contrast_ratio(t.overlay_select_muted, t.overlay_select_bg) >= 4.5,
                "{preset}: overlay_select_muted contrast too low"
            );
            assert!(
                contrast_ratio(t.overlay_select_ok, t.overlay_select_bg) >= 4.5,
                "{preset}: overlay_select_ok contrast too low"
            );
        }
    }

    #[test]
    fn custom_key_overrides_work() {
        let raw = r#"
[keys]
leader = "alt+space"
direct_chords = true

[keys.direct]
"alt+shift+left" = "noop"
"alt+shift+n" = "new_tab"

[keys.leader_map]
"x" = "close_pane"
"#;
        let cfg = Config::from_toml_str(raw).unwrap();
        assert_eq!(cfg.keys.leader, parse_key("alt+space").unwrap());
        assert_eq!(
            cfg.keys.lookup_direct(&parse_key("alt+shift+left").unwrap()),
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

    #[test]
    fn save_and_reload_config_roundtrips() {
        let tmp = std::env::temp_dir().join(format!(
            "paneo-cfg-test-{}.toml",
            std::process::id()
        ));
        let mut file = ConfigFile::default();
        file.theme.preset = "tokyo-night".into();
        file.general.pane_frames = PaneFrames::Boxes;
        file.general.trim_copied_whitespace = false;
        file.general.check_for_updates = false;

        let saved = Config::save_file(&file, Some(&tmp)).unwrap();
        let loaded = Config::load_from_path(&saved).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(loaded.file.theme.preset, "tokyo-night");
        assert_eq!(loaded.general.pane_frames, PaneFrames::Boxes);
        assert!(!loaded.general.trim_copied_whitespace);
        assert!(!loaded.general.check_for_updates);
    }

    #[test]
    fn parse_color_rejects_non_ascii_without_panicking() {
        assert_eq!(theme::parse_color("#a€ab"), None);
        assert_eq!(theme::parse_color("#ééé"), None);
        assert_eq!(
            theme::parse_color("#1a2b3c"),
            Some(paneo_protocol::Color::Rgb(0x1a, 0x2b, 0x3c))
        );
    }

    #[test]
    fn tmux_preset_applies_defaults_while_respecting_explicit_overrides() {
        let tmux_default = Config::from_toml_str("[keys]\npreset = \"tmux\"\n").unwrap();
        assert_eq!(tmux_default.keys.leader, parse_key("ctrl+b").unwrap());
        assert!(!tmux_default.keys.direct_chords_enabled);
        assert!(!tmux_default.keys.leader_opens_palette);
        assert_eq!(
            tmux_default.keys.lookup_leader(&parse_key("%").unwrap()),
            Some(&Action::SplitRight)
        );

        let tmux_custom = Config::from_toml_str(
            "[keys]\npreset = \"tmux\"\nleader = \"ctrl+space\"\ndirect_chords = true\nleader_opens_palette = true\n",
        )
        .unwrap();
        assert_eq!(tmux_custom.keys.leader, parse_key("ctrl+space").unwrap());
        assert!(tmux_custom.keys.direct_chords_enabled);
        assert!(tmux_custom.keys.leader_opens_palette);
        assert_eq!(
            tmux_custom
                .keys
                .lookup_direct(&parse_key("alt+shift+enter").unwrap()),
            Some(&Action::SplitRight)
        );

        // Saving and reloading a tmux config with explicit overrides preserves all overrides.
        let tmp = std::env::temp_dir().join(format!(
            "paneo-tmux-roundtrip-{}.toml",
            std::process::id()
        ));
        let saved = Config::save_file(&tmux_custom.file, Some(&tmp)).unwrap();
        let reloaded = Config::load_from_path(&saved).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(reloaded.file.keys.preset, KeyPreset::Tmux);
        assert_eq!(reloaded.keys.leader, parse_key("ctrl+space").unwrap());
        assert!(reloaded.keys.direct_chords_enabled);
        assert!(reloaded.keys.leader_opens_palette);
        assert_eq!(
            reloaded.keys.lookup_leader(&parse_key("%").unwrap()),
            Some(&Action::SplitRight)
        );
    }
}
