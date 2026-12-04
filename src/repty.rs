//! Native Linux PTY transfer (`paneo grab <pid>`) via ptrace syscall injection.
//!
//! Moves an already-running process from its current terminal onto a new `paneo`
//! PTY slave (`/dev/pts/N`), migrating its controlling terminal (`setsid` + `TIOCSCTTY`),
//! preserving `termios` flags (so raw-mode TUIs keep working), and redirecting all
//! terminal file descriptors (`stdin`/`stdout`/`stderr` + `/dev/tty`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub comm: String,
    pub cmdline: String,
    pub cwd: Option<String>,
    pub state: char,
    pub ppid: u32,
    pub pgrp: u32,
    pub sid: u32,
    pub tpgid: u32,
    pub tty_nr: u64,
    pub tty_path: Option<String>,
    pub age_secs: u64,
    pub uid: u32,
    pub in_paneo: bool,
}

#[derive(Debug, Clone)]
pub struct ReptyReport {
    pub redirected_fds: Vec<i32>,
    pub migrated_ctty: bool,
    #[allow(dead_code)]
    pub copied_termios: bool,
    #[allow(dead_code)]
    pub updated_epoll_fds: usize,
}

#[derive(Debug, Clone, Copy)]
struct EpollWatch {
    epfd: i32,
    tfd: i32,
    events: u32,
    data: u64,
}

fn parse_proc_stat_header(stat: &str) -> Result<(&str, Vec<&str>)> {
    let open = stat.find('(').context("malformed /proc/pid/stat")?;
    let close = stat.rfind(')').context("malformed /proc/pid/stat")?;
    let comm = stat
        .get(open + 1..close)
        .context("malformed /proc/pid/stat")?;
    let fields: Vec<&str> = stat
        .get(close + 2..)
        .context("malformed /proc/pid/stat")?
        .split_whitespace()
        .collect();
    if fields.len() < 6 {
        bail!("unexpected /proc/pid/stat layout");
    }
    Ok((comm, fields))
}

