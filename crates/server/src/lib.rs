mod pty;
pub mod recorder;
mod updater;

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use paneo_config::{Config, parse_action};
use paneo_core::snapshot::PaneoSnapshot;
use paneo_core::{
    AdoptTarget, CoreEffect, CwdSuggestion, CwdSuggestionKind, PaneoState, UpdateInfo,
};
use paneo_protocol::{
    Action, CLIENT_MAGIC, ClientId, ClientMessage, JsonRpcRequest, JsonRpcResponse,
    MAX_FRAME_BYTES, PaneId, ServerMessage, Size, SplitAxis, read_frame, write_frame,
    write_json_line,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::pty::{PtyHandle, open_raw_pty_pair, set_cloexec};
use crate::recorder::ActiveRecorder;

struct PendingAdoption {
    master_fd: Option<RawFd>,
    _keeper_slave: File,
    target: AdoptTarget,
    fallback_viewport: Size,
    title: Option<String>,
    cwd: Option<String>,
    created_at: Instant,
}

impl Drop for PendingAdoption {
    fn drop(&mut self) {
        if let Some(fd) = self.master_fd.take() {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

pub fn default_socket_path() -> PathBuf {
    if let Ok(custom) = std::env::var("PANEO_SOCKET")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Some(runtime) = dirs::runtime_dir() {
        return runtime.join("paneo").join("default.sock");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    PathBuf::from(format!("/tmp/paneo-{user}/default.sock"))
}

#[derive(Debug, Serialize, Deserialize)]
struct InheritedPty {
    pane_id: PaneId,
    master_fd: RawFd,
    pid: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HotReloadPayload {
    listener_fd: RawFd,
    ptys: Vec<InheritedPty>,
    state: PaneoSnapshot,
    #[serde(default)]
    auto_triggered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BinaryStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_secs: i64,
    mtime_nanos: i64,
}

fn is_executable_by_access(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

fn stat_executable_elf(path: &Path) -> Option<BinaryStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || (meta.mode() & 0o111) == 0 || meta.len() < 64 {
        return None;
    }
    if !is_executable_by_access(path) {
        return None;
    }
    let mut magic = [0u8; 4];
    let mut f = File::open(path).ok()?;
    f.read_exact(&mut magic).ok()?;
    if &magic != b"\x7fELF" {
        return None;
    }
    Some(BinaryStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime_secs: meta.mtime(),
        mtime_nanos: meta.mtime_nsec(),
    })
}

struct UpdateRuntime {
    check_in_flight: bool,
    install_in_flight: bool,
    skipped_tag: Option<String>,
}

enum LoopControl {
    Continue,
    Shutdown,
    HotReload { binary_path: Option<String> },
}

pub(crate) enum ServerEvent {
    ClientAttach {
        session: Option<String>,
        create_if_missing: bool,
        size: Size,
        cwd: Option<String>,
        out_tx: mpsc::Sender<ServerMessage>,
        reply: oneshot::Sender<Result<ClientId, String>>,
    },
    ClientMsg {
        client_id: ClientId,
        msg: ClientMessage,
    },
    ClientDisconnected {
        client_id: ClientId,
    },
    PtyOutput {
        pane_id: PaneId,
        bytes: Vec<u8>,
    },
    PtyExited {
        pane_id: PaneId,
    },
    JsonRpc {
        req: JsonRpcRequest,
        reply: oneshot::Sender<JsonRpcResponse>,
    },
    ConfigChanged,
    UpdateCheckResult {
        manual: bool,
        client_id: Option<ClientId>,
        result: Result<Option<UpdateInfo>, String>,
    },
    UpdateInstallResult {
        version: String,
        result: Result<PathBuf, String>,
    },
}

pub async fn run_server(socket_path: PathBuf, restore_path: Option<PathBuf>) -> Result<()> {
    let config = Config::load_default().unwrap_or_else(|e| {
        warn!("failed to load config, falling back to defaults: {e}");
        Config::default()
    });

    let (event_tx, mut event_rx) = mpsc::channel::<ServerEvent>(1024);

    let is_restore = restore_path.is_some();
    let force_wizard = std::env::var_os("PANEO_WIZARD").is_some();
    let (listener, mut state, mut ptys, restored_banner) = if let Some(rpath) = restore_path {
        restore_from_hot_reload(&rpath, config, &event_tx)?
    } else {
        prepare_socket_path(&socket_path).await?;
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("failed to bind Unix socket at {}", socket_path.display()))?;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        info!("paneo daemon listening on {}", socket_path.display());
        (
            Arc::new(listener),
            PaneoState::new(config),
            HashMap::new(),
            None,
        )
    };

    // Open the interactive setup wizard on first launch (when no config.toml exists yet).
    let mut first_launch_wizard_pending =
        !is_restore && (state.config.source_path.is_none() || force_wizard);

    // Watch config directory for live hot-reload.
    let mut watcher = spawn_config_watcher(event_tx.clone());
    let mut last_self_save: Option<Instant> = None;
    let mut pending_reload_banner: Option<String> = restored_banner;

    // Accept loop for both interactive MessagePack clients and JSON-RPC control connections.
    let accept_handle = spawn_accept_loop(Arc::clone(&listener), event_tx.clone());

    let mut client_senders: HashMap<ClientId, mpsc::Sender<ServerMessage>> = HashMap::new();
    let mut pending_adoptions: HashMap<u64, PendingAdoption> = HashMap::new();
    let mut next_adopt_id: u64 = 1;
    let mut render_interval = tokio::time::interval(Duration::from_millis(16));
    render_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut cwd_sync_interval = tokio::time::interval(Duration::from_millis(300));
    cwd_sync_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Watch the installed paneo binary for updates so upgrades hot-reload automatically.
    let watched_exe = resolve_reload_binary(None).ok();
    let startup_stamp = watched_exe.as_deref().and_then(stat_executable_elf);
    let mut seen_new_stamp: Option<BinaryStamp> = None;
    let mut notified_stamp: Option<BinaryStamp> = None;
    let mut binary_check_interval = tokio::time::interval(Duration::from_secs(1));
    binary_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut update_rt = UpdateRuntime {
        check_in_flight: false,
        install_in_flight: false,
        skipped_tag: updater::load_skipped_version(),
    };
    let auto_check_allowed = !cfg!(test) && std::env::var_os("PANEO_NO_UPDATE_CHECK").is_none();
    let mut initial_update_check_done = is_restore || !auto_check_allowed;
    let initial_update_sleep = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(initial_update_sleep);
    let mut update_check_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(6 * 3600),
        Duration::from_secs(6 * 3600),
    );
    update_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut pending_reload: Option<(PathBuf, bool)> = None;
    let mut recorder: Option<ActiveRecorder> = None;
    let mut sigterm = signal(SignalKind::terminate()).ok();

    loop {
        tokio::select! {
            maybe_ev = event_rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                let mut control = LoopControl::Continue;
                match ev {
                    ServerEvent::ClientAttach {
                        session,
                        create_if_missing,
                        size,
                        cwd,
                        out_tx,
                        reply,
                    } => {
                        match state.attach_client(session, create_if_missing, size, cwd) {
                            Ok((cid, sid, sname, effects)) => {
                                client_senders.insert(cid, out_tx.clone());
                                let _ = out_tx.try_send(ServerMessage::Attached {
                                    client_id: cid,
                                    session_id: sid,
                                    session_name: sname,
                                });
                                if let Some(banner) = pending_reload_banner.take() {
                                    state.set_client_toast(cid, banner);
                                }
                                let mut wizard_opened = false;
                                if first_launch_wizard_pending {
                                    first_launch_wizard_pending = false;
                                    let config_missing = state.config.source_path.is_none()
                                        && Config::default_path().is_none_or(|p| !p.exists());
                                    if force_wizard || config_missing {
                                        state.open_config_wizard(cid);
                                        wizard_opened = true;
                                    }
                                }
                                if !wizard_opened && state.config.general.check_for_updates {
                                    state.maybe_show_pending_update(cid);
                                }
                                if let Some(rec) = recorder.as_mut()
                                    && rec.session_id == sid
                                {
                                    rec.record_client_attach(cid, size);
                                }
                                control = apply_effects(
                                    effects,
                                    &mut state,
                                    &mut ptys,
                                    &mut client_senders,
                                    &socket_path,
                                    &event_tx,
                                    &mut watcher,
                                    &mut last_self_save,
                                    &mut update_rt,
                                    &mut recorder,
                                );
                                let _ = reply.send(Ok(cid));
                                flush_renders(&mut state, &client_senders, &mut recorder);
                            }
                            Err(msg) => {
                                let _ = out_tx.try_send(ServerMessage::Error { message: msg.clone() });
                                let _ = reply.send(Err(msg));
                            }
                        }
                    }
                    ServerEvent::ClientMsg { client_id, msg } => {
                        if let Some(rec) = recorder.as_mut()
                            && state.client_session_id(client_id) == Some(rec.session_id)
                        {
                            match &msg {
                                ClientMessage::Resize(sz) => rec.record_client_resize(client_id, *sz),
                                ClientMessage::Key(k) => rec.record_key(client_id, k.clone()),
                                ClientMessage::Mouse(m) => rec.record_mouse(client_id, *m),
                                ClientMessage::Paste(text) => rec.record_paste(client_id, text),
                                ClientMessage::FocusChanged(f) => {
                                    rec.record_client_focus(client_id, *f)
                                }
                                ClientMessage::Action(a) => rec.record_action(client_id, a.clone()),
                                ClientMessage::Detach => {
                                    rec.record_action(client_id, Action::Detach)
                                }
                                ClientMessage::Attach { .. } | ClientMessage::Ping => {}
                            }
                        }
                        let mut effects = Vec::new();
                        let refresh_cwd_before = match &msg {
                            ClientMessage::Key(k) => k.modifiers.alt || k.modifiers.ctrl,
                            ClientMessage::Action(_) | ClientMessage::FocusChanged(true) => true,
                            _ => false,
                        };
                        if refresh_cwd_before {
                            effects.extend(sync_live_pane_cwds(&mut state, &ptys));
                        }
                        let coalesce_render = matches!(
                            &msg,
                            ClientMessage::Mouse(m)
                                if matches!(m.kind, paneo_protocol::MouseEventKind::Moved)
                        );
                        let msg_effects = match msg {
                            ClientMessage::Resize(size) => state.resize_client(client_id, size),
                            ClientMessage::Key(key) => state.handle_key(client_id, key),
                            ClientMessage::Mouse(m) => {
                                let mut me = state.handle_mouse(client_id, m);
                                me.extend(state.sync_client_cwds());
                                me
                            }
                            ClientMessage::Paste(text) => state.handle_paste(client_id, text),
                            ClientMessage::FocusChanged(focused) => {
                                state.handle_focus_changed(client_id, focused)
                            }
                            ClientMessage::Action(act) => state.execute_action(client_id, act),
                            ClientMessage::Detach => state.execute_action(client_id, Action::Detach),
                            ClientMessage::Ping => {
                                if let Some(tx) = client_senders.get(&client_id) {
                                    let _ = tx.try_send(ServerMessage::Pong);
                                }
                                Vec::new()
                            }
                            ClientMessage::Attach { .. } => Vec::new(),
                        };
                        effects.extend(msg_effects);
                        control = apply_effects(
                            effects,
                            &mut state,
                            &mut ptys,
                            &mut client_senders,
                            &socket_path,
                            &event_tx,
                            &mut watcher,
                            &mut last_self_save,
                            &mut update_rt,
                            &mut recorder,
                        );
                        if !coalesce_render && state.take_dirty() {
                            flush_renders(&mut state, &client_senders, &mut recorder);
                        }
                    }
                    ServerEvent::ClientDisconnected { client_id } => {
                        if let Some(rec) = recorder.as_mut()
                            && state.client_session_id(client_id) == Some(rec.session_id)
                        {
                            rec.record_client_disconnect(client_id);
                        }
                        state.disconnect_client(client_id);
                        client_senders.remove(&client_id);
                    }
                    ServerEvent::PtyOutput { pane_id, bytes } => {
                        if let Some(rec) = recorder.as_mut()
                            && state.session_id_for_pane(pane_id) == Some(rec.session_id)
                        {
                            rec.record_pty_output(pane_id, &bytes);
                        }
                        let effects = state.feed_pty_output(pane_id, &bytes);
                        control = apply_effects(
                            effects,
                            &mut state,
                            &mut ptys,
                            &mut client_senders,
                            &socket_path,
                            &event_tx,
                            &mut watcher,
                            &mut last_self_save,
                            &mut update_rt,
                            &mut recorder,
                        );
                    }
                    ServerEvent::PtyExited { pane_id } => {
                        if let Some(rec) = recorder.as_mut()
                            && state.session_id_for_pane(pane_id) == Some(rec.session_id)
                        {
                            rec.record_pty_exited(pane_id);
                        }
                        ptys.remove(&pane_id);
                        let effects = state.handle_pane_exited(pane_id);
                        control = apply_effects(
                            effects,
                            &mut state,
                            &mut ptys,
                            &mut client_senders,
                            &socket_path,
                            &event_tx,
                            &mut watcher,
                            &mut last_self_save,
                            &mut update_rt,
                            &mut recorder,
                        );
                        flush_renders(&mut state, &client_senders, &mut recorder);
                    }
                    ServerEvent::JsonRpc { req, reply } => {
                        let (resp, effects) = handle_json_rpc(
                            &mut state,
                            &mut ptys,
                            &mut pending_adoptions,
                            &mut next_adopt_id,
                            &event_tx,
                            &mut recorder,
                            req,
                        );
                        // Send JSON-RPC reply before any potential hot-reload execv so the CLI receives it.
                        let _ = reply.send(resp);
                        control = apply_effects(
                            effects,
                            &mut state,
                            &mut ptys,
                            &mut client_senders,
                            &socket_path,
                            &event_tx,
                            &mut watcher,
                            &mut last_self_save,
                            &mut update_rt,
                            &mut recorder,
                        );
                        if state.take_dirty() {
                            flush_renders(&mut state, &client_senders, &mut recorder);
                        }
                    }
                    ServerEvent::ConfigChanged => {
                        if last_self_save
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(400))
                        {
                            continue;
                        }
                        match Config::load_default() {
                            Ok(new_cfg) => {
                                let eff = state.update_config(new_cfg);
                                control = apply_effects(
                                    eff,
                                    &mut state,
                                    &mut ptys,
                                    &mut client_senders,
                                    &socket_path,
                                    &event_tx,
                                    &mut watcher,
                                    &mut last_self_save,
                                    &mut update_rt,
                                    &mut recorder,
                                );
                                state.broadcast_toast("Config reloaded");
                                flush_renders(&mut state, &client_senders, &mut recorder);
                            }
                            Err(e) => {
                                warn!("config reload failed: {e}");
                                state.broadcast_toast(&format!("Config error: {e}"));
                                flush_renders(&mut state, &client_senders, &mut recorder);
                            }
                        }
                    }
                    ServerEvent::UpdateCheckResult {
                        manual,
                        client_id,
                        result,
                    } => {
                        update_rt.check_in_flight = false;
                        match result {
                            Ok(Some(info)) => {
                                let skipped = !manual
                                    && update_rt.skipped_tag.as_deref() == Some(info.tag.as_str());
                                let disabled = !manual && !state.config.general.check_for_updates;
                                if !skipped && !disabled {
                                    info!(
                                        "GitHub release update available: v{} -> v{}",
                                        info.current_version, info.latest_version
                                    );
                                    state.notify_update_available(info, manual, client_id);
                                    flush_renders(&mut state, &client_senders, &mut recorder);
                                }
                            }
                            Ok(None) => {
                                if manual {
                                    state.notify_up_to_date(client_id, env!("CARGO_PKG_VERSION"));
                                    flush_renders(&mut state, &client_senders, &mut recorder);
                                }
                            }
                            Err(err) => {
                                if manual {
                                    let msg = format!("Update check failed: {err}");
                                    if let Some(cid) = client_id {
                                        state.set_client_toast(cid, msg);
                                    } else {
                                        state.broadcast_toast(&msg);
                                    }
                                    flush_renders(&mut state, &client_senders, &mut recorder);
                                } else {
                                    debug!("background GitHub update check failed: {err}");
                                }
                            }
                        }
                    }
                    ServerEvent::UpdateInstallResult { version, result } => {
                        update_rt.install_in_flight = false;
                        match result {
                            Ok(bin_path) => {
                                match resolve_reload_binary(Some(
                                    bin_path.to_string_lossy().into_owned(),
                                )) {
                                    Ok(resolved) => {
                                        info!(
                                            "installed paneo v{version} to {}, hot-reloading daemon in place",
                                            resolved.display()
                                        );
                                        pending_reload = Some((resolved, true));
                                        break;
                                    }
                                    Err(err) => {
                                        warn!("installed binary failed reload validation: {err}");
                                        state.notify_update_error(err.to_string());
                                        flush_renders(&mut state, &client_senders, &mut recorder);
                                    }
                                }
                            }
                            Err(err) => {
                                warn!("failed to install paneo v{version}: {err}");
                                state.notify_update_error(err);
                                flush_renders(&mut state, &client_senders, &mut recorder);
                            }
                        }
                    }
                }

                // Auto-save an active recording if its session has exited or been killed.
                if let Some(rec_sid) = recorder.as_ref().map(|r| r.session_id)
                    && !state.sessions.contains_key(&rec_sid)
                    && let Some(active) = recorder.take()
                {
                    state.set_recording_session(None);
                    if let Err(e) = active.finish(
                        &state,
                        &ptys,
                        Some("auto-saved when recorded session ended".to_string()),
                    ) {
                        warn!("failed to save recording for ended session {rec_sid}: {e}");
                    }
                }

                match control {
                    LoopControl::Continue => {}
                    LoopControl::Shutdown => break,
                    LoopControl::HotReload { binary_path } => {
                        match resolve_reload_binary(binary_path) {
                            Ok(resolved) => {
                                pending_reload = Some((resolved, false));
                                break;
                            }
                            Err(e) => {
                                warn!("hot-reload aborted: {e}");
                                state.broadcast_toast(&format!("Hot-reload failed: {e}"));
                                flush_renders(&mut state, &client_senders, &mut recorder);
                            }
                        }
                    }
                }
            }
            _ = render_interval.tick() => {
                // Reap stale pending adoptions (e.g. if `paneo grab` was cancelled mid-sudo).
                pending_adoptions.retain(|_, p| p.created_at.elapsed() <= Duration::from_secs(120));
                if state.take_dirty() {
                    flush_renders(&mut state, &client_senders, &mut recorder);
                }
            }
            _ = cwd_sync_interval.tick() => {
                let cwd_eff = sync_live_pane_cwds(&mut state, &ptys);
                if !cwd_eff.is_empty() {
                    let _ = apply_effects(
                        cwd_eff,
                        &mut state,
                        &mut ptys,
                        &mut client_senders,
                        &socket_path,
                        &event_tx,
                        &mut watcher,
                        &mut last_self_save,
                        &mut update_rt,
                        &mut recorder,
                    );
                }
            }
            _ = binary_check_interval.tick() => {
                if !update_rt.install_in_flight
                    && let (Some(exe_path), Some(initial)) = (watched_exe.as_deref(), startup_stamp)
                    && let Some(current) = stat_executable_elf(exe_path)
                {
                    if current != initial {
                        if seen_new_stamp == Some(current) {
                            // Binary has remained stable across consecutive checks (write complete).
                            if state.config.general.auto_reload_binary {
                                info!(
                                    "detected updated paneo binary at {}, hot-reloading automatically",
                                    exe_path.display()
                                );
                                pending_reload = Some((exe_path.to_path_buf(), true));
                                break;
                            } else if notified_stamp != Some(current) {
                                notified_stamp = Some(current);
                                let leader = state.config.keys.leader_label.clone();
                                state.broadcast_toast(&format!(
                                    "Update ready · {leader} → Hot-reload server"
                                ));
                                flush_renders(&mut state, &client_senders, &mut recorder);
                            }
                        } else {
                            seen_new_stamp = Some(current);
                        }
                    } else {
                        seen_new_stamp = None;
                    }
                }
            }
            () = &mut initial_update_sleep, if !initial_update_check_done => {
                initial_update_check_done = true;
                if state.config.general.check_for_updates
                    && !update_rt.check_in_flight
                    && !update_rt.install_in_flight
                {
                    update_rt.check_in_flight = true;
                    spawn_update_check(event_tx.clone(), false, None);
                }
            }
            _ = update_check_interval.tick(), if auto_check_allowed => {
                if state.config.general.check_for_updates
                    && !update_rt.check_in_flight
                    && !update_rt.install_in_flight
                {
                    update_rt.check_in_flight = true;
                    spawn_update_check(event_tx.clone(), false, None);
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("paneo daemon received SIGINT, shutting down");
                break;
            }
            _ = async {
                match &mut sigterm {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                info!("paneo daemon received SIGTERM, shutting down");
                break;
            }
        }
    }

    if let Some(active) = recorder.take() {
        let reason = if pending_reload.is_some() {
            "auto-saved before server hot-reload"
        } else {
            "auto-saved before server shutdown"
        };
        if let Err(e) = active.finish(&state, &ptys, Some(reason.to_string())) {
            warn!("failed to save active session recording on exit: {e}");
        }
        state.set_recording_session(None);
    }

    if let Some((target_bin, auto_triggered)) = pending_reload {
        let target_bin_str = target_bin.to_string_lossy().into_owned();
        if !client_senders.is_empty() {
            let mut flush_tasks = tokio::task::JoinSet::new();
            for (cid, tx) in client_senders.drain() {
                let session_name = state
                    .client_session_name(cid)
                    .unwrap_or_else(|| "main".to_string());
                let msg = ServerMessage::ServerReloading {
                    binary_path: target_bin_str.clone(),
                    session_name,
                };
                flush_tasks.spawn(async move {
                    if tx.send(msg).await.is_ok() {
                        tx.closed().await;
                    }
                });
            }
            let _ = tokio::time::timeout(Duration::from_millis(200), async {
                while flush_tasks.join_next().await.is_some() {}
            })
            .await;
        }
        // Give outgoing JSON-RPC replies time to flush before execv.
        tokio::time::sleep(Duration::from_millis(60)).await;
        accept_handle.abort();

        return perform_hot_reload_exec(
            &listener,
            &socket_path,
            &target_bin,
            &state,
            &ptys,
            auto_triggered,
        );
    }

    // Graceful shutdown: stop accepting and unlink socket immediately, flush Detached frames
    // concurrently across all clients (waiting for writer_task completion within a bounded budget),
    // then tear down PTYs.
    accept_handle.abort();
    let _ = std::fs::remove_file(&socket_path);
    if !client_senders.is_empty() {
        let mut flush_tasks = tokio::task::JoinSet::new();
        for (_, tx) in client_senders.drain() {
            flush_tasks.spawn(async move {
                if tx
                    .send(ServerMessage::Detached {
                        reason: "server stopped".to_string(),
                    })
                    .await
                    .is_ok()
                {
                    tx.closed().await;
                }
            });
        }
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            while flush_tasks.join_next().await.is_some() {}
        })
        .await;
    }
    for (_, pty) in ptys.drain() {
        pty.kill();
    }
    info!("paneo daemon exited cleanly");
    Ok(())
}

fn spawn_accept_loop(
    listener: Arc<UnixListener>,
    event_tx: mpsc::Sender<ServerEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let tx = event_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_connection(stream, tx).await {
                            debug!("connection ended: {e}");
                        }
                    });
                }
                Err(e) => {
                    warn!("accept error: {e}");
                    break;
                }
            }
        }
    })
}

