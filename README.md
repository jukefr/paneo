# paneo

Split one terminal window into resizable panes, tabs, and movable floating windows, and keep everything running in the background even if you close your terminal or drop SSH. Think of it as browser tabs plus a tiling window manager inside your terminal (a mouse-friendly alternative to `tmux`).

[![Status](https://img.shields.io/badge/Status-Alpha-F59E0B?style=flat-square)](https://github.com/jukefr/paneo/releases)
[![Rust](https://img.shields.io/badge/Rust-2024-DEA584?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://kernel.org/)
[![License](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](https://github.com/jukefr/paneo/blob/main/LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support-FF5E5B?style=flat-square&logo=ko-fi&logoColor=white)](https://ko-fi.com/cmoswipe)

> [!NOTE]
> `paneo` is in alpha. Expect bugs and rough edges while things settle down. [Issues](https://github.com/jukefr/paneo/issues) and [pull requests](https://github.com/jukefr/paneo/pulls) are welcome.

![paneo demo](./assets/paneo-demo-v2.gif)

## Install

Prebuilt Linux (`x86_64`) release (verifies SHA-256 and hot-reloads any running `paneo` sessions):

```bash
curl -fsSL https://raw.githubusercontent.com/jukefr/paneo/main/install.sh | sh
```

Or build from source with Cargo (Rust edition 2024):

```bash
cargo install --git https://github.com/jukefr/paneo.git --root ~/.local
```

Optional shell completions (`bash`, `zsh`, or `fish`):

```bash
paneo completions bash --install
```

## What it does

- Command palette (`Ctrl+Space`) and a first-launch setup card (`Alt+Shift+,` anytime) with live preview and built-in themes (`adaptive`, `dracula`, `catppuccin-mocha`, `tokyo-night`, `gruvbox-dark`, `rose-pine`).
- Hyprland-style drag and drop: hold `Ctrl` and drag any split pane onto another pane to swap or dock it, or open a per-tab floating terminal (`Alt+Shift+F`) and Ctrl-drag it anywhere on screen.
- Mouse-first workflow: click to focus panes or switch tabs, double-click a tab or session name in the status bar to rename it, drag split dividers to resize, and drag-select inside a single pane with automatic copy on release (`OSC 52` + `wl-copy` / `xclip` / `xsel`).
- Grab running processes (`paneo grab <pid>`) started outside `paneo` and move them into a session without restarting them.
- In-app GitHub release checks (toggleable in config, asks with a confirmation popup) and automatic `execv` hot-reloading so updates never kill running shells.

## Quick start

```bash
paneo                 # attach to existing session or start "main"
paneo new -s work     # create and attach to a named session
paneo ls              # list active sessions
paneo attach work     # reattach to a session
paneo grab            # list running terminal apps you can move into paneo
paneo grab 48123      # move PID 48123 into paneo without restarting it
```

Inside `paneo`, press `Ctrl+Space` for all commands, `Alt+Shift+D` to detach while keeping sessions alive, and `Alt+Shift+,` for settings.

## Docs

- [Keybindings and mouse controls](./docs/keybindings.md)
- [Configuration and themes](./docs/configuration.md)
- [Grabbing running processes (`paneo grab`)](./docs/grab.md)
- [Scripting, CLI, and JSON-RPC](./docs/scripting.md)
- [Architecture and development](./docs/architecture.md)

## Requirements

- Linux (Unix domain sockets and PTY support)
- Optional local clipboard sync alongside OSC 52: `wl-copy` (Wayland) or `xclip` / `xsel` (X11)

## License

Licensed under the GNU General Public License v3.0 or later (`GPL-3.0-or-later`). See [LICENSE](./LICENSE).
