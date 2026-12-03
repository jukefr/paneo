use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use paneo_client::{rpc_call, run_attach};
use paneo_config::{Config, default_config_toml};
use paneo_protocol::SessionSummary;
use paneo_server::{default_socket_path, run_server};
use tokio::net::UnixStream;

#[derive(Parser)]
#[command(
    name = "paneo",
    version,
    about = "A modern terminal multiplexer with floating panes, a command palette, and collision-free keybindings."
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
    /// Run the background multiplexer daemon in the foreground.
    Daemon,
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
    /// Send literal keystrokes to the active pane.
    SendKeys { text: String },
    /// Execute any named paneo action (e.g. toggle_float, toggle_zoom, reload_config).
    Action { name: String },
    /// Hot-reload ~/.config/paneo/config.toml across attached clients.
    ReloadConfig,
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
            if let Some(reason) = run_attach(&socket, None, true).await? {
                eprintln!("[paneo] {reason}");
            }
        }
        Some(Commands::Daemon) => {
            run_server(socket).await?;
        }
        Some(Commands::New { name, detached }) => {
            ensure_daemon_running(&socket).await?;
            if detached {
                let cwd = std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned());
                let res = rpc_call(
                    &socket,
                    "session.new",
                    serde_json::json!({ "name": name, "cwd": cwd }),
                )
                .await?;
                let created = res["name"].as_str().unwrap_or("main");
                println!("created detached session '{created}'");
            } else if let Some(reason) = run_attach(&socket, name, true).await? {
                eprintln!("[paneo] {reason}");
            }
        }
        Some(Commands::Attach { name }) => {
            if UnixStream::connect(&socket).await.is_err() {
                bail!("no running paneo daemon found (run `paneo` to start a session)");
            }
            if let Some(reason) = run_attach(&socket, name, false).await? {
                eprintln!("[paneo] {reason}");
            }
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
        Some(Commands::KillServer) => {
            if UnixStream::connect(&socket).await.is_err() {
                println!("paneo daemon is not running");
                return Ok(());
            }
            let _ = rpc_call(&socket, "server.shutdown", serde_json::json!({})).await?;
            println!("paneo daemon stopped");
        }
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
                CtlCmd::SendKeys { text } => (
                    "pane.send_keys",
                    serde_json::json!({ "session": session, "keys": text }),
                ),
                CtlCmd::Action { name } => (
                    "action.run",
                    serde_json::json!({ "session": session, "action": name }),
                ),
                CtlCmd::ReloadConfig => ("config.reload", serde_json::json!({})),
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

async fn ensure_daemon_running(socket: &Path) -> Result<()> {
    if UnixStream::connect(socket).await.is_ok() {
        return Ok(());
    }

    let exe = std::env::current_exe().context("failed to resolve current paneo binary")?;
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
            if libc_setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn().context("failed to auto-spawn paneo daemon")?;

    for _ in 0..80 {
        if UnixStream::connect(socket).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    bail!(
        "timed out waiting for paneo daemon on {}",
        socket.display()
    );
}

unsafe extern "C" {
    #[link_name = "setsid"]
    fn libc_setsid() -> i32;
}