pub fn inspect_process(pid: u32) -> Result<ProcessInfo> {
    let proc_dir = format!("/proc/{pid}");
    if !Path::new(&proc_dir).is_dir() {
        bail!("process {pid} does not exist");
    }

    let stat = fs::read_to_string(format!("{proc_dir}/stat"))
        .with_context(|| format!("failed to read /proc/{pid}/stat"))?;
    let (comm_str, fields) = parse_proc_stat_header(&stat)?;
    let comm = comm_str.to_string();
    let state = fields[0].chars().next().unwrap_or('?');
    let ppid: u32 = fields[1].parse().unwrap_or(0);
    let pgrp: u32 = fields[2].parse().unwrap_or(0);
    let sid: u32 = fields[3].parse().unwrap_or(0);
    let tty_nr_signed: i64 = fields[4].parse().unwrap_or(0);
    let tty_nr = tty_nr_signed as u64;
    let tpgid_signed: i64 = fields[5].parse().unwrap_or(0);
    let tpgid = tpgid_signed.max(0) as u32;
    let start_ticks: u64 = fields.get(19).and_then(|s| s.parse().ok()).unwrap_or(0);
    let age_secs = compute_process_age_secs(start_ticks);

    let cmdline = fs::read(format!("{proc_dir}/cmdline"))
        .ok()
        .map(|raw| {
            let parts: Vec<String> = raw
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            parts.join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| comm.clone());

    let cwd = fs::read_link(format!("{proc_dir}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    let uid = read_real_uid(pid).unwrap_or(u32::MAX);
    let in_paneo = fs::read(format!("{proc_dir}/environ"))
        .ok()
        .is_some_and(|env| {
            env.split(|&b| b == 0)
                .any(|entry| entry == b"PANEO=1" || entry.starts_with(b"PANEO_PANE="))
        });

    let tty_path = find_tty_path(pid, tty_nr);

    Ok(ProcessInfo {
        pid,
        comm,
        cmdline,
        cwd,
        state,
        ppid,
        pgrp,
        sid,
        tpgid,
        tty_nr,
        tty_path,
        age_secs,
        uid,
        in_paneo,
    })
}

fn compute_process_age_secs(start_ticks: u64) -> u64 {
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if clk_tck <= 0 || start_ticks == 0 {
        return 0;
    }
    let uptime_secs = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    let start_secs = start_ticks as f64 / clk_tck as f64;
    (uptime_secs - start_secs).max(0.0) as u64
}

pub fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

pub fn shorten_home(path: &str) -> String {
    if let Ok(home_raw) = std::env::var("HOME") {
        let home = if home_raw == "/" {
            "/"
        } else {
            home_raw.trim_end_matches('/')
        };
        if !home.is_empty()
            && let Some(rest) = path.strip_prefix(home)
        {
            if rest.is_empty() {
                return "~".to_string();
            }
            if rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    path.to_string()
}

fn read_real_uid(pid: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn find_tty_path(pid: u32, tty_nr: u64) -> Option<String> {
    for fd in [0, 1, 2] {
        let p = format!("/proc/{pid}/fd/{fd}");
        if let Ok(target) = fs::read_link(&p) {
            let s = target.to_string_lossy();
            if s.starts_with("/dev/pts/") || s.starts_with("/dev/tty") {
                return Some(s.into_owned());
            }
        }
    }
    if tty_nr != 0 {
        let major = libc::major(tty_nr);
        let minor = libc::minor(tty_nr);
        if major == 136 {
            return Some(format!("/dev/pts/{minor}"));
        }
        if major == 4 {
            return Some(format!("/dev/tty{minor}"));
        }
    }
    None
}

/// List interactive TTY processes owned by the current user that can be transferred into `paneo`.
/// By default (`show_all = false`), filters to foreground or stopped (`Ctrl+Z`) apps outside `paneo`
/// and collapses helper subprocesses (like MCP servers or sub-shells) into their group leader so
/// each terminal app shows up cleanly once with its working directory and age.
pub fn list_grabbable_processes(show_all: bool) -> Vec<ProcessInfo> {
    let my_uid = unsafe { libc::geteuid() };
    let my_pid = std::process::id();

    // Exclude ourselves and our ancestor chain (the shell + terminal running `paneo grab`).
    let mut excluded = HashSet::new();
    let mut cur = my_pid;
    for _ in 0..64 {
        if cur <= 1 || !excluded.insert(cur) {
            break;
        }
        match inspect_process(cur) {
            Ok(info) => cur = info.ppid,
            Err(_) => break,
        }
    }

    let mut raw = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return raw;
    };

    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if excluded.contains(&pid) {
            continue;
        }
        let Ok(info) = inspect_process(pid) else {
            continue;
        };
        if info.uid != my_uid || info.state == 'Z' || info.comm == "paneo" {
            continue;
        }
        if info.tty_nr == 0 && info.tty_path.is_none() {
            continue;
        }
        raw.push(info);
    }

    if show_all {
        raw.sort_by(|a, b| a.in_paneo.cmp(&b.in_paneo).then_with(|| a.age_secs.cmp(&b.age_secs)));
        return raw;
    }

    // Group processes by (tty_path, pgrp) to find the top-level leader of each foreground/stopped job.
    let mut active_ttys_with_non_shell: HashSet<String> = HashSet::new();
    let mut by_pgrp: HashMap<u32, Vec<ProcessInfo>> = HashMap::new();

    for info in raw {
        if info.in_paneo {
            continue;
        }
        let Some(ref tty) = info.tty_path else {
            continue;
        };
        // Skip Linux console login/session plumbing (/dev/tty1..6) by default.
        if !tty.starts_with("/dev/pts/") {
            continue;
        }
        let is_fg = info.tpgid != 0 && info.pgrp == info.tpgid;
        let is_stopped = info.state == 'T' || info.state == 't';
        if !is_fg && !is_stopped {
            continue;
        }
        if !is_shell_comm(&info.comm) {
            active_ttys_with_non_shell.insert(tty.clone());
        }
        by_pgrp.entry(info.pgrp).or_default().push(info);
    }

    let mut out = Vec::new();
    for (pgrp, mut members) in by_pgrp {
        // Pick the process group leader (`pid == pgrp`) if present, otherwise the oldest member.
        let chosen = if let Some(pos) = members.iter().position(|m| m.pid == pgrp) {
            members.swap_remove(pos)
        } else {
            members.sort_by_key(|m| std::cmp::Reverse(m.age_secs));
            members.remove(0)
        };
        // Skip idle login shells on a pts that already has a real foreground app.
        if is_shell_comm(&chosen.comm)
            && chosen
                .tty_path
                .as_ref()
                .is_some_and(|t| active_ttys_with_non_shell.contains(t))
        {
            continue;
        }
        out.push(chosen);
    }

    out.sort_by(|a, b| a.age_secs.cmp(&b.age_secs).then_with(|| b.pid.cmp(&a.pid)));
    out
}

fn is_shell_comm(comm: &str) -> bool {
    matches!(comm, "bash" | "zsh" | "fish" | "sh" | "dash" | "nu" | "elvish")
}

pub fn yama_ptrace_scope() -> u8 {
    fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
        .unwrap_or(0)
}

pub fn has_cap_sys_ptrace() -> bool {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    for line in status.lines() {
        if let Some(hex) = line.strip_prefix("CapEff:")
            && let Ok(mask) = u64::from_str_radix(hex.trim(), 16)
        {
            // CAP_SYS_PTRACE is capability bit 19 on Linux.
            return (mask & (1u64 << 19)) != 0;
        }
    }
    false
}

pub fn is_descendant_of(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..128 {
        if pid <= 1 {
            return false;
        }
        if pid == ancestor {
            return true;
        }
        match inspect_process(pid) {
            Ok(info) => {
                if info.ppid == pid {
                    return false;
                }
                pid = info.ppid;
            }
            Err(_) => return false,
        }
    }
    false
}

pub fn can_ptrace_directly(target_pid: u32) -> bool {
    if unsafe { libc::geteuid() } == 0 || has_cap_sys_ptrace() {
        return true;
    }
    match yama_ptrace_scope() {
        0 => true,
        1 => is_descendant_of(target_pid, std::process::id()),
        _ => false,
    }
}

/// Collect all file descriptors of `pid` that point to its old terminal device.
fn collect_tty_fds(pid: u32, tty_nr: u64) -> Result<Vec<i32>> {
    let mut fds = Vec::new();
    let entries =
        fs::read_dir(format!("/proc/{pid}/fd")).with_context(|| format!("cannot read /proc/{pid}/fd"))?;

    for entry in entries.flatten() {
        let Some(fd_num) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let is_chr = (meta.mode() & libc::S_IFMT) == libc::S_IFCHR;
        if !is_chr {
            continue;
        }

        let target_str = fs::read_link(&path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let matches_ctty = tty_nr != 0 && meta.rdev() == tty_nr;
        let is_dev_tty = target_str == "/dev/tty";
        let is_stdio_pts = fd_num <= 2
            && (target_str.starts_with("/dev/pts/") || target_str.starts_with("/dev/tty"));

        if matches_ctty || is_dev_tty || is_stdio_pts {
            fds.push(fd_num);
        }
    }

    fds.sort_unstable();
    fds.dedup();
    Ok(fds)
}

/// Check whether `fd` in `pid` currently has `O_NONBLOCK` set (critical for async Node/Tokio TUIs).
fn fd_has_nonblock(pid: u32, fd: i32) -> bool {
    let Ok(fdinfo) = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")) else {
        return false;
    };
    for line in fdinfo.lines() {
        if let Some(rest) = line.strip_prefix("flags:")
            && let Ok(flags) = u32::from_str_radix(rest.trim(), 8)
        {
            return (flags & (libc::O_NONBLOCK as u32)) != 0;
        }
    }
    false
}

/// Find any `epoll` instances in `pid` currently watching any of `tty_fds` so we can
/// `EPOLL_CTL_DEL` before `dup2` and `EPOLL_CTL_ADD` afterwards (keeps async Node/Tokio/agy TUIs interactive!).
fn collect_epoll_watches(pid: u32, tty_fds: &[i32]) -> Vec<EpollWatch> {
    let mut watches = Vec::new();
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return watches;
    };
    for entry in entries.flatten() {
        let Some(epfd) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(link) = fs::read_link(entry.path()) else {
            continue;
        };
        if link.to_string_lossy() != "anon_inode:[eventpoll]" {
            continue;
        }
        let Ok(info) = fs::read_to_string(format!("/proc/{pid}/fdinfo/{epfd}")) else {
            continue;
        };
        for line in info.lines() {
            if !line.starts_with("tfd:") {
                continue;
            }
            let toks: Vec<&str> = line.split_whitespace().collect();
            // Format: tfd: <fd> events: <hex> data: <hex> ...
            let mut tfd: Option<i32> = None;
            let mut events: Option<u32> = None;
            let mut data: Option<u64> = None;
            for pair in toks.chunks(2) {
                if pair.len() < 2 {
                    continue;
                }
                match pair[0] {
                    "tfd:" => tfd = pair[1].parse().ok(),
                    "events:" => events = u32::from_str_radix(pair[1], 16).ok(),
                    "data:" => data = u64::from_str_radix(pair[1], 16).ok(),
                    _ => {}
                }
            }
            if let (Some(tfd), Some(events), Some(data)) = (tfd, events, data)
                && tty_fds.contains(&tfd)
            {
                watches.push(EpollWatch {
                    epfd,
                    tfd,
                    events,
                    data,
                });
            }
        }
    }
    watches
}

/// Return all other processes currently sharing process group `pgrp` with `target_pid`.
fn find_other_pgrp_members(target_pid: u32, pgrp: u32) -> Vec<u32> {
    let mut peers = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return peers;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == target_pid {
            continue;
        }
        if let Ok(info) = inspect_process(pid)
            && info.pgrp == pgrp
            && info.state != 'Z'
        {
            peers.push(pid);
        }
    }
    peers
}

/// Find a valid process group ID in `sid` other than `target_pid` so `setpgid(0, other)`
/// can step `target_pid` out of being a pgrp leader before calling `setsid()`.
fn find_alternate_pgid_in_session(target_pid: u32, ppid: u32, sid: u32) -> Option<u32> {
    if ppid > 1
        && ppid != target_pid
        && let Ok(parent) = inspect_process(ppid)
        && parent.sid == sid
        && parent.pgrp != target_pid
    {
        return Some(parent.pgrp);
    }
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == target_pid {
            continue;
        }
        if let Ok(info) = inspect_process(pid)
            && info.sid == sid
            && info.pgrp != target_pid
        {
            return Some(info.pgrp);
        }
    }
    None
}

/// Move a non-leader child/peer process (e.g. an MCP server or npm helper spawned by `agy`)
/// out of the target's process group and old terminal session into its own session with
/// `SIGHUP = SIG_IGN`. This unlocks `setsid()` on the parent process AND ensures closing
/// the old terminal window does not kill the child helpers either.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn detach_peer_to_own_session(peer_pid: u32) {
    let Ok(mut peer) = x86_64_impl::AttachedTarget::attach(peer_pid) else {
        return;
    };
    if let Ok(scratch) = peer.mmap_scratch() {
        ignore_sighup_in_target(&mut peer, scratch);
    }
    let _ = peer.remote_syscall(libc::SYS_setsid, 0, 0, 0, 0, 0, 0);
    let _ = peer.finish_and_detach();
}