fn resolve_reload_binary(requested: Option<String>) -> Result<PathBuf> {
    let raw = if let Some(p) = requested.filter(|s| !s.trim().is_empty()) {
        PathBuf::from(p)
    } else {
        let exe = std::env::current_exe().context("failed to resolve current paneo executable")?;
        // On Linux, replacing a running executable appends " (deleted)" to /proc/self/exe.
        let s = exe.to_string_lossy();
        if let Some(stripped) = s.strip_suffix(" (deleted)") {
            PathBuf::from(stripped)
        } else {
            exe
        }
    };
    let path = if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .context("failed to resolve current directory for relative reload binary")?
            .join(raw)
    };
    if !path.is_file() {
        bail!("reload binary does not exist: {}", path.display());
    }
    if !is_executable_by_access(&path) {
        bail!("reload binary is not executable: {}", path.display());
    }
    if stat_executable_elf(&path).is_none() {
        bail!(
            "reload binary is not a valid Linux ELF executable: {}",
            path.display()
        );
    }
    Ok(path)
}

fn perform_hot_reload_exec(
    listener: &Arc<UnixListener>,
    socket_path: &Path,
    target_bin: &Path,
    state: &PaneoState,
    ptys: &HashMap<PaneId, PtyHandle>,
    auto_triggered: bool,
) -> Result<()> {
    // Clear FD_CLOEXEC on listening socket and every live PTY master fd.
    let listener_fd = listener.as_raw_fd();
    set_cloexec(listener_fd, false).context("failed to clear FD_CLOEXEC on UnixListener")?;

    let mut inherited_ptys = Vec::with_capacity(ptys.len());
    for (&pane_id, handle) in ptys {
        if let Some((master_fd, pid)) = handle.prepare_for_exec() {
            inherited_ptys.push(InheritedPty {
                pane_id,
                master_fd,
                pid,
            });
        }
    }

    let restore_fds = || {
        let _ = set_cloexec(listener_fd, true);
        for handle in ptys.values() {
            handle.restore_cloexec();
        }
    };

    let payload = HotReloadPayload {
        listener_fd,
        ptys: inherited_ptys,
        state: state.export_snapshot(),
        auto_triggered,
    };

    let state_file = socket_path.with_file_name(format!("hot-reload-{}.json", std::process::id()));
    let write_res: Result<()> = (|| {
        let json =
            serde_json::to_vec(&payload).context("failed to serialize hot-reload snapshot")?;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&state_file)
            .with_context(|| format!("failed to create {}", state_file.display()))?;
        f.write_all(&json)
            .with_context(|| format!("failed to write {}", state_file.display()))?;
        drop(f);
        let _ = std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o600));
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&state_file);
        restore_fds();
        return Err(e);
    }

    info!(
        "hot-reloading paneo daemon via {} ({} live PTYs preserved)",
        target_bin.display(),
        ptys.len()
    );

    let err = std::process::Command::new(target_bin)
        .arg("--socket")
        .arg(socket_path)
        .arg("daemon")
        .arg("--restore")
        .arg(&state_file)
        .exec();

    // Only reached if execv failed: clean up temp file and restore FD_CLOEXEC / O_NONBLOCK.
    let _ = std::fs::remove_file(&state_file);
    restore_fds();
    Err(anyhow::Error::new(err).context(format!("execv({}) failed", target_bin.display())))
}

