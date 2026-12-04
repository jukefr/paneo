---
name: terminal-rendering-vt
description: >-
  VT emulation, pane_frames layout geometry, TUI compositing, ANSI diff
  rendering, and keyboard/mouse input invariants for paneo. Use whenever
  editing crates/vt/, crates/core/src/compositor.rs, crates/core/src/layout.rs,
  crates/client/, or crates/config/src/keys.rs, or debugging rendering glitches,
  flicker, wide characters, OSC 8 hyperlinks, OSC 52 clipboard, OSC 7/133 shell
  integration, Kitty keyboard protocol, or split frame geometry.
---

# Terminal, VT, and Rendering Invariants

Follow these invariants whenever changing terminal emulation, pane layout, compositing, client TTY handling, or key encoding.

## 1. VT Parsing and Shell Integration (`crates/vt/`)

- **Exact OSC 133 boundary ordering** (`AlacrittyBackend::feed` in `crates/vt/src/lib.rs`, `OscScanner` in `crates/vt/src/osc.rs`): always advance `alacritty_terminal` up to each OSC byte offset before recording cursor/history indices. Otherwise single-chunk output (`\x1b]133;C...output...\x1b]133;D`) captures empty output.
- **Inner DEC 2026 sync updates** (`ModifyOtherKeysScanner` / `AlacrittyBackend::is_sync_updating` in `crates/vt/src/lib.rs`): track inner-app `\x1b[?2026h` / `\x1b[?2026l` so `flush_renders` in `crates/server/src/lib.rs` (via `PaneoState::client_has_sync_update`) defers painting while a visible pane is mid-update.
- **PTY key encoding** (`encode_key_to_pty` in `crates/vt/src/input.rs`): respect Kitty keyboard flags and `modifyOtherKeys`, and forward disambiguated `Shift+Enter` / `Ctrl+Enter` as CSI-u (`\x1b[13;<mod>u`) so running TUIs keep Shift+Return across hot-reloads.

## 2. Layout Geometry and Compositing (`crates/core/`)

- **`pane_frames` gap geometry** (`PaneFrames` in `crates/config/src/lib.rs`, `PaneoState::tiled_gap` and `PaneoState::tiled_inner_rect` in `crates/core/src/lib.rs`):
  - `PaneFrames::Dividers`: 1-cell shared divider gap (`tiled_gap() == 1`) with `tiled_inner_rect(rect) == rect`.
  - `PaneFrames::Boxes`: `gap == 0` with `tiled_inner_rect(rect) == rect.inner(1)`.
  - Layout math (`crates/core/src/layout.rs`), PTY resizing, mouse hit-testing, and `compose_frame` (`crates/core/src/compositor.rs`) must all derive from these helpers.
- **Wide-character companion cleanup** (`Canvas::set` in `crates/core/src/compositor.rs`): overwriting either cell of a `WIDE_CHAR` + `WIDE_CHAR_SPACER` pair must blank its companion cell so overlays, pills, or borders never leave orphaned half-glyphs.
- **Session-scoped passthrough** (`crates/core/src/lib.rs`): route `BEL` and OSC 52 clipboard events only to the pane's owning session so background tab bells never steal focus, and apply `trim_copied_whitespace` to OSC 52 copies consistently with selection copies.

## 3. Client TTY Lifecycle and Input (`crates/client/`, `crates/config/src/keys.rs`)

- **Never block startup on terminal queries** (`TerminalGuard::enter` in `crates/client/src/lib.rs`): never call `crossterm::terminal::supports_keyboard_enhancement()` synchronously, because terminals that ignore `\x1b[?u` hang for seconds. Push `KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES` directly when `TERM` is not `""`, `"dumb"`, `"linux"`, or `"vt100"`, and reset OSC 8, wrap, DEC 2026, cursor, SGR, and pop flags in `TerminalGuard::drop`.
- **Cancel-safe socket framing** (`run_attach` in `crates/client/src/lib.rs`): keep `read_frame` inside a dedicated `reader_task` so `tokio::select!` never cancels `read_exact` mid-frame and corrupts the length-prefixed `PNO1` stream.
- **Single key-normalization path** (`translate_key` in `crates/client/src/input.rs`, `normalize_key` in `crates/config/src/keys.rs`):
  - Ignore `KeyEventKind::Release` in `translate_key` to prevent doubled input under Kitty keyboard mode, and map NUL (`\0`) to `Ctrl+Space`.
  - Route all keybinding lookups through `paneo_config::normalize_key` so legacy xterm, Kitty CSI-u, shifted punctuation, and AZERTY `Alt+<digit>` variants match identically.

## 4. Flicker-Free ANSI Rendering and Frame Sync (`crates/client/src/renderer.rs`, `crates/server/src/lib.rs`)

- **DEC 2026 synchronized output** (`AnsiRenderer::render`): wrap every non-empty frame in `\x1b[?2026h` ... `\x1b[?2026l`, hide cursor and disable autowrap (`\x1b[?25l\x1b[?7l`) while painting, and skip no-op frames when size, dirty rows, cursor, and title are unchanged.
- **Wide-glyph and control-char hygiene**: propagate dirty flags across wide-glyph pairs, clear `x + 1` before painting a wide glyph over stale content, sanitize control chars to spaces, re-anchor cursor coordinates after non-ASCII or wide glyphs, and emit EL (`\x1b[K`) for cleared trailing default cells.
- **OSC 8 hyperlinks**: track per-cell hyperlink URIs alongside cells and close active hyperlinks (`\x1b]8;;\x07`) before cursor jumps and at row ends.
- **Prevent delta-frame desyncs** (`flush_renders` in `crates/server/src/lib.rs`): check `tx.capacity() == 0` before computing a delta frame (and call `PaneoState::invalidate_client_frame` on `TrySendError::Full`), and coalesce `MouseEventKind::Moved` renders so backpressure never leaves stale rows.

## Verification

```bash
cargo test -p paneo-vt -p paneo-config -p paneo-core -p paneo-client
cargo clippy --workspace --all-targets -- -D warnings
```
