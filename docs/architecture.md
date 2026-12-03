# Architecture and development

`paneo` is a Rust (edition 2024) workspace that builds into a single Linux binary acting as the TUI client, CLI controller, and auto-spawned background daemon.

## Workspace layout

Crate dependencies flow strictly downward:

```text
src/main.rs           CLI entrypoint, completions, and detached daemon auto-spawn
src/repty.rs          Linux x86_64 ptrace PTY + epoll transfer for `paneo grab`
crates/protocol/      Wire types, MessagePack framing (PNO1), and JSON-RPC codecs
crates/config/        TOML config schema, themes, key parser/normalizer, and presets
crates/vt/            TerminalBackend trait on alacritty_terminal + OSC 7/133 scanner
crates/core/          Pure I/O-free state machine, BSP layout, mouse drag/selection, overlays, compositor
crates/server/        Tokio Unix-socket daemon, PTY manager, GitHub updater, hot-reload, config watcher
crates/client/        Raw TTY guard, crossterm input, cancel-safe reader, DEC 2026 renderer, clipboard sync
```

## Design notes

- Pure core state machine: `crates/core` has no Tokio, PTY, or filesystem I/O. Input, mouse, and PTY events return `Vec<CoreEffect>` for `crates/server` to execute, so layouts, modals, copy mode, and drag-and-drop are tested directly in unit tests.
- Flicker-free rendering: the client wraps differential frame updates in DEC 2026 Synchronized Output (`\x1b[?2026h` ... `\x1b[?2026l`) and skips unchanged rows.
- Zero-downtime hot-reload: when reloading, the daemon clears `FD_CLOEXEC` on its Unix listener and every live PTY master fd, writes a JSON state snapshot, sends `ServerReloading` to attached clients so they re-exec, and calls `execv` into the new binary.

## Building and testing

Requirements: Linux and a Rust toolchain supporting edition 2024 (the repo includes `mise.toml` pinned to `rust = "stable"`).

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release
cargo install --path . --root ~/.local --force
```

When testing against a live daemon without touching your running sessions, pass an isolated socket and stop it afterwards:

```bash
paneo --socket /tmp/paneo-test.sock new -s test
paneo --socket /tmp/paneo-test.sock kill-server
```
