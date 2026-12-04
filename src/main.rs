mod repty;

use std::io::{IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use paneo_client::{AttachOutcome, rpc_call, run_attach};
use paneo_config::{ALL_ACTION_NAMES, Config, default_config_toml};
use paneo_protocol::SessionSummary;
use paneo_server::recorder::{
    SavedReportInfo, default_recordings_dir, format_report_summary, list_saved_recordings,
    load_report,
};
use paneo_server::{default_socket_path, run_server};
use tokio::net::UnixStream;

#[derive(Parser)]
#[command(
    name = "paneo",
    version,
    about = "A modern terminal multiplexer with persistent sessions, floating panes, a command palette, and live hot-reloads."
)]
struct Cli {
    /// Custom Unix socket path (overrides PANEO_SOCKET and XDG_RUNTIME_DIR).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a new session (attaches unless --detached is set).
    New {
        /// Optional session name.
        #[arg(short = 's', long)]
        name: Option<String>,
        /// Create session in the background without attaching.
        #[arg(short = 'd', long)]
        detached: bool,
    },
    /// Attach to an existing session (or the first active session).
    #[command(visible_alias = "a")]
    Attach {
        /// Optional target session name.
        name: Option<String>,
    },
    /// List active sessions.
    #[command(visible_alias = "list")]
    Ls {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Kill a session and all of its panes.
    Kill {
        /// Session name or ID.
        name: String,
    },
    /// Print or manually set the tracked working directory (CWD) of the active pane.
    #[command(visible_alias = "cd")]
    Cwd {
        /// Directory path to set (omit to print the current tracked CWD).
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: Option<String>,
        /// Target session name (defaults to current pane or focused session).
        #[arg(short = 's', long)]
        session: Option<String>,
    },
    /// Record a session trace for bug reports (keys, resizes, PTY output, and terminal modes).
    Record {
        /// Target session name when starting (defaults to current pane or focused session).
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Output JSON file path (defaults to ~/.local/state/paneo/recordings/...).
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
        /// Description of what you are doing or what went wrong.
        #[arg(short = 'n', long)]
        note: Option<String>,
        /// Record layout/input/resize metadata only (omit raw PTY output & screen text).
        #[arg(long)]
        no_pty_output: bool,
        #[command(subcommand)]
        cmd: Option<RecordCmd>,
    },
    /// Transfer an already-running process from another terminal into a paneo session.
    #[command(visible_alias = "adopt", visible_alias = "take")]
    Grab {
        /// PID of the running process to transfer (omit to list running terminal processes).
        pid: Option<u32>,
        /// Target session name (creates it if missing, or names the new session).
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Always create a new session even when invoked from inside paneo.
        #[arg(long)]
        new_session: bool,
        /// Open the transferred process in a new tab instead of replacing/splitting.
        #[arg(long)]
        tab: bool,
        /// Force opening in a new split pane even when invoked from a single-pane session.
        #[arg(long)]
        split: bool,
        /// Split downward instead of right when adding as a split pane.
        #[arg(long)]
        down: bool,
        /// Transfer without attaching afterwards.
        #[arg(short = 'd', long)]
        detached: bool,
        /// Include background helper processes and processes already inside paneo when listing.
        #[arg(short = 'a', long)]
        all: bool,
        /// Automatically elevate ptrace attach via sudo if kernel.yama.ptrace_scope blocks it.
        #[arg(long)]
        sudo: bool,
    },
    /// Internal helper to perform the ptrace PTY transfer (may be invoked via sudo).
    #[command(name = "__repty", hide = true)]
    InternalRepty {
        pid: u32,
        slave_path: String,
    },
    /// Hot-reload the running daemon binary in place without killing active sessions.
    ReloadServer {
        /// Optional explicit path to the new paneo binary (defaults to current binary).
        #[arg(long)]
        binary: Option<PathBuf>,
    },
    /// Rebuild/install the latest paneo binary and hot-reload the running daemon in place.
    Upgrade {
        /// Optional local source checkout path (defaults to current directory if paneo, else GitHub).
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Stop the running paneo background daemon.
    KillServer,
    /// Manage paneo configuration (~/.config/paneo/config.toml).
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Scriptable JSON-RPC control commands for running sessions.
    Ctl {
        /// Target session name (defaults to first active session).
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Emit raw JSON response.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        cmd: CtlCmd,
    },
    /// Generate or install shell autocompletion scripts (bash, zsh, fish, elvish, powershell).
    Completions {
        /// Target shell.
        shell: Shell,
        /// Install the completion script directly into the user's shell completion directory.
        #[arg(long)]
        install: bool,
    },
    /// Internal dynamic completion helper for live sessions and action names.
    #[command(name = "__complete", hide = true)]
    CompleteHelper {
        /// What to list: "sessions" or "actions".
        kind: String,
    },
    /// Run the background multiplexer daemon in the foreground.
    Daemon {
        /// Internal: restore live sessions and inherited PTY fds from a hot-reload snapshot.
        #[arg(long, hide = true)]
        restore: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RecordCmd {
    /// Start recording a session for a bug report.
    Start {
        /// Target session name (defaults to current pane or focused session).
        #[arg(short = 's', long)]
        session: Option<String>,
        /// Output JSON file path (defaults to ~/.local/state/paneo/recordings/...).
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
        /// Description of what you are trying to reproduce.
        #[arg(short = 'n', long)]
        note: Option<String>,
        /// Omit raw PTY output and screen text (record events/sizes/modes only).
        #[arg(long)]
        no_pty_output: bool,
    },
    /// Stop the active recording and write the JSON bug report.
    Stop {
        /// Optional closing note describing what went wrong.
        #[arg(short = 'n', long)]
        note: Option<String>,
    },
    /// Add a timestamped note/marker to the active recording.
    Note {
        /// Marker text (e.g. "pressed backspace here").
        text: String,
    },
    /// Show whether a recording is currently active.
    Status,
    /// List saved session recordings.
    #[command(visible_alias = "ls")]
    List,
    /// Print a readable diagnostic summary and timeline from a saved recording.
    #[command(visible_alias = "replay")]
    Inspect {
        /// Path to a saved paneo-report-*.json file.
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write a commented default config.toml to ~/.config/paneo/config.toml.
    Init {
        /// Overwrite existing config file.
        #[arg(long)]
        force: bool,
    },
    /// Print the active config file path.
    Path,
}

#[derive(Subcommand)]
enum CtlCmd {
    /// Split the active pane right (or down with --down).
    Split {
        #[arg(long)]
        down: bool,
    },
    /// Open a new tab in the session.
    NewTab,
    /// Rename the active tab in the session.
    RenameTab { name: String },
    /// Manually set the tracked working directory (CWD) of the active pane.
    SetCwd {
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: String,
    },
    /// Send literal keystrokes to the active pane.
    SendKeys { text: String },
    /// Execute any named paneo action (e.g. toggle_float, toggle_zoom, reload_config).
    Action { name: String },
    /// Hot-reload ~/.config/paneo/config.toml across attached clients.
    ReloadConfig,
    /// Hot-reload the running daemon binary without killing active sessions.
    ReloadServer {
        #[arg(long)]
        binary: Option<PathBuf>,
    },
    /// Check daemon health.
    Ping,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let socket = cli.socket.unwrap_or_else(default_socket_path);

    match cli.command {
        None => {
            ensure_daemon_running(&socket).await?;
            attach_and_handle_reexec(&socket, None, true).await?;
        }
        Some(Commands::Daemon { restore }) => {
            run_server(socket, restore).await?;
        }
        Some(Commands::New { name, detached }) => {
            ensure_daemon_running(&socket).await?;
            let cwd = std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            let res = rpc_call(
                &socket,
                "session.new",
                serde_json::json!({ "name": name, "cwd": cwd }),
            )
            .await?;
            let created = res["name"]
                .as_str()
                .context("daemon did not return created session name")?
                .to_string();
            if detached {
                println!("created detached session '{created}'");
            } else {
                attach_and_handle_reexec(&socket, Some(created), false).await?;
            }
        }
        Some(Commands::Attach { name }) => {
            if UnixStream::connect(&socket).await.is_err() {
                bail!("no running paneo daemon found (run `paneo` to start a session)");
            }
            attach_and_handle_reexec(&socket, name, false).await?;
        }
        Some(Commands::Ls { json }) => {
            if UnixStream::connect(&socket).await.is_err() {
                if json {
                    println!("[]");
                } else {
                    println!("no active sessions (daemon not running)");
                }
                return Ok(());
            }
            let val = rpc_call(&socket, "session.list", serde_json::json!({})).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                let sessions: Vec<SessionSummary> = serde_json::from_value(val)?;
                if sessions.is_empty() {
                    println!("no active sessions");
                } else {
                    for s in sessions {
                        let status = if s.attached_clients > 0 {
                            format!("attached ({})", s.attached_clients)
                        } else {
                            "detached".to_string()
                        };
                        println!(
                            "{:<16}  {} tab(s), {} pane(s)  [{}]  active: {}",
                            s.name, s.tab_count, s.pane_count, status, s.active_tab_name
                        );
                    }
                }
            }
        }
        Some(Commands::Kill { name }) => {
            let _ = rpc_call(&socket, "session.kill", serde_json::json!({ "name": name })).await?;
            println!("killed session '{name}'");
        }
        Some(Commands::Cwd { path, session }) => {
            if UnixStream::connect(&socket).await.is_err() {
                bail!("no running paneo daemon found (run `paneo` to start a session)");
            }
            let pane_id = if session.is_none() {
                std::env::var("PANEO_PANE")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
            } else {
                None
            };
            if let Some(raw_path) = path {
                let base_dir = std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned());
                let res = rpc_call(
                    &socket,
                    "pane.set_cwd",
                    serde_json::json!({
                        "session": session,
                        "pane_id": pane_id,
                        "path": raw_path,
                        "base_dir": base_dir,
                    }),
                )
                .await?;
                let resolved = res["cwd"].as_str().unwrap_or(&raw_path);
                println!("set cwd to {resolved}");
            } else {
                let res = rpc_call(
                    &socket,
                    "pane.get_cwd",
                    serde_json::json!({
                        "session": session,
                        "pane_id": pane_id,
                    }),
                )
                .await?;
                if let Some(dir) = res["cwd"].as_str() {
                    println!("{dir}");
                } else {
                    bail!("active pane has no tracked working directory");
                }
            }
        }
        Some(Commands::Record {
            session,
            output,
            note,
            no_pty_output,
            cmd,
        }) => {
            run_record(&socket, session, output, note, no_pty_output, cmd).await?;
        }
        Some(Commands::Grab {
            pid,
            session,
            new_session,
            tab,
            split,
            down,
            detached,
            all,
            sudo,
        }) => {
            run_grab(
                &socket,
                pid,
                session,
                new_session,
                tab,
                split || down,
                down,
                detached,
                all,
                sudo,
            )
            .await?;
        }
        Some(Commands::InternalRepty { pid, slave_path }) => {
            let report = repty::repty_process(pid, &slave_path)?;
            if !report.migrated_ctty {
                eprintln!(
                    "[paneo] note: redirected terminal fds {:?} (controlling terminal kept by existing session)",
                    report.redirected_fds
                );
            }
        }
        Some(Commands::ReloadServer { binary }) => {
            trigger_hot_reload(&socket, binary).await?;
        }
        Some(Commands::Upgrade { path }) => {
            let installed_bin = run_upgrade_install(path.as_deref())?;
            if UnixStream::connect(&socket).await.is_ok() {
                trigger_hot_reload(&socket, Some(installed_bin)).await?;
            } else {
                println!(
                    "upgraded {} (no running daemon to reload)",
                    installed_bin.display()
                );
            }
        }
        Some(Commands::KillServer) => {
            if UnixStream::connect(&socket).await.is_err() {
                println!("paneo daemon is not running");
                return Ok(());
            }
            let _ = rpc_call(&socket, "server.shutdown", serde_json::json!({})).await?;
            println!("paneo daemon stopped");
        }
        Some(Commands::Completions { shell, install }) => {
            let script = build_completion_script(shell);
            if install {
                let path = install_completion_script(shell, &script)?;
                println!("installed {shell} completions to {}", path.display());
            } else {
                print!("{script}");
            }
        }
        Some(Commands::CompleteHelper { kind }) => match kind.as_str() {
            "sessions" => {
                if UnixStream::connect(&socket).await.is_ok()
                    && let Ok(val) = rpc_call(&socket, "session.list", serde_json::json!({})).await
                    && let Ok(sessions) = serde_json::from_value::<Vec<SessionSummary>>(val)
                {
                    for s in sessions {
                        println!("{}", s.name);
                    }
                }
            }
            "actions" => {
                for name in ALL_ACTION_NAMES {
                    println!("{name}");
                }
            }
            "pids" => {
                for proc_info in repty::list_grabbable_processes(false) {
                    println!("{}", proc_info.pid);
                }
            }
            _ => {}
        },
        Some(Commands::Config { cmd }) => match cmd {
            ConfigCmd::Path => {
                if let Some(path) = Config::default_path() {
                    println!("{}", path.display());
                } else {
                    bail!("could not determine XDG config directory");
                }
            }
            ConfigCmd::Init { force } => {
                let path = Config::default_path()
                    .context("could not determine XDG config directory")?;
                if path.exists() && !force {
                    bail!(
                        "config already exists at {} (pass --force to overwrite)",
                        path.display()
                    );
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, default_config_toml())?;
                println!("wrote default config to {}", path.display());
            }
        },
        Some(Commands::Ctl { session, json, cmd }) => {
            let (method, params) = match cmd {
                CtlCmd::Split { down } => (
                    "pane.split",
                    serde_json::json!({
                        "session": session,
                        "axis": if down { "down" } else { "right" }
                    }),
                ),
                CtlCmd::NewTab => ("tab.new", serde_json::json!({ "session": session })),
                CtlCmd::RenameTab { name } => (
                    "tab.rename",
                    serde_json::json!({ "session": session, "name": name }),
                ),
                CtlCmd::SetCwd { path } => {
                    let pane_id = if session.is_none() {
                        std::env::var("PANEO_PANE")
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                    } else {
                        None
                    };
                    let base_dir = std::env::current_dir()
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned());
                    (
                        "pane.set_cwd",
                        serde_json::json!({
                            "session": session,
                            "pane_id": pane_id,
                            "path": path,
                            "base_dir": base_dir,
                        }),
                    )
                }
                CtlCmd::SendKeys { text } => (
                    "pane.send_keys",
                    serde_json::json!({ "session": session, "keys": text }),
                ),
                CtlCmd::Action { name } => (
                    "action.run",
                    serde_json::json!({ "session": session, "action": name }),
                ),
                CtlCmd::ReloadConfig => ("config.reload", serde_json::json!({})),
                CtlCmd::ReloadServer { binary } => {
                    let bin = resolve_current_binary(binary)?;
                    (
                        "server.reload",
                        serde_json::json!({ "binary_path": bin.to_string_lossy() }),
                    )
                }
                CtlCmd::Ping => ("server.ping", serde_json::json!({})),
            };
            let res = rpc_call(&socket, method, params).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("ok");
            }
        }
    }

    Ok(())
}

fn print_saved_recording(saved: &SavedReportInfo) {
    println!(
        "saved bug report to {} ({} events, {:.2}s, {:.1} KB{})",
        saved.path.display(),
        saved.event_count,
        saved.duration_ms as f64 / 1000.0,
        saved.bytes_written as f64 / 1024.0,
        if saved.truncated { ", truncated" } else { "" },
    );
    if saved.include_pty_output {
        println!(
            "note: includes terminal output and keystrokes from '{}'; review with `paneo record inspect {}` before sharing publicly (or use --no-pty-output for metadata only).",
            saved.session_name,
            saved.path.display()
        );
    } else {
        println!(
            "inspect summary with: paneo record inspect {}",
            saved.path.display()
        );
    }
}

async fn run_record(
    socket: &Path,
    top_session: Option<String>,
    top_output: Option<PathBuf>,
    top_note: Option<String>,
    top_no_pty: bool,
    cmd: Option<RecordCmd>,
) -> Result<()> {
    match cmd {
        Some(RecordCmd::List) => {
            let entries = list_saved_recordings();
            if entries.is_empty() {
                println!(
                    "no saved recordings found in {}",
                    default_recordings_dir().display()
                );
                return Ok(());
            }
            for e in entries {
                println!("{:>8.1} KB  {}", e.size_bytes as f64 / 1024.0, e.path.display());
            }
            return Ok(());
        }
        Some(RecordCmd::Inspect { file }) => {
            let report = load_report(&file)?;
            print!("{}", format_report_summary(&report));
            return Ok(());
        }
        _ => {}
    }

    if UnixStream::connect(socket).await.is_err() {
        bail!("no running paneo daemon found (run `paneo` to start a session)");
    }

    let env_pane_id = |sess: &Option<String>| {
        if sess.is_none() {
            std::env::var("PANEO_PANE")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
        } else {
            None
        }
    };

    let resolve_output_path = |p: Option<PathBuf>| -> Option<String> {
        let path = p?;
        let abs = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&path))
                .unwrap_or(path)
        };
        Some(abs.to_string_lossy().into_owned())
    };

    match cmd {
        None => {
            // Toggle: if currently recording, stop and save; otherwise start recording.
            let status = rpc_call(socket, "record.status", serde_json::json!({})).await?;
            if status["recording"].as_bool() == Some(true) {
                let res =
                    rpc_call(socket, "record.stop", serde_json::json!({ "note": top_note }))
                        .await?;
                let saved: SavedReportInfo = serde_json::from_value(res)?;
                print_saved_recording(&saved);
            } else {
                let pane_id = env_pane_id(&top_session);
                let res = rpc_call(
                    socket,
                    "record.start",
                    serde_json::json!({
                        "session": top_session,
                        "pane_id": pane_id,
                        "output": resolve_output_path(top_output),
                        "note": top_note,
                        "include_pty_output": !top_no_pty,
                    }),
                )
                .await?;
                let sname = res["session"].as_str().unwrap_or("main");
                let path = res["path"].as_str().unwrap_or("");
                let leader = configured_leader_label();
                println!("recording session '{sname}' -> {path}");
                println!(
                    "reproduce the issue, then run `paneo record stop` (or {leader} -> Record session)"
                );
            }
        }
        Some(RecordCmd::Start {
            session,
            output,
            note,
            no_pty_output,
        }) => {
            let eff_session = session.or(top_session);
            let eff_output = output.or(top_output);
            let eff_note = note.or(top_note);
            let include_pty = !(no_pty_output || top_no_pty);
            let pane_id = env_pane_id(&eff_session);
            let res = rpc_call(
                socket,
                "record.start",
                serde_json::json!({
                    "session": eff_session,
                    "pane_id": pane_id,
                    "output": resolve_output_path(eff_output),
                    "note": eff_note,
                    "include_pty_output": include_pty,
                }),
            )
            .await?;
            let sname = res["session"].as_str().unwrap_or("main");
            let path = res["path"].as_str().unwrap_or("");
            let leader = configured_leader_label();
            println!("recording session '{sname}' -> {path}");
            println!(
                "reproduce the issue, then run `paneo record stop --note \"what happened\"` (or {leader} -> Record session)"
            );
        }
        Some(RecordCmd::Stop { note }) => {
            let eff_note = note.or(top_note);
            let res =
                rpc_call(socket, "record.stop", serde_json::json!({ "note": eff_note })).await?;
            let saved: SavedReportInfo = serde_json::from_value(res)?;
            print_saved_recording(&saved);
        }
        Some(RecordCmd::Note { text }) => {
            let res =
                rpc_call(socket, "record.note", serde_json::json!({ "text": text })).await?;
            let t_ms = res["t_ms"].as_u64().unwrap_or(0);
            println!("added note at +{:.2}s", t_ms as f64 / 1000.0);
        }
        Some(RecordCmd::Status) => {
            let res = rpc_call(socket, "record.status", serde_json::json!({})).await?;
            if res["recording"].as_bool() == Some(true) {
                let sname = res["session"].as_str().unwrap_or("main");
                let dur = res["duration_ms"].as_u64().unwrap_or(0) as f64 / 1000.0;
                let events = res["event_count"].as_u64().unwrap_or(0);
                let path = res["path"].as_str().unwrap_or("");
                println!("recording session '{sname}' ({dur:.1}s, {events} events) -> {path}");
            } else {
                println!("not currently recording");
            }
        }
        Some(RecordCmd::List | RecordCmd::Inspect { .. }) => unreachable!(),
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_grab(
    socket: &Path,
    pid: Option<u32>,
    session: Option<String>,
    new_session: bool,
    tab: bool,
    force_split: bool,
    down: bool,
    detached: bool,
    show_all: bool,
    force_sudo: bool,
) -> Result<()> {
    let Some(target_pid) = pid else {
        let procs = repty::list_grabbable_processes(show_all);
        let mut out = std::io::stdout().lock();
        if procs.is_empty() {
            let _ = writeln!(
                out,
                "no foreground terminal apps found outside paneo (pass --all to see everything)"
            );
            return Ok(());
        }
        let _ = writeln!(
            out,
            "{:<8} {:<28} {:<7} {:<11} COMMAND",
            "PID", "DIR", "AGE", "TTY"
        );
        for p in procs {
            let tty = p.tty_path.as_deref().unwrap_or("-");
            let dir_raw = p
                .cwd
                .as_deref()
                .map(repty::shorten_home)
                .unwrap_or_else(|| "-".to_string());
            let dir = if dir_raw.chars().count() > 27 {
                let tail: String = dir_raw
                    .chars()
                    .rev()
                    .take(26)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                format!("…{tail}")
            } else {
                dir_raw
            };
            let age = repty::format_age(p.age_secs);
            let single_line: String = p.cmdline.split_whitespace().collect::<Vec<_>>().join(" ");
            let cmd = if single_line.chars().count() > 54 {
                let prefix: String = single_line.chars().take(53).collect();
                format!("{prefix}…")
            } else {
                single_line
            };
            if writeln!(out, "{:<8} {:<28} {:<7} {:<11} {}", p.pid, dir, age, tty, cmd).is_err() {
                return Ok(());
            }
        }
        let _ = writeln!(
            out,
            "\nRun `paneo grab <PID>` to move a process into paneo (or `paneo grab --all` for all TTY processes)."
        );
        return Ok(());
    };

    let info = repty::inspect_process(target_pid)?;
    if info.state == 'Z' {
        bail!(
            "process {target_pid} ({}) is a zombie and has already exited",
            info.comm
        );
    }

    let mut use_sudo = false;
    if !repty::can_ptrace_directly(target_pid) {
        let scope = repty::yama_ptrace_scope();
        let exe = resolve_current_binary(None).unwrap_or_else(|_| PathBuf::from("paneo"));
        if force_sudo {
            use_sudo = true;
        } else if std::io::stdin().is_terminal() {
            eprintln!(
                "[paneo] Linux kernel.yama.ptrace_scope={scope} blocks attaching to non-child process {target_pid} ({}).",
                info.comm
            );
            eprintln!(
                "        Tip: for passwordless grabs in the future, run:\n        sudo setcap cap_sys_ptrace=ep {}",
                exe.display()
            );
            eprint!("Retry privileged attach with sudo? [Y/n] ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            let trimmed = answer.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes") {
                use_sudo = true;
            } else {
                bail!("aborted process transfer");
            }
        } else {
            bail!(
                "kernel.yama.ptrace_scope={scope} blocks attaching to PID {target_pid} ({}); pass --sudo or grant cap_sys_ptrace=ep to {}",
                info.comm,
                exe.display()
            );
        }
    }

    ensure_daemon_running(socket).await?;

    let (cols, rows) = current_tty_size().unwrap_or((120, 40));
    let caller_pane_id = std::env::var("PANEO_PANE")
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    let inside_paneo = std::env::var_os("PANEO").is_some();

    // Step 1: Ask daemon to allocate a raw PTY pair WITHOUT touching layout or stealing focus yet.
    let begin = rpc_call(
        socket,
        "pane.adopt_begin",
        serde_json::json!({
            "session": session,
            "new_session": new_session,
            "new_tab": tab,
            "split": force_split,
            "axis": if down { "down" } else { "right" },
            "caller_pane_id": caller_pane_id,
            "title": info.comm,
            "cwd": info.cwd,
            "cols": cols,
            "rows": rows,
        }),
    )
    .await?;

    let adopt_id = begin["adopt_id"]
        .as_u64()
        .context("daemon did not return adopt_id")?;
    let slave_path = begin["slave_path"]
        .as_str()
        .context("daemon did not return slave_path")?
        .to_string();

    // Step 2: Perform the ptrace PTY transfer (sudo prompts right in the user's focused shell!).
    let transfer_res: Result<()> = if use_sudo {
        let exe = resolve_current_binary(None)?;
        let status = Command::new("sudo")
            .arg(&exe)
            .arg("__repty")
            .arg(target_pid.to_string())
            .arg(&slave_path)
            .status()
            .context("failed to invoke sudo for ptrace PTY transfer")?;
        if status.success() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "privileged PTY transfer failed with status {status}"
            ))
        }
    } else {
        repty::repty_process(target_pid, &slave_path).map(|report| {
            if !report.migrated_ctty {
                eprintln!(
                    "[paneo] note: redirected terminal fds {:?} (controlling terminal kept by existing session)",
                    report.redirected_fds
                );
            }
        })
    };

    if let Err(err) = transfer_res {
        let _ = rpc_call(
            socket,
            "pane.adopt_abort",
            serde_json::json!({ "adopt_id": adopt_id }),
        )
        .await;
        return Err(err);
    }

    // Step 3: Insert the adopted pane into the session/layout and trigger SIGWINCH repaint!
    let finish = rpc_call(
        socket,
        "pane.adopt_finish",
        serde_json::json!({
            "adopt_id": adopt_id,
            "pid": target_pid,
            "title": info.comm,
            "cwd": info.cwd,
        }),
    )
    .await?;

    let target_session = finish["session"]
        .as_str()
        .unwrap_or("main")
        .to_string();
    let pane_id = finish["pane_id"].as_u64().unwrap_or(0);

    if detached || inside_paneo {
        println!(
            "transferred PID {target_pid} ({}) into session '{target_session}' (pane {pane_id})",
            info.comm
        );
        if inside_paneo && (new_session || session.is_some()) {
            let leader = configured_leader_label();
            println!("hint: switch to it via {leader} -> Switch session, or `paneo attach {target_session}`");
        }
        return Ok(());
    }

    attach_and_handle_reexec(socket, Some(target_session), false).await
}

