# paneo

A terminal multiplexer written in Rust with persistent sessions, edge-to-edge splits, floating scratchpad panes, a fuzzy command palette, and configurable lane-separated keybindings.

[![Rust](https://img.shields.io/badge/Rust-2024-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://kernel.org/)
[![License](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](https://github.com/jukefr/paneo/blob/main/LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support-FF5E5B?style=flat-square&logo=ko-fi&logoColor=white)](https://ko-fi.com/cmoswipe)

## What it does

`paneo` ships as a single binary that runs both the terminal client and an auto-spawned background daemon over a Unix socket. Shells stay alive when you detach or close your terminal window, and reattaching restores every session, tab, and pane.

- Edge-to-edge tiled splits separated by a single shared 1-cell divider with connected junctions and active-pane edge highlighting, plus optional full pane boxes or borderless mode.
- Per-tab centered floating scratchpad panes for temporary shells or tools.
- Built-in fuzzy command palette, session switcher, interactive config panel with live preview, and a floating Which-Key popup when you press the leader key.
- Pane-aware mouse support: click to focus panes or switch tabs, drag split borders to resize, scroll wheel for history, and click-and-drag (or double-click a word, triple-click a line) to select text inside a pane without crossing split dividers.
- Automatic copy on selection release via OSC 52 (for SSH and supporting terminals) and local `wl-copy` / `xclip` / `xsel` sync, with per-line leading and trailing whitespace trimming enabled by default.
- Keyboard copy and scrollback mode with vi movement, incremental `/` search, visual selection, and OSC 133 last-command output capture.
- Truecolor, undercurl, OSC 7 working directory tracking (new splits and tabs open in the active pane's directory), Kitty keyboard disambiguation, and DEC 2026 synchronized output to prevent flicker.
- Live-reloaded TOML configuration at `~/.config/paneo/config.toml` with an adaptive ANSI default theme that follows your terminal palette, plus Catppuccin Mocha, Tokyo Night, Gruvbox Dark, and Rose Pine presets.
- Scriptable CLI (`paneo ctl`) and newline-delimited JSON-RPC over the daemon socket.

## Requirements

- Linux (Unix domain sockets and PTY support)
- Rust toolchain (Cargo, edition 2024)
- Optional for local clipboard fallback alongside OSC 52: `wl-copy` (Wayland) or `xclip` / `xsel` (X11)

## Installation

Install into `~/.local/bin`:

```bash
git clone https://github.com/jukefr/paneo.git
cd paneo
cargo install --path . --root ~/.local
```

Or install into `~/.cargo/bin` with plain `cargo install --path .`, or build locally without installing:

```bash
cargo build --release
./target/release/paneo
```

## Quick start

Running `paneo` with no arguments starts the background daemon if it is not already running and attaches to the default `main` session.

```bash
paneo                        # attach to existing session or start "main"
paneo new -s work            # create and attach to a named session
paneo new -s build -d        # create a detached background session
paneo ls                     # list sessions (add --json for scripts)
paneo attach work            # reattach to a session
paneo kill build             # kill a session and its panes
paneo kill-server            # stop the background daemon
```

## Default keybindings

The default `paneo` preset separates bindings from desktop, terminal, and editor lanes: window managers keep `Super`, terminal emulators keep `Ctrl+Shift`, and shells or editors keep `Ctrl` and lowercase `Alt`. `paneo` uses `Ctrl+Space` as its leader key, `Alt+Shift` for direct shortcuts, and `F12` to toggle passthrough lock for nested sessions.

| Action | Leader (`Ctrl+Space`, then ...) | Direct chord / mouse |
| --- | --- | --- |
| Open command palette | `p` | `Alt+Shift+P` |
| Open session switcher | `w` | `Alt+Shift+S` |
| Open config panel | `,` | `Alt+Shift+,` |
| Split pane right | `v` or `\|` | `Alt+Shift+Enter` |
| Split pane down | `s` or `-` | `Alt+Shift+\` |
| Toggle floating pane | `f` | `Alt+Shift+F` |
| Focus left / down / up / right | `h` / `j` / `k` / `l` (or arrows) | `Alt+Shift+H/J/K/L`, click pane |
| Resize active pane | `Shift+H/J/K/L` | Drag split divider |
| Toggle pane zoom | `z` | `Alt+Shift+Z` |
| Close active pane | `x` | `Alt+Shift+W` |
| New / next / previous tab | `t` / `n` / `b` (or `1` to `9`) | `Alt+Shift+T`, `Alt+Shift+]` / `[`, click tab |
| Select and copy text | `[` (copy mode: `v`, `y`) | Drag, double-click word, triple-click line |
| Yank last command output (OSC 133) | `y` | |
| Toggle passthrough lock | `g` | `F12` |
| Reload configuration | `r` | |
| Detach from session | `d` | |

Pressing the leader key twice sends a literal `Ctrl+Space` to the active pane. Inside apps that capture mouse events (such as Neovim or `btop`), hold `Shift` while dragging to select with your outer terminal, or use `Ctrl+Space [` for keyboard copy mode.

## Configuration

Press `Ctrl+Space ,` (or `Alt+Shift+,`, or open "Open config panel" from the command palette) to edit appearance, behavior, and keybinding settings directly inside `paneo` with live preview. Use arrow keys or `hjkl` to change values, `Enter` to edit text fields, `s` to save, `u` to undo, and `Esc` to save and close.

You can also generate a commented starter file at `~/.config/paneo/config.toml`:

```bash
paneo config init
```

Saving `config.toml` reloads themes, borders, pane frames, whitespace trimming, and keybindings live across attached clients. You can change the leader key, turn off direct shortcuts (`direct_chords = false`), switch presets (`"paneo"`, `"leader_only"`, or `"tmux"`), or override individual bindings under `[keys.direct]` and `[keys.leader_map]` (use `"noop"` to unbind a key).

```toml
[general]
status_bar = "bottom"          # "bottom", "top", or "hidden"
pane_frames = "dividers"       # "dividers" (edge-to-edge), "boxes", or "none"
border_style = "rounded"       # "rounded", "sharp", "double", or "minimal"
trim_copied_whitespace = true  # trim leading and trailing whitespace per line on copy

[theme]
preset = "adaptive"            # or "catppuccin-mocha", "tokyo-night", "gruvbox-dark", "rose-pine"

[keys]
preset = "paneo"
leader = "ctrl+space"
passthrough_lock = "f12"
direct_chords = true
```

## Scripting and JSON-RPC control

Control running sessions from scripts with `paneo ctl`:

```bash
paneo ctl -s work split
paneo ctl -s work split --down
paneo ctl -s work new-tab
paneo ctl -s work send-keys $'cargo test\r'
paneo ctl -s work action toggle_float
paneo ctl reload-config
paneo ctl ping --json
```

External tools can also send newline-delimited JSON-RPC requests directly to the daemon Unix socket (default `$XDG_RUNTIME_DIR/paneo/default.sock`, overrideable with `PANEO_SOCKET` or `--socket`). Supported methods: `server.ping`, `server.shutdown`, `session.list`, `session.new`, `session.kill`, `pane.split`, `pane.send_keys`, `tab.new`, `action.run`, and `config.reload`.

## Workspace layout

```text
src/main.rs           CLI entrypoint and detached daemon auto-spawn
crates/protocol/      Wire types, MessagePack framing, and JSON-RPC codecs
crates/config/        TOML config parser, themes, and keybinding resolver
crates/vt/            TerminalBackend trait on alacritty_terminal + OSC 7/133 scanner
crates/core/          Pure state machine, BSP layout, mouse selection, overlays, and compositor
crates/server/        Tokio Unix-socket daemon, PTY manager, and live config watcher
crates/client/        Raw TTY input handler, DEC 2026 diff renderer, and clipboard sync
```

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

Licensed under the GNU General Public License v3.0 or later (`GPL-3.0-or-later`). See [LICENSE](./LICENSE).
