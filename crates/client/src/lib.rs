mod input;
mod renderer;

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use paneo_protocol::{
    CLIENT_MAGIC, ClientMessage, JsonRpcRequest, JsonRpcResponse, ServerMessage, Size, read_frame,
    read_json_line, write_frame, write_json_line,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::input::translate_event;
use crate::renderer::AnsiRenderer;

struct TerminalGuard {
    kitty_pushed: bool,
    mouse_enabled: bool,
}

fn enter_terminal_modes<W: Write>(out: &mut W) -> io::Result<()> {
    if let Err(e) = execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        EnableMouseCapture
    ) {
        let _ = execute!(
            out,
            DisableMouseCapture,
            DisableFocusChange,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = out.flush();
        return Err(e);
    }
    Ok(())
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("failed to enable terminal raw mode")?;
        let mut stdout = io::stdout();
        if let Err(e) = enter_terminal_modes(&mut stdout) {
            let _ = disable_raw_mode();
            return Err(e).context("failed to initialize alternate screen");
        }

        let term = std::env::var("TERM").unwrap_or_default();
        let allow_kitty = !matches!(term.as_str(), "" | "dumb" | "linux" | "vt100");
        let kitty_pushed = allow_kitty
            && execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok();

        Ok(Self {
            kitty_pushed,
            mouse_enabled: true,
        })
    }

    fn set_mouse(&mut self, enabled: bool) {
        if self.mouse_enabled == enabled {
            return;
        }
        let mut stdout = io::stdout();
        let res = if enabled {
            execute!(stdout, EnableMouseCapture)
        } else {
            execute!(stdout, DisableMouseCapture)
        };
        if res.is_ok() {
            self.mouse_enabled = enabled;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b]8;;\x07\x1b[?7h\x1b[?2026l\x1b[0 q\x1b[?25h\x1b[0m");
        if self.kitty_pushed {
            let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        }
        if self.mouse_enabled {
            let _ = execute!(stdout, DisableMouseCapture);
        }
        let _ = execute!(
            stdout,
            DisableFocusChange,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = stdout.flush();
        let _ = disable_raw_mode();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AttachOutcome {
    Detached(Option<String>),
    Reexec {
        binary_path: String,
        session_name: String,
    },
}

/// After a `write_frame` error (e.g. EPIPE during daemon hot-reload or clean detach),
/// briefly drain `server_rx` so an in-flight `ServerReloading` / `Detached` / `Error`
/// frame still in the kernel socket buffer is not missed when `reader_task` is aborted.
async fn recover_outcome_after_write_err(
    server_rx: &mut mpsc::Receiver<std::result::Result<ServerMessage, String>>,
) -> (AttachOutcome, bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(120);
    loop {
        let item = match server_rx.try_recv() {
            Ok(v) => Some(v),
            Err(mpsc::error::TryRecvError::Disconnected) => None,
            Err(mpsc::error::TryRecvError::Empty) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, server_rx.recv()).await {
                    Ok(v) => v,
                    Err(_) => break,
                }
            }
        };
        match item {
            Some(Ok(ServerMessage::ServerReloading {
                binary_path,
                session_name,
            })) => {
                return (
                    AttachOutcome::Reexec {
                        binary_path,
                        session_name,
                    },
                    false,
                );
            }
            Some(Ok(ServerMessage::Detached { reason })) => {
                return (AttachOutcome::Detached(Some(reason)), false);
            }
            Some(Ok(ServerMessage::Error { message })) => {
                return (AttachOutcome::Detached(Some(format!("error: {message}"))), false);
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => break,
        }
    }
    (
        AttachOutcome::Detached(Some("disconnected from daemon".to_string())),
        true,
    )
}

pub async fn run_attach(
    socket_path: &Path,
    session: Option<String>,
    create_if_missing: bool,
) -> Result<AttachOutcome> {
    let mut stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("failed to connect to paneo daemon at {}", socket_path.display()))?;

    let (cols, rows) = crossterm::terminal::size().unwrap_or((120, 40));
    let cwd = std::env::var("PANEO_LAUNCH_CWD")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });

    stream.write_all(CLIENT_MAGIC).await?;
    let (mut reader, mut writer) = stream.into_split();

    write_frame(
        &mut writer,
        &ClientMessage::Attach {
            session,
            create_if_missing,
            size: Size { cols, rows },
            cwd,
        },
    )
    .await?;

    // Wait for server handshake before entering alternate screen so errors print cleanly.
    let first: ServerMessage = read_frame(&mut reader).await?;
    let initial_session_name = match first {
        ServerMessage::Attached { session_name, .. } => session_name,
        ServerMessage::Error { message } => bail!("{message}"),
        other => bail!("unexpected handshake response: {other:?}"),
    };

    let mut term_guard = TerminalGuard::enter()?;

    // Spawn a dedicated reader task so `read_frame` is never cancelled mid-frame by `tokio::select!`.
    // Cancelling `read_exact` inside `select!` corrupts the length-prefixed framing stream.
    let (server_tx, mut server_rx) = mpsc::channel::<std::result::Result<ServerMessage, String>>(128);
    let reader_task = tokio::spawn(async move {
        loop {
            match read_frame::<_, ServerMessage>(&mut reader).await {
                Ok(msg) => {
                    let is_terminal = matches!(
                        msg,
                        ServerMessage::Detached { .. }
                            | ServerMessage::ServerReloading { .. }
                            | ServerMessage::Error { .. }
                    );
                    if server_tx.send(Ok(msg)).await.is_err() || is_terminal {
                        break;
                    }
                }
                Err(e) => {
                    let _ = server_tx.send(Err(e.to_string())).await;
                    break;
                }
            }
        }
    });

    let stop_flag = Arc::new(AtomicBool::new(false));
    let (input_tx, mut input_rx) = mpsc::channel::<ClientMessage>(256);

    // Spawn blocking terminal input thread using poll so shutdown is clean and responsive.
    let stop_input = Arc::clone(&stop_flag);
    let input_thread = match std::thread::Builder::new()
        .name("paneo-input".to_string())
        .spawn(move || {
            while !stop_input.load(Ordering::Acquire) {
                match crossterm::event::poll(Duration::from_millis(50)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(ev) => {
                            if let Some(msg) = translate_event(ev)
                                && input_tx.blocking_send(msg).is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        }) {
        Ok(handle) => handle,
        Err(e) => {
            reader_task.abort();
            drop(term_guard);
            return Err(e.into());
        }
    };

    let mut renderer = AnsiRenderer::new();
    let mut stdout = io::stdout();
    let mut outcome = AttachOutcome::Detached(None);
    let mut last_sent_size = Size { cols, rows };

    // Native SIGWINCH listener + lightweight size reconciliation tick so rapid tiling-WM
    // resize animations (e.g. Hyprland closing a neighboring window) never leave a stale width.
    let mut sigwinch = signal(SignalKind::window_change()).ok();
    let mut size_check = tokio::time::interval(Duration::from_millis(120));
    size_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Re-check terminal size right after entering alt screen in case WM finished tiling during attach.
    if let Ok((cur_cols, cur_rows)) = crossterm::terminal::size() {
        let cur = Size {
            cols: cur_cols,
            rows: cur_rows,
        };
        if cur != last_sent_size && cur.cols > 0 && cur.rows > 0 {
            last_sent_size = cur;
            let _ = write_frame(&mut writer, &ClientMessage::Resize(cur)).await;
        }
    }

    let mut last_known_session = initial_session_name;
    let mut unexpected_disconnect = false;
    let mut loop_err: Option<anyhow::Error> = None;

    loop {
        tokio::select! {
            maybe_server = server_rx.recv() => {
                match maybe_server {
                    Some(Ok(ServerMessage::Render(frame))) => {
                        term_guard.set_mouse(frame.mouse_tracking);
                        if let Some(ref title) = frame.title
                            && let Some(rest) = title.strip_prefix("paneo · ")
                            && let Some((sname, _)) = rest.split_once(" — ")
                        {
                            last_known_session = sname.to_string();
                        }
                        // If the outer terminal already resized before this frame arrived, notify
                        // the daemon immediately and skip painting an oversized stale frame.
                        if let Ok((cur_cols, cur_rows)) = crossterm::terminal::size()
                            && cur_cols > 0
                            && cur_rows > 0
                        {
                            let cur = Size {
                                cols: cur_cols,
                                rows: cur_rows,
                            };
                            if cur != last_sent_size {
                                last_sent_size = cur;
                                if write_frame(&mut writer, &ClientMessage::Resize(cur))
                                    .await
                                    .is_err()
                                {
                                    (outcome, unexpected_disconnect) =
                                        recover_outcome_after_write_err(&mut server_rx).await;
                                    break;
                                }
                            }
                            if frame.cols != cur.cols || frame.rows != cur.rows {
                                continue;
                            }
                        }
                        if let Err(e) = renderer.render(&mut stdout, &frame) {
                            loop_err = Some(e.into());
                            break;
                        }
                    }
                    Some(Ok(ServerMessage::Passthrough(ev))) => {
                        if let Err(e) = renderer.emit_passthrough(&mut stdout, &ev) {
                            loop_err = Some(e.into());
                            break;
                        }
                    }
                    Some(Ok(ServerMessage::Detached { reason })) => {
                        outcome = AttachOutcome::Detached(Some(reason));
                        break;
                    }
                    Some(Ok(ServerMessage::ServerReloading {
                        binary_path,
                        session_name,
                    })) => {
                        outcome = AttachOutcome::Reexec {
                            binary_path,
                            session_name,
                        };
                        break;
                    }
                    Some(Ok(ServerMessage::Error { message })) => {
                        outcome = AttachOutcome::Detached(Some(format!("error: {message}")));
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        unexpected_disconnect = true;
                        outcome = AttachOutcome::Detached(Some("disconnected from daemon".to_string()));
                        break;
                    }
                }
            }
            maybe_input = input_rx.recv() => {
                let Some(msg) = maybe_input else {
                    break;
                };
                if let ClientMessage::Resize(sz) = msg {
                    if sz == last_sent_size || sz.cols == 0 || sz.rows == 0 {
                        continue;
                    }
                    last_sent_size = sz;
                }
                if write_frame(&mut writer, &msg).await.is_err() {
                    (outcome, unexpected_disconnect) =
                        recover_outcome_after_write_err(&mut server_rx).await;
                    break;
                }
            }
            _ = async {
                match &mut sigwinch {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok((cur_cols, cur_rows)) = crossterm::terminal::size() {
                    let cur = Size { cols: cur_cols, rows: cur_rows };
                    if cur != last_sent_size && cur.cols > 0 && cur.rows > 0 {
                        last_sent_size = cur;
                        if write_frame(&mut writer, &ClientMessage::Resize(cur)).await.is_err() {
                            (outcome, unexpected_disconnect) =
                                recover_outcome_after_write_err(&mut server_rx).await;
                            break;
                        }
                    }
                }
            }
            _ = size_check.tick() => {
                if let Ok((cur_cols, cur_rows)) = crossterm::terminal::size() {
                    let cur = Size { cols: cur_cols, rows: cur_rows };
                    if cur != last_sent_size && cur.cols > 0 && cur.rows > 0 {
                        last_sent_size = cur;
                        if write_frame(&mut writer, &ClientMessage::Resize(cur)).await.is_err() {
                            (outcome, unexpected_disconnect) =
                                recover_outcome_after_write_err(&mut server_rx).await;
                            break;
                        }
                    }
                }
            }
        }
    }

    reader_task.abort();
    stop_flag.store(true, Ordering::Release);
    // Drop `input_rx` BEFORE joining `input_thread` so a full input channel can never deadlock
    // `input_tx.blocking_send(...)` on detach, disconnect, or hot-reload. Join `input_thread`
    // BEFORE `drop(term_guard)` so stdin is no longer polled when cooked mode is restored.
    drop(input_rx);
    let _ = input_thread.join();
    drop(term_guard);

    if let Some(err) = loop_err {
        return Err(err);
    }

    // If the socket closed unexpectedly right as the daemon hot-reloaded (racing ServerReloading),
    // poll briefly for the reloaded daemon to answer ping and seamlessly re-exec back into our session.
    if unexpected_disconnect {
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if rpc_call(socket_path, "server.ping", serde_json::json!({}))
                .await
                .is_ok()
                && let Ok(exe) = std::env::current_exe()
            {
                let s = exe.to_string_lossy();
                let bin = s.strip_suffix(" (deleted)").unwrap_or(&s).to_string();
                return Ok(AttachOutcome::Reexec {
                    binary_path: bin,
                    session_name: last_known_session,
                });
            }
        }
    }

    Ok(outcome)
}

pub async fn rpc_call(
    socket_path: &Path,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    let stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("could not connect to paneo daemon at {}", socket_path.display()))?;
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    let req = JsonRpcRequest {
        id: Some(serde_json::json!(1)),
        method: method.to_string(),
        params,
    };
    write_json_line(&mut w, &req).await?;
    let resp: JsonRpcResponse = read_json_line(&mut reader).await?;
    if let Some(err) = resp.error {
        bail!("{}", err.message);
    }
    Ok(resp.result.unwrap_or(serde_json::Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_error_recovers_in_flight_server_reloading_over_unix_socket() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let (mut c_reader, mut c_writer) = client_stream.into_split();
        let (s_reader, mut s_writer) = server_stream.into_split();

        let (server_tx, mut server_rx) =
            mpsc::channel::<std::result::Result<ServerMessage, String>>(16);
        let reader_task = tokio::spawn(async move {
            loop {
                match read_frame::<_, ServerMessage>(&mut c_reader).await {
                    Ok(msg) => {
                        let is_terminal = matches!(
                            msg,
                            ServerMessage::Detached { .. }
                                | ServerMessage::ServerReloading { .. }
                                | ServerMessage::Error { .. }
                        );
                        if server_tx.send(Ok(msg)).await.is_err() || is_terminal {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = server_tx.send(Err(e.to_string())).await;
                        break;
                    }
                }
            }
        });

        // Simulate daemon closing its read half right before sending ServerReloading (so a
        // concurrent client write hits EPIPE/broken pipe while ServerReloading arrives 15ms later).
        drop(s_reader);
        let server_send = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            write_frame(
                &mut s_writer,
                &ServerMessage::ServerReloading {
                    binary_path: "/opt/paneo/new-paneo".to_string(),
                    session_name: "work".to_string(),
                },
            )
            .await
            .unwrap();
        });

        // Trigger write failure (or simulated write failure) and run recovery.
        let _ = write_frame(&mut c_writer, &ClientMessage::Ping).await;
        let (outcome, unexpected) = recover_outcome_after_write_err(&mut server_rx).await;
        assert!(!unexpected);
        assert_eq!(
            outcome,
            AttachOutcome::Reexec {
                binary_path: "/opt/paneo/new-paneo".to_string(),
                session_name: "work".to_string(),
            }
        );

        server_send.await.unwrap();
        reader_task.await.unwrap();
    }

    #[tokio::test]
    async fn write_error_flags_unexpected_disconnect_when_peer_drops_silently() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let (mut c_reader, _c_writer) = client_stream.into_split();
        drop(server_stream);

        let (server_tx, mut server_rx) =
            mpsc::channel::<std::result::Result<ServerMessage, String>>(16);
        let reader_task = tokio::spawn(async move {
            if let Err(e) = read_frame::<_, ServerMessage>(&mut c_reader).await {
                let _ = server_tx.send(Err(e.to_string())).await;
            }
        });

        let (outcome, unexpected) = recover_outcome_after_write_err(&mut server_rx).await;
        assert!(unexpected);
        assert_eq!(
            outcome,
            AttachOutcome::Detached(Some("disconnected from daemon".to_string()))
        );
        reader_task.await.unwrap();
    }

    #[test]
    fn enter_terminal_modes_rolls_back_all_modes_on_midway_write_failure() {
        struct FailOnceWriter {
            fail_on_write: usize,
            writes: usize,
            buf: Vec<u8>,
        }

        impl Write for FailOnceWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                if self.writes == self.fail_on_write {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "injected mid-init failure",
                    ));
                }
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Fail on the 3rd write (mid-way after entering alt screen & enabling bracketed paste).
        let mut w = FailOnceWriter {
            fail_on_write: 3,
            writes: 0,
            buf: Vec::new(),
        };
        assert!(enter_terminal_modes(&mut w).is_err());
        let written = String::from_utf8_lossy(&w.buf);
        // Must have emitted rollback disables for mouse, focus change, bracketed paste, and alt screen.
        assert!(
            written.contains("\x1b[?1000l"),
            "missing DisableMouseCapture rollback in {written:?}"
        );
        assert!(
            written.contains("\x1b[?1004l"),
            "missing DisableFocusChange rollback in {written:?}"
        );
        assert!(
            written.contains("\x1b[?2004l"),
            "missing DisableBracketedPaste rollback in {written:?}"
        );
        assert!(
            written.contains("\x1b[?1049l"),
            "missing LeaveAlternateScreen rollback in {written:?}"
        );
    }
}