#[allow(clippy::type_complexity)]
fn restore_from_hot_reload(
    restore_path: &Path,
    config: Config,
    event_tx: &mpsc::Sender<ServerEvent>,
) -> Result<(
    Arc<UnixListener>,
    PaneoState,
    HashMap<PaneId, PtyHandle>,
    Option<String>,
)> {
    let raw = std::fs::read(restore_path)
        .with_context(|| format!("failed to read hot-reload snapshot {}", restore_path.display()))?;
    let _ = std::fs::remove_file(restore_path);

    let payload: HotReloadPayload =
        serde_json::from_slice(&raw).context("failed to parse hot-reload snapshot")?;

    // Re-enable FD_CLOEXEC on inherited listening socket and adopt into Tokio.
    set_cloexec(payload.listener_fd, true)
        .context("failed to restore FD_CLOEXEC on inherited listener")?;
    let std_listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(payload.listener_fd) };
    std_listener
        .set_nonblocking(true)
        .context("failed to set nonblocking on inherited listener")?;
    let listener =
        UnixListener::from_std(std_listener).context("failed to adopt UnixListener into tokio")?;

    let mut state = PaneoState::from_snapshot(config, payload.state);
    let mut ptys = HashMap::new();
    for entry in payload.ptys {
        let size = state
            .panes
            .get(&entry.pane_id)
            .map(|p| p.backend.size())
            .unwrap_or(Size { cols: 80, rows: 24 });
        match PtyHandle::adopt(
            entry.pane_id,
            entry.master_fd,
            entry.pid,
            size,
            event_tx.clone(),
        ) {
            Ok(handle) => {
                if let Some(dir) = handle.current_cwd() {
                    let _ = state.set_pane_cwd(entry.pane_id, dir);
                }
                ptys.insert(entry.pane_id, handle);
            }
            Err(e) => {
                warn!("failed to adopt inherited PTY {}: {e}", entry.pane_id);
            }
        }
    }

    info!(
        "paneo daemon hot-reloaded ({} sessions, {} live PTYs restored)",
        state.sessions.len(),
        ptys.len()
    );
    let banner = if payload.auto_triggered {
        format!(
            "paneo auto-updated (v{} · sessions preserved)",
            env!("CARGO_PKG_VERSION")
        )
    } else {
        format!("paneo hot-reloaded (v{})", env!("CARGO_PKG_VERSION"))
    };
    Ok((Arc::new(listener), state, ptys, Some(banner)))
}

#[allow(clippy::too_many_arguments)]
fn apply_effects(
    effects: Vec<CoreEffect>,
    state: &mut PaneoState,
    ptys: &mut HashMap<PaneId, PtyHandle>,
    client_senders: &mut HashMap<ClientId, mpsc::Sender<ServerMessage>>,
    socket_path: &Path,
    event_tx: &mpsc::Sender<ServerEvent>,
    watcher: &mut Option<RecommendedWatcher>,
    last_self_save: &mut Option<Instant>,
    update_rt: &mut UpdateRuntime,
    recorder: &mut Option<ActiveRecorder>,
) -> LoopControl {
    let mut control = LoopControl::Continue;
    for eff in effects {
        match eff {
            CoreEffect::SpawnPane { pane_id, size, cwd } => {
                let shell = state.config.resolve_shell();
                match PtyHandle::spawn(
                    pane_id,
                    size,
                    &shell,
                    cwd.as_deref(),
                    socket_path,
                    event_tx.clone(),
                ) {
                    Ok(handle) => {
                        ptys.insert(pane_id, handle);
                    }
                    Err(e) => {
                        warn!("failed to spawn PTY for pane {pane_id}: {e}");
                        let _ = state.feed_pty_output(
                            pane_id,
                            format!("\r\n[paneo] failed to spawn shell '{shell}': {e}\r\n")
                                .as_bytes(),
                        );
                    }
                }
            }
            CoreEffect::KillPane { pane_id } => {
                if let Some(handle) = ptys.remove(&pane_id) {
                    tokio::task::spawn_blocking(move || handle.kill());
                }
            }
            CoreEffect::ResizePty { pane_id, size } => {
                if let Some(handle) = ptys.get(&pane_id) {
                    handle.resize(size);
                    if let Some(rec) = recorder.as_mut()
                        && state.session_id_for_pane(pane_id) == Some(rec.session_id)
                    {
                        rec.record_pty_resize(pane_id, size, handle.winsize());
                    }
                }
            }
            CoreEffect::WritePty { pane_id, bytes } => {
                if let Some(rec) = recorder.as_mut()
                    && state.session_id_for_pane(pane_id) == Some(rec.session_id)
                {
                    rec.record_pty_write(pane_id, &bytes);
                }
                if let Some(handle) = ptys.get_mut(&pane_id) {
                    handle.write_all(&bytes);
                }
            }
            CoreEffect::Passthrough { client_id, event } => {
                if let Some(tx) = client_senders.get(&client_id) {
                    let _ = tx.try_send(ServerMessage::Passthrough(event));
                }
            }
            CoreEffect::DetachClient { client_id, reason } => {
                if let Some(tx) = client_senders.remove(&client_id) {
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(250),
                            tx.send(ServerMessage::Detached { reason }),
                        )
                        .await;
                    });
                }
            }
            CoreEffect::ReloadConfig => match Config::load_default() {
                Ok(new_cfg) => {
                    let resize_eff = state.update_config(new_cfg);
                    for re in resize_eff {
                        if let CoreEffect::ResizePty { pane_id, size } = re
                            && let Some(handle) = ptys.get(&pane_id)
                        {
                            handle.resize(size);
                            if let Some(rec) = recorder.as_mut()
                                && state.session_id_for_pane(pane_id) == Some(rec.session_id)
                            {
                                rec.record_pty_resize(pane_id, size, handle.winsize());
                            }
                        }
                    }
                    state.broadcast_toast("Config reloaded");
                }
                Err(e) => {
                    state.broadcast_toast(&format!("Config error: {e}"));
                }
            },
            CoreEffect::SaveConfig(file) => {
                *last_self_save = Some(Instant::now());
                match Config::save_file(&file, state.config.source_path.as_deref()) {
                    Ok(saved_path) => {
                        state.config.source_path = Some(saved_path);
                        if watcher.is_none() {
                            *watcher = spawn_config_watcher(event_tx.clone());
                        }
                    }
                    Err(e) => {
                        warn!("failed to save config: {e}");
                        state.broadcast_toast(&format!("Save failed: {e}"));
                    }
                }
            }
            CoreEffect::ReloadServer { binary_path } => {
                control = LoopControl::HotReload { binary_path };
            }
            CoreEffect::CheckForUpdates { client_id, manual } => {
                if !update_rt.check_in_flight && !update_rt.install_in_flight {
                    update_rt.check_in_flight = true;
                    spawn_update_check(event_tx.clone(), manual, client_id);
                }
            }
            CoreEffect::InstallUpdate { info } => {
                if !update_rt.install_in_flight {
                    match resolve_reload_binary(None) {
                        Ok(target_exe) => {
                            update_rt.install_in_flight = true;
                            spawn_update_install(event_tx.clone(), *info, target_exe);
                        }
                        Err(e) => {
                            state.notify_update_error(e.to_string());
                        }
                    }
                }
            }
            CoreEffect::SkipUpdateVersion { tag } => {
                update_rt.skipped_tag = Some(tag.clone());
                if let Err(e) = updater::save_skipped_version(&tag) {
                    warn!("failed to save skipped update version '{tag}': {e}");
                }
            }
            CoreEffect::SetPaneCwd {
                client_id,
                pane_id,
                path,
            } => {
                let base_dir = state.panes.get(&pane_id).and_then(|p| p.cwd.clone());
                match resolve_directory_path(&path, base_dir.as_deref()) {
                    Ok(resolved) => {
                        let proc_cwd = ptys.get(&pane_id).and_then(|p| p.current_cwd());
                        let follow_up =
                            state.set_pane_cwd_manual(Some(client_id), pane_id, resolved, proc_cwd);
                        for fe in follow_up {
                            if let CoreEffect::Passthrough { client_id, event } = fe
                                && let Some(tx) = client_senders.get(&client_id)
                            {
                                let _ = tx.try_send(ServerMessage::Passthrough(event));
                            }
                        }
                    }
                    Err(msg) => {
                        state.set_cwd_prompt_error(client_id, msg);
                    }
                }
            }
            CoreEffect::QueryCwdSuggestions {
                client_id,
                pane_id,
                input,
            } => {
                let base_dir = state.panes.get(&pane_id).and_then(|p| p.cwd.clone());
                let session_cwds = state.known_session_cwds();
                let suggestions =
                    compute_cwd_suggestions(&input, base_dir.as_deref(), &session_cwds);
                state.set_cwd_suggestions(client_id, &input, suggestions);
            }
            CoreEffect::ToggleRecord {
                client_id,
                session_id,
            } => {
                if let Some(active) = recorder.take() {
                    let rec_sid = active.session_id;
                    state.set_recording_session(None);
                    match active.finish(state, ptys, None) {
                        Ok(saved) => {
                            let home = dirs::home_dir();
                            let short = shorten_home_for_display(&saved.path, home.as_deref());
                            let msg = format!("Saved bug report: {short}");
                            if let Some(cid) = client_id {
                                state.set_client_toast(cid, msg);
                            } else {
                                state.toast_session(rec_sid, &msg);
                            }
                        }
                        Err(e) => {
                            let msg = format!("Failed to save recording: {e}");
                            if let Some(cid) = client_id {
                                state.set_client_toast(cid, msg);
                            } else {
                                state.toast_session(rec_sid, &msg);
                            }
                        }
                    }
                } else {
                    match ActiveRecorder::start(state, ptys, session_id, None, None, true) {
                        Ok(rec) => {
                            state.set_recording_session(Some(rec.session_id));
                            *recorder = Some(rec);
                            let leader = state.config.keys.leader_label.clone();
                            let msg = format!(
                                "Recording started · {leader} → Record session to stop"
                            );
                            if let Some(cid) = client_id {
                                state.set_client_toast(cid, msg);
                            } else {
                                state.toast_session(session_id, &msg);
                            }
                        }
                        Err(e) => {
                            let msg = format!("Recording failed: {e}");
                            if let Some(cid) = client_id {
                                state.set_client_toast(cid, msg);
                            } else {
                                state.toast_session(session_id, &msg);
                            }
                        }
                    }
                }
            }
            CoreEffect::ShutdownServer => {
                control = LoopControl::Shutdown;
            }
        }
    }
    control
}

