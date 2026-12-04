use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{Context, Result};
use paneo_protocol::{PaneId, Size};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::ServerEvent;

/// Upper bound on queued outbound bytes per PTY while a pane is stopped/unresponsive (e.g. SIGSTOP/XOFF).
const MAX_QUEUED_PTY_WRITE_BYTES: usize = 4 * 1024 * 1024;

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

pub fn set_nonblocking(fd: RawFd, nonblocking: bool) -> std::io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let new_flags = if nonblocking {
            flags | libc::O_NONBLOCK
        } else {
            flags & !libc::O_NONBLOCK
        };
        if libc::fcntl(fd, libc::F_SETFL, new_flags) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn dup_cloexec_file(fd: RawFd) -> std::io::Result<File> {
    let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(dup_fd) })
}

fn read_pty_blocking(reader: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut saw_hup_only = false;
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if saw_hup_only {
                    return Ok(0);
                }
                let mut pfd = libc::pollfd {
                    fd: reader.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if (pfd.revents & libc::POLLNVAL) != 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EBADF));
                }
                saw_hup_only = (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0
                    && (pfd.revents & libc::POLLIN) == 0;
            }
            Err(e) => return Err(e),
        }
    }
}

#[derive(Default)]
struct WriteQueue {
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    closed: bool,
    paused: bool,
    parked: bool,
}

/// Asynchronous FIFO PTY writer backed by a non-blocking master fd and an `eventfd`-woken
/// background writer thread so a `SIGSTOP`'d or hung pane can never stall the Tokio event loop.
struct PtyWriter {
    pane_id: PaneId,
    queue: Arc<Mutex<WriteQueue>>,
    state_cv: Arc<Condvar>,
    wakeup: Arc<File>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PtyWriter {
    fn spawn(pane_id: PaneId, writer_file: File) -> Result<Self> {
        let efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if efd < 0 {
            return Err(std::io::Error::last_os_error()).context("failed to create PTY eventfd");
        }
        let wakeup = Arc::new(unsafe { File::from_raw_fd(efd) });
        let queue = Arc::new(Mutex::new(WriteQueue::default()));
        let state_cv = Arc::new(Condvar::new());

        let thread_queue = Arc::clone(&queue);
        let thread_cv = Arc::clone(&state_cv);
        let thread_wakeup = Arc::clone(&wakeup);
        let thread = std::thread::Builder::new()
            .name(format!("paneo-pty-w-{pane_id}"))
            .spawn(move || {
                pty_writer_loop(pane_id, writer_file, thread_queue, thread_cv, thread_wakeup)
            })
            .context("failed to spawn PTY writer thread")?;

        Ok(Self {
            pane_id,
            queue,
            state_cv,
            wakeup,
            thread: Some(thread),
        })
    }

    fn enqueue(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut notify = false;
        if let Ok(mut q) = self.queue.lock() {
            if q.closed {
                return;
            }
            if q.queued_bytes.saturating_add(bytes.len()) > MAX_QUEUED_PTY_WRITE_BYTES {
                warn!(
                    "PTY {} write queue full ({} bytes queued); dropping {} bytes",
                    self.pane_id,
                    q.queued_bytes,
                    bytes.len()
                );
                return;
            }
            q.queued_bytes += bytes.len();
            q.chunks.push_back(bytes.to_vec());
            notify = true;
        }
        if notify {
            signal_eventfd(&self.wakeup);
        }
    }

    /// Park the writer thread before clearing `O_NONBLOCK` on the shared PTY open file
    /// description (e.g. in `prepare_for_exec`) so it can never enter a blocking `write(2)`.
    fn pause(&self) {
        if let Ok(mut q) = self.queue.lock() {
            if q.closed {
                return;
            }
            q.paused = true;
            drop(q);
            signal_eventfd(&self.wakeup);
            if let Ok(mut q) = self.queue.lock() {
                while !q.parked && !q.closed {
                    let Ok(guard) = self.state_cv.wait(q) else {
                        break;
                    };
                    q = guard;
                }
            }
        }
    }

    /// Resume the writer thread after `O_NONBLOCK` has been restored (e.g. in `restore_cloexec`).
    fn resume(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.paused = false;
            self.state_cv.notify_all();
        }
        signal_eventfd(&self.wakeup);
    }

