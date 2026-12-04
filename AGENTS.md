# AGENTS.md

Rust (`edition = "2024"`) is pinned to `stable` in `mise.toml`; prefix `cargo` with `mise exec --` if not on `PATH`.

## Commands
- Targeted test: `cargo test -p <crate> <test_name>`
- Workspace tests: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets -- -D warnings`
- Release build: `cargo build --release`

## Guardrails
- Keep `crates/core` pure: never add Tokio, filesystem, PTY, or TTY I/O; return `Vec<CoreEffect>` for `crates/server`.
- Keep crate dependencies strictly downward (`crates/protocol` -> `crates/config`, `crates/vt` -> `crates/core` -> `crates/server`; `crates/client` depends only on `crates/protocol`).
- Isolate live daemon tests with `--socket /tmp/paneo-test.sock` (or `PANEO_SOCKET`) and stop them with `kill-server`; never touch `$XDG_RUNTIME_DIR/paneo/default.sock`.
- To install changes locally without killing active sessions, run `paneo upgrade --path .` (or `cargo install --path . --root ~/.local --force` then `paneo reload-server`).
- Keep `LICENSE`, `Cargo.toml`, and `README.md` aligned on `GPL-3.0-or-later`.