fn current_tty_size() -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        Some((ws.ws_col, ws.ws_row))
    } else {
        None
    }
}

async fn attach_and_handle_reexec(
    socket: &Path,
    session: Option<String>,
    create_if_missing: bool,
) -> Result<()> {
    let launch_cwd = std::env::var("PANEO_LAUNCH_CWD")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });
    match run_attach(socket, session, create_if_missing).await? {
        AttachOutcome::Detached(Some(reason)) => {
            eprintln!("[paneo] {reason}");
            Ok(())
        }
        AttachOutcome::Detached(None) => Ok(()),
        AttachOutcome::Reexec {
            binary_path,
            session_name,
        } => {
            // Wait briefly for the newly exec'd daemon to answer ping, then exec into the updated binary.
            tokio::time::sleep(Duration::from_millis(60)).await;
            wait_for_daemon_ping(socket, Duration::from_secs(5)).await?;
            let mut cmd = Command::new(&binary_path);
            cmd.arg("--socket")
                .arg(socket)
                .arg("attach")
                .arg("--")
                .arg(&session_name);
            if let Some(dir) = &launch_cwd {
                cmd.env("PANEO_LAUNCH_CWD", dir);
            }
            let err = cmd.exec();
            Err(anyhow::Error::new(err)
                .context(format!("failed to re-exec client binary '{binary_path}'")))
        }
    }
}

