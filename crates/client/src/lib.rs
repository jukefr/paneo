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

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("failed to enable terminal raw mode")?;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableFocusChange,
            EnableMouseCapture
        )
        .context("failed to initialize alternate screen")?;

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

pub enum AttachOutcome {
    Detached(Option<String>),
    Reexec {
        binary_path: String,
        session_name: String,
    },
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

    let mut term_guard = TerminalGuard::enter()?;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let (input_tx, mut input_rx) = mpsc::channel::<ClientMessage>(256);

    // Spawn blocking terminal input thread using poll so shutdown is clean and responsive.
    let stop_input = Arc::clone(&stop_flag);
    let input_thread = std::thread::Builder::new()
        .name("paneo-input".to_string())
        .spawn(move || {
            while !stop_input.load(Ordering::Relaxed) {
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
        })?;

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
                                    break;
                                }
                            }
                            if frame.cols != cur.cols || frame.rows != cur.rows {
                                continue;
                            }
                        }
                        renderer.render(&mut stdout, &frame)?;
                    }
                    Some(Ok(ServerMessage::Passthrough(ev))) => {
                        renderer.emit_passthrough(&mut stdout, &ev)?;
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
                            break;
                        }
                    }
                }
            }
        }
    }

    reader_task.abort();
    stop_flag.store(true, Ordering::Relaxed);
    drop(term_guard);
    let _ = input_thread.join();

    // If the socket closed unexpectedly right as the daemon hot-reloaded (racing ServerReloading),
    // verify whether the daemon is immediately reachable and seamlessly re-exec back into our session.
    if unexpected_disconnect {
        tokio::time::sleep(Duration::from_millis(120)).await;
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
