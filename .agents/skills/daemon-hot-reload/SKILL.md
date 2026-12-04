---
name: daemon-hot-reload
description: >-
  Daemon lifecycle, PTY cleanup, zero-downtime hot-reload snapshots, local
  reinstall/upgrade, isolated live-daemon testing, and session bug recording
  for paneo. Use whenever editing crates/server/, crates/core/src/snapshot.rs,
  or daemon/reload/upgrade/record commands in src/main.rs, deploying local
  binary updates without dropping live sessions, debugging zombie shells or
  hot-reload regressions, or capturing/inspecting `paneo record` traces.
---

# Daemon Lifecycle, Hot-Reload, and Bug Recording

Use these rules and procedures when modifying the background daemon, snapshot format, PTY lifecycle, or installing local updates.

## 1. PTY Cleanup, Live CWD, and Socket Hygiene (`crates/server/`)

- **Prevent zombie shells** (`PtyHandle::kill` in `crates/server/src/pty.rs`): always drop `writer` and `master` (or the adopted `file`) before killing and waiting on the child process (`guard.kill()` + `guard.wait()`, or `SIGKILL` + `waitpid`).
- **Prevent stale sockets** (`run_server` in `crates/server/src/lib.rs`): on graceful shutdown, abort `accept_handle` and immediately unlink `socket_path` before tearing down PTYs.
- **Live CWD lookup** (`PtyHandle::current_cwd` in `crates/server/src/pty.rs`): queries `tcgetpgrp` and `/proc/<pid>/cwd`, falling back to the shell PID, complementing OSC 7 updates.

## 2. Zero-Downtime Hot-Reload Contract (`crates/server/src/lib.rs`, `crates/core/src/snapshot.rs`, `src/main.rs`)

1. `perform_hot_reload_exec` broadcasts `ServerMessage::ServerReloading` so attached clients prepare to re-exec (`attach_and_handle_reexec` in `src/main.rs`).
2. Clear `FD_CLOEXEC` on the listening `UnixListener` and every live PTY master fd (`PtyHandle::prepare_for_exec`).
3. Serialize `HotReloadPayload` (`PaneoState::export_snapshot` + base64 `export_ansi_replay` per pane) to a `0600` temp file and `execv` into `paneo --socket <path> daemon --restore <file>`. If `execv` fails, remove the temp file and restore `FD_CLOEXEC` on the listener and all PTYs (`PtyHandle::restore_cloexec`).
4. `restore_from_hot_reload` reads and deletes the snapshot file, immediately re-enables `FD_CLOEXEC` on the inherited listener and every adopted PTY (`PtyHandle::adopt`) so future shells never inherit daemon fds, and rebuilds state via `PaneoState::from_snapshot`.
5. **Backward-compatible snapshots** (`crates/core/src/snapshot.rs`): add `#[serde(default)]` to every new field on `PaneoSnapshot`, `SessionSnapshot`, `TabSnapshot`, or `PaneSnapshot` so live reloads from an older running binary never fail deserialization.

## 3. Isolated Live-Daemon Testing

Never run ad-hoc daemon tests against `$XDG_RUNTIME_DIR/paneo/default.sock`. Always isolate them on a temporary socket and stop the test daemon afterward:

```bash
cargo run -- --socket /tmp/paneo-test.sock new -d -s test
cargo run -- --socket /tmp/paneo-test.sock ls
cargo run -- --socket /tmp/paneo-test.sock kill-server
```

You can also export `PANEO_SOCKET=/tmp/paneo-test.sock` for multi-command tests.

## 4. Installing Local Changes Without Killing Sessions

Preferred one-step flow from the repository root:

```bash
paneo upgrade --path .
```

Manual equivalent:

```bash
cargo install --path . --root ~/.local --force
paneo reload-server
```

If passwordless `paneo grab` is configured via file capabilities (`docs/grab.md`), reinstalling replaces the binary and clears `cap_sys_ptrace` until `setcap` is re-applied.

## 5. Session Bug Recorder (`crates/server/src/recorder.rs`, `src/main.rs`)

Use `paneo record` to capture keystrokes, resizes, render frames, and terminal mode snapshots when diagnosing live TUI bugs:

```bash
paneo record start -n "repro description"    # add --no-pty-output for metadata only
paneo record note "triggering action"
paneo record stop
paneo record list
paneo record inspect <report.json>
```

## Verification

```bash
cargo test -p paneo-server -p paneo-core
cargo clippy --workspace --all-targets -- -D warnings
```
