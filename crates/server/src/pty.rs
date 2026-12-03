use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use paneo_protocol::{PaneId, Size};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::ServerEvent;

/// Open a fresh raw PTY pair `(master_fd, keeper_slave, slave_path)` for process adoption
/// before inserting the pane into the layout (so `sudo` prompts never lose focus).
pub fn open_raw_pty_pair() -> Result<(RawFd, File, String)> {
    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_fd < 0 {
        return Err(std::io::Error::last_os_error()).context("posix_openpt failed");
    }

    let setup = (|| -> Result<(File, String)> {
        if unsafe { libc::grantpt(master_fd) } != 0 {
            return Err(std::io::Error::last_os_error()).context("grantpt failed");
        }
        if unsafe { libc::unlockpt(master_fd) } != 0 {
            return Err(std::io::Error::last_os_error()).context("unlockpt failed");
        }

        let mut name_buf = [0i8; 256];
        if unsafe { libc::ptsname_r(master_fd, name_buf.as_mut_ptr(), name_buf.len()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("ptsname_r failed");
        }
        let cstr = unsafe { std::ffi::CStr::from_ptr(name_buf.as_ptr()) };
        let slave_path = cstr
            .to_str()
            .context("ptsname_r returned non-UTF-8 slave path")?
            .to_string();

        let slave_fd = unsafe {
            libc::open(
                cstr.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave_fd < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to open PTY slave {slave_path}"));
        }
        let keeper_slave = unsafe { File::from_raw_fd(slave_fd) };
        Ok((keeper_slave, slave_path))
    })();

    match setup {
        Ok((keeper_slave, slave_path)) => Ok((master_fd, keeper_slave, slave_path)),
        Err(e) => {
            unsafe {
                libc::close(master_fd);
            }
            Err(e)
        }
    }
}

pub fn set_cloexec(fd: RawFd, cloexec: bool) -> std::io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let new_flags = if cloexec {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        if libc::fcntl(fd, libc::F_SETFD, new_flags) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

enum PtyInner {
    Spawned {
        master: Box<dyn MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
        pid: Option<u32>,
    },
    Adopted {
        file: File,
        pid: Option<u32>,
    },
}

pub struct PtyHandle {
    inner: PtyInner,
}

impl PtyHandle {
    pub(crate) fn spawn(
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
        cmd.env_remove("PANEO_LAUNCH_CWD");

        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn shell '{shell}'"))?;
        let pid = child.process_id();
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
            inner: PtyInner::Spawned {
                master: pair.master,
                writer,
                child: child_arc,
                pid,
            },
        })
    }

    /// Adopt an open PTY master fd inherited across `execv` hot-reload.
    pub(crate) fn adopt(
        pane_id: PaneId,
        master_fd: RawFd,
        pid: Option<u32>,
        size: Size,
        event_tx: mpsc::Sender<ServerEvent>,
    ) -> Result<Self> {
        // Re-enable FD_CLOEXEC immediately so future child shells do not inherit this master fd.
        set_cloexec(master_fd, true)
            .with_context(|| format!("failed to set FD_CLOEXEC on inherited PTY fd {master_fd}"))?;

        let file = unsafe { File::from_raw_fd(master_fd) };
        let mut reader = file
            .try_clone()
            .with_context(|| format!("failed to clone inherited PTY fd {master_fd}"))?;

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
                            debug!("inherited PTY {pane_id} read ended: {e}");
                            break;
                        }
                    }
                }
                if let Some(child_pid) = pid {
                    unsafe {
                        let mut status: libc::c_int = 0;
                        let _ = libc::waitpid(child_pid as libc::pid_t, &mut status, libc::WNOHANG);
                    }
                }
                let _ = event_tx.blocking_send(ServerEvent::PtyExited { pane_id });
            })
            .context("failed to spawn reader thread for adopted PTY")?;

        let handle = Self {
            inner: PtyInner::Adopted { file, pid },
        };
        // Trigger SIGWINCH so full-screen TUIs (Neovim, btop, etc.) repaint cleanly.
        handle.resize(size);
        Ok(handle)
    }

    pub fn set_adopted_pid(&mut self, new_pid: u32, size: Size) {
        if let PtyInner::Adopted { pid, .. } = &mut self.inner {
            *pid = Some(new_pid);
        }
        // Apply current pane dimensions and nudge the adopted process to repaint.
        self.resize(size);
        unsafe {
            let p = new_pid as libc::pid_t;
            let _ = libc::kill(p, libc::SIGWINCH);
            let pgid = libc::getpgid(p);
            if pgid > 0 && pgid != p {
                let _ = libc::kill(-pgid, libc::SIGWINCH);
            }
        }
    }

    pub fn prepare_for_exec(&self) -> Option<(RawFd, Option<u32>)> {
        let (fd, pid) = match &self.inner {
            PtyInner::Spawned { master, pid, .. } => (master.as_raw_fd()?, *pid),
            PtyInner::Adopted { file, pid } => (file.as_raw_fd(), *pid),
        };
        if let Err(e) = set_cloexec(fd, false) {
            warn!("failed to clear FD_CLOEXEC on PTY fd {fd}: {e}");
            return None;
        }
        Some((fd, pid))
    }

    pub fn restore_cloexec(&self) {
        let fd = match &self.inner {
            PtyInner::Spawned { master, .. } => master.as_raw_fd(),
            PtyInner::Adopted { file, .. } => Some(file.as_raw_fd()),
        };
        if let Some(fd) = fd {
            let _ = set_cloexec(fd, true);
        }
    }

    pub fn write_all(&mut self, bytes: &[u8]) {
        let res = match &mut self.inner {
            PtyInner::Spawned { writer, .. } => writer.write_all(bytes).and_then(|_| writer.flush()),
            PtyInner::Adopted { file, .. } => file.write_all(bytes).and_then(|_| file.flush()),
        };
        if let Err(e) = res {
            warn!("PTY write failed: {e}");
        }
    }

    pub fn resize(&self, size: Size) {
        let rows = size.rows.max(1);
        let cols = size.cols.max(2);
        match &self.inner {
            PtyInner::Spawned { master, .. } => {
                let _ = master.resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
            PtyInner::Adopted { file, pid } => {
                let ws = libc::winsize {
                    ws_row: rows,
                    ws_col: cols,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                unsafe {
                    let _ = libc::ioctl(file.as_raw_fd(), libc::TIOCSWINSZ, &ws);
                    // Also explicitly notify the adopted process (and its pgrp) with SIGWINCH
                    // so resizing or closing a neighboring split always triggers a redraw even
                    // if the process could not acquire TIOCSCTTY.
                    if let Some(child_pid) = *pid {
                        let p = child_pid as libc::pid_t;
                        let _ = libc::kill(p, libc::SIGWINCH);
                        let pgid = libc::getpgid(p);
                        if pgid > 0 && pgid != p {
                            let _ = libc::kill(-pgid, libc::SIGWINCH);
                        }
                    }
                }
            }
        }
    }

    /// Query the kernel's current PTY window size (`TIOCGWINSZ`) for diagnostics/recording.
    pub fn winsize(&self) -> Option<Size> {
        let fd = match &self.inner {
            PtyInner::Spawned { master, .. } => master.as_raw_fd()?,
            PtyInner::Adopted { file, .. } => file.as_raw_fd(),
        };
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            Some(Size {
                cols: ws.ws_col,
                rows: ws.ws_row,
            })
        } else {
            None
        }
    }

    /// Query the live working directory of the foreground process (or shell) on this PTY.
    pub fn current_cwd(&self) -> Option<String> {
        let (master_fd, shell_pid) = match &self.inner {
            PtyInner::Spawned { master, pid, .. } => (master.as_raw_fd(), *pid),
            PtyInner::Adopted { file, pid } => (Some(file.as_raw_fd()), *pid),
        };
        if let Some(fd) = master_fd {
            let fg_pgrp = unsafe { libc::tcgetpgrp(fd) };
            if fg_pgrp > 0
                && let Some(dir) = read_proc_cwd(fg_pgrp as u32)
            {
                return Some(dir);
            }
        }
        shell_pid.and_then(read_proc_cwd)
    }

    pub fn kill(self) {
        match self.inner {
            PtyInner::Spawned {
                master,
                writer,
                child,
                ..
            } => {
                drop(writer);
                drop(master);
                if let Ok(mut guard) = child.lock() {
                    let _ = guard.kill();
                    let _ = guard.wait();
                }
            }
            PtyInner::Adopted { file, pid } => {
                drop(file);
                if let Some(child_pid) = pid {
                    unsafe {
                        let _ = libc::kill(child_pid as libc::pid_t, libc::SIGKILL);
                        let mut status: libc::c_int = 0;
                        let _ = libc::waitpid(child_pid as libc::pid_t, &mut status, 0);
                    }
                }
            }
        }
    }
}

fn read_proc_cwd(pid: u32) -> Option<String> {
    let path = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    if path.is_dir() {
        Some(path.to_string_lossy().into_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pty_current_cwd_tracks_cd_via_proc() {
        let (tx, _rx) = mpsc::channel(64);
        let mut handle = PtyHandle::spawn(
            1,
            Size { cols: 80, rows: 24 },
            "/bin/sh",
            Some("/"),
            Path::new("/tmp/paneo-cwd-test.sock"),
            tx,
        )
        .expect("spawn sh");

        handle.write_all(b"cd /tmp\n");
        let mut saw_tmp = false;
        for _ in 0..40 {
            if handle.current_cwd().as_deref() == Some("/tmp") {
                saw_tmp = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        handle.kill();
        assert!(saw_tmp, "expected PtyHandle::current_cwd() to observe /tmp");
    }
}