fn spawn_update_check(
    event_tx: mpsc::Sender<ServerEvent>,
    manual: bool,
    client_id: Option<ClientId>,
) {
    tokio::spawn(async move {
        let result = updater::check_github_releases(env!("CARGO_PKG_VERSION"))
            .await
            .map_err(|e| e.to_string());
        let _ = event_tx
            .send(ServerEvent::UpdateCheckResult {
                manual,
                client_id,
                result,
            })
            .await;
    });
}

fn spawn_update_install(
    event_tx: mpsc::Sender<ServerEvent>,
    info: UpdateInfo,
    target_exe: PathBuf,
) {
    tokio::spawn(async move {
        let version = info.latest_version.clone();
        let result = updater::download_and_install_update(&info, &target_exe)
            .await
            .map_err(|e| e.to_string());
        let _ = event_tx
            .send(ServerEvent::UpdateInstallResult { version, result })
            .await;
    });
}

fn sync_live_pane_cwds(
    state: &mut PaneoState,
    ptys: &HashMap<PaneId, PtyHandle>,
) -> Vec<CoreEffect> {
    let mut effects = Vec::new();
    for pane_id in state.active_pane_ids() {
        if let Some(pty) = ptys.get(&pane_id)
            && let Some(dir) = pty.current_cwd()
        {
            effects.extend(state.set_pane_cwd(pane_id, dir));
        }
    }
    effects
}

fn resolve_directory_path(raw: &str, base_dir: Option<&str>) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Directory path cannot be empty".to_string());
    }

    let expanded = if trimmed == "~" {
        dirs::home_dir().ok_or_else(|| "Could not determine home directory".to_string())?
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        dirs::home_dir()
            .ok_or_else(|| "Could not determine home directory".to_string())?
            .join(rest)
    } else {
        PathBuf::from(trimmed)
    };

    let candidate = if expanded.is_absolute() {
        expanded
    } else if let Some(base) = base_dir
        .filter(|b| !b.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
    {
        base.join(expanded)
    } else {
        expanded
    };

    match std::fs::metadata(&candidate) {
        Ok(meta) if meta.is_dir() => {
            let resolved = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            Ok(resolved.to_string_lossy().into_owned())
        }
        Ok(_) => Err(format!("Not a directory: {trimmed}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("Directory not found: {trimmed}"))
        }
        Err(e) => Err(format!("Cannot access directory: {e}")),
    }
}

fn expand_dir_for_fs(dir_part: &str, base_dir: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    if dir_part == "~" {
        home.map(Path::to_path_buf)
    } else if let Some(rest) = dir_part.strip_prefix("~/") {
        home.map(|h| h.join(rest))
    } else if dir_part.starts_with('/') {
        Some(PathBuf::from(dir_part))
    } else if dir_part.is_empty() {
        base_dir
            .filter(|b| !b.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(Path::to_path_buf))
    } else {
        base_dir
            .filter(|b| !b.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(Path::to_path_buf))
            .map(|b| b.join(dir_part))
    }
}

fn shorten_home_for_display(path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home
        && let Ok(rel) = path.strip_prefix(h)
    {
        if rel.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rel.to_string_lossy());
    }
    path.to_string_lossy().into_owned()
}

fn format_dir_suggestion(dir_prefix: &str, name: &str) -> String {
    if dir_prefix.is_empty() {
        format!("{name}/")
    } else if dir_prefix.ends_with('/') {
        format!("{dir_prefix}{name}/")
    } else {
        format!("{dir_prefix}/{name}/")
    }
}

fn is_dir_entry(entry: &std::fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => true,
        Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
        _ => false,
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}

fn scan_subdirectories(dir: &Path, include_hidden: bool, max_scan: usize) -> Vec<(String, PathBuf)> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in read_dir.take(max_scan).flatten() {
        if !is_dir_entry(&entry) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        dirs.push((name, entry.path()));
    }
    dirs
}

fn compute_cwd_suggestions(
    raw_input: &str,
    base_dir: Option<&str>,
    session_cwds: &[(String, String)],
) -> Vec<CwdSuggestion> {
    const MAX_SCAN: usize = 512;
    const MAX_SUGGESTIONS: usize = 30;

    let home = dirs::home_dir();
    let input = raw_input;
    let mut scored: Vec<(u8, String, PathBuf, CwdSuggestion)> = Vec::new();

    if input.is_empty() {
        // Show active session CWDs first, then subdirectories of the current working directory.
        for (sess_name, sess_cwd) in session_cwds {
            let fs_path = PathBuf::from(sess_cwd);
            if !fs_path.is_dir() {
                continue;
            }
            let short = shorten_home_for_display(&fs_path, home.as_deref());
            let display = if short.ends_with('/') {
                short
            } else {
                format!("{short}/")
            };
            scored.push((
                1,
                display.to_ascii_lowercase(),
                fs_path,
                CwdSuggestion {
                    path: display,
                    kind: CwdSuggestionKind::Session,
                    detail: Some(sess_name.clone()),
                },
            ));
        }

        if let Some(root) = expand_dir_for_fs("", base_dir, home.as_deref()) {
            let root_prefix = shorten_home_for_display(&root, home.as_deref());
            for (name, child_path) in scan_subdirectories(&root, false, MAX_SCAN) {
                let display = format_dir_suggestion(&root_prefix, &name);
                scored.push((
                    2,
                    name.to_ascii_lowercase(),
                    child_path,
                    CwdSuggestion {
                        path: display,
                        kind: CwdSuggestionKind::Dir,
                        detail: None,
                    },
                ));
            }
        }
    } else if input == "~" {
        if let Some(h) = home.as_deref() {
            for (name, child_path) in scan_subdirectories(h, false, MAX_SCAN) {
                let display = format!("~/{name}/");
                scored.push((
                    0,
                    name.to_ascii_lowercase(),
                    child_path,
                    CwdSuggestion {
                        path: display,
                        kind: CwdSuggestionKind::Dir,
                        detail: None,
                    },
                ));
            }
        }
    } else if input.ends_with('/') {
        if let Some(fs_dir) = expand_dir_for_fs(input, base_dir, home.as_deref()) {
            for (name, child_path) in scan_subdirectories(&fs_dir, false, MAX_SCAN) {
                let display = format_dir_suggestion(input, &name);
                scored.push((
                    0,
                    name.to_ascii_lowercase(),
                    child_path,
                    CwdSuggestion {
                        path: display,
                        kind: CwdSuggestionKind::Dir,
                        detail: None,
                    },
                ));
            }
        }
    } else {
        let (dir_part, stem) = match input.rfind('/') {
            Some(idx) => (&input[..=idx], &input[idx + 1..]),
            None => ("", input),
        };
        let stem_lower = stem.to_ascii_lowercase();
        let include_hidden = stem.starts_with('.');

        let fs_exact = expand_dir_for_fs(input, base_dir, home.as_deref()).filter(|p| p.is_dir());
        let exact_children = fs_exact
            .as_deref()
            .map(|p| scan_subdirectories(p, false, MAX_SCAN))
            .unwrap_or_default();
        let exact_canon = fs_exact
            .as_deref()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));

        // 1. Sibling subdirectories in `dir_part` matching `stem`.
        if let Some(fs_parent) = expand_dir_for_fs(dir_part, base_dir, home.as_deref()) {
            for (name, child_path) in scan_subdirectories(&fs_parent, include_hidden, MAX_SCAN) {
                // If `input` is already an exact directory that has children, skip echoing the
                // exact same directory row so children and longer siblings take priority.
                if !exact_children.is_empty()
                    && exact_canon.as_deref()
                        == Some(
                            std::fs::canonicalize(&child_path)
                                .unwrap_or_else(|_| child_path.clone())
                                .as_path(),
                        )
                {
                    continue;
                }
                let name_lower = name.to_ascii_lowercase();
                let tier = if name.starts_with(stem) {
                    0
                } else if name_lower.starts_with(&stem_lower) {
                    1
                } else if name_lower.contains(&stem_lower) {
                    4
                } else if is_subsequence(&stem_lower, &name_lower) {
                    5
                } else {
                    continue;
                };
                let display = format_dir_suggestion(dir_part, &name);
                scored.push((
                    tier,
                    name_lower,
                    child_path,
                    CwdSuggestion {
                        path: display,
                        kind: CwdSuggestionKind::Dir,
                        detail: None,
                    },
                ));
            }
        }

        // 2. Children of `input` itself when `input` already names an existing directory.
        for (child_name, child_path) in exact_children {
            let display = format_dir_suggestion(input, &child_name);
            scored.push((
                3,
                child_name.to_ascii_lowercase(),
                child_path,
                CwdSuggestion {
                    path: display,
                    kind: CwdSuggestionKind::Dir,
                    detail: None,
                },
            ));
        }

        // 3. Matching CWDs from other live paneo sessions.
        let input_lower = input.to_ascii_lowercase();
        for (sess_name, sess_cwd) in session_cwds {
            let fs_path = PathBuf::from(sess_cwd);
            if !fs_path.is_dir() {
                continue;
            }
            if exact_canon.as_deref()
                == Some(
                    std::fs::canonicalize(&fs_path)
                        .unwrap_or_else(|_| fs_path.clone())
                        .as_path(),
                )
            {
                continue;
            }
            let short = shorten_home_for_display(&fs_path, home.as_deref());
            let display = if short.ends_with('/') {
                short
            } else {
                format!("{short}/")
            };
            let display_lower = display.to_ascii_lowercase();
            let folder_lower = fs_path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let sess_lower = sess_name.to_ascii_lowercase();

            let tier = if display.starts_with(input)
                || display_lower.starts_with(&input_lower)
                || (dir_part.is_empty()
                    && (folder_lower.starts_with(&stem_lower)
                        || sess_lower.starts_with(&stem_lower)))
            {
                2
            } else if display_lower.contains(&input_lower)
                || (dir_part.is_empty() && sess_lower.contains(&stem_lower))
            {
                6
            } else {
                continue;
            };

            scored.push((
                tier,
                display_lower,
                fs_path,
                CwdSuggestion {
                    path: display,
                    kind: CwdSuggestionKind::Session,
                    detail: Some(sess_name.clone()),
                },
            ));
        }
    }

    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut seen_display: HashSet<String> = HashSet::new();
    let mut results = Vec::new();
    for (_, _, fs_path, item) in scored {
        let canon = std::fs::canonicalize(&fs_path).unwrap_or(fs_path);
        if !seen_canon.insert(canon) || !seen_display.insert(item.path.clone()) {
            continue;
        }
        results.push(item);
        if results.len() >= MAX_SUGGESTIONS {
            break;
        }
    }
    results
}

