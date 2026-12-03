# paneo

A terminal multiplexer written in Rust with persistent sessions, edge-to-edge splits, floating scratchpad panes, a fuzzy command palette, and configurable lane-separated keybindings.

[![Rust](https://img.shields.io/badge/Rust-2024-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://kernel.org/)
[![License](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](https://github.com/jukefr/paneo/blob/main/LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support-FF5E5B?style=flat-square&logo=ko-fi&logoColor=white)](https://ko-fi.com/cmoswipe)

![paneo demo](./assets/demo.gif)

## What it does

`paneo` ships as a single binary that runs both the terminal client and an auto-spawned background daemon over a Unix socket. Shells stay alive when you detach or close your terminal window, and reattaching restores every session, tab, and pane.

- Command palette as the default interface: press `Ctrl+Space` to see the most used actions right away with a focused search bar to filter every command by name or keyword, plus mouse click and scroll support.
- Edge-to-edge tiled splits separated by a single shared 1-cell divider with connected junctions and active-pane edge highlighting, plus optional full pane boxes or borderless mode.
- Per-tab centered floating scratchpad panes for temporary shells or tools.
- Interactive in-app config panel (which also opens automatically as a quick setup wizard on first launch) and session switcher with live preview.
- Live process transfer (`paneo grab <PID>`): move an already-running process from another terminal into a `paneo` session or split pane without restarting it, migrating its controlling terminal, `termios` mode, and stdio descriptors.
- Pane-aware mouse support: click to focus panes or switch tabs, drag split borders to resize, scroll wheel for history, and click-and-drag (or double-click a word, triple-click a line) to select text inside a pane without crossing split dividers.
- Automatic copy on selection release via OSC 52 (for SSH and supporting terminals) and local `wl-copy` / `xclip` / `xsel` sync, with per-line leading and trailing whitespace trimming enabled by default.
- Keyboard copy and scrollback mode with vi movement, incremental `/` search, visual selection, and OSC 133 last-command output capture.
- Truecolor, undercurl, OSC 7 working directory tracking (new splits and tabs open in the active pane's directory), Kitty keyboard disambiguation, and DEC 2026 synchronized output to prevent flicker.
- Live-reloaded TOML configuration at `~/.config/paneo/config.toml` with an adaptive ANSI default theme that follows your terminal palette, plus Catppuccin Mocha, Tokyo Night, Gruvbox Dark, and Rose Pine presets.
- Zero-downtime hot-upgrades (`paneo upgrade` and `paneo reload-server`): replaces the running daemon and attached clients in place via `execv`, preserving live PTYs, running shells, editors, dev servers, split layouts, and scrollback without killing active sessions.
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

Install shell autocompletion (subcommands, flags, live session names, and `ctl action` names):

```bash
paneo completions bash --install   # also supports zsh and fish
```

## Quick start

Running `paneo` with no arguments starts the background daemon if it is not already running and attaches to the default `main` session.

```bash
paneo                        # attach to existing session or start "main"
paneo new -s work            # create and attach to a named session
paneo new -s build -d        # create a detached background session
paneo ls                     # list sessions (add --json for scripts)
paneo attach work            # reattach to a session
paneo grab                   # list running terminal processes you can move into paneo
paneo grab 48123             # transfer a running process into a new session (or current session if inside paneo)
paneo kill build             # kill a session and its panes
paneo reload-server          # hot-reload running daemon without killing sessions
paneo upgrade                # rebuild/install latest paneo and hot-reload in place
paneo kill-server            # stop the background daemon
```

## Default keybindings

The default `paneo` preset makes `Ctrl+Space` open the searchable command palette directly, showing the most useful commands first with the search input focused so you can type any command without memorizing chords. Direct shortcuts use arrow keys in lanes left free by desktop window managers (`Super`), terminal emulators (`Ctrl+Shift`), and shells or editors (`Ctrl` and lowercase `Alt`). Press `F12` to toggle passthrough lock for nested sessions.

| Action | Shortcut |
| --- | --- |
| Open command palette (search all commands) | `Ctrl+Space` (or `Alt+Shift+P`) |
| Focus pane left / down / up / right | `Alt+Shift+← / ↓ / ↑ / →` (or click pane) |
| Resize active pane | `Ctrl+Alt+← / ↓ / ↑ / →` (or drag split divider) |
| Split pane right | `Alt+Shift+Enter` |
| Split pane down | `Alt+Shift+\` |
| Toggle floating scratchpad pane | `Alt+Shift+F` |
| Open config panel | `Alt+Shift+,` |
| Open session switcher | `Alt+Shift+S` |
| New tab | `Alt+Shift+T` |
| Previous / next tab | `Alt+Shift+PgUp / PgDn` (or `Alt+Shift+[ / ]`, or click tab) |
| Toggle pane zoom | `Alt+Shift+Z` |
| Close active pane | `Alt+Shift+W` |
| Select and copy text | Drag, double-click word, triple-click line |
| Toggle passthrough lock | `F12` |

Inside apps that capture mouse events (such as Neovim or `btop`), hold `Shift` while dragging to select with your outer terminal, or open copy mode from `Ctrl+Space` (then move with arrow keys, select with `Space`, copy with `Enter`, search with `/`, exit with `Esc`). If you prefer a two-key leader menu instead of opening the palette directly, switch `leader_opens_palette = false` or pick the `"leader_only"` or `"tmux"` preset in the config panel.

## Configuration

On first launch (when `~/.config/paneo/config.toml` does not exist yet), `paneo` opens the config panel automatically as a quick setup wizard so you can pick your theme, borders, status bar position, and keybinding preset with live preview. Press `Alt+Shift+,` (or `Ctrl+Space` and type `config`) to reopen it anytime. Use arrow keys to navigate and change values, `Enter` to edit text fields, `s` or `Ctrl+S` to save, `u` to undo, and `Esc` to save and close.

You can also generate a commented starter file at `~/.config/paneo/config.toml`:

```bash
paneo config init
```

Saving `config.toml` reloads themes, borders, pane frames, whitespace trimming, and keybindings live across attached clients. You can change the leader key, turn off direct shortcuts (`direct_chords = false`), switch presets (`"paneo"`, `"leader_only"`, or `"tmux"`), or override individual bindings under `[keys.direct]` and `[keys.leader_map]` (use `"noop"` to unbind a key).

```toml
[general]
status_bar = "top"             # "top", "bottom", or "hidden"
pane_frames = "dividers"       # "dividers" (edge-to-edge), "boxes", or "none"
border_style = "rounded"       # "rounded", "sharp", "double", or "minimal"
trim_copied_whitespace = true  # trim leading and trailing whitespace per line on copy

[theme]
preset = "adaptive"            # or "catppuccin-mocha", "tokyo-night", "gruvbox-dark", "rose-pine"

[keys]
preset = "paneo"
leader = "ctrl+space"
leader_opens_palette = true
passthrough_lock = "f12"
direct_chords = true
```

## Transferring a running process into paneo

If you started a long-running command or TUI in a plain terminal and forgot to open `paneo` first, you can move it directly into a `paneo` session with `paneo grab` (aliases: `adopt`, `take`):

```bash
paneo grab                     # list running terminal processes with their PIDs
paneo grab 48123               # move PID 48123 into a new session and attach (or split if run inside paneo)
paneo grab 48123 -s work       # add PID 48123 as a split in session "work"
paneo grab 48123 -s work --tab # add PID 48123 in a new tab of session "work"
paneo grab 48123 -d            # transfer in the background without attaching
```

`paneo grab` uses Linux `ptrace` syscall injection (on `x86_64`) to migrate the process's controlling terminal (`setsid` + `TIOCSCTTY`), preserve its `termios` settings, redirect terminal file descriptors, and resume it if it was suspended with `Ctrl+Z`. On systems with `kernel.yama.ptrace_scope=1` (the default on most Linux distros), attaching to a non-child process requires `CAP_SYS_PTRACE`: `paneo grab` will prompt to elevate just the short attach step via `sudo` (or pass `--sudo`). To allow passwordless grabs in the future:

```bash
sudo setcap cap_sys_ptrace=ep ~/.local/bin/paneo
```

## Upgrading without killing sessions

`paneo` passes open PTY master file descriptors and its listening Unix socket across `execv`, then automatically re-execs attached clients back into their sessions.

```bash
paneo upgrade                # installs latest paneo (from current checkout or GitHub) and hot-reloads
paneo upgrade --path ~/Projects/tools/paneo
```

If you build or install the binary yourself (for example with `cargo install --path . --root ~/.local --force`), run `paneo reload-server` or select "Hot-reload paneo server (keep sessions)" from the `Ctrl+Space` command palette.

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

External tools can also send newline-delimited JSON-RPC requests directly to the daemon Unix socket (default `$XDG_RUNTIME_DIR/paneo/default.sock`, overrideable with `PANEO_SOCKET` or `--socket`). Supported methods: `server.ping`, `server.reload`, `server.shutdown`, `session.list`, `session.new`, `session.kill`, `pane.split`, `pane.send_keys`, `pane.adopt_begin`, `pane.adopt_finish`, `pane.adopt_abort`, `tab.new`, `action.run`, and `config.reload`.

## Workspace layout

```text
src/main.rs           CLI entrypoint, completions, and detached daemon auto-spawn
src/repty.rs          Native Linux ptrace PTY transfer for `paneo grab`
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
