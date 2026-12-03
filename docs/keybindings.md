# Keybindings and mouse controls

`Ctrl+Space` opens the searchable command palette so you can find any action without memorizing bindings. Direct shortcuts sit on `Alt+Shift`, `Ctrl+Alt`, and `Alt+1` through `Alt+9`, leaving desktop window manager (`Super`), terminal emulator (`Ctrl+Shift`), and shell/editor (`Ctrl`, lowercase `Alt+letter`) shortcuts free.

Press `F12` to lock passthrough when working inside nested SSH sessions or remote multiplexers, and press `F12` again to unlock.

## Default shortcuts

| Action | Shortcut |
| --- | --- |
| Open command palette | `Ctrl+Space` (or `Alt+Shift+P`) |
| Focus pane left / down / up / right | `Alt+Shift+← / ↓ / ↑ / →` (or click pane) |
| Cycle to next pane | `Alt+Shift+O` |
| Resize split divider | `Ctrl+Alt+← / ↓ / ↑ / →` (or drag divider) |
| Split pane right | `Alt+Shift+Enter` |
| Split pane down | `Alt+Shift+\` |
| Toggle floating pop-up pane | `Alt+Shift+F` |
| Toggle pane zoom | `Alt+Shift+Z` |
| Close active pane | `Alt+Shift+W` |
| New tab | `Alt+Shift+T` |
| Rename active tab | `Alt+Shift+R` (or double-click tab in status bar) |
| Close current tab | `Alt+Shift+X` |
| Jump to tab 1 to 9 | `Alt+1` .. `Alt+9` (or click tab) |
| Previous / next tab | `Alt+Shift+PgUp / PgDn` (or `Alt+Shift+[ / ]`) |
| Detach from session | `Alt+Shift+D` |
| Open session switcher | `Alt+Shift+S` |
| Create new session | `Alt+Shift+N` |
| Rename current session | `Alt+Shift+E` (or double-click session title in status bar) |
| Set working directory (CWD) | `Ctrl+Space` -> `Set working directory (CWD)` (or bind `set_cwd`) |
| Record session (bug report) | `Ctrl+Space` -> `Record session (bug report)` (or bind `toggle_record`) |
| Enter copy / scrollback mode | `Alt+Shift+C` |
| Yank last command output (OSC 133) | `Alt+Shift+Y` |
| Open config panel | `Alt+Shift+,` |
| Toggle passthrough lock | `F12` |

`Alt+1` through `Alt+9` normalize shifted digits under `Alt`, so direct tab switching works on AZERTY and other layouts where digits require `Shift`.

## Mouse controls

- Click a pane to focus it, or click a tab in the status bar to switch tabs.
- Double-click any tab or the session title in the status bar to rename it.
- Drag a split divider border to resize adjacent panes.
- Hold `Ctrl` and hover over a URL or OSC 8 hyperlink to underline it and preview its destination in the status bar; `Ctrl+Click` opens it in your default browser via `xdg-open` (can be disabled with `open_links = false`, while OSC 8 passthrough stays active for your outer terminal).
- Hold `Ctrl` and drag a tiled pane onto another pane's center to swap them, or onto its left, right, top, or bottom edge to dock it there (with a live drop preview).
- Hold `Ctrl` and drag a floating pop-up pane to move it anywhere on screen.
- Scroll the mouse wheel to browse a pane's scrollback history.
- Drag, double-click a word, or triple-click a line to select text inside a single pane without crossing split dividers. Releasing the mouse copies via OSC 52 and `wl-copy` / `xclip` / `xsel`.

Inside apps that capture mouse events (like Neovim or `btop`), hold `Shift` while dragging to select with your outer terminal, hold `Shift` to use your outer terminal's own link click handler (OSC 8 hyperlinks are passed through automatically), or use copy mode.

## Copy mode

Press `Alt+Shift+C` (or run `Enter copy / scrollback mode` from `Ctrl+Space`):

- Move cursor with arrow keys or `h/j/k/l` (`PgUp` / `PgDn` to scroll)
- Press `Space` or `v` to start a selection
- Press `Enter` or `y` to copy the selection and exit
- Press `o` to open the link under the cursor (or the first link on the current line)
- Press `/` to search scrollback (`n` / `N` for next/previous match)
- Press `Esc` or `q` to exit

## Presets and custom bindings

Switch between `"paneo"`, `"leader_only"`, and `"tmux"` presets in the config panel (`Alt+Shift+,`) or under `[keys]` in `~/.config/paneo/config.toml`.

You can override or unbind any shortcut in `[keys.direct]` or `[keys.leader_map]` (set an action to `"noop"` to unbind it):

```toml
[keys]
preset = "paneo"
leader = "ctrl+space"
leader_opens_palette = true
passthrough_lock = "f12"
direct_chords = true

[keys.direct]
"alt+shift+d" = "detach"
"alt+shift+r" = "rename_tab"
"alt+shift+o" = "noop"
```

Run `paneo __complete actions` to list every valid action name.
