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

async fn attach_and_handle_reexec(
    socket: &Path,
    session: Option<String>,
    create_if_missing: bool,
) -> Result<()> {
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
            let err = Command::new(&binary_path)
                .arg("--socket")
                .arg(socket)
                .arg("attach")
                .arg(&session_name)
                .exec();
            Err(anyhow::Error::new(err)
                .context(format!("failed to re-exec client binary '{binary_path}'")))
        }
    }
}

fn resolve_current_binary(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let path = if let Some(p) = explicit {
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
        elif [[ "$sub" == "ctl" && ( "$prev" == "-s" || "$prev" == "--session" ) ]]; then
            local sessions
            sessions=$(paneo "${sock_args[@]}" __complete sessions 2>/dev/null)
            if [[ -n "$sessions" ]]; then
                COMPREPLY=( $(compgen -W "$sessions" -- "$cur") )
                return 0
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

unsafe extern "C" {
    #[link_name = "setsid"]
    fn libc_setsid() -> i32;
}
