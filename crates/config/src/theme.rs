use paneo_protocol::Color;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BorderStyle {
    #[default]
    Rounded,
    Sharp,
    Double,
    Minimal,
}

#[derive(Debug, Clone, Copy)]
pub struct BorderChars {
    pub top_left: char,
    pub top_right: char,
    pub bottom_left: char,
    pub bottom_right: char,
    pub horizontal: char,
    pub vertical: char,
}

impl BorderStyle {
    pub fn chars(&self) -> BorderChars {
        match self {
            BorderStyle::Rounded => BorderChars {
                top_left: '╭',
                top_right: '╮',
                bottom_left: '╰',
                bottom_right: '╯',
                horizontal: '─',
                vertical: '│',
            },
            BorderStyle::Sharp => BorderChars {
                top_left: '┌',
                top_right: '┐',
                bottom_left: '└',
                bottom_right: '┘',
                horizontal: '─',
                vertical: '│',
            },
            BorderStyle::Double => BorderChars {
                top_left: '╔',
                top_right: '╗',
                bottom_left: '╚',
                bottom_right: '╝',
                horizontal: '═',
                vertical: '║',
            },
            BorderStyle::Minimal => BorderChars {
                top_left: ' ',
                top_right: ' ',
                bottom_left: ' ',
                bottom_right: ' ',
                horizontal: '─',
                vertical: '│',
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub preset: String,
    pub border_active: Option<String>,
    pub border_inactive: Option<String>,
    pub status_bg: Option<String>,
    pub status_fg: Option<String>,
    pub status_muted: Option<String>,
    pub accent: Option<String>,
    pub accent_fg: Option<String>,
    pub mode_leader: Option<String>,
    pub mode_copy: Option<String>,
    pub mode_locked: Option<String>,
    pub overlay_bg: Option<String>,
    pub overlay_fg: Option<String>,
    pub overlay_select_bg: Option<String>,
    pub overlay_select_fg: Option<String>,
    pub overlay_select_accent: Option<String>,
    pub overlay_select_muted: Option<String>,
    pub selection_bg: Option<String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: "adaptive".to_string(),
            border_active: None,
            border_inactive: None,
            status_bg: None,
            status_fg: None,
            status_muted: None,
            accent: None,
            accent_fg: None,
            mode_leader: None,
            mode_copy: None,
            mode_locked: None,
            overlay_bg: None,
            overlay_fg: None,
            overlay_select_bg: None,
            overlay_select_fg: None,
            overlay_select_accent: None,
            overlay_select_muted: None,
            selection_bg: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ResolvedTheme {
    pub border_active: Color,
    pub border_inactive: Color,
    pub status_bg: Color,
    pub status_fg: Color,
    pub status_muted: Color,
    pub accent: Color,
    pub accent_fg: Color,
    pub mode_leader: Color,
    pub mode_copy: Color,
    pub mode_locked: Color,
    pub overlay_bg: Color,
    pub overlay_fg: Color,
    pub overlay_select_bg: Color,
    pub overlay_select_fg: Color,
    pub overlay_select_accent: Color,
    pub overlay_select_muted: Color,
    pub overlay_select_ok: Color,
    pub selection_bg: Color,
}

impl ThemeConfig {
    pub fn resolve(&self) -> ResolvedTheme {
        let mut base = match self.preset.to_ascii_lowercase().as_str() {
            "dracula" => ResolvedTheme {
                border_active: Color::Rgb(189, 147, 249),
                border_inactive: Color::Rgb(68, 71, 90),
                status_bg: Color::Rgb(33, 34, 44),
                status_fg: Color::Rgb(248, 248, 242),
                status_muted: Color::Rgb(150, 163, 212),
                accent: Color::Rgb(189, 147, 249),
                accent_fg: Color::Rgb(33, 34, 44),
                mode_leader: Color::Rgb(241, 250, 140),
                mode_copy: Color::Rgb(80, 250, 123),
                mode_locked: Color::Rgb(255, 85, 85),
                overlay_bg: Color::Rgb(40, 42, 54),
                overlay_fg: Color::Rgb(248, 248, 242),
                overlay_select_bg: Color::Rgb(56, 59, 77),
                overlay_select_fg: Color::Rgb(248, 248, 242),
                overlay_select_accent: Color::Rgb(214, 172, 255),
                overlay_select_muted: Color::Rgb(186, 196, 232),
                overlay_select_ok: Color::Rgb(80, 250, 123),
                selection_bg: Color::Rgb(68, 71, 90),
            },
            "catppuccin-mocha" | "catppuccin" => ResolvedTheme {
                border_active: Color::Rgb(137, 180, 250),
                border_inactive: Color::Rgb(69, 71, 90),
                status_bg: Color::Rgb(24, 24, 37),
                status_fg: Color::Rgb(205, 214, 244),
                status_muted: Color::Rgb(147, 153, 178),
                accent: Color::Rgb(137, 180, 250),
                accent_fg: Color::Rgb(17, 17, 27),
                mode_leader: Color::Rgb(249, 226, 175),
                mode_copy: Color::Rgb(166, 227, 161),
                mode_locked: Color::Rgb(243, 139, 168),
                overlay_bg: Color::Rgb(30, 30, 46),
                overlay_fg: Color::Rgb(205, 214, 244),
                overlay_select_bg: Color::Rgb(49, 50, 68),
                overlay_select_fg: Color::Rgb(205, 214, 244),
                overlay_select_accent: Color::Rgb(137, 180, 250),
                overlay_select_muted: Color::Rgb(166, 173, 200),
                overlay_select_ok: Color::Rgb(166, 227, 161),
                selection_bg: Color::Rgb(69, 71, 90),
            },
            "tokyo-night" | "tokyonight" => ResolvedTheme {
                border_active: Color::Rgb(122, 162, 247),
                border_inactive: Color::Rgb(59, 66, 97),
                status_bg: Color::Rgb(22, 22, 30),
                status_fg: Color::Rgb(192, 202, 245),
                status_muted: Color::Rgb(132, 143, 189),
                accent: Color::Rgb(122, 162, 247),
                accent_fg: Color::Rgb(21, 22, 30),
                mode_leader: Color::Rgb(224, 175, 104),
                mode_copy: Color::Rgb(158, 206, 106),
                mode_locked: Color::Rgb(247, 118, 142),
                overlay_bg: Color::Rgb(26, 27, 38),
                overlay_fg: Color::Rgb(192, 202, 245),
                overlay_select_bg: Color::Rgb(41, 46, 66),
                overlay_select_fg: Color::Rgb(210, 219, 255),
                overlay_select_accent: Color::Rgb(122, 162, 247),
                overlay_select_muted: Color::Rgb(154, 165, 206),
                overlay_select_ok: Color::Rgb(158, 206, 106),
                selection_bg: Color::Rgb(51, 70, 124),
            },
            "gruvbox-dark" | "gruvbox" => ResolvedTheme {
                border_active: Color::Rgb(250, 189, 47),
                border_inactive: Color::Rgb(80, 73, 69),
                status_bg: Color::Rgb(29, 32, 33),
                status_fg: Color::Rgb(235, 219, 178),
                status_muted: Color::Rgb(168, 153, 132),
                accent: Color::Rgb(250, 189, 47),
                accent_fg: Color::Rgb(40, 40, 40),
                mode_leader: Color::Rgb(254, 128, 25),
                mode_copy: Color::Rgb(184, 187, 38),
                mode_locked: Color::Rgb(251, 73, 52),
                overlay_bg: Color::Rgb(40, 40, 40),
                overlay_fg: Color::Rgb(235, 219, 178),
                overlay_select_bg: Color::Rgb(60, 56, 54),
                overlay_select_fg: Color::Rgb(251, 241, 199),
                overlay_select_accent: Color::Rgb(250, 189, 47),
                overlay_select_muted: Color::Rgb(189, 174, 147),
                overlay_select_ok: Color::Rgb(184, 187, 38),
                selection_bg: Color::Rgb(80, 73, 69),
            },
            "rose-pine" | "rosepine" => ResolvedTheme {
                border_active: Color::Rgb(196, 167, 231),
                border_inactive: Color::Rgb(64, 61, 82),
                status_bg: Color::Rgb(25, 23, 36),
                status_fg: Color::Rgb(224, 222, 244),
                status_muted: Color::Rgb(144, 140, 170),
                accent: Color::Rgb(196, 167, 231),
                accent_fg: Color::Rgb(25, 23, 36),
                mode_leader: Color::Rgb(246, 193, 119),
                mode_copy: Color::Rgb(156, 207, 216),
                mode_locked: Color::Rgb(235, 111, 146),
                overlay_bg: Color::Rgb(31, 29, 46),
                overlay_fg: Color::Rgb(224, 222, 244),
                overlay_select_bg: Color::Rgb(57, 53, 82),
                overlay_select_fg: Color::Rgb(224, 222, 244),
                overlay_select_accent: Color::Rgb(196, 167, 231),
                overlay_select_muted: Color::Rgb(176, 172, 204),
                overlay_select_ok: Color::Rgb(156, 207, 216),
                selection_bg: Color::Rgb(64, 61, 82),
            },
            // Default "adaptive": inherits the user's terminal / Omarchy ANSI palette
            // while keeping selected rows high-contrast (dark text on accent bar, never
            // bright-black-on-bright-black or blue-on-bright-black).
            _ => ResolvedTheme {
                border_active: Color::Indexed(4),
                border_inactive: Color::Indexed(8),
                status_bg: Color::Indexed(0),
                status_fg: Color::Indexed(7),
                status_muted: Color::Indexed(8),
                accent: Color::Indexed(4),
                accent_fg: Color::Indexed(0),
                mode_leader: Color::Indexed(3),
                mode_copy: Color::Indexed(2),
                mode_locked: Color::Indexed(1),
                overlay_bg: Color::Default,
                overlay_fg: Color::Default,
                overlay_select_bg: Color::Indexed(4),
                overlay_select_fg: Color::Indexed(0),
                overlay_select_accent: Color::Indexed(0),
                overlay_select_muted: Color::Indexed(0),
                overlay_select_ok: Color::Indexed(0),
                selection_bg: Color::Default,
            },
        };

        let apply = |slot: &mut Color, opt: &Option<String>| {
            if let Some(hex) = opt
                && let Some(c) = parse_color(hex)
            {
                *slot = c;
            }
        };

        apply(&mut base.border_active, &self.border_active);
        apply(&mut base.border_inactive, &self.border_inactive);
        apply(&mut base.status_bg, &self.status_bg);
        apply(&mut base.status_fg, &self.status_fg);
        apply(&mut base.status_muted, &self.status_muted);
        apply(&mut base.accent, &self.accent);
        apply(&mut base.accent_fg, &self.accent_fg);
        apply(&mut base.mode_leader, &self.mode_leader);
        apply(&mut base.mode_copy, &self.mode_copy);
        apply(&mut base.mode_locked, &self.mode_locked);
        apply(&mut base.overlay_bg, &self.overlay_bg);
        apply(&mut base.overlay_fg, &self.overlay_fg);
        apply(&mut base.overlay_select_bg, &self.overlay_select_bg);
        apply(&mut base.overlay_select_fg, &self.overlay_select_fg);
        apply(&mut base.overlay_select_accent, &self.overlay_select_accent);
        apply(&mut base.overlay_select_muted, &self.overlay_select_muted);
        apply(&mut base.selection_bg, &self.selection_bg);

        base
    }
}

pub fn parse_color(spec: &str) -> Option<Color> {
    let s = spec.trim();
    if s.eq_ignore_ascii_case("default") {
        return Some(Color::Default);
    }
    if let Some(hex) = s.strip_prefix('#')
        && hex.len() == 6
        && hex.is_ascii()
    {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::Rgb(r, g, b));
    }
    if let Ok(idx) = s.parse::<u8>() {
        return Some(Color::Indexed(idx));
    }
    None
}