fn flush_renders(
    state: &mut PaneoState,
    client_senders: &HashMap<ClientId, mpsc::Sender<ServerMessage>>,
    recorder: &mut Option<ActiveRecorder>,
) {
    let client_ids: Vec<ClientId> = client_senders.keys().copied().collect();
    for cid in client_ids {
        let Some(tx) = client_senders.get(&cid) else {
            continue;
        };
        if state.client_has_sync_update(cid) {
            // Defer painting while a visible pane is mid-DEC 2026 synchronized update so TUIs
            // like agy/Neovim never tear across partial PTY chunks.
            state.mark_dirty();
            continue;
        }
        if tx.capacity() == 0 {
            // Client outbound queue is full: keep `prev_cells` intact so we never drop a delta
            // frame and leave stale or duplicated rows on screen, and retry on the next tick.
            state.mark_dirty();
            continue;
        }
        if let Some(frame) = state.render_client_if_changed(cid) {
            if let Some(rec) = recorder.as_mut()
                && state.client_session_id(cid) == Some(rec.session_id)
            {
                rec.record_render(cid, &frame);
            }
            if let Err(mpsc::error::TrySendError::Full(_)) =
                tx.try_send(ServerMessage::Render(frame))
            {
                state.invalidate_client_frame(cid);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_json_rpc(
    state: &mut PaneoState,
    ptys: &mut HashMap<PaneId, PtyHandle>,
    pending_adoptions: &mut HashMap<u64, PendingAdoption>,
    next_adopt_id: &mut u64,
    event_tx: &mpsc::Sender<ServerEvent>,
    recorder: &mut Option<ActiveRecorder>,
    req: JsonRpcRequest,
) -> (JsonRpcResponse, Vec<CoreEffect>) {
    let id = req.id.clone();
    match req.method.as_str() {
        "server.ping" => (
            JsonRpcResponse::ok(
                id,
                serde_json::json!({
                    "ok": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "pid": std::process::id(),
                }),
            ),
            Vec::new(),
        ),
        "server.reload" => {
            let binary_path = req
                .params
                .get("binary_path")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            match resolve_reload_binary(binary_path.clone()) {
                Ok(resolved) => (
                    JsonRpcResponse::ok(
                        id,
                        serde_json::json!({
                            "reloading": true,
                            "binary": resolved.to_string_lossy(),
                        }),
                    ),
                    vec![CoreEffect::ReloadServer {
                        binary_path: Some(resolved.to_string_lossy().into_owned()),
                    }],
                ),
                Err(e) => (JsonRpcResponse::err(id, -32002, e.to_string()), Vec::new()),
            }
        }
        "server.shutdown" => (
            JsonRpcResponse::ok(id, serde_json::json!({ "shutdown": true })),
            vec![CoreEffect::ShutdownServer],
        ),
        "session.list" => {
            let list = state.list_sessions();
            (
                JsonRpcResponse::ok(id, serde_json::to_value(list).unwrap_or_default()),
                Vec::new(),
            )
        }
        "session.new" => {
            let mut cwd_effects = sync_live_pane_cwds(state, ptys);
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let requested_cwd = req
                .params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let cwd = state.resolve_new_session_cwd(requested_cwd);
            let cols = req
                .params
                .get("cols")
                .and_then(|v| v.as_u64())
                .unwrap_or(120)
                .clamp(2, 1000) as u16;
            let rows = req
                .params
                .get("rows")
                .and_then(|v| v.as_u64())
                .unwrap_or(40)
                .clamp(1, 500) as u16;
            if let Some(ref n) = name
                && state.find_session_by_name(n).is_some()
            {
                return (
                    JsonRpcResponse::err(id, -32001, format!("session '{n}' already exists")),
                    cwd_effects,
                );
            }
            let (sid, mut effects) = state.create_session(name, Size { cols, rows }, cwd);
            cwd_effects.append(&mut effects);
            let created_name = state
                .sessions
                .get(&sid)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            (
                JsonRpcResponse::ok(id, serde_json::json!({ "id": sid, "name": created_name })),
                cwd_effects,
            )
        }
        "session.kill" => {
            let Some(name) = req.params.get("name").and_then(|v| v.as_str()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'name'"),
                    Vec::new(),
                );
            };
            match state.kill_session(name) {
                Ok(effects) => (
                    JsonRpcResponse::ok(id, serde_json::json!({ "killed": name })),
                    effects,
                ),
                Err(msg) => (JsonRpcResponse::err(id, -32004, msg), Vec::new()),
            }
        }
        "pane.split" => {
            let mut cwd_effects = sync_live_pane_cwds(state, ptys);
            let session = req.params.get("session").and_then(|v| v.as_str());
            let axis = req
                .params
                .get("axis")
                .and_then(|v| v.as_str())
                .unwrap_or("right");
            let action = match axis {
                "down" | "horizontal" => Action::SplitDown,
                _ => Action::SplitRight,
            };
            match state.execute_ctl_action(session, action) {
                Ok(mut eff) => {
                    cwd_effects.append(&mut eff);
                    (JsonRpcResponse::ok(id, serde_json::json!({ "ok": true })), cwd_effects)
                }
                Err(msg) => (JsonRpcResponse::err(id, -32000, msg), cwd_effects),
            }
        }
        "pane.send_keys" => {
            let session = req.params.get("session").and_then(|v| v.as_str());
            let Some(keys) = req.params.get("keys").and_then(|v| v.as_str()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'keys'"),
                    Vec::new(),
                );
            };
            match state.execute_ctl_action(session, Action::SendKeys(keys.to_string())) {
                Ok(eff) => (JsonRpcResponse::ok(id, serde_json::json!({ "ok": true })), eff),
                Err(msg) => (JsonRpcResponse::err(id, -32000, msg), Vec::new()),
            }
        }
        "pane.set_cwd" => {
            let session = req.params.get("session").and_then(|v| v.as_str());
            let pane_param = req.params.get("pane_id").and_then(|v| v.as_u64());
            let base_dir = req.params.get("base_dir").and_then(|v| v.as_str());
            let Some(path) = req.params.get("path").and_then(|v| v.as_str()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'path'"),
                    Vec::new(),
                );
            };
            let pane_id = match state.resolve_pane_for_ctl(session, pane_param) {
                Ok(pid) => pid,
                Err(msg) => return (JsonRpcResponse::err(id, -32000, msg), Vec::new()),
            };
            let fallback_base = state.panes.get(&pane_id).and_then(|p| p.cwd.clone());
            let effective_base = base_dir.or(fallback_base.as_deref());
            match resolve_directory_path(path, effective_base) {
                Ok(resolved) => {
                    let proc_cwd = ptys.get(&pane_id).and_then(|p| p.current_cwd());
                    let eff =
                        state.set_pane_cwd_manual(None, pane_id, resolved.clone(), proc_cwd);
                    (
                        JsonRpcResponse::ok(
                            id,
                            serde_json::json!({
                                "ok": true,
                                "pane_id": pane_id,
                                "cwd": resolved,
                            }),
                        ),
                        eff,
                    )
                }
                Err(msg) => (JsonRpcResponse::err(id, -32000, msg), Vec::new()),
            }
        }
        "pane.get_cwd" => {
            let mut cwd_effects = sync_live_pane_cwds(state, ptys);
            let session = req.params.get("session").and_then(|v| v.as_str());
            let pane_param = req.params.get("pane_id").and_then(|v| v.as_u64());
            let pane_id = match state.resolve_pane_for_ctl(session, pane_param) {
                Ok(pid) => pid,
                Err(msg) => return (JsonRpcResponse::err(id, -32000, msg), cwd_effects),
            };
            if let Some(pty) = ptys.get(&pane_id)
                && let Some(dir) = pty.current_cwd()
            {
                cwd_effects.extend(state.set_pane_cwd(pane_id, dir));
            }
            let (cwd, pinned) = state
                .panes
                .get(&pane_id)
                .map(|p| (p.cwd.clone(), p.cwd_pinned))
                .unwrap_or((None, false));
            (
                JsonRpcResponse::ok(
                    id,
                    serde_json::json!({
                        "pane_id": pane_id,
                        "cwd": cwd,
                        "pinned": pinned,
                    }),
                ),
                cwd_effects,
            )
        }
        "tab.new" => {
            let mut cwd_effects = sync_live_pane_cwds(state, ptys);
            let session = req.params.get("session").and_then(|v| v.as_str());
            match state.execute_ctl_action(session, Action::NewTab) {
                Ok(mut eff) => {
                    cwd_effects.append(&mut eff);
                    (JsonRpcResponse::ok(id, serde_json::json!({ "ok": true })), cwd_effects)
                }
                Err(msg) => (JsonRpcResponse::err(id, -32000, msg), cwd_effects),
            }
        }
        "tab.rename" => {
            let session = req.params.get("session").and_then(|v| v.as_str());
            let Some(name) = req.params.get("name").and_then(|v| v.as_str()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'name'"),
                    Vec::new(),
                );
            };
            match state.execute_ctl_action(session, Action::RenameTab(name.to_string())) {
                Ok(eff) => (JsonRpcResponse::ok(id, serde_json::json!({ "ok": true })), eff),
                Err(msg) => (JsonRpcResponse::err(id, -32000, msg), Vec::new()),
            }
        }
        "action.run" => {
            let session = req.params.get("session").and_then(|v| v.as_str());
            let Some(act_str) = req.params.get("action").and_then(|v| v.as_str()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'action'"),
                    Vec::new(),
                );
            };
            let action = match parse_action(act_str) {
                Ok(a) => a,
                Err(e) => return (JsonRpcResponse::err(id, -32602, e.to_string()), Vec::new()),
            };
            match state.execute_ctl_action(session, action) {
                Ok(eff) => (JsonRpcResponse::ok(id, serde_json::json!({ "ok": true })), eff),
                Err(msg) => (JsonRpcResponse::err(id, -32000, msg), Vec::new()),
            }
        }
        "pane.adopt_begin" => {
            let session_param = req
                .params
                .get("session")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let new_session = req
                .params
                .get("new_session")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let new_tab = req
                .params
                .get("new_tab")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let force_split = req
                .params
                .get("split")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let axis = match req.params.get("axis").and_then(|v| v.as_str()) {
                Some("down" | "horizontal") => SplitAxis::Horizontal,
                _ => SplitAxis::Vertical,
            };
            let caller_pane_id = req.params.get("caller_pane_id").and_then(|v| v.as_u64());
            let title = req
                .params
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let cwd = req
                .params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let cols = req
                .params
                .get("cols")
                .and_then(|v| v.as_u64())
                .unwrap_or(120)
                .clamp(2, 1000) as u16;
            let rows = req
                .params
                .get("rows")
                .and_then(|v| v.as_u64())
                .unwrap_or(40)
                .clamp(1, 500) as u16;

            let target = if new_session {
                AdoptTarget::NewSession {
                    name: session_param,
                }
            } else if let Some(sess) = session_param {
                if new_tab {
                    AdoptTarget::NewTabInSession {
                        session: sess,
                        tab_name: title.clone(),
                    }
                } else {
                    AdoptTarget::SplitSession {
                        session: sess,
                        axis,
                    }
                }
            } else if let Some(caller_pid) = caller_pane_id
                && let Some(caller_sess) = state.session_name_for_pane(caller_pid)
            {
                if new_tab {
                    AdoptTarget::NewTabInSession {
                        session: caller_sess,
                        tab_name: title.clone(),
                    }
                } else if !force_split && state.is_sole_tiled_pane(caller_pid) {
                    // Fresh single-pane session/tab: replace the caller pane directly at full width
                    // instead of leaving an unused empty shell split next to the grabbed process.
                    AdoptTarget::ReplacePane {
                        pane_id: caller_pid,
                    }
                } else {
                    AdoptTarget::SplitSession {
                        session: caller_sess,
                        axis,
                    }
                }
            } else {
                AdoptTarget::NewSession { name: None }
            };

            // Only allocate the PTY pair here; defer inserting the pane into the layout until
            // `pane.adopt_finish` so interactive sudo prompts keep focus in the caller's shell.
            match open_raw_pty_pair() {
                Ok((master_fd, keeper_slave, slave_path)) => {
                    let adopt_id = *next_adopt_id;
                    *next_adopt_id += 1;
                    pending_adoptions.insert(
                        adopt_id,
                        PendingAdoption {
                            master_fd: Some(master_fd),
                            _keeper_slave: keeper_slave,
                            target,
                            fallback_viewport: Size { cols, rows },
                            title,
                            cwd,
                            created_at: Instant::now(),
                        },
                    );
                    (
                        JsonRpcResponse::ok(
                            id,
                            serde_json::json!({
                                "adopt_id": adopt_id,
                                "slave_path": slave_path,
                            }),
                        ),
                        Vec::new(),
                    )
                }
                Err(e) => (
                    JsonRpcResponse::err(id, -32010, format!("failed to open PTY: {e}")),
                    Vec::new(),
                ),
            }
        }
        "pane.adopt_finish" => {
            let Some(adopt_id) = req.params.get("adopt_id").and_then(|v| v.as_u64()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'adopt_id'"),
                    Vec::new(),
                );
            };
            let Some(pid) = req
                .params
                .get("pid")
                .and_then(|v| v.as_u64())
                .and_then(|p| u32::try_from(p).ok())
                .filter(|&p| p > 1 && p <= libc::pid_t::MAX as u32)
            else {
                return (
                    JsonRpcResponse::err(id, -32602, "invalid or missing required param 'pid'"),
                    Vec::new(),
                );
            };
            let title_override = req
                .params
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let cwd_override = req
                .params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);

            let Some(mut pending) = pending_adoptions.remove(&adopt_id) else {
                return (
                    JsonRpcResponse::err(id, -32011, "pending adoption expired or not found"),
                    Vec::new(),
                );
            };
            let Some(master_fd) = pending.master_fd.take() else {
                return (
                    JsonRpcResponse::err(id, -32011, "pending adoption missing PTY master fd"),
                    Vec::new(),
                );
            };

            let title = title_override.or_else(|| pending.title.take());
            let cwd = cwd_override.or_else(|| pending.cwd.take());
            let (sid, session_name, pane_id, pane_size, mut effects) = state.create_adopted_pane(
                pending.target.clone(),
                pending.fallback_viewport,
                title.clone(),
                cwd,
            );

            // If we replaced the caller's temporary shell pane, delay reaping its PTY briefly so
            // `paneo grab` finishes reading its JSON-RPC reply and exits cleanly.
            let mut deferred_kill = Vec::new();
            effects.retain(|e| {
                if let CoreEffect::KillPane { pane_id: old_pid } = e
                    && let Some(old_pty) = ptys.remove(old_pid)
                {
                    deferred_kill.push(old_pty);
                    return false;
                }
                true
            });
            if !deferred_kill.is_empty() {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = tokio::task::spawn_blocking(move || {
                        for pty in deferred_kill {
                            pty.kill();
                        }
                    })
                    .await;
                });
            }

            // Drop keeper_slave now that the target process owns the slave PTY, and adopt master_fd.
            drop(pending);

            match PtyHandle::adopt(pane_id, master_fd, Some(pid), pane_size, event_tx.clone()) {
                Ok(handle) => {
                    ptys.insert(pane_id, handle);
                    let label = title.unwrap_or_else(|| format!("pid {pid}"));
                    state.toast_session(sid, &format!("Adopted {label} (pid {pid})"));
                    (
                        JsonRpcResponse::ok(
                            id,
                            serde_json::json!({
                                "ok": true,
                                "session_id": sid,
                                "session": session_name,
                                "pane_id": pane_id,
                                "pid": pid,
                            }),
                        ),
                        effects,
                    )
                }
                Err(e) => {
                    let cleanup = state.close_pane_by_id(pane_id);
                    (
                        JsonRpcResponse::err(id, -32012, format!("failed to adopt PTY: {e}")),
                        cleanup,
                    )
                }
            }
        }
        "pane.adopt_abort" => {
            if let Some(adopt_id) = req.params.get("adopt_id").and_then(|v| v.as_u64()) {
                pending_adoptions.remove(&adopt_id);
            }
            (JsonRpcResponse::ok(id, serde_json::json!({ "aborted": true })), Vec::new())
        }
        "config.reload" => (
            JsonRpcResponse::ok(id, serde_json::json!({ "reloaded": true })),
            vec![CoreEffect::ReloadConfig],
        ),
        "record.start" => {
            if let Some(active) = recorder.as_ref() {
                return (
                    JsonRpcResponse::err(
                        id,
                        -32020,
                        format!(
                            "already recording session '{}' (run `paneo record stop` first)",
                            active.session_name
                        ),
                    ),
                    Vec::new(),
                );
            }
            let session = req.params.get("session").and_then(|v| v.as_str());
            let pane_param = req.params.get("pane_id").and_then(|v| v.as_u64());
            let output = req
                .params
                .get("output")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let note = req
                .params
                .get("note")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let include_pty_output = req
                .params
                .get("include_pty_output")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let sid = match state.resolve_session_for_ctl(session, pane_param) {
                Ok(sid) => sid,
                Err(msg) => return (JsonRpcResponse::err(id, -32000, msg), Vec::new()),
            };
            match ActiveRecorder::start(state, ptys, sid, output, note, include_pty_output) {
                Ok(rec) => {
                    let sname = rec.session_name.clone();
                    let out_path = rec.output_path.clone();
                    state.set_recording_session(Some(sid));
                    state.toast_session(sid, "Recording started · run `paneo record stop` when done");
                    *recorder = Some(rec);
                    (
                        JsonRpcResponse::ok(
                            id,
                            serde_json::json!({
                                "ok": true,
                                "recording": true,
                                "session_id": sid,
                                "session": sname,
                                "path": out_path,
                                "include_pty_output": include_pty_output,
                            }),
                        ),
                        Vec::new(),
                    )
                }
                Err(e) => (JsonRpcResponse::err(id, -32021, e.to_string()), Vec::new()),
            }
        }
        "record.stop" => {
            let note = req
                .params
                .get("note")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let Some(active) = recorder.take() else {
                return (
                    JsonRpcResponse::err(id, -32022, "no active session recording"),
                    Vec::new(),
                );
            };
            let sid = active.session_id;
            state.set_recording_session(None);
            match active.finish(state, ptys, note) {
                Ok(saved) => {
                    let home = dirs::home_dir();
                    let short = shorten_home_for_display(&saved.path, home.as_deref());
                    state.toast_session(sid, &format!("Saved bug report: {short}"));
                    (
                        JsonRpcResponse::ok(
                            id,
                            serde_json::to_value(&saved).unwrap_or_default(),
                        ),
                        Vec::new(),
                    )
                }
                Err(e) => (JsonRpcResponse::err(id, -32023, e.to_string()), Vec::new()),
            }
        }
        "record.note" => {
            let Some(text) = req.params.get("text").and_then(|v| v.as_str()) else {
                return (
                    JsonRpcResponse::err(id, -32602, "missing required param 'text'"),
                    Vec::new(),
                );
            };
            let Some(active) = recorder.as_mut() else {
                return (
                    JsonRpcResponse::err(id, -32022, "no active session recording"),
                    Vec::new(),
                );
            };
            active.add_note(text.to_string());
            let sid = active.session_id;
            let t_ms = active.elapsed_ms();
            state.toast_session(sid, "Added note to recording");
            (
                JsonRpcResponse::ok(id, serde_json::json!({ "ok": true, "t_ms": t_ms })),
                Vec::new(),
            )
        }
        "record.status" => {
            if let Some(active) = recorder.as_ref() {
                (
                    JsonRpcResponse::ok(
                        id,
                        serde_json::json!({
                            "recording": true,
                            "session_id": active.session_id,
                            "session": active.session_name,
                            "path": active.output_path,
                            "duration_ms": active.elapsed_ms(),
                            "event_count": active.event_count(),
                            "include_pty_output": active.include_pty_output,
                        }),
                    ),
                    Vec::new(),
                )
            } else {
                (
                    JsonRpcResponse::ok(id, serde_json::json!({ "recording": false })),
                    Vec::new(),
                )
            }
        }
        other => (
            JsonRpcResponse::err(id, -32601, format!("unknown method '{other}'")),
            Vec::new(),
        ),
    }
}