fn resolve_current_binary(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let raw = if let Some(p) = explicit {
        p
    } else {
        let exe = std::env::current_exe().context("failed to resolve current paneo binary")?;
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
            .context("failed to resolve current directory for binary path")?
            .join(raw)
    };
    if !path.is_file() {
        bail!("paneo binary not found at {}", path.display());
    }
    Ok(path)
}

async fn trigger_hot_reload(socket: &Path, explicit_binary: Option<PathBuf>) -> Result<()> {
    if UnixStream::connect(socket).await.is_err() {
        bail!("no running paneo daemon found on {}", socket.display());
    }
    let bin = resolve_current_binary(explicit_binary)?;
    let res = rpc_call(
        socket,
        "server.reload",
        serde_json::json!({ "binary_path": bin.to_string_lossy() }),
    )
    .await;

    match res {
        Ok(_) => {
            tokio::time::sleep(Duration::from_millis(80)).await;
            wait_for_daemon_ping(socket, Duration::from_secs(5)).await?;
            println!(
                "paneo server hot-reloaded using {} (active sessions preserved)",
                bin.display()
            );
            Ok(())
        }
        Err(e) if e.to_string().contains("unknown method 'server.reload'") => {
            bail!(
                "the running paneo daemon predates hot-reload support; restart it once with `paneo kill-server && paneo`, and all future updates will reload live"
            );
        }
        Err(e) => Err(e),
    }
}

