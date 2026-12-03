# paneo — Agent Guide

`paneo` is a Linux terminal multiplexer written in Rust (edition 2024) that builds into a single binary acting as the TUI client, CLI controller, and auto-spawned background daemon.

## Workspace structure

Crate dependencies flow strictly downward (avoid upward or circular dependencies):

- `crates/protocol` — Shared wire types (`Cell`, `RenderFrame`, `KeyEvent`, `MouseEvent`, `Action`, `ClientMessage`, `ServerMessage`, `JsonRpcRequest`/`JsonRpcResponse`) and codecs (4-byte length-prefixed MessagePack preceded by `PNO1` magic for interactive clients; newline-delimited JSON-RPC for external control).
- `crates/config` — TOML config schema (`~/.config/paneo/config.toml`), color themes (`adaptive`, `catppuccin-mocha`, `tokyo-night`, `gruvbox-dark`, `rose-pine`), key parser/normalizer (`normalize_key`), and presets (`paneo`, `leader_only`, `tmux`).
- `crates/vt` — `TerminalBackend` trait backed by `alacritty_terminal`, stateful OSC 7 (CWD) and OSC 133 (prompt/output capture) byte scanner (`osc.rs`), and key/paste/mouse-to-PTY byte encoders (`input.rs`).
- `crates/core` — Pure, I/O-free state machine (`PaneoState`), BSP split tree (`layout.rs`), interactive overlays (`overlay.rs`), mouse text selection, and full-screen TUI compositor (`compositor.rs`).
- `crates/server` — Async Tokio Unix-socket daemon, `portable-pty` process manager (`pty.rs`), 60fps coalesced frame flusher, JSON-RPC handler, and `notify` config watcher.
- `crates/client` — Raw TTY lifecycle guard, `crossterm` event translation (`input.rs`), DEC 2026 differential ANSI renderer, OSC 52 + local clipboard (`wl-copy`/`xclip`/`xsel`) emitter (`renderer.rs`).
- `src/main.rs` — Unified `clap` CLI entrypoint (`attach`, `new`, `ls`, `kill`, `grab`, `reload-server`, `upgrade`, `kill-server`, `config`, `ctl`, `completions`, `daemon`) and detached `setsid` daemon auto-spawner.
- `src/repty.rs` — Native Linux `x86_64` `ptrace` PTY transfer engine for `paneo grab <pid>` (migrates controlling terminal, `termios`, and terminal fds).

## Build, test, and install

Rust is configured via `mise.toml` (`rust = "stable"`). Run commands with `mise exec --` if `cargo` is not on the shell `PATH`:

```bash
mise exec -- cargo test --workspace
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
mise exec -- cargo build --release
mise exec -- cargo install --path . --root "$HOME/.local" --force
```

When testing against a live daemon, pass `--socket /tmp/paneo-test.sock` (or set `PANEO_SOCKET`) so tests never interfere with the user's running session at `$XDG_RUNTIME_DIR/paneo/default.sock`. Always stop test daemons with `kill-server`.

## Architectural invariants

1. **Keep `paneo-core` pure.** Never add Tokio, filesystem, PTY, or TTY I/O inside `crates/core`. State transitions return `Vec<CoreEffect>` for `paneo-server` to execute so layout math, keybindings, overlays, copy mode, and mouse selection remain fast and unit-testable.
2. **Keep OSC boundary ordering exact in `paneo-vt`.** `AlacrittyBackend::feed` must advance `alacritty_terminal` up to each OSC 133 byte offset before recording cursor/history indices; otherwise single-chunk command output (`\x1b]133;C...output...\x1b]133;D`) captures empty output.
3. **Keep `pane_frames` gap geometry aligned.** `PaneFrames::Dividers` uses a 1-cell shared divider gap (`tiled_gap() == 1`) with `tiled_inner_rect(rect) == rect`, while `PaneFrames::Boxes` uses `gap == 0` and `rect.inner(1)`. Layout computation, PTY resizing, mouse hit-testing, and compositor rendering must all derive from those helpers.
4. **Never block client startup on synchronous terminal queries.** Do not call `crossterm::terminal::supports_keyboard_enhancement()` synchronously on startup, because terminals that ignore `\x1b[?u` cause a multi-second hang. Emit Kitty disambiguation flags directly for non-dumb/non-linux `TERM` values and pop them in `TerminalGuard::drop`.
5. **Keep terminal rendering flicker-free.** Wrap frame writes in DEC 2026 Synchronized Output (`\x1b[?2026h` ... `\x1b[?2026l`), skip no-op frames when dirty rows, cursor, and title are unchanged, and ignore `KeyEventKind::Release` in `paneo-client/src/input.rs` to prevent doubled input under Kitty keyboard mode.
6. **Prevent zombie shells and stale sockets.** `PtyHandle::kill` drops master/writer before killing and waiting on the child process; daemon shutdown unlinks the Unix socket immediately after aborting the accept loop.
7. **Normalize key events in one place.** Route all key matching through `paneo_config::normalize_key` so legacy xterm and Kitty CSI u variants (such as `Alt+Shift+h` vs `Alt+H`, or NUL `\0` for `Ctrl+Space`) match identically.

## Conventions

- License is `GPL-3.0-or-later`. Keep `LICENSE`, `Cargo.toml`, and `README.md` in sync.
- Keep `Cargo.toml` free of unused crate dependencies (`cargo clippy --workspace --all-targets -- -D warnings` must pass cleanly).
- After modifying `paneo` for the user's installed binary, reinstall with `cargo install --path . --root "$HOME/.local" --force` and hot-reload the running daemon in place with `paneo reload-server` (or run `paneo upgrade --path .`) so active sessions stay alive.