async fn handle_connection(
    stream: UnixStream,
    event_tx: mpsc::Sender<ServerEvent>,
) -> Result<()> {
    let (r, writer) = stream.into_split();
    let mut reader = BufReader::new(r);
    let buf = reader.fill_buf().await?;
    if buf.is_empty() {
        return Ok(());
    }
    if buf[0] == CLIENT_MAGIC[0] {
        let mut magic = [0u8; 4];
        reader.read_exact(&mut magic).await?;
        if &magic != CLIENT_MAGIC {
            bail!("invalid client magic header");
        }
        handle_interactive_client(reader, writer, event_tx).await
    } else {
        handle_json_rpc_stream(reader, writer, event_tx).await
    }
}

async fn handle_interactive_client(
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    event_tx: mpsc::Sender<ServerEvent>,
) -> Result<()> {
    let first: ClientMessage = read_frame(&mut reader).await?;
    let ClientMessage::Attach {
        session,
        create_if_missing,
        size,
        cwd,
    } = first
    else {
        let _ = write_frame(
            &mut writer,
            &ServerMessage::Error {
                message: "first message must be Attach".to_string(),
            },
        )
        .await;
        return Ok(());
    };

    let (out_tx, mut out_rx) = mpsc::channel::<ServerMessage>(64);
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let is_terminal = matches!(
                msg,
                ServerMessage::Detached { .. }
                    | ServerMessage::ServerReloading { .. }
                    | ServerMessage::Error { .. }
            );
            if write_frame(&mut writer, &msg).await.is_err() || is_terminal {
                break;
            }
        }
    });

    let (reply_tx, reply_rx) = oneshot::channel();
    if event_tx
        .send(ServerEvent::ClientAttach {
            session,
            create_if_missing,
            size,
            cwd,
            out_tx,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return Ok(());
    }

    let client_id = match reply_rx.await {
        Ok(Ok(cid)) => cid,
        _ => {
            let _ = writer_task.await;
            return Ok(());
        }
    };

    while let Ok(msg) = read_frame::<_, ClientMessage>(&mut reader).await {
        let is_detach = matches!(msg, ClientMessage::Detach);
        if event_tx
            .send(ServerEvent::ClientMsg { client_id, msg })
            .await
            .is_err()
        {
            break;
        }
        if is_detach {
            break;
        }
    }

    let _ = event_tx
        .send(ServerEvent::ClientDisconnected { client_id })
        .await;
    let _ = writer_task.await;
    Ok(())
}