fn run_upgrade_install(explicit_path: Option<&Path>) -> Result<PathBuf> {
    let current = resolve_current_binary(None)?;
    // Infer install root from binary location (e.g. ~/.local/bin/paneo -> ~/.local).
    let install_root = current
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "bin"))
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);

    let local_source = if let Some(p) = explicit_path {
        Some(p.to_path_buf())
    } else {
        let cwd_toml = Path::new("Cargo.toml");
        if cwd_toml.is_file()
            && std::fs::read_to_string(cwd_toml)
                .is_ok_and(|c| c.contains("name = \"paneo\""))
        {
            Some(std::env::current_dir()?)
        } else {
            None
        }
    };

    let has_cargo = Command::new("cargo")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    let mut cmd = if has_cargo {
        Command::new("cargo")
    } else {
        let mut m = Command::new("mise");
        m.arg("exec").arg("--").arg("cargo");
        m
    };

    cmd.arg("install").arg("--force");
    if let Some(dir) = &local_source {
        cmd.arg("--path").arg(dir);
    } else {
        cmd.arg("--git").arg("https://github.com/jukefr/paneo.git");
    }
    if let Some(root) = &install_root {
        cmd.arg("--root").arg(root);
    }

    let status = cmd
        .status()
        .context("failed to run cargo install during upgrade")?;
    if !status.success() {
        bail!("cargo install failed with status {status}");
    }

    Ok(if let Some(root) = install_root {
        root.join("bin").join("paneo")
    } else {
        current
    })
}

