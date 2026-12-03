use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use paneo_protocol::{PaneId, Size};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::ServerEvent;

pub struct PtyHandle {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
}

impl PtyHandle {
    pub fn spawn(
        pane_id: PaneId,
        size: Size,
        shell: &str,
        cwd: Option<&str>,
        socket_path: &Path,
        event_tx: mpsc::Sender<ServerEvent>,
    ) -> Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: size.rows.max(1),
                cols: size.cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open PTY pair")?;

        let mut cmd = CommandBuilder::new(shell);
        if let Some(dir) = cwd
            && Path::new(dir).is_dir()
        {
            cmd.cwd(dir);
        } else if let Ok(current) = std::env::current_dir() {
            cmd.cwd(current);
        }

        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("PANEO", "1");
        cmd.env("PANEO_PANE", pane_id.to_string());
        cmd.env("PANEO_SOCKET", socket_path.to_string_lossy().as_ref());

        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn shell '{shell}'"))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to take PTY writer")?;

        let child_arc: Arc<Mutex<Box<dyn Child + Send + Sync>>> = Arc::new(Mutex::new(child));
        let child_wait = Arc::clone(&child_arc);

        std::thread::Builder::new()
            .name(format!("paneo-pty-{pane_id}"))
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if event_tx
                                .blocking_send(ServerEvent::PtyOutput {
                                    pane_id,
                                    bytes: buf[..n].to_vec(),
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            debug!("PTY {pane_id} read ended: {e}");
                            break;
                        }
                    }
                }
                if let Ok(mut guard) = child_wait.lock() {
                    let _ = guard.wait();
                }
                let _ = event_tx.blocking_send(ServerEvent::PtyExited { pane_id });
            })
            .context("failed to spawn PTY reader thread")?;

        Ok(Self {
            master: pair.master,
            writer,
            child: child_arc,
        })
    }

    pub fn write_all(&mut self, bytes: &[u8]) {
        if let Err(e) = self.writer.write_all(bytes) {
            warn!("PTY write failed: {e}");
        } else {
            let _ = self.writer.flush();
        }
    }

    pub fn resize(&self, size: Size) {
        let _ = self.master.resize(PtySize {
            rows: size.rows.max(1),
            cols: size.cols.max(2),
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    pub fn kill(self) {
        let Self {
            master,
            writer,
            child,
        } = self;
        drop(writer);
        drop(master);
        if let Ok(mut guard) = child.lock() {
            let _ = guard.kill();
            let _ = guard.wait();
        }
    }
}