async fn handle_json_rpc_stream(
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    event_tx: mpsc::Sender<ServerEvent>,
) -> Result<()> {
    let mut raw = Vec::new();

    loop {
        raw.clear();
        let n = (&mut reader)
            .take((MAX_FRAME_BYTES + 1) as u64)
            .read_until(b'\n', &mut raw)
            .await?;
        if n == 0 {
            break;
        }
        if raw.len() > MAX_FRAME_BYTES {
            let _ = write_json_line(
                &mut writer,
                &JsonRpcResponse::err(None, -32700, "request line exceeds maximum frame size"),
            )
            .await;
            break;
        }
        let line = match std::str::from_utf8(&raw) {
            Ok(s) => s,
            Err(e) => {
                let _ = write_json_line(
                    &mut writer,
                    &JsonRpcResponse::err(None, -32700, format!("invalid UTF-8: {e}")),
                )
                .await;
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let _ = write_json_line(
                    &mut writer,
                    &JsonRpcResponse::err(None, -32700, format!("parse error: {e}")),
                )
                .await;
                continue;
            }
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if event_tx
            .send(ServerEvent::JsonRpc {
                req,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            break;
        }
        if let Ok(resp) = reply_rx.await {
            write_json_line(&mut writer, &resp).await?;
        }
    }
    Ok(())
}

async fn prepare_socket_path(socket_path: &Path) -> Result<()> {
    if let Some(parent) = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        let parent_existed = parent.exists();
        if !parent_existed {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .with_context(|| format!("failed to create socket dir {}", parent.display()))?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        } else if default_socket_path().parent().is_some_and(|d| d == parent) {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }

    if let Ok(meta) = socket_path.symlink_metadata() {
        let ft = meta.file_type();
        if !ft.is_socket() && !ft.is_symlink() {
            bail!(
                "refusing to remove non-socket path at {}",
                socket_path.display()
            );
        }
        match UnixStream::connect(socket_path).await {
            Ok(_) => {
                bail!(
                    "a paneo daemon is already listening on {}",
                    socket_path.display()
                );
            }
            Err(_) => {
                std::fs::remove_file(socket_path).with_context(|| {
                    format!("failed to clean stale socket {}", socket_path.display())
                })?;
            }
        }
    }
    Ok(())
}

fn spawn_config_watcher(event_tx: mpsc::Sender<ServerEvent>) -> Option<RecommendedWatcher> {
    let config_path = Config::default_path()?;
    let watch_dir = config_path.parent()?.to_path_buf();
    if !watch_dir.exists() {
        return None;
    }

    let target_name = config_path.file_name()?.to_os_string();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && matches!(ev.kind, EventKind::Modify(_) | EventKind::Create(_))
            && ev
                .paths
                .iter()
                .any(|p| p.file_name() == Some(target_name.as_os_str()))
        {
            let _ = event_tx.try_send(ServerEvent::ConfigChanged);
        }
    })
    .ok()?;

    if watcher
        .watch(&watch_dir, RecursiveMode::NonRecursive)
        .is_err()
    {
        return None;
    }
    Some(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use paneo_protocol::read_json_line;

    #[tokio::test]
    async fn daemon_json_rpc_session_lifecycle_and_pty() {
        let sock = std::env::temp_dir().join(format!(
            "paneo-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let server_sock = sock.clone();
        let server_task = tokio::spawn(async move { run_server(server_sock, None).await });

        let mut connected = None;
        for _ in 0..40 {
            if let Ok(s) = UnixStream::connect(&sock).await {
                connected = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let stream = connected.expect("server did not start in time");
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        // Ping.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(1)),
                method: "server.ping".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        // Create session.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(2)),
                method: "session.new".into(),
                params: serde_json::json!({ "name": "smoke" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert_eq!(resp.result.unwrap()["name"], "smoke");

        // Split pane.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(3)),
                method: "pane.split".into(),
                params: serde_json::json!({ "session": "smoke", "axis": "right" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        // Verify list reports 2 panes.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(4)),
                method: "session.list".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        let sessions = resp.result.unwrap();
        assert_eq!(sessions[0]["name"], "smoke");
        assert_eq!(sessions[0]["pane_count"], 2);

        // Manually set CWD and read it back via JSON-RPC.
        let temp_target = std::env::temp_dir();
        let canonical_target = std::fs::canonicalize(&temp_target)
            .unwrap_or(temp_target)
            .to_string_lossy()
            .into_owned();
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(41)),
                method: "pane.set_cwd".into(),
                params: serde_json::json!({ "session": "smoke", "path": canonical_target }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["cwd"], canonical_target);

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(42)),
                method: "pane.get_cwd".into(),
                params: serde_json::json!({ "session": "smoke" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        let cwd_res = resp.result.unwrap();
        assert_eq!(cwd_res["cwd"], canonical_target);
        assert_eq!(cwd_res["pinned"], true);

        // Start a session recording, send keys + note, check status, stop, and inspect report.
        let report_path = std::env::temp_dir().join(format!(
            "paneo-report-test-{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(43)),
                method: "record.start".into(),
                params: serde_json::json!({
                    "session": "smoke",
                    "output": report_path.to_string_lossy(),
                    "note": "testing bug recorder",
                }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["recording"], true);

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(44)),
                method: "pane.send_keys".into(),
                params: serde_json::json!({ "session": "smoke", "keys": "echo rec_test\r" }),
            },
        )
        .await
        .unwrap();
        let _: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(45)),
                method: "record.note".into(),
                params: serde_json::json!({ "text": "sent echo command" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(46)),
                method: "record.status".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert_eq!(resp.result.unwrap()["recording"], true);

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(47)),
                method: "record.stop".into(),
                params: serde_json::json!({ "note": "done testing" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        let loaded = recorder::load_report(&report_path).expect("saved report should parse");
        assert_eq!(loaded.meta.session_name, "smoke");
        assert!(loaded.meta.notes.iter().any(|n| n == "testing bug recorder"));
        assert!(loaded.meta.notes.iter().any(|n| n == "sent echo command"));
        assert!(loaded.meta.notes.iter().any(|n| n == "done testing"));
        assert!(loaded.final_state.is_some());
        let mode = std::fs::metadata(&report_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "bug report file must have 0600 permissions");
        let summary = recorder::format_report_summary(&loaded);
        assert!(summary.contains("session: smoke"));
        let _ = std::fs::remove_file(&report_path);

        // Killing a session while recording auto-saves the report and clears the active recorder.
        let auto_report = std::env::temp_dir().join(format!(
            "paneo-report-autosave-{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(48)),
                method: "record.start".into(),
                params: serde_json::json!({
                    "session": "smoke",
                    "output": auto_report.to_string_lossy(),
                }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(49)),
                method: "session.kill".into(),
                params: serde_json::json!({ "name": "smoke" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(50)),
                method: "record.status".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert_eq!(resp.result.unwrap()["recording"], false);
        assert!(auto_report.is_file(), "recording should auto-save when session is killed");
        let _ = std::fs::remove_file(&auto_report);

        // Shutdown cleanly.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(5)),
                method: "server.shutdown".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let _: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();

        server_task.await.unwrap().unwrap();
        assert!(!sock.exists());
    }

    #[test]
    fn resolve_directory_path_handles_tilde_relative_and_errors() {
        let home = dirs::home_dir().expect("home dir");
        let canonical_home = std::fs::canonicalize(&home).unwrap_or(home);
        assert_eq!(
            resolve_directory_path("~", None).unwrap(),
            canonical_home.to_string_lossy()
        );

        let root = std::env::temp_dir().join(format!(
            "paneo-cwd-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nested = root.join("sub");
        let file_path = root.join("plain.txt");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&file_path, "hi").unwrap();

        let expected_nested = std::fs::canonicalize(&nested)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            resolve_directory_path("sub", Some(root.to_str().unwrap())).unwrap(),
            expected_nested
        );
        assert!(
            resolve_directory_path("does-not-exist", Some(root.to_str().unwrap()))
                .unwrap_err()
                .contains("Directory not found")
        );
        assert!(
            resolve_directory_path(file_path.to_str().unwrap(), None)
                .unwrap_err()
                .contains("Not a directory")
        );
        assert!(
            resolve_directory_path("   ", None)
                .unwrap_err()
                .contains("cannot be empty")
        );
        assert_eq!(
            resolve_directory_path(&format!("{}/", nested.display()), None).unwrap(),
            expected_nested
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compute_cwd_suggestions_handles_prefixes_hidden_exact_dirs_and_sessions() {
        let root = std::env::temp_dir().join(format!(
            "paneo-cwd-suggest-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let alpha = root.join("alpha");
        let alpha_two = root.join("alpha-two");
        let beta = root.join("beta");
        let hidden = root.join(".secret");
        let child1 = alpha.join("child1");
        let child2 = alpha.join("child2");
        let session_dir = root.join("other-proj");
        std::fs::create_dir_all(&child1).unwrap();
        std::fs::create_dir_all(&child2).unwrap();
        std::fs::create_dir_all(&alpha_two).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(root.join("alpha-file.txt"), "not a dir").unwrap();

        let root_str = root.to_string_lossy().into_owned();
        let sessions = vec![("special".to_string(), session_dir.to_string_lossy().into_owned())];

        // Trailing slash lists non-hidden dirs only (no plain files, no hidden dirs).
        let slash = compute_cwd_suggestions(&format!("{root_str}/"), None, &sessions);
        let slash_paths: Vec<&str> = slash.iter().map(|s| s.path.as_str()).collect();
        assert!(slash_paths.contains(&format!("{root_str}/alpha/").as_str()));
        assert!(slash_paths.contains(&format!("{root_str}/alpha-two/").as_str()));
        assert!(slash_paths.contains(&format!("{root_str}/beta/").as_str()));
        assert!(!slash_paths.iter().any(|p| p.contains(".secret")));
        assert!(!slash_paths.iter().any(|p| p.contains("alpha-file.txt")));

        // Prefix matches both `alpha/` and `alpha-two/` first.
        let pref = compute_cwd_suggestions(&format!("{root_str}/al"), None, &sessions);
        let pref_paths: Vec<&str> = pref.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(
            &pref_paths[..2],
            &[
                format!("{root_str}/alpha/").as_str(),
                format!("{root_str}/alpha-two/").as_str()
            ]
        );

        // Dot prefix includes hidden directories.
        let dot = compute_cwd_suggestions(&format!("{root_str}/."), None, &sessions);
        assert!(dot.iter().any(|s| s.path == format!("{root_str}/.secret/")));

        // Exact directory input shows longer siblings AND child directories (not duplicate self).
        let exact = compute_cwd_suggestions(&format!("{root_str}/alpha"), None, &sessions);
        let exact_paths: Vec<&str> = exact.iter().map(|s| s.path.as_str()).collect();
        assert!(exact_paths.contains(&format!("{root_str}/alpha-two/").as_str()));
        assert!(exact_paths.contains(&format!("{root_str}/alpha/child1/").as_str()));
        assert!(exact_paths.contains(&format!("{root_str}/alpha/child2/").as_str()));
        assert!(!exact_paths.contains(&format!("{root_str}/alpha/").as_str()));

        // Typing a session name/folder without slashes suggests that session's CWD.
        let sess_match = compute_cwd_suggestions("spec", Some(&root_str), &sessions);
        assert!(sess_match.iter().any(|s| {
            s.kind == CwdSuggestionKind::Session
                && s.detail.as_deref() == Some("special")
                && s.path.contains("other-proj")
        }));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn prepare_socket_path_refuses_regular_file_and_cleans_stale_socket() {
        let root = std::env::temp_dir().join(format!(
            "paneo-sock-prep-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        // Regular file must never be deleted when accidentally passed as --socket.
        let regular = root.join("important.txt");
        std::fs::write(&regular, b"do not delete").unwrap();
        let err = prepare_socket_path(&regular).await.unwrap_err();
        assert!(
            err.to_string().contains("non-socket"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&regular).unwrap(), b"do not delete");

        // Directory must also be refused.
        let sub = root.join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(prepare_socket_path(&sub).await.is_err());
        assert!(sub.is_dir());

        // Stale Unix socket IS cleaned up cleanly.
        let stale_sock = root.join("stale.sock");
        {
            let _listener = std::os::unix::net::UnixListener::bind(&stale_sock).unwrap();
        }
        assert!(stale_sock.symlink_metadata().is_ok());
        prepare_socket_path(&stale_sock).await.unwrap();
        assert!(stale_sock.symlink_metadata().is_err());

        // Existing parent directory permissions must not be silently chmodded to 0700.
        let existing_parent = root.join("existing-0755");
        std::fs::create_dir_all(&existing_parent).unwrap();
        std::fs::set_permissions(&existing_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_socket_path(&existing_parent.join("new.sock"))
            .await
            .unwrap();
        let existing_mode = std::fs::metadata(&existing_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(existing_mode, 0o755, "existing parent dir mode must be preserved");

        // Newly created parent directory gets 0700 permissions.
        let fresh_parent = root.join("fresh-dir");
        prepare_socket_path(&fresh_parent.join("new.sock"))
            .await
            .unwrap();
        let fresh_mode = std::fs::metadata(&fresh_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(fresh_mode, 0o700, "newly created socket dir must be 0700");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_reload_binary_validates_executability_and_elf_magic() {
        let root = std::env::temp_dir().join(format!(
            "paneo-reload-bin-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        // Missing path fails.
        assert!(
            resolve_reload_binary(Some(root.join("missing").to_string_lossy().into_owned()))
                .is_err()
        );

        // Executable non-ELF script fails ELF validation before execv.
        let script = root.join("script.sh");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = resolve_reload_binary(Some(script.to_string_lossy().into_owned())).unwrap_err();
        assert!(err.to_string().contains("ELF"), "unexpected error: {err}");

        // Non-executable ELF fails access(..., X_OK) validation.
        let non_exec_elf = root.join("non-exec-elf");
        let mut fake_elf = vec![0u8; 128];
        fake_elf[..4].copy_from_slice(b"\x7fELF");
        std::fs::write(&non_exec_elf, &fake_elf).unwrap();
        std::fs::set_permissions(&non_exec_elf, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err =
            resolve_reload_binary(Some(non_exec_elf.to_string_lossy().into_owned())).unwrap_err();
        assert!(
            err.to_string().contains("not executable"),
            "unexpected error: {err}"
        );

        // Current test binary is a valid executable ELF and succeeds.
        let cur = std::env::current_exe().unwrap();
        assert_eq!(
            resolve_reload_binary(Some(cur.to_string_lossy().into_owned())).unwrap(),
            cur
        );

        // Relative path resolves to an absolute path so clients in other CWDs can re-exec cleanly.
        if let Ok(cwd) = std::env::current_dir()
            && let Ok(rel) = cur.strip_prefix(&cwd)
        {
            let resolved =
                resolve_reload_binary(Some(rel.to_string_lossy().into_owned())).unwrap();
            assert!(
                resolved.is_absolute(),
                "expected absolute path, got {}",
                resolved.display()
            );
            assert_eq!(resolved, cur);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn daemon_rejects_invalid_adopt_pids_and_stays_responsive_when_pane_is_sigstopped() {
        let sock = std::env::temp_dir().join(format!(
            "paneo-sigstop-daemon-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let server_sock = sock.clone();
        let server_task = tokio::spawn(async move { run_server(server_sock, None).await });

        let mut connected = None;
        for _ in 0..40 {
            if let Ok(s) = UnixStream::connect(&sock).await {
                connected = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let stream = connected.expect("server did not start in time");
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        // 1. Validate pane.adopt_finish rejects invalid pids (0, 1, > u32::MAX).
        for bad_pid in [0u64, 1u64, u64::from(u32::MAX) + 2] {
            write_json_line(
                &mut w,
                &JsonRpcRequest {
                    id: Some(serde_json::json!(10)),
                    method: "pane.adopt_finish".into(),
                    params: serde_json::json!({ "adopt_id": 999, "pid": bad_pid }),
                },
            )
            .await
            .unwrap();
            let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
            let err = resp.error.expect("expected invalid pid error");
            assert_eq!(err.code, -32602, "bad_pid={bad_pid}: {err:?}");
        }

        // 2. Create session, SIGSTOP its shell (kill -STOP $$), blast 32 KiB via pane.send_keys,
        //    and verify server.ping still answers promptly without freezing the Tokio event loop.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(11)),
                method: "session.new".into(),
                params: serde_json::json!({ "name": "stopped" }),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        assert!(resp.error.is_none());

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(12)),
                method: "pane.send_keys".into(),
                params: serde_json::json!({ "session": "stopped", "keys": "kill -STOP $$\n" }),
            },
        )
        .await
        .unwrap();
        let _: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;

        let big_payload = "x".repeat(32 * 1024);
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(13)),
                method: "pane.send_keys".into(),
                params: serde_json::json!({ "session": "stopped", "keys": big_payload }),
            },
        )
        .await
        .unwrap();
        let send_resp: JsonRpcResponse =
            tokio::time::timeout(Duration::from_secs(1), read_json_line(&mut reader))
                .await
                .expect("daemon event loop froze on large write to SIGSTOP'd pane")
                .unwrap();
        assert!(send_resp.error.is_none());

        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(14)),
                method: "server.ping".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let ping_resp: JsonRpcResponse =
            tokio::time::timeout(Duration::from_secs(1), read_json_line(&mut reader))
                .await
                .expect("server.ping stalled while pane is SIGSTOP'd")
                .unwrap();
        assert!(ping_resp.error.is_none());

        // Shutdown cleans up the SIGSTOP'd PTY without hanging.
        write_json_line(
            &mut w,
            &JsonRpcRequest {
                id: Some(serde_json::json!(15)),
                method: "server.shutdown".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let _: JsonRpcResponse = read_json_line(&mut reader).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), server_task)
            .await
            .expect("daemon shutdown hung with SIGSTOP'd pane")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn daemon_shutdown_delivers_detached_to_backpressured_interactive_client() {
        use tokio::io::AsyncWriteExt;

        let sock = std::env::temp_dir().join(format!(
            "paneo-backpressure-shutdown-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let server_sock = sock.clone();
        let server_task = tokio::spawn(async move { run_server(server_sock, None).await });

        let mut client_stream = None;
        for _ in 0..40 {
            if let Ok(s) = UnixStream::connect(&sock).await {
                client_stream = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut client = client_stream.expect("server did not start in time");
        client.write_all(CLIENT_MAGIC).await.unwrap();
        let (mut cr, mut cw) = client.into_split();

        // Attach interactive client (40x12 full frames are ~30 KiB each in MessagePack: enough
        // to saturate both the Unix socket send buffer and all 64 slots of `out_tx`, while
        // draining quickly in debug builds).
        write_frame(
            &mut cw,
            &ClientMessage::Attach {
                session: Some("bp".into()),
                create_if_missing: true,
                size: Size { cols: 40, rows: 12 },
                cwd: Some("/tmp".into()),
            },
        )
        .await
        .unwrap();
        let first: ServerMessage = read_frame(&mut cr).await.unwrap();
        assert!(matches!(first, ServerMessage::Attached { .. }));

        // Stop reading from `cr` while forcing 80 full-size RenderFrames (by alternating sizes)
        // so both the Unix socket send buffer and the server's 64-slot `out_tx` channel fill up.
        for i in 0u16..80 {
            let cols = if i % 2 == 0 { 40 } else { 39 };
            write_frame(&mut cw, &ClientMessage::Resize(Size { cols, rows: 12 }))
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Trigger graceful shutdown via JSON-RPC while the client reader is stalled.
        let rpc_stream = UnixStream::connect(&sock).await.unwrap();
        let (rr, mut rw) = rpc_stream.into_split();
        let mut rpc_reader = BufReader::new(rr);
        write_json_line(
            &mut rw,
            &JsonRpcRequest {
                id: Some(serde_json::json!(1)),
                method: "server.shutdown".into(),
                params: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let resp: JsonRpcResponse = read_json_line(&mut rpc_reader).await.unwrap();
        assert!(resp.error.is_none());

        // Pause briefly so shutdown enters the bounded async send wait, then drain the socket.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut drained_frames = 0usize;
        let mut saw_detached = None;
        let drain_res = tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(msg) = read_frame::<_, ServerMessage>(&mut cr).await {
                match msg {
                    ServerMessage::Detached { reason } => {
                        saw_detached = Some(reason);
                        break;
                    }
                    _ => drained_frames += 1,
                }
            }
        })
        .await;
        assert!(drain_res.is_ok(), "timed out draining interactive client frames");
        assert!(
            drained_frames >= 64,
            "expected >=64 buffered frames before Detached (proving out_tx was saturated), got {drained_frames}"
        );
        assert_eq!(
            saw_detached.as_deref(),
            Some("server stopped"),
            "backpressured client must still receive ServerMessage::Detached on shutdown"
        );

        tokio::time::timeout(Duration::from_secs(3), server_task)
            .await
            .expect("daemon shutdown hung")
            .unwrap()
            .unwrap();
    }
}