    fn shutdown(&mut self) {
        if let Ok(mut q) = self.queue.lock() {
            q.closed = true;
            q.paused = false;
            q.chunks.clear();
            q.queued_bytes = 0;
            self.state_cv.notify_all();
        }
        signal_eventfd(&self.wakeup);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PtyWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn signal_eventfd(efd: &File) {
    let one: u64 = 1;
    unsafe {
        let _ = libc::write(
            efd.as_raw_fd(),
            (&one as *const u64).cast::<libc::c_void>(),
            std::mem::size_of::<u64>(),
        );
    }
}

fn drain_eventfd(efd: &File) {
    let mut val: u64 = 0;
    unsafe {
        let _ = libc::read(
            efd.as_raw_fd(),
            (&mut val as *mut u64).cast::<libc::c_void>(),
            std::mem::size_of::<u64>(),
        );
    }
}

fn pty_writer_loop(
    pane_id: PaneId,
    writer_file: File,
    queue: Arc<Mutex<WriteQueue>>,
    state_cv: Arc<Condvar>,
    wakeup: Arc<File>,
) {
    let writer_fd = writer_file.as_raw_fd();
    let wakeup_fd = wakeup.as_raw_fd();
    let mut current: Option<(Vec<u8>, usize)> = None;

    loop {
        {
            let Ok(mut q) = queue.lock() else {
                break;
            };
            if q.closed {
                break;
            }
            if q.paused {
                q.parked = true;
                state_cv.notify_all();
                while q.paused && !q.closed {
                    let Ok(guard) = state_cv.wait(q) else {
                        return;
                    };
                    q = guard;
                }
                q.parked = false;
                if q.closed {
                    break;
                }
            }
        }

        if current.is_none() {
            let next = match queue.lock() {
                Ok(mut q) => {
                    if q.closed {
                        break;
                    }
                    if q.paused {
                        continue;
                    }
                    q.chunks.pop_front().map(|buf| (buf, 0usize))
                }
                Err(_) => break,
            };
            if let Some(item) = next {
                current = Some(item);
            } else {
                // Idle: sleep until a write, pause, or shutdown arrives on `wakeup_fd`.
                let mut pfd = libc::pollfd {
                    fd: wakeup_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                // Always drain BEFORE re-checking `queue` to prevent lost wakeups.
                drain_eventfd(&wakeup);
                continue;
            }
        }

        let Some((buf, pos)) = current.as_mut() else {
            continue;
        };

        let slice = &buf[*pos..];
        let rc = unsafe {
            libc::write(
                writer_fd,
                slice.as_ptr().cast::<libc::c_void>(),
                slice.len(),
            )
        };
        if rc > 0 {
            let written = rc as usize;
            *pos += written;
            if let Ok(mut q) = queue.lock() {
                if q.closed {
                    break;
                }
                q.queued_bytes = q.queued_bytes.saturating_sub(written);
            }
            if *pos >= buf.len() {
                current = None;
            }
            continue;
        }
        if rc == 0 {
            break;
        }

        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            // Kernel PTY buffer is full (e.g. child is SIGSTOP'd or paused with XOFF).
            // Wait until either the PTY becomes writable OR pause/shutdown wakes `wakeup_fd`.
            let mut keep_going = false;
            loop {
                let mut pfds = [
                    libc::pollfd {
                        fd: writer_fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wakeup_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let prc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if prc < 0 {
                    let perr = std::io::Error::last_os_error();
                    if perr.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if (pfds[1].revents & libc::POLLIN) != 0 {
                    drain_eventfd(&wakeup);
                    let (closed, paused) = queue
                        .lock()
                        .map(|q| (q.closed, q.paused))
                        .unwrap_or((true, false));
                    if closed {
                        break;
                    }
                    if paused {
                        keep_going = true;
                        break;
                    }
                }
                if (pfds[0].revents & libc::POLLNVAL) != 0 {
                    break;
                }
                if (pfds[0].revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP)) != 0 {
                    keep_going = true;
                    break;
                }
            }
            if !keep_going {
                break;
            }
            continue;
        }

        debug!("PTY {pane_id} write ended: {err}");
        break;
    }

    if let Ok(mut q) = queue.lock() {
        q.closed = true;
        q.parked = true;
        q.chunks.clear();
        q.queued_bytes = 0;
        state_cv.notify_all();
    }
}

fn try_reap_adopted_wnohang(child_pid: libc::pid_t, reaped: &Mutex<bool>) -> bool {
    let Ok(mut guard) = reaped.lock() else {
        return true;
    };
    if *guard {
        return true;
    }
    loop {
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) };
        if rc == 0 {
            return false;
        }
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        *guard = true;
        return true;
    }
}

fn wait_and_reap_adopted(child_pid: libc::pid_t, reaped: &Mutex<bool>) {
    loop {
        if reaped.lock().map(|g| *g).unwrap_or(true) {
            return;
        }
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                child_pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(libc::EINTR) {
                continue;
            }
            if let Ok(mut guard) = reaped.lock() {
                *guard = true;
            }
            return;
        }
        if try_reap_adopted_wnohang(child_pid, reaped) {
            return;
        }
    }
}

fn valid_signal_pid(pid: u32) -> Option<libc::pid_t> {
    if pid > 1 && pid <= libc::pid_t::MAX as u32 {
        Some(pid as libc::pid_t)
    } else {
        None
    }
}

enum PtyInner {
    Spawned {
        master: Box<dyn MasterPty + Send>,
        writer: PtyWriter,
        child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
        pid: Option<u32>,
        reaped: Arc<AtomicBool>,
    },
    Adopted {
        file: File,
        writer: PtyWriter,
        pid: Option<u32>,
        reaped: Arc<Mutex<bool>>,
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

        let master_fd = pair
            .master
            .as_raw_fd()
            .context("PTY master does not expose raw fd")?;
        set_nonblocking(master_fd, true)
            .context("failed to set O_NONBLOCK on PTY master")?;
        let mut reader = dup_cloexec_file(master_fd).context("failed to clone PTY reader fd")?;
        let writer_file = dup_cloexec_file(master_fd).context("failed to clone PTY writer fd")?;
        let writer = PtyWriter::spawn(pane_id, writer_file)?;

        let child_arc: Arc<Mutex<Box<dyn Child + Send + Sync>>> = Arc::new(Mutex::new(child));
        let child_wait = Arc::clone(&child_arc);
        let reaped = Arc::new(AtomicBool::new(false));
        let reaped_wait = Arc::clone(&reaped);

        std::thread::Builder::new()
            .name(format!("paneo-pty-{pane_id}"))
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match read_pty_blocking(&mut reader, &mut buf) {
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
                    reaped_wait.store(true, Ordering::Release);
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
                reaped,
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
        // Take ownership immediately so `master_fd` is closed automatically on any error.
        let file = unsafe { File::from_raw_fd(master_fd) };
        // Re-enable FD_CLOEXEC immediately so future child shells do not inherit this master fd.
        set_cloexec(file.as_raw_fd(), true)
            .with_context(|| format!("failed to set FD_CLOEXEC on inherited PTY fd {master_fd}"))?;
        set_nonblocking(file.as_raw_fd(), true)
            .with_context(|| format!("failed to set O_NONBLOCK on inherited PTY fd {master_fd}"))?;

        let mut reader = dup_cloexec_file(file.as_raw_fd())
            .with_context(|| format!("failed to clone inherited PTY fd {master_fd}"))?;
        let writer_file = dup_cloexec_file(file.as_raw_fd())
            .with_context(|| format!("failed to clone inherited PTY writer fd {master_fd}"))?;
        let writer = PtyWriter::spawn(pane_id, writer_file)?;

        let reaped = Arc::new(Mutex::new(false));
        let reaped_wait = Arc::clone(&reaped);

        std::thread::Builder::new()
            .name(format!("paneo-pty-{pane_id}"))
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match read_pty_blocking(&mut reader, &mut buf) {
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
                let mut still_running_child = false;
                if let Some(child_pid) = pid.and_then(valid_signal_pid) {
                    // Retry WNOHANG briefly: Linux closes child files (triggering master EIO)
                    // slightly before marking the exiting task reapable. Non-child grabbed
                    // processes immediately return -1 (ECHILD) and exit the loop on attempt 0.
                    still_running_child = true;
                    for _ in 0..20 {
                        if try_reap_adopted_wnohang(child_pid, &reaped_wait) {
                            still_running_child = false;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                let _ = event_tx.blocking_send(ServerEvent::PtyExited { pane_id });

                // If the inherited child took longer than 200ms after closing stdio (e.g. an EXIT
                // trap or slow teardown), continue reaping in the background so it never becomes a zombie.
                if still_running_child && let Some(child_pid) = pid.and_then(valid_signal_pid) {
                    wait_and_reap_adopted(child_pid, &reaped_wait);
                }
            })
            .context("failed to spawn reader thread for adopted PTY")?;

        let handle = Self {
            inner: PtyInner::Adopted {
                file,
                writer,
                pid,
                reaped,
            },
        };
        // Trigger SIGWINCH so full-screen TUIs (Neovim, btop, etc.) repaint cleanly.
        handle.resize(size);
        Ok(handle)
    }

    pub fn prepare_for_exec(&self) -> Option<(RawFd, Option<u32>)> {
        let (fd, writer, pid) = match &self.inner {
            PtyInner::Spawned {
                master,
                writer,
                pid,
                ..
            } => (master.as_raw_fd()?, writer, *pid),
            PtyInner::Adopted {
                file, writer, pid, ..
            } => (file.as_raw_fd(), writer, *pid),
        };
        // Park the background writer while O_NONBLOCK is still set so clearing O_NONBLOCK on the
        // shared open file description can never cause the writer thread to block in write(2).
        writer.pause();
        if let Err(e) = set_cloexec(fd, false) {
            warn!("failed to clear FD_CLOEXEC on PTY fd {fd}: {e}");
            writer.resume();
            return None;
        }
        // Restore blocking mode on the inherited master fd so hot-reloading into any binary
        // version inherits standard blocking semantics before `PtyHandle::adopt` runs.
        if let Err(e) = set_nonblocking(fd, false) {
            warn!("failed to clear O_NONBLOCK on PTY fd {fd}: {e}");
            let _ = set_cloexec(fd, true);
            writer.resume();
            return None;
        }
        Some((fd, pid))
    }

    pub fn restore_cloexec(&self) {
        let (fd, writer) = match &self.inner {
            PtyInner::Spawned { master, writer, .. } => (master.as_raw_fd(), writer),
            PtyInner::Adopted { file, writer, .. } => (Some(file.as_raw_fd()), writer),
        };
        if let Some(fd) = fd {
            let _ = set_cloexec(fd, true);
            let _ = set_nonblocking(fd, true);
        }
        writer.resume();
    }

    pub fn write_all(&mut self, bytes: &[u8]) {
        match &self.inner {
            PtyInner::Spawned { writer, .. } | PtyInner::Adopted { writer, .. } => {
                writer.enqueue(bytes);
            }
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
            PtyInner::Adopted {
                file, pid, reaped, ..
            } => {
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
                    // if the process could not acquire TIOCSCTTY, synchronized with the reaper
                    // lock so a reaped/recycled PID can never be signaled.
                    if let Some(p) = (*pid).and_then(valid_signal_pid)
                        && let Ok(guard) = reaped.lock()
                        && !*guard
                    {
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
        let (master_fd, shell_pid, is_reaped) = match &self.inner {
            PtyInner::Spawned {
                master,
                pid,
                reaped,
                ..
            } => (master.as_raw_fd(), *pid, reaped.load(Ordering::Acquire)),
            PtyInner::Adopted {
                file, pid, reaped, ..
            } => (
                Some(file.as_raw_fd()),
                *pid,
                reaped.lock().map(|g| *g).unwrap_or(true),
            ),
        };
        if let Some(fd) = master_fd {
            let fg_pgrp = unsafe { libc::tcgetpgrp(fd) };
            if fg_pgrp > 0
                && let Some(dir) = read_proc_cwd(fg_pgrp as u32)
            {
                return Some(dir);
            }
        }
        if is_reaped {
            return None;
        }
        shell_pid.and_then(read_proc_cwd)
    }

    pub fn kill(self) {
        match self.inner {
            PtyInner::Spawned {
                master,
                mut writer,
                child,
                pid,
                reaped,
            } => {
                writer.shutdown();
                drop(writer);
                drop(master);
                // Signal the child before locking `child`: if the child closed its stdio fds
                // while still running, the reader thread may already be holding `child.lock()`
                // inside `guard.wait()`, and sending SIGKILL first unblocks it without deadlock.
                if !reaped.load(Ordering::Acquire)
                    && let Some(child_pid) = pid.and_then(valid_signal_pid)
                {
                    unsafe {
                        let _ = libc::kill(child_pid, libc::SIGKILL);
                    }
                }
                if let Ok(mut guard) = child.lock() {
                    if !reaped.load(Ordering::Acquire) {
                        let _ = guard.kill();
                    }
                    let _ = guard.wait();
                    reaped.store(true, Ordering::Release);
                }
            }
            PtyInner::Adopted {
                file,
                mut writer,
                pid,
                reaped,
            } => {
                writer.shutdown();
                drop(writer);
                drop(file);
                if let Some(child_pid) = pid.and_then(valid_signal_pid) {
                    let should_wait = if let Ok(guard) = reaped.lock() {
                        if !*guard {
                            unsafe {
                                let _ = libc::kill(child_pid, libc::SIGKILL);
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if should_wait {
                        wait_and_reap_adopted(child_pid, &reaped);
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

    #[tokio::test]
    async fn pty_kill_does_not_deadlock_when_child_closes_stdio_early() {
        let (tx, _rx) = mpsc::channel(64);
        let mut handle = PtyHandle::spawn(
            2,
            Size { cols: 80, rows: 24 },
            "/bin/sh",
            Some("/tmp"),
            Path::new("/tmp/paneo-kill-deadlock-test.sock"),
            tx,
        )
        .expect("spawn sh");

        // Close all PTY slave fds while staying alive -> master gets EIO so reader thread enters
        // `guard.wait()` while holding `child.lock()`. `kill()` must still finish promptly.
        handle.write_all(b"exec >/dev/null 2>&1 </dev/null; sleep 30\n");
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::task::spawn_blocking(move || handle.kill()),
        )
        .await
        .expect("PtyHandle::kill deadlocked waiting on child mutex")
        .expect("join kill task");
    }

    #[tokio::test]
    async fn pty_adopt_reaps_slow_exiting_child_without_leaving_zombie() {
        use std::os::unix::process::CommandExt;

        let (master_fd, keeper_slave, slave_path) = open_raw_pty_pair().expect("open raw pty");
        let slave_for_child = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&slave_path)
            .expect("open slave");
        let slave_out = slave_for_child.try_clone().unwrap();
        let slave_err = slave_for_child.try_clone().unwrap();

        // Child closes stdio immediately (triggering master EIO), sleeps 350ms (>200ms fast-poll window),
        // then exits — proving the background waitpid reaps it with zero zombie left behind.
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("exec >/dev/null 2>&1 </dev/null; sleep 0.35; exit 0")
            .stdin(slave_for_child)
            .stdout(slave_out)
            .stderr(slave_err);
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn child");
        drop(cmd);
        let child_pid = child.id();
        // Drop keeper_slave so closing child's stdio immediately triggers EIO on master_fd.
        drop(keeper_slave);
        // Intentionally forget std::process::Child so only PtyHandle::adopt reaps `child_pid`.
        std::mem::forget(child);

        let (tx, mut rx) = mpsc::channel(64);
        let _handle = PtyHandle::adopt(
            99,
            master_fd,
            Some(child_pid),
            Size { cols: 80, rows: 24 },
            tx,
        )
        .expect("adopt pty");

        // Wait for PtyExited event.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(ev) = rx.recv().await {
                if matches!(ev, ServerEvent::PtyExited { pane_id: 99 }) {
                    break;
                }
            }
        })
        .await
        .expect("expected PtyExited");

        // Verify the child is completely reaped (no `/proc/<pid>` zombie remaining) within 1.5s.
        let proc_stat = format!("/proc/{child_pid}/stat");
        let mut reaped = false;
        for _ in 0..60 {
            if !Path::new(&proc_stat).exists() {
                reaped = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            reaped,
            "adopted slow-exiting child {child_pid} remained as zombie in {proc_stat}"
        );
    }

    #[tokio::test]
    async fn pty_large_writes_to_sigstopped_child_never_block_and_preserve_order_and_clean_kill() {
        let (tx, mut rx) = mpsc::channel(256);
        let mut handle = PtyHandle::spawn(
            77,
            Size { cols: 80, rows: 24 },
            "/bin/sh",
            Some("/tmp"),
            Path::new("/tmp/paneo-sigstop-test.sock"),
            tx,
        )
        .expect("spawn sh");

        let child_pid = match &handle.inner {
            PtyInner::Spawned { pid: Some(p), .. } => *p,
            _ => panic!("expected spawned PTY pid"),
        };

        // Put PTY into raw non-echoing `cat` so resumed writes come back verbatim in FIFO order.
        handle.write_all(b"stty raw -echo && echo READY && exec cat\n");
        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut seen = Vec::new();
            while let Some(ev) = rx.recv().await {
                if let ServerEvent::PtyOutput { bytes, .. } = ev {
                    seen.extend_from_slice(&bytes);
                    if seen.windows(5).any(|w| w == b"READY") {
                        return true;
                    }
                }
            }
            false
        })
        .await
        .expect("timed out waiting for cat READY");
        assert!(ready);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // SIGSTOP the child process (and its process group) so kernel PTY buffer stops draining.
        unsafe {
            assert_eq!(libc::kill(-(child_pid as libc::pid_t), libc::SIGSTOP), 0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Write 64 KiB across ordered chunks (>> 4 KiB kernel PTY buffer). Must return immediately!
        let start = std::time::Instant::now();
        let mut expected = Vec::new();
        for i in 0u32..16 {
            let mut chunk = format!("CHUNK-{i:02}-").into_bytes();
            chunk.resize(4096, b'A' + (i as u8 % 26));
            expected.extend_from_slice(&chunk);
            handle.write_all(&chunk);
        }
        handle.write_all(b"END_MARKER");
        expected.extend_from_slice(b"END_MARKER");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(250),
            "write_all blocked for {:?} against SIGSTOP'd child",
            start.elapsed()
        );

        // Prepare/restore for hot-reload must keep O_NONBLOCK clean across round-trip.
        let (exec_fd, _) = handle.prepare_for_exec().expect("prepare_for_exec");
        let fl_exec = unsafe { libc::fcntl(exec_fd, libc::F_GETFL) };
        assert_eq!(fl_exec & libc::O_NONBLOCK, 0, "exec fd should be blocking");
        handle.restore_cloexec();
        let fl_restored = unsafe { libc::fcntl(exec_fd, libc::F_GETFL) };
        assert_ne!(
            fl_restored & libc::O_NONBLOCK,
            0,
            "restored fd should be nonblocking again"
        );

        // Resume child: all 64 KiB + END_MARKER must arrive in strict FIFO order.
        unsafe {
            assert_eq!(libc::kill(-(child_pid as libc::pid_t), libc::SIGCONT), 0);
        }
        let received = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            let mut buf = Vec::new();
            while let Some(ev) = rx.recv().await {
                if let ServerEvent::PtyOutput { bytes, .. } = ev {
                    buf.extend_from_slice(&bytes);
                    if buf.ends_with(b"END_MARKER") {
                        break;
                    }
                }
            }
            buf
        })
        .await
        .expect("timed out draining resumed PTY output");
        assert!(
            received.ends_with(&expected),
            "FIFO payload mismatch after SIGCONT (got {} bytes, expected suffix {} bytes)",
            received.len(),
            expected.len()
        );

        // Now SIGSTOP again, queue another 64 KiB, and verify kill() finishes promptly without deadlock!
        unsafe {
            assert_eq!(libc::kill(-(child_pid as libc::pid_t), libc::SIGSTOP), 0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        handle.write_all(&vec![b'Z'; 64 * 1024]);

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::task::spawn_blocking(move || handle.kill()),
        )
        .await
        .expect("PtyHandle::kill hung on SIGSTOP'd child with queued writes")
        .expect("join kill task");
    }

    #[tokio::test]
    async fn pty_adopted_sigstop_prepare_for_exec_restore_and_kill_never_deadlocks() {
        use std::os::unix::process::CommandExt;

        let (master_fd, keeper_slave, slave_path) = open_raw_pty_pair().expect("open raw pty");
        let slave_in = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&slave_path)
            .expect("open slave");
        let slave_out = slave_in.try_clone().unwrap();
        let slave_err = slave_in.try_clone().unwrap();

        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("stty raw -echo && exec sleep 30")
            .stdin(slave_in)
            .stdout(slave_out)
            .stderr(slave_err);
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn child");
        drop(cmd);
        let child_pid = child.id();
        drop(keeper_slave);
        std::mem::forget(child);

        let (tx, _rx) = mpsc::channel(64);
        let mut handle = PtyHandle::adopt(
            88,
            master_fd,
            Some(child_pid),
            Size { cols: 80, rows: 24 },
            tx,
        )
        .expect("adopt pty");

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // SIGSTOP the adopted child so the kernel PTY input buffer stops draining.
        unsafe {
            assert_eq!(libc::kill(-(child_pid as libc::pid_t), libc::SIGSTOP), 0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Enqueue 32 KiB and immediately prepare_for_exec() (which clears O_NONBLOCK).
        // Also enqueue another 32 KiB while paused: the paused writer must NOT enter a
        // blocking write(2) while O_NONBLOCK is cleared.
        handle.write_all(&vec![b'A'; 32 * 1024]);
        let (exec_fd, _) = handle.prepare_for_exec().expect("prepare_for_exec");
        assert_eq!(
            unsafe { libc::fcntl(exec_fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        handle.write_all(&vec![b'B'; 32 * 1024]);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Simulate execv failure -> restore_cloexec -> kill(). Must finish promptly without deadlock!
        handle.restore_cloexec();
        assert_ne!(
            unsafe { libc::fcntl(exec_fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::task::spawn_blocking(move || handle.kill()),
        )
        .await
        .expect("Adopted PtyHandle::kill deadlocked after prepare_for_exec/restore_cloexec")
        .expect("join kill task");

        // Confirm adopted child was cleanly reaped (no zombie left).
        let proc_stat = format!("/proc/{child_pid}/stat");
        let mut gone = false;
        for _ in 0..40 {
            if !Path::new(&proc_stat).exists() {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(gone, "adopted child {child_pid} remained in {proc_stat}");
    }

    #[tokio::test]
    async fn pty_adopted_resize_skips_sigwinch_when_reaped() {
        let marker = std::env::temp_dir().join(format!(
            "paneo-winch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ready = marker.with_extension("ready");

        // Spawn a separate process detached from our raw PTY so ONLY explicit libc::kill(SIGWINCH)
        // from Adopted::resize can trigger its trap (not kernel TIOCSWINSZ).
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "trap 'echo WINCH >> \"{}\"' WINCH; touch \"{}\"; while :; do sleep 0.05; done",
                marker.display(),
                ready.display()
            ))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn trap helper");
        let helper_pid = child.id();

        for _ in 0..40 {
            if ready.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(ready.exists(), "helper did not arm SIGWINCH trap in time");

        let (master_fd, _keeper_slave, _slave_path) = open_raw_pty_pair().expect("open raw pty");
        let (tx, _rx) = mpsc::channel(16);
        let handle = PtyHandle::adopt(
            101,
            master_fd,
            Some(helper_pid),
            Size { cols: 80, rows: 24 },
            tx,
        )
        .expect("adopt pty");

        // Initial resize during adopt (while !reaped) should deliver SIGWINCH.
        let mut saw_winch = false;
        for _ in 0..40 {
            if std::fs::read_to_string(&marker)
                .is_ok_and(|s| s.contains("WINCH"))
            {
                saw_winch = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(saw_winch, "expected SIGWINCH while adopted process is not reaped");

        // Mark reaped = true (simulating PID already reaped and potentially recycled), clear marker,
        // resize again, and confirm no SIGWINCH is delivered.
        if let PtyInner::Adopted { reaped, .. } = &handle.inner {
            *reaped.lock().unwrap() = true;
        }
        let _ = std::fs::remove_file(&marker);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        handle.resize(Size { cols: 100, rows: 30 });
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(
            !marker.exists(),
            "Adopted::resize must not send SIGWINCH after reaped == true"
        );

        drop(handle);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_file(&ready);
    }
}