/// Set `SIGHUP` to `SIG_IGN` in `target` via Linux `rt_sigaction(SIGHUP, &act, NULL, 8)`
/// so closing the old terminal window (and its parent shell's `hangup_all_jobs()`) cannot
/// kill the grabbed process after it has moved into `paneo`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn ignore_sighup_in_target(target: &mut x86_64_impl::AttachedTarget, scratch_addr: u64) {
    // x86_64 Linux `struct kernel_sigaction` is 32 bytes:
    //   sa_handler (u64) = 1 (SIG_IGN), sa_flags (u64) = 0, sa_restorer (u64) = 0, sa_mask (u64) = 0.
    let mut sigact = [0u8; 32];
    sigact[0..8].copy_from_slice(&1u64.to_ne_bytes());
    if target.write_mem(scratch_addr, &sigact).is_ok() {
        let _ = target.remote_syscall(
            libc::SYS_rt_sigaction,
            libc::SIGHUP as u64,
            scratch_addr,
            0,
            8, // kernel sizeof(sigset_t) on x86_64 is always 8 bytes
            0,
            0,
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn repty_process(pid: u32, slave_path: &str) -> Result<ReptyReport> {
    if !slave_path.starts_with("/dev/pts/") {
        bail!("refusing to adopt onto non-pts device '{slave_path}'");
    }
    if pid <= 1 || pid == std::process::id() {
        bail!("cannot grab PID {pid}");
    }

    let info = inspect_process(pid)?;
    if info.state == 'Z' {
        bail!("process {pid} ({}) is a zombie and has already exited", info.comm);
    }

    let tty_fds = collect_tty_fds(pid, info.tty_nr)?;
    if tty_fds.is_empty() {
        bail!(
            "process {pid} ({}) has no open terminal file descriptors to transfer",
            info.comm
        );
    }

    // If the target has child/peer processes sharing `pgrp == pid` (e.g. `agy` with MCP helpers),
    // detach those peers into their own sessions first so `setsid()` succeeds on `pid` and the
    // peers also survive closing the old terminal window.
    if info.sid != pid {
        for peer_pid in find_other_pgrp_members(pid, pid) {
            detach_peer_to_own_session(peer_pid);
        }
    }

    let first_tty_fd = tty_fds[0];
    let keep_nonblock = fd_has_nonblock(pid, first_tty_fd);
    let extra_open_flags = if keep_nonblock { libc::O_NONBLOCK } else { 0 };
    let epoll_watches = collect_epoll_watches(pid, &tty_fds);

    let was_stopped = info.state == 'T' || info.state == 't';
    let mut target = x86_64_impl::AttachedTarget::attach(pid)?;

    // Allocate a 4 KiB scratch page inside the target for slave path + termios + epoll_event + sigaction.
    let scratch = target.mmap_scratch()?;

    // Protect the grabbed process from `SIGHUP` sent by its old parent shell when the user closes
    // the old terminal window (`bash` runs `hangup_all_jobs()` -> `kill(-pid, SIGHUP)`).
    ignore_sighup_in_target(&mut target, scratch + 896);

    // Save old TTY termios so full-screen/raw-mode TUIs (vim, htop, python) keep working.
    let termios_addr = scratch + 512;
    let copied_termios = target
        .remote_syscall(
            libc::SYS_ioctl,
            first_tty_fd as u64,
            libc::TCGETS,
            termios_addr,
            0,
            0,
            0,
        )
        .is_ok_and(|r| r == 0);

    // Write NUL-terminated slave PTY path into scratch memory.
    let mut path_bytes = slave_path.as_bytes().to_vec();
    path_bytes.push(0);
    target.write_mem(scratch, &path_bytes)?;

    // Try full controlling-terminal migration (setsid + open without O_NOCTTY + TIOCSCTTY).
    let mut migrated_ctty = false;
    let mut new_fd: Option<i32> = None;

    if info.sid != pid && find_other_pgrp_members(pid, pid).is_empty() {
        let can_setsid = if info.pgrp == pid {
            if let Some(alt_pgid) = find_alternate_pgid_in_session(pid, info.ppid, info.sid) {
                target
                    .remote_syscall(libc::SYS_setpgid, 0, alt_pgid as u64, 0, 0, 0, 0)
                    .is_ok_and(|r| r == 0)
            } else {
                false
            }
        } else {
            true
        };

        if can_setsid
            && target
                .remote_syscall(libc::SYS_setsid, 0, 0, 0, 0, 0, 0)
                .is_ok_and(|r| r >= 0)
        {
            let opened = target.remote_syscall(
                libc::SYS_openat,
                libc::AT_FDCWD as u64,
                scratch,
                (libc::O_RDWR | extra_open_flags) as u64,
                0,
                0,
                0,
            )?;
            if opened < 0 {
                bail!(
                    "target process could not open {slave_path}: {}",
                    std::io::Error::from_raw_os_error((-opened) as i32)
                );
            }
            let fd = opened as i32;
            let _ = target.remote_syscall(
                libc::SYS_ioctl,
                fd as u64,
                libc::TIOCSCTTY,
                0,
                0,
                0,
                0,
            );
            new_fd = Some(fd);
            migrated_ctty = true;
        }
    }

    // Fallback when process is already a session leader or shares its process group with children:
    // open slave with O_NOCTTY (and try TIOCNOTTY + TIOCSCTTY best-effort), then redirect all TTY fds.
    let new_fd = match new_fd {
        Some(fd) => fd,
        None => {
            if info.sid == pid {
                let _ = target.remote_syscall(
                    libc::SYS_ioctl,
                    first_tty_fd as u64,
                    libc::TIOCNOTTY,
                    0,
                    0,
                    0,
                    0,
                );
            }
            let opened = target.remote_syscall(
                libc::SYS_openat,
                libc::AT_FDCWD as u64,
                scratch,
                (libc::O_RDWR | libc::O_NOCTTY | extra_open_flags) as u64,
                0,
                0,
                0,
            )?;
            if opened < 0 {
                bail!(
                    "target process could not open {slave_path}: {}",
                    std::io::Error::from_raw_os_error((-opened) as i32)
                );
            }
            let fd = opened as i32;
            if info.sid == pid
                && target
                    .remote_syscall(
                        libc::SYS_ioctl,
                        fd as u64,
                        libc::TIOCSCTTY,
                        0,
                        0,
                        0,
                        0,
                    )
                    .is_ok_and(|r| r == 0)
            {
                migrated_ctty = true;
            }
            fd
        }
    };

    if copied_termios {
        let _ = target.remote_syscall(
            libc::SYS_ioctl,
            new_fd as u64,
            libc::TCSETS,
            termios_addr,
            0,
            0,
            0,
        );
    }

    // Remove old TTY fds from any epoll instances before dup2 replaces their open file description.
    for w in &epoll_watches {
        let _ = target.remote_syscall(
            libc::SYS_epoll_ctl,
            w.epfd as u64,
            libc::EPOLL_CTL_DEL as u64,
            w.tfd as u64,
            0,
            0,
            0,
        );
    }

    let mut redirected_fds = Vec::new();
    for &old_fd in &tty_fds {
        if old_fd != new_fd {
            let ret = target.remote_syscall(
                libc::SYS_dup2,
                new_fd as u64,
                old_fd as u64,
                0,
                0,
                0,
                0,
            )?;
            if ret < 0 {
                bail!(
                    "dup2({new_fd}, {old_fd}) failed in target: {}",
                    std::io::Error::from_raw_os_error((-ret) as i32)
                );
            }
        }
        redirected_fds.push(old_fd);
    }

    // Re-register redirected TTY fds into their original epoll instances with exact events & data.
    let epoll_ev_addr = scratch + 768;
    let mut updated_epoll_fds = 0usize;
    for w in &epoll_watches {
        // On x86_64 Linux, struct epoll_event is packed 12 bytes: u32 events + u64 data.
        let mut raw_ev = [0u8; 12];
        raw_ev[0..4].copy_from_slice(&w.events.to_ne_bytes());
        raw_ev[4..12].copy_from_slice(&w.data.to_ne_bytes());
        if target.write_mem(epoll_ev_addr, &raw_ev).is_ok()
            && target
                .remote_syscall(
                    libc::SYS_epoll_ctl,
                    w.epfd as u64,
                    libc::EPOLL_CTL_ADD as u64,
                    w.tfd as u64,
                    epoll_ev_addr,
                    0,
                    0,
                )
                .is_ok_and(|r| r == 0)
        {
            updated_epoll_fds += 1;
        }
    }

    if !tty_fds.contains(&new_fd) {
        let _ = target.remote_syscall(libc::SYS_close, new_fd as u64, 0, 0, 0, 0, 0);
    }

    // Explicitly clean up scratch memory, restore code/registers, and detach threads.
    target.finish_and_detach()?;

    // Wake up the process if it was suspended (Ctrl+Z) and notify it of the new pane size.
    unsafe {
        if was_stopped {
            let _ = libc::kill(pid as libc::pid_t, libc::SIGCONT);
        }
        let _ = libc::kill(pid as libc::pid_t, libc::SIGWINCH);
    }

    Ok(ReptyReport {
        redirected_fds,
        migrated_ctty,
        copied_termios,
        updated_epoll_fds,
    })
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn repty_process(_pid: u32, _slave_path: &str) -> Result<ReptyReport> {
    bail!("`paneo grab` native PTY transfer is currently only supported on Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_impl {
    use std::fs;

    use anyhow::{Context, Result, bail};

    // Linux x86_64 kernel internal syscall-restart return codes.
    const ERESTARTSYS: i64 = -512;
    const ERESTARTNOINTR: i64 = -513;
    const ERESTARTNOHAND: i64 = -514;
    const ERESTART_RESTARTBLOCK: i64 = -516;

    pub struct AttachedTarget {
        leader: libc::pid_t,
        sibling_tids: Vec<libc::pid_t>,
        code_addr: u64,
        orig_word: u64,
        code_patched: bool,
        orig_regs: libc::user_regs_struct,
        scratch_addr: Option<u64>,
        deferred_signals: Vec<libc::c_int>,
        detached: bool,
    }

    impl AttachedTarget {
        pub fn attach(pid: u32) -> Result<Self> {
            let leader = pid as libc::pid_t;
            attach_and_stop(leader)?;

            // Stop any sibling threads while we temporarily patch 3 bytes at `code_addr`.
            let mut sibling_tids = Vec::new();
            if let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) {
                for entry in entries.flatten() {
                    if let Some(tid) = entry
                        .file_name()
                        .to_str()
                        .and_then(|s| s.parse::<libc::pid_t>().ok())
                        && tid != leader
                        && attach_and_stop(tid).is_ok()
                    {
                        sibling_tids.push(tid);
                    }
                }
            }

            let orig_regs = match get_regs(leader) {
                Ok(r) => r,
                Err(e) => {
                    detach_all(leader, &sibling_tids);
                    return Err(e);
                }
            };

            let code_addr = match find_exec_addr(pid) {
                Ok(addr) => addr,
                Err(e) => {
                    detach_all(leader, &sibling_tids);
                    return Err(e);
                }
            };

            let orig_word = match peek_word(leader, code_addr) {
                Ok(w) => w,
                Err(e) => {
                    detach_all(leader, &sibling_tids);
                    return Err(e);
                }
            };

            // Little-endian x86_64 bytes: 0x0f 0x05 (syscall), 0xcc (int3).
            let patched_word = (orig_word & !0x00ff_ffffu64) | 0x00cc_050fu64;
            if let Err(e) = poke_text(leader, code_addr, patched_word) {
                detach_all(leader, &sibling_tids);
                return Err(e);
            }

            Ok(Self {
                leader,
                sibling_tids,
                code_addr,
                orig_word,
                code_patched: true,
                orig_regs,
                scratch_addr: None,
                deferred_signals: Vec::new(),
                detached: false,
            })
        }

        pub fn mmap_scratch(&mut self) -> Result<u64> {
            let ret = self.remote_syscall(
                libc::SYS_mmap,
                0,
                4096,
                (libc::PROT_READ | libc::PROT_WRITE) as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
                (-1i64) as u64,
                0,
            )?;
            if (-4095..=-1).contains(&ret) {
                bail!(
                    "remote mmap failed: {}",
                    std::io::Error::from_raw_os_error((-ret) as i32)
                );
            }
            let addr = ret as u64;
            self.scratch_addr = Some(addr);
            Ok(addr)
        }

        pub fn write_mem(&self, addr: u64, data: &[u8]) -> Result<()> {
            let mut offset = 0usize;
            while offset < data.len() {
                let chunk_addr = addr + offset as u64;
                let remaining = data.len() - offset;
                let word = if remaining >= 8 {
                    u64::from_ne_bytes(data[offset..offset + 8].try_into().unwrap())
                } else {
                    let existing = peek_word(self.leader, chunk_addr)?;
                    let mut bytes = existing.to_ne_bytes();
                    bytes[..remaining].copy_from_slice(&data[offset..]);
                    u64::from_ne_bytes(bytes)
                };
                poke_data(self.leader, chunk_addr, word)?;
                offset += 8;
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn remote_syscall(
            &mut self,
            nr: libc::c_long,
            a1: u64,
            a2: u64,
            a3: u64,
            a4: u64,
            a5: u64,
            a6: u64,
        ) -> Result<i64> {
            let mut regs = self.orig_regs;
            regs.rip = self.code_addr;
            regs.rax = nr as u64;
            regs.rdi = a1;
            regs.rsi = a2;
            regs.rdx = a3;
            regs.r10 = a4;
            regs.r8 = a5;
            regs.r9 = a6;
            set_regs(self.leader, &regs)?;

            loop {
                ptrace_cont(self.leader)?;
                let mut status: libc::c_int = 0;
                let w = loop {
                    let rc = unsafe { libc::waitpid(self.leader, &mut status, libc::__WALL) };
                    if rc < 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    break rc;
                };
                if w < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("waitpid failed during remote syscall");
                }
                if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                    bail!("target process exited during PTY transfer");
                }
                if libc::WIFSTOPPED(status) {
                    let sig = libc::WSTOPSIG(status);
                    if sig == libc::SIGTRAP {
                        break;
                    }
                    if matches!(
                        sig,
                        libc::SIGSEGV | libc::SIGILL | libc::SIGBUS | libc::SIGFPE
                    ) {
                        bail!("target received fatal signal {sig} during remote syscall");
                    }
                    // Suppress job-control stop signals; defer other signals until after detach.
                    if !matches!(
                        sig,
                        libc::SIGSTOP | libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU
                    ) {
                        self.deferred_signals.push(sig);
                    }
                }
            }

            let after = get_regs(self.leader)?;
            Ok(after.rax as i64)
        }

        pub fn finish_and_detach(mut self) -> Result<()> {
            self.cleanup();
            Ok(())
        }

        fn cleanup(&mut self) {
            if self.detached {
                return;
            }
            self.detached = true;

            if let Some(addr) = self.scratch_addr.take() {
                let _ = self.remote_syscall(libc::SYS_munmap, addr, 4096, 0, 0, 0, 0);
            }

            if self.code_patched {
                let _ = poke_text(self.leader, self.code_addr, self.orig_word);
                self.code_patched = false;
            }

            // Restore original registers, properly restarting any syscall interrupted by PTRACE_ATTACH.
            let mut restore = self.orig_regs;
            restore.orig_rax = (-1i64) as u64;
            match self.orig_regs.rax as i64 {
                ERESTARTSYS | ERESTARTNOINTR | ERESTARTNOHAND => {
                    restore.rax = self.orig_regs.orig_rax;
                    restore.rip = self.orig_regs.rip.wrapping_sub(2);
                }
                ERESTART_RESTARTBLOCK => {
                    restore.rax = libc::SYS_restart_syscall as u64;
                    restore.rip = self.orig_regs.rip.wrapping_sub(2);
                }
                _ => {}
            }
            let _ = set_regs(self.leader, &restore);

            detach_all(self.leader, &self.sibling_tids);

            for sig in self.deferred_signals.drain(..) {
                unsafe {
                    let _ = libc::kill(self.leader, sig);
                }
            }
        }
    }

    impl Drop for AttachedTarget {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn attach_and_stop(tid: libc::pid_t) -> Result<()> {
        let rc = unsafe {
            libc::ptrace(
                libc::PTRACE_ATTACH,
                tid,
                std::ptr::null_mut::<libc::c_void>(),
                std::ptr::null_mut::<libc::c_void>(),
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("ptrace(PTRACE_ATTACH, {tid}) failed"));
        }

        let mut status: libc::c_int = 0;
        loop {
            let w = unsafe { libc::waitpid(tid, &mut status, libc::__WALL) };
            if w < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                let _ = unsafe {
                    libc::ptrace(
                        libc::PTRACE_DETACH,
                        tid,
                        std::ptr::null_mut::<libc::c_void>(),
                        std::ptr::null_mut::<libc::c_void>(),
                    )
                };
                return Err(err).with_context(|| format!("waitpid({tid}) failed after attach"));
            }
            if libc::WIFSTOPPED(status) {
                return Ok(());
            }
            bail!("process {tid} exited before attach completed");
        }
    }

    fn detach_all(leader: libc::pid_t, siblings: &[libc::pid_t]) {
        for &tid in siblings {
            unsafe {
                let _ = libc::ptrace(
                    libc::PTRACE_DETACH,
                    tid,
                    std::ptr::null_mut::<libc::c_void>(),
                    std::ptr::null_mut::<libc::c_void>(),
                );
            }
        }
        unsafe {
            let _ = libc::ptrace(
                libc::PTRACE_DETACH,
                leader,
                std::ptr::null_mut::<libc::c_void>(),
                std::ptr::null_mut::<libc::c_void>(),
            );
        }
    }

    fn find_exec_addr(pid: u32) -> Result<u64> {
        let maps = fs::read_to_string(format!("/proc/{pid}/maps"))
            .with_context(|| format!("failed to read /proc/{pid}/maps"))?;
        let mut fallback: Option<u64> = None;
        for line in maps.lines() {
            let mut parts = line.split_whitespace();
            let Some(range) = parts.next() else { continue };
            let Some(perms) = parts.next() else { continue };
            if !perms.contains('x') {
                continue;
            }
            let pathname = parts.nth(3).unwrap_or("");
            if pathname == "[vdso]" || pathname == "[vsyscall]" || pathname == "[vectors]" {
                continue;
            }
            let Some(start_hex) = range.split('-').next() else {
                continue;
            };
            let Ok(addr) = u64::from_str_radix(start_hex, 16) else {
                continue;
            };
            if !pathname.is_empty() && pathname.starts_with('/') {
                return Ok(addr);
            }
            if fallback.is_none() {
                fallback = Some(addr);
            }
        }
        fallback.context("could not find an executable memory mapping in target process")
    }

    fn get_regs(pid: libc::pid_t) -> Result<libc::user_regs_struct> {
        let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::ptrace(
                libc::PTRACE_GETREGS,
                pid,
                std::ptr::null_mut::<libc::c_void>(),
                (&mut regs as *mut libc::user_regs_struct).cast::<libc::c_void>(),
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("PTRACE_GETREGS failed");
        }
        Ok(regs)
    }

    fn set_regs(pid: libc::pid_t, regs: &libc::user_regs_struct) -> Result<()> {
        let rc = unsafe {
            libc::ptrace(
                libc::PTRACE_SETREGS,
                pid,
                std::ptr::null_mut::<libc::c_void>(),
                (regs as *const libc::user_regs_struct).cast::<libc::c_void>(),
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("PTRACE_SETREGS failed");
        }
        Ok(())
    }

    fn peek_word(pid: libc::pid_t, addr: u64) -> Result<u64> {
        unsafe {
            *libc::__errno_location() = 0;
            let val = libc::ptrace(
                libc::PTRACE_PEEKTEXT,
                pid,
                addr as *mut libc::c_void,
                std::ptr::null_mut::<libc::c_void>(),
            );
            let errno = *libc::__errno_location();
            if val == -1 && errno != 0 {
                return Err(std::io::Error::from_raw_os_error(errno))
                    .with_context(|| format!("PTRACE_PEEKTEXT(0x{addr:x}) failed"));
            }
            Ok(val as u64)
        }
    }

    fn poke_text(pid: libc::pid_t, addr: u64, word: u64) -> Result<()> {
        let rc = unsafe {
            libc::ptrace(
                libc::PTRACE_POKETEXT,
                pid,
                addr as *mut libc::c_void,
                word as *mut libc::c_void,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("PTRACE_POKETEXT(0x{addr:x}) failed"));
        }
        Ok(())
    }

    fn poke_data(pid: libc::pid_t, addr: u64, word: u64) -> Result<()> {
        let rc = unsafe {
            libc::ptrace(
                libc::PTRACE_POKEDATA,
                pid,
                addr as *mut libc::c_void,
                word as *mut libc::c_void,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("PTRACE_POKEDATA(0x{addr:x}) failed"));
        }
        Ok(())
    }

    fn ptrace_cont(pid: libc::pid_t) -> Result<()> {
        let rc = unsafe {
            libc::ptrace(
                libc::PTRACE_CONT,
                pid,
                std::ptr::null_mut::<libc::c_void>(),
                std::ptr::null_mut::<libc::c_void>(),
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("PTRACE_CONT failed");
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn open_test_pty() -> (File, File, String) {
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        assert!(master >= 0, "posix_openpt failed");
        assert_eq!(unsafe { libc::grantpt(master) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master) }, 0);
        let mut buf = [0i8; 256];
        assert_eq!(unsafe { libc::ptsname_r(master, buf.as_mut_ptr(), buf.len()) }, 0);
        let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        let path = cstr.to_str().unwrap().to_string();
        let slave = unsafe { libc::open(cstr.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        assert!(slave >= 0, "open slave failed");
        unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave), path) }
    }

    fn spawn_in_pty(slave: &File, sh_cmd: &str) -> std::process::Child {
        let slave_fd = slave.as_raw_fd();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(sh_cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for fd in [0, 1, 2] {
                    if libc::dup2(slave_fd, fd) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        cmd.spawn().expect("spawn test shell in PTY")
    }

    fn wait_for_child_pid(parent_pid: u32, expected_comm: &str) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(raw) = fs::read_to_string(format!("/proc/{parent_pid}/task/{parent_pid}/children")) {
                for tok in raw.split_whitespace() {
                    if let Ok(pid) = tok.parse::<u32>()
                        && let Ok(info) = inspect_process(pid)
                        && info.comm == expected_comm
                    {
                        return pid;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for child '{expected_comm}' under {parent_pid}");
    }

    fn read_master_until(master: &mut File, needle: &str, timeout: Duration) -> String {
        let fd = master.as_raw_fd();
        let mut collected = String::new();
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 1024];
        while Instant::now() < deadline {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
            if rc > 0
                && (pfd.revents & libc::POLLIN) != 0
                && let Ok(n) = master.read(&mut buf)
                && n > 0
            {
                collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                if collected.contains(needle) {
                    return collected;
                }
            }
        }
        collected
    }

    #[test]
    fn repty_transfers_live_interactive_cat_between_ptys() {
        let (_master_a, slave_a, _path_a) = open_test_pty();
        let (mut master_b, slave_b, path_b) = open_test_pty();

        // Keep sh alive as parent of `cat` (just like a user's interactive shell).
        let mut sh = spawn_in_pty(&slave_a, "cat; true");
        let cat_pid = wait_for_child_pid(sh.id(), "cat");
        // Give `cat` a moment to block inside read(0, ...).
        std::thread::sleep(Duration::from_millis(60));

        let report = repty_process(cat_pid, &path_b).expect("repty_process failed");
        assert!(report.migrated_ctty, "expected full ctty migration via setsid");
        assert!(report.copied_termios, "expected termios copy");
        assert!(report.redirected_fds.contains(&0));
        assert!(report.redirected_fds.contains(&1));
        assert!(report.redirected_fds.contains(&2));

        // Drop our keeper slave fd; `cat` now exclusively owns `path_b`.
        drop(slave_b);

        master_b
            .write_all(b"paneo-transfer-works\n")
            .expect("write to new PTY master");
        master_b.flush().unwrap();

        let output = read_master_until(&mut master_b, "paneo-transfer-works", Duration::from_secs(2));
        assert!(
            output.contains("paneo-transfer-works"),
            "expected echoed output on new PTY, got: {output:?}"
        );

        // Send Ctrl+D so `cat` exits cleanly on its new PTY.
        let _ = master_b.write_all(&[0x04]);
        let _ = master_b.flush();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = sh.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = sh.kill();
        let _ = sh.wait();
        panic!("transferred cat did not exit cleanly on Ctrl+D");
    }

    #[test]
    fn repty_transfers_stopped_sleep_and_resumes_it() {
        let (_master_a, slave_a, _path_a) = open_test_pty();
        let (_master_b, slave_b, path_b) = open_test_pty();

        let mut sh = spawn_in_pty(&slave_a, "sleep 30; true");
        let sleep_pid = wait_for_child_pid(sh.id(), "sleep");
        std::thread::sleep(Duration::from_millis(50));

        // Simulate user suspending the process with Ctrl+Z (SIGSTOP).
        unsafe {
            libc::kill(sleep_pid as libc::pid_t, libc::SIGSTOP);
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if inspect_process(sleep_pid).is_ok_and(|i| i.state == 'T') {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(inspect_process(sleep_pid).unwrap().state, 'T');

        let report = repty_process(sleep_pid, &path_b).expect("repty_process on stopped sleep failed");
        assert!(report.migrated_ctty);
        drop(slave_b);

        // Give SIGCONT a moment to wake the process up and verify it is alive on the new PTY.
        std::thread::sleep(Duration::from_millis(80));
        let after = inspect_process(sleep_pid).expect("sleep process should still be alive");
        assert_ne!(after.state, 'T', "stopped process should be resumed after transfer");
        let fd0 = fs::read_link(format!("/proc/{sleep_pid}/fd/0")).unwrap();
        assert_eq!(fd0.to_string_lossy(), path_b);

        unsafe {
            libc::kill(sleep_pid as libc::pid_t, libc::SIGKILL);
        }
        let _ = sh.kill();
        let _ = sh.wait();
    }

    #[test]
    fn repty_transfers_pgrp_leader_like_interactive_shell_job() {
        let (_master_a, slave_a, _path_a) = open_test_pty();
        let (mut master_b, slave_b, path_b) = open_test_pty();

        // Spawn an interactive-like shell with job control (`set -m`) so `cat` becomes its own
        // process group leader (`pgrp == cat_pid`, `sid == sh_pid != cat_pid`), exercising the
        // `setpgid(0, alt_pgid)` -> `setsid()` -> `TIOCSCTTY` path.
        let mut sh = spawn_in_pty(&slave_a, "set -m; cat; true");
        let cat_pid = wait_for_child_pid(sh.id(), "cat");
        std::thread::sleep(Duration::from_millis(60));
        let before = inspect_process(cat_pid).unwrap();
        assert_eq!(before.pgrp, cat_pid, "expected cat to be its own pgrp leader");
        assert_ne!(before.sid, cat_pid, "expected cat not to be session leader");

        let report = repty_process(cat_pid, &path_b).expect("repty_process failed for pgrp leader");
        assert!(report.migrated_ctty, "expected full ctty migration for pgrp leader");
        drop(slave_b);

        master_b.write_all(b"pgrp-leader-ok\n").unwrap();
        master_b.flush().unwrap();
        let out = read_master_until(&mut master_b, "pgrp-leader-ok", Duration::from_secs(2));
        assert!(out.contains("pgrp-leader-ok"), "got: {out:?}");

        let _ = master_b.write_all(&[0x04]);
        let _ = master_b.flush();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = sh.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = sh.kill();
        let _ = sh.wait();
        panic!("pgrp-leader cat did not exit cleanly");
    }

    #[test]
    fn repty_transfers_live_epoll_nonblock_process_and_reregisters_epoll() {
        let (_master_a, slave_a, _path_a) = open_test_pty();
        let (mut master_b, slave_b, path_b) = open_test_pty();

        // Mimics Node.js / Tokio / agy: non-blocking stdin monitored via epoll_wait.
        let py_script = concat!(
            "import os, select, sys\n",
            "os.set_blocking(0, False)\n",
            "ep = select.epoll()\n",
            "ep.register(0, select.EPOLLIN)\n",
            "buf = b\"\"\n",
            "while True:\n",
            "  for fd, ev in ep.poll(5.0):\n",
            "    if ev & select.EPOLLIN:\n",
            "      data = os.read(0, 1024)\n",
            "      if not data: sys.exit(0)\n",
            "      buf += data\n",
            "      if b\"\\n\" in buf:\n",
            "        os.write(1, b\"GOT:\" + buf)\n",
            "        sys.exit(0)\n",
        );
        let mut sh = spawn_in_pty(&slave_a, &format!("python3 -u -c '{py_script}'; true"));
        let py_pid = wait_for_child_pid(sh.id(), "python3");
        // Wait until python3 has opened its epoll fd and registered fd 0.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !collect_epoll_watches(py_pid, &[0]).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !collect_epoll_watches(py_pid, &[0]).is_empty(),
            "expected python3 to register fd 0 in epoll"
        );

        let report = repty_process(py_pid, &path_b).expect("repty_process failed on epoll process");
        assert!(report.migrated_ctty);
        assert!(
            report.updated_epoll_fds >= 1,
            "expected epoll fd 0 to be re-registered on new PTY"
        );
        assert!(
            fd_has_nonblock(py_pid, 0),
            "expected O_NONBLOCK to be preserved on redirected fd 0"
        );
        drop(slave_b);

        master_b.write_all(b"epoll-ok\n").unwrap();
        master_b.flush().unwrap();
        let out = read_master_until(&mut master_b, "GOT:epoll-ok", Duration::from_secs(2));
        assert!(
            out.contains("GOT:epoll-ok"),
            "epoll process did not receive input on new PTY! got: {out:?}"
        );

        let _ = sh.wait();
    }

    #[test]
    fn repty_multiprocess_survives_closing_old_interactive_bash_window() {
        let (mut master_a, slave_a, _path_a) = open_test_pty();
        let (mut master_b, slave_b, path_b) = open_test_pty();

        // Spawn a real interactive bash (exact replica of a plain Alacritty window).
        let slave_fd = slave_a.as_raw_fd();
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["--norc", "--noprofile", "-i"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for fd in [0, 1, 2] {
                    if libc::dup2(slave_fd, fd) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut old_bash = cmd.spawn().expect("spawn interactive bash");
        drop(slave_a);
        std::thread::sleep(Duration::from_millis(150));

        // Run a foreground app that spawns a child helper in the SAME pgrp (just like `agy` + MCP)
        // and prints its terminal size whenever it receives a line on stdin.
        let py_cmd = concat!(
            "python3 -u -c '",
            "import os, subprocess, sys; ",
            "child = subprocess.Popen([\"sleep\", \"60\"]); ",
            "print(f\"READY:{os.getpid()}:{child.pid}\", flush=True); ",
            "line = sys.stdin.readline(); ",
            "sz = os.get_terminal_size(0); ",
            "print(f\"ALIVE:{sz.columns}x{sz.lines}:{child.poll()}\", flush=True); ",
            "child.terminate()'\n"
        );
        master_a.write_all(py_cmd.as_bytes()).unwrap();
        master_a.flush().unwrap();

        let ready = read_master_until(&mut master_a, "READY:", Duration::from_secs(3));
        let py_pid = wait_for_child_pid(old_bash.id(), "python3");
        let child_pid = wait_for_child_pid(py_pid, "sleep");
        assert!(ready.contains("READY:"), "python3 did not become ready: {ready:?}");

        // Confirm child shares py_pid's process group (the exact case that used to break setsid).
        assert_eq!(inspect_process(py_pid).unwrap().pgrp, py_pid);
        assert_eq!(inspect_process(child_pid).unwrap().pgrp, py_pid);

        // Transfer py_pid onto paneo's new PTY!
        let report = repty_process(py_pid, &path_b).expect("repty_process failed");
        assert!(
            report.migrated_ctty,
            "expected full ctty migration even with child process in same pgrp"
        );
        drop(slave_b);

        // Simulate closing the old Alacritty window completely: close master_a!
        drop(master_a);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = old_bash.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // Give any SIGHUP from old_bash time to be delivered if not properly blocked.
        std::thread::sleep(Duration::from_millis(150));

        // BOTH py_pid and its child helper must still be alive!
        assert!(
            inspect_process(py_pid).is_ok_and(|p| p.state != 'Z'),
            "grabbed process died when old terminal window closed!"
        );
        assert!(
            inspect_process(child_pid).is_ok_and(|p| p.state != 'Z'),
            "child helper process died when old terminal window closed!"
        );

        // Resize paneo's PTY to 200x50 and verify the grabbed process sees the full new size!
        let ws = libc::winsize {
            ws_row: 50,
            ws_col: 200,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(master_b.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
        master_b.write_all(b"check\n").unwrap();
        master_b.flush().unwrap();

        let out = read_master_until(&mut master_b, "ALIVE:200x50:None", Duration::from_secs(2));
        assert!(
            out.contains("ALIVE:200x50:None"),
            "expected grabbed process alive with resized 200x50 PTY and live child, got: {out:?}"
        );

        unsafe {
            let _ = libc::kill(child_pid as libc::pid_t, libc::SIGKILL);
            let _ = libc::kill(py_pid as libc::pid_t, libc::SIGKILL);
        }
        let _ = old_bash.kill();
        let _ = old_bash.wait();
    }

    #[test]
    fn shorten_home_requires_directory_boundary() {
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            assert_eq!(shorten_home(&home), "~");
            assert_eq!(shorten_home(&format!("{home}/docs")), "~/docs");
            let sibling = format!("{home}2/docs");
            assert_eq!(shorten_home(&sibling), sibling);
        }
    }

    #[test]
    fn parse_proc_stat_header_rejects_malformed_and_handles_parens_in_comm() {
        assert!(parse_proc_stat_header("").is_err());
        assert!(parse_proc_stat_header("123 )( S 1 2 3 4 5").is_err());
        assert!(parse_proc_stat_header("123 (sh)").is_err());
        assert!(parse_proc_stat_header("123 (sh) S 1 2").is_err());
        let (comm, fields) =
            parse_proc_stat_header("42 (my (app)) S 1 42 42 34816 42 0").unwrap();
        assert_eq!(comm, "my (app)");
        assert_eq!(fields[0], "S");
        assert_eq!(fields[1], "1");
    }
}