async fn wait_for_daemon_ping(socket: &Path, timeout: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if rpc_call(socket, "server.ping", serde_json::json!({}))
            .await
            .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bail!(
        "timed out waiting for reloaded paneo daemon on {}",
        socket.display()
    );
}

fn configured_leader_label() -> String {
    Config::load_default()
        .map(|cfg| cfg.keys.leader_label)
        .unwrap_or_else(|_| Config::default().keys.leader_label)
}

async fn ensure_daemon_running(socket: &Path) -> Result<()> {
    if UnixStream::connect(socket).await.is_ok() {
        return Ok(());
    }

    let exe = resolve_current_binary(None)?;
    let mut cmd = Command::new(exe);
    cmd.arg("--socket")
        .arg(socket)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Detach daemon into its own session so terminal SIGHUP does not kill background shells.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("failed to auto-spawn paneo daemon")?;

    for _ in 0..80 {
        if UnixStream::connect(socket).await.is_ok() {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .context("failed to check paneo daemon startup status")?
        {
            // One final connect check in case a racing daemon bound the socket first.
            if UnixStream::connect(socket).await.is_ok() {
                return Ok(());
            }
            bail!(
                "paneo daemon exited during startup ({status}) for socket {}",
                socket.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    bail!(
        "timed out waiting for paneo daemon on {}",
        socket.display()
    );
}

fn build_completion_script(shell: Shell) -> String {
    let mut cmd = Cli::command();
    let mut buf = Vec::new();
    clap_complete::generate(shell, &mut cmd, "paneo", &mut buf);
    let mut script = String::from_utf8_lossy(&buf).into_owned();

    match shell {
        Shell::Bash => {
            script.push_str(
                r#"
# Dynamic session and action completion wrapper for paneo
_paneo_dynamic() {
    local cur="${COMP_WORDS[COMP_CWORD]}"
    local prev=""
    if (( COMP_CWORD > 0 )); then
        prev="${COMP_WORDS[COMP_CWORD-1]}"
    fi

    local sub=""
    local sock_args=()
    local i=1
    while (( i < COMP_CWORD )); do
        if [[ "${COMP_WORDS[i]}" == "--socket" && $((i + 1)) -lt COMP_CWORD ]]; then
            sock_args=(--socket "${COMP_WORDS[i+1]}")
            (( i += 2 ))
            continue
        fi
        if [[ -z "$sub" && "${COMP_WORDS[i]}" != -* ]]; then
            sub="${COMP_WORDS[i]}"
        fi
        (( i += 1 ))
    done

    if [[ "$cur" != -* ]]; then
        if [[ "$sub" == "attach" || "$sub" == "a" || "$sub" == "kill" ]]; then
            if [[ "$prev" == "attach" || "$prev" == "a" || "$prev" == "kill" ]]; then
                local sessions
                sessions=$(paneo "${sock_args[@]}" __complete sessions 2>/dev/null)
                if [[ -n "$sessions" ]]; then
                    COMPREPLY=( $(compgen -W "$sessions" -- "$cur") )
                    return 0
                fi
            fi
        elif [[ ( "$sub" == "ctl" || "$sub" == "grab" || "$sub" == "adopt" || "$sub" == "take" || "$sub" == "cwd" || "$sub" == "cd" || "$sub" == "record" ) && ( "$prev" == "-s" || "$prev" == "--session" ) ]]; then
            local sessions
            sessions=$(paneo "${sock_args[@]}" __complete sessions 2>/dev/null)
            if [[ -n "$sessions" ]]; then
                COMPREPLY=( $(compgen -W "$sessions" -- "$cur") )
                return 0
            fi
        elif [[ "$sub" == "grab" || "$sub" == "adopt" || "$sub" == "take" ]]; then
            if [[ "$prev" == "grab" || "$prev" == "adopt" || "$prev" == "take" ]]; then
                local pids
                pids=$(paneo __complete pids 2>/dev/null)
                if [[ -n "$pids" ]]; then
                    COMPREPLY=( $(compgen -W "$pids" -- "$cur") )
                    return 0
                fi
            fi
        elif [[ "$sub" == "ctl" && "$prev" == "action" ]]; then
            local actions
            actions=$(paneo __complete actions 2>/dev/null)
            COMPREPLY=( $(compgen -W "$actions" -- "$cur") )
            return 0
        fi
    fi

    _paneo "$@"
}
if [[ "${BASH_VERSINFO[0]}" -eq 4 && "${BASH_VERSINFO[1]}" -ge 4 || "${BASH_VERSINFO[0]}" -gt 4 ]]; then
    complete -F _paneo_dynamic -o nosort -o bashdefault -o default paneo
else
    complete -F _paneo_dynamic -o bashdefault -o default paneo
fi
"#,
            );
        }
        Shell::Fish => {
            script.push_str(
                r#"
# Dynamic live session and action completions
complete -c paneo -n "__fish_seen_subcommand_from attach a kill" -f -a "(paneo __complete sessions 2>/dev/null)"
complete -c paneo -n "__fish_seen_subcommand_from grab adopt take" -f -a "(paneo __complete pids 2>/dev/null)"
complete -c paneo -n "__fish_seen_subcommand_from ctl; and __fish_seen_subcommand_from action" -f -a "(paneo __complete actions 2>/dev/null)"
"#,
            );
        }
        _ => {}
    }

    script
}

fn install_completion_script(shell: Shell, script: &str) -> Result<PathBuf> {
    let path = match shell {
        Shell::Bash => dirs::data_local_dir()
            .context("could not determine XDG data directory")?
            .join("bash-completion")
            .join("completions")
            .join("paneo"),
        Shell::Fish => dirs::config_dir()
            .context("could not determine XDG config directory")?
            .join("fish")
            .join("completions")
            .join("paneo.fish"),
        Shell::Zsh => dirs::data_local_dir()
            .context("could not determine XDG data directory")?
            .join("zsh")
            .join("site-functions")
            .join("_paneo"),
        other => bail!(
            "--install is only supported for bash, zsh, and fish; pipe `paneo completions {other}` into your shell config"
        ),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, script)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_current_binary_absolutizes_relative_paths() {
        let cur = std::env::current_exe().unwrap();
        if let Ok(cwd) = std::env::current_dir()
            && let Ok(rel) = cur.strip_prefix(&cwd)
        {
            let resolved = resolve_current_binary(Some(rel.to_path_buf())).unwrap();
            assert!(
                resolved.is_absolute(),
                "expected absolute path, got {}",
                resolved.display()
            );
            assert_eq!(resolved, cur);
        }
    }
}
