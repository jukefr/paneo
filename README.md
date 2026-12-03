# paneo

Split one terminal window into resizable panes, tabs, and movable floating pop-up windows, and keep everything running in the background even if you close your terminal or drop your SSH connection.

Think of it like browser tabs plus a tiling window manager, built directly inside your terminal (a mouse-friendly, zero-jargon alternative to `tmux`).

[![Status](https://img.shields.io/badge/Status-Alpha-F59E0B?style=flat-square)](https://github.com/jukefr/paneo/releases)
[![Rust](https://img.shields.io/badge/Rust-2024-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://kernel.org/)
[![License](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](https://github.com/jukefr/paneo/blob/main/LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support-FF5E5B?style=flat-square&logo=ko-fi&logoColor=white)](https://ko-fi.com/cmoswipe)

> [!NOTE]
> `paneo` is currently in **alpha**. Expect bugs and rough edges while things are still settling down. [Issues](https://github.com/jukefr/paneo/issues) and [pull requests](https://github.com/jukefr/paneo/pulls) are very welcome!

![paneo demo](./assets/paneo-demo-v2.gif)

## Install

Install the latest prebuilt Linux (`x86_64`) release into `~/.local/bin` (also verifies SHA-256 and automatically hot-reloads any running `paneo` sessions):

```bash
curl -fsSL https://raw.githubusercontent.com/jukefr/paneo/main/install.sh | sh
```

Optional shell autocompletion (subcommands, flags, live session names, `grab` PIDs, and `ctl action` names):

```bash
paneo completions bash --install   # also supports zsh and fish
```

Or build from source with Cargo (Rust edition 2024):

```bash
cargo install --git https://github.com/jukefr/paneo.git --root ~/.local
```

## What it does

`paneo` is a single Linux binary that runs a lightweight background service for your terminal sessions. Close your terminal window whenever you want, reopen `paneo` later, and every running command, editor, and layout is still right where you left it.

- **Command palette first**: press `Ctrl+Space` to see the most common actions immediately with a focused search bar to find anything (splitting panes, renaming sessions, toggling floats, changing settings) without memorizing cryptic shortcuts.
- **Hyprland-style drag and drop**: hold `Ctrl` and drag any tiled pane onto another pane's center to swap them, or onto any edge to dock it left, right, top, or bottom with a live drop preview. Hold `Ctrl` and drag a floating pane to move it anywhere on screen.
- **Clean edge-to-edge splits**: tiled panes share a single 1-cell divider line with connected junctions and active-pane highlighting, or switch to full boxes or borderless panes in settings.
- **Movable floating pop-up terminals**: press `Alt+Shift+F` for a quick per-tab scratchpad shell that floats over your splits.
- **First-launch setup wizard & in-app config panel**: on your first run, `paneo` opens a live-preview setup card so you can pick your theme, status bar position (top by default), border style, and keybindings right away. Press `Alt+Shift+,` anytime to reopen it.
- **Built-in themes**: follows your terminal's ANSI colors by default (`adaptive`), or pick `dracula`, `catppuccin-mocha`, `tokyo-night`, `gruvbox-dark`, or `rose-pine`.
- **Natural mouse selection and clipboard**: click to focus panes or switch tabs, drag split borders to resize, scroll wheel through history, and drag (or double-click a word, triple-click a line) to select text inside a single pane without crossing split dividers. Releasing the mouse copies automatically via OSC 52 and `wl-copy` / `xclip` / `xsel`, trimming stray whitespace per line by default.
- **Grab an already-running process (`paneo grab`)**: forgot to start `paneo` before launching a long command or TUI in another terminal? Move the live process straight into a `paneo` pane without restarting it.
- **In-app release updates & zero-downtime reloads**: `paneo` checks GitHub for newer releases (enabled by default, toggleable in settings) and asks with a confirmation popup before downloading, verifying SHA-256, and installing. When updated, the running background service hot-reloads itself and your attached windows in place, keeping every shell, editor, and dev server alive.
- **Smart session history**: switching sessions and pressing `Ctrl+D` returns you to the previous session you were on; pressing `Ctrl+D` in a fresh standalone window closes it cleanly.
- **Scriptable CLI and JSON-RPC**: control layouts, tabs, and keystrokes from scripts via `paneo ctl` or newline-delimited JSON-RPC over the Unix socket.

## Requirements

- Linux (Unix domain sockets and PTY support)
- Optional for local clipboard sync alongside OSC 52: `wl-copy` (Wayland) or `xclip` / `xsel` (X11)
- Only needed if building from source: Rust toolchain (Cargo, edition 2024)

## Quick start

Running `paneo` with no arguments starts the background service if needed and opens your session (with the quick setup wizard on first launch).

```bash
paneo                        # attach to existing session or start "main"
paneo new -s work            # create and attach to a named session
paneo new -s build -d        # create a detached background session
paneo ls                     # list active sessions (add --json for scripts)
paneo attach work            # reattach to a session
paneo grab                   # list foreground terminal apps you can move into paneo
paneo grab 48123             # move a running process into paneo without restarting it
paneo kill build             # kill a session and its panes
paneo upgrade                # rebuild/install latest paneo and hot-reload in place
paneo kill-server            # stop the background service
```

## Default controls

`Ctrl+Space` opens the searchable command palette so you never have to memorize letter chords. Direct shortcuts use arrow keys in lanes left free by desktop window managers (`Super`), terminal emulators (`Ctrl+Shift`), and shells or editors (`Ctrl` and lowercase `Alt`). Press `F12` to lock passthrough when working inside nested SSH or remote sessions.

| Action | Shortcut |
| --- | --- |
| Open command palette (search all commands, check updates, etc.) | `Ctrl+Space` (or `Alt+Shift+P`) |
| Swap or dock tiled panes (Hyprland-style) | `Ctrl + click & drag` onto another pane |
| Move floating pop-up pane | `Ctrl + click & drag` on floating pane |
| Resize split divider | Drag divider border, or `Ctrl+Alt+← / ↓ / ↑ / →` |
| Focus pane left / down / up / right | `Alt+Shift+← / ↓ / ↑ / →` (or click pane, `Alt+Shift+O` cycle next) |
| Split pane right | `Alt+Shift+Enter` |
| Split pane down | `Alt+Shift+\` |
| Toggle floating pop-up pane | `Alt+Shift+F` |
| Toggle pane zoom | `Alt+Shift+Z` |
| Close active pane | `Alt+Shift+W` |
| New tab | `Alt+Shift+T` |
| Rename active tab | `Alt+Shift+R` (or double-click tab in status bar) |
| Close current tab | `Alt+Shift+X` |
| Jump to tab 1–9 | `Alt+1` .. `Alt+9` (or click tab) |
| Previous / next tab | `Alt+Shift+PgUp / PgDn` (or `Alt+Shift+[ / ]`) |
| Detach from session (keep running in background) | `Alt+Shift+D` |
| Open session switcher | `Alt+Shift+S` |
| Create new session | `Alt+Shift+N` |
| Rename current session | `Alt+Shift+E` |
| Enter copy / scrollback mode | `Alt+Shift+C` |
| Yank last command output (OSC 133) | `Alt+Shift+Y` |
| Open config panel | `Alt+Shift+,` |
| Select and copy text | Drag, double-click word, triple-click line |
| Toggle passthrough lock | `F12` |

Inside apps that capture mouse events (such as Neovim or `btop`), hold `Shift` while dragging to select with your outer terminal, or open copy mode from `Ctrl+Space` (move with arrows, select with `Space`, copy with `Enter`, search with `/`, exit with `Esc`). If you prefer a classic two-key leader menu instead of the command palette, turn off `leader_opens_palette` or switch to the `"leader_only"` or `"tmux"` preset in the config panel.

## Configuration

On first launch (when `~/.config/paneo/config.toml` does not exist yet), `paneo` opens the config panel automatically as a setup wizard so you can pick your defaults with live preview. Press `Alt+Shift+,` anytime to reopen it. Use arrow keys to move and change values, `Enter` to edit text fields, `s` or `Ctrl+S` to save, `u` to undo, and `Esc` to save and close.

You can also generate a commented starter file at `~/.config/paneo/config.toml`:

```bash
paneo config init
```

Saving `config.toml` reloads themes, borders, pane frames, whitespace trimming, and keybindings live across attached windows.

```toml
[general]
status_bar = "top"             # "top", "bottom", or "hidden"
pane_frames = "dividers"       # "dividers" (edge-to-edge), "boxes", or "none"
border_style = "rounded"       # "rounded", "sharp", "double", or "minimal"
trim_copied_whitespace = true  # trim leading and trailing whitespace per line on copy
check_for_updates = true       # check GitHub releases and ask via popup before updating
auto_reload_binary = true      # auto hot-reload when the paneo binary on disk is updated

[theme]
preset = "adaptive"            # or "dracula", "catppuccin-mocha", "tokyo-night", "gruvbox-dark", "rose-pine"

[keys]
preset = "paneo"
leader = "ctrl+space"
leader_opens_palette = true
passthrough_lock = "f12"
direct_chords = true
```

## Moving an already-running process into paneo

If you started a command or TUI in a plain terminal and forgot to open `paneo` first, move it into a `paneo` session with `paneo grab` (aliases: `adopt`, `take`):

```bash
paneo grab                     # list running foreground terminal apps with directory, age, and PID
paneo grab --all               # include background helper processes and apps inside paneo
paneo grab 48123               # move PID 48123 into a new session (replaces a fresh single-pane session at full width, or splits an existing workspace)
paneo grab 48123 --split       # force opening in a split pane even in a single-pane session
paneo grab 48123 -s work       # add PID 48123 as a split in session "work"
paneo grab 48123 -s work --tab # open PID 48123 in a new tab of session "work"
paneo grab 48123 -d            # transfer in the background without attaching
```

`paneo grab` uses Linux `ptrace` syscall injection (on `x86_64`) to migrate the process's controlling terminal (`setsid` + `TIOCSCTTY`), preserve `termios` and `O_NONBLOCK`, re-register `epoll` terminal descriptors (so async Node.js and Tokio TUIs stay interactive), and resume `Ctrl+Z`-stopped processes.

On systems with `kernel.yama.ptrace_scope=1` (most Linux distros), attaching to a non-child process requires `CAP_SYS_PTRACE`: `paneo grab` prompts to elevate just that short attach step with `sudo` (or pass `--sudo`). To allow passwordless grabs in the future:

```bash
sudo setcap cap_sys_ptrace=ep ~/.local/bin/paneo
```

## Automatic updates without killing sessions

By default (`check_for_updates = true`), `paneo` checks GitHub releases on startup and periodically in the background. When a newer release is available for your architecture, it opens an in-app confirmation popup showing the version and release notes so you can choose **Update now**, **Later**, or **Skip version**. Confirming downloads the release tarball, verifies its `SHA256SUMS.txt` checksum, atomically replaces the installed binary, and hot-reloads all open windows in place without killing your shells or running programs.

You can trigger a check manually anytime from `Ctrl+Space` -> `Check for updates (GitHub)`, or disable automatic update checks by setting `check_for_updates = false` in `~/.config/paneo/config.toml` (or toggling **Check for updates** in `Alt+Shift+,`).

`paneo` also watches its own installed executable on disk (`auto_reload_binary = true`). Whenever you reinstall or upgrade manually (via `install.sh`, `paneo upgrade`, `cargo install --path . --root ~/.local --force`, or a package manager), the running daemon hands its live PTY file descriptors and listening socket across `execv` and seamlessly reattaches all open windows within a couple seconds. If you set `auto_reload_binary = false`, `paneo` shows a status bar notification so you can reload manually via `paneo reload-server` or `Ctrl+Space` -> `Hot-reload paneo server`.

## Scripting and JSON-RPC control

Control running sessions from scripts with `paneo ctl`:

```bash
paneo ctl -s work split
paneo ctl -s work split --down
paneo ctl -s work new-tab
paneo ctl -s work rename-tab api
paneo ctl -s work send-keys $'cargo test\r'
paneo ctl -s work action toggle_float
paneo ctl reload-config
paneo ctl --json ping
```

External tools can also send newline-delimited JSON-RPC requests directly to the daemon Unix socket (default `$XDG_RUNTIME_DIR/paneo/default.sock`, overrideable with `PANEO_SOCKET` or `--socket`). Supported methods: `server.ping`, `server.reload`, `server.shutdown`, `session.list`, `session.new`, `session.kill`, `pane.split`, `pane.send_keys`, `pane.adopt_begin`, `pane.adopt_finish`, `pane.adopt_abort`, `tab.new`, `tab.rename`, `action.run`, and `config.reload`.

## Workspace layout

```text
src/main.rs           CLI entrypoint, completions, and detached daemon auto-spawn
src/repty.rs          Native Linux ptrace PTY + epoll transfer for `paneo grab`
crates/protocol/      Wire types, MessagePack framing, and JSON-RPC codecs
crates/config/        TOML config parser, themes, and keybinding resolver
crates/vt/            TerminalBackend trait on alacritty_terminal + OSC 7/133 scanner
crates/core/          Pure state machine, BSP layout, mouse drag/selection, overlays, and compositor
crates/server/        Tokio Unix-socket daemon, PTY manager, auto-reload watcher, and live config watcher
crates/client/        Raw TTY input handler, cancel-safe socket reader, DEC 2026 renderer, and clipboard sync
```

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

Licensed under the GNU General Public License v3.0 or later (`GPL-3.0-or-later`). See [LICENSE](./LICENSE).
