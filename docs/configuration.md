# Configuration and themes

Configuration lives at `~/.config/paneo/config.toml`. Saving changes reloads themes, borders, pane frames, whitespace trimming, update settings, and keybindings live across attached windows.

## Setup wizard and in-app config panel

On first launch (when `~/.config/paneo/config.toml` does not exist yet), `paneo` opens the config panel automatically as a setup card with live preview behind it. Press `Alt+Shift+,` anytime to reopen it.

Inside the config panel:

- `Up` / `Down` or `j` / `k` moves between settings
- `Left` / `Right` or `Space` cycles options and toggles switches
- `Enter` edits text fields (default shell, leader key, passthrough lock key)
- `s` or `Ctrl+S` saves to `~/.config/paneo/config.toml`
- `u` reverts unsaved changes
- `Esc` saves and closes

You can also write a commented starter file from the CLI:

```bash
paneo config init        # pass --force to overwrite an existing file
paneo config path        # print the active config path
```

## Full config reference

```toml
[general]
# Leave empty to use $SHELL (fallback: /bin/sh)
shell = ""
scrollback_lines = 10000
mouse = true
# Open OSC 8 hyperlinks and URLs with Ctrl+Click (OSC 8 passthrough stays active either way)
open_links = true
# Trim leading and trailing whitespace on each line when copying
trim_copied_whitespace = true
# Check GitHub releases and ask via popup before updating
check_for_updates = true
# Hot-reload in place when the installed paneo binary changes on disk
auto_reload_binary = true
# "top", "bottom", or "hidden"
status_bar = "top"
# "dividers" (1-cell shared splits), "boxes", or "none"
pane_frames = "dividers"
# "rounded", "sharp", "double", or "minimal"
border_style = "rounded"
float_width_percent = 80
float_height_percent = 78

[theme]
# "adaptive", "dracula", "catppuccin-mocha", "tokyo-night", "gruvbox-dark", "rose-pine"
preset = "adaptive"

# Optional "#rrggbb" overrides for individual color slots:
# border_active = "#89b4fa"
# border_inactive = "#45475a"
# status_bg = "#1e1e2e"
# status_fg = "#cdd6f4"
# status_muted = "#9399b2"
# accent = "#89b4fa"
# accent_fg = "#11111b"
# mode_leader = "#f9e2af"
# mode_copy = "#a6e3a1"
# mode_locked = "#f38ba8"
# overlay_bg = "#1e1e2e"
# overlay_fg = "#cdd6f4"
# overlay_select_bg = "#313244"
# overlay_select_fg = "#cdd6f4"
# selection_bg = "#45475a"

[keys]
# "paneo", "leader_only", or "tmux"
preset = "paneo"
leader = "ctrl+space"
leader_opens_palette = true
passthrough_lock = "f12"
direct_chords = true
which_key_popup = true
```

## Themes

The default `"adaptive"` preset inherits your terminal emulator's ANSI palette, so it follows system theme switchers automatically. The built-in RGB presets (`dracula`, `catppuccin-mocha`, `tokyo-night`, `gruvbox-dark`, `rose-pine`) are verified to keep overlay and selection text at 4.5:1 contrast or better.

## Updates and hot-reloading

- `check_for_updates = true` (default): `paneo` checks GitHub releases shortly after startup and every 6 hours. When a newer release exists for your Linux architecture, it opens a compact in-app confirmation popup with a short changelog summary and **Update now**, **Later**, and **Skip version** buttons. Confirming downloads the release tarball, verifies `SHA256SUMS.txt`, atomically replaces the binary, and hot-reloads in place while keeping your sessions and shells running. You can also check manually via `Ctrl+Space` and searching `Check for updates`.
- `auto_reload_binary = true` (default): the daemon watches its own binary on disk and hot-reloads automatically whenever you reinstall via `install.sh`, `paneo upgrade`, `cargo install`, or a package manager. If you set it to `false`, `paneo` shows a status bar toast so you can reload manually with `paneo reload-server` or `Ctrl+Space`.
