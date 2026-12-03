# Grabbing running processes (`paneo grab`)

If you started a command or TUI in a regular terminal and forgot to open `paneo` first, you can move the running process into a `paneo` pane without restarting it using `paneo grab` (aliases: `adopt`, `take`).

## Usage

```bash
paneo grab                     # list foreground terminal apps outside paneo (PID, dir, age, TTY, command)
paneo grab --all               # include background helpers and processes already inside paneo
paneo grab 48123               # move PID 48123 into paneo
paneo grab 48123 --split       # force a split even inside a fresh single-pane tab
paneo grab 48123 --down        # split downward instead of right
paneo grab 48123 -s work       # add PID 48123 as a split in session "work"
paneo grab 48123 -s work --tab # open PID 48123 in a new tab of session "work"
paneo grab 48123 --new-session # always open in a brand-new session
paneo grab 48123 -d            # transfer in the background without attaching
paneo grab 48123 --sudo        # skip the sudo confirmation prompt when elevation is needed
```

When run from inside a fresh single-pane `paneo` tab without `--split` or `--tab`, `paneo grab` replaces that empty shell pane in place so the grabbed process gets the full window width.

## How it works

On Linux `x86_64`, `paneo grab` uses `ptrace` syscall injection (`src/repty.rs`) to:

1. Open a new PTY in the `paneo` daemon.
2. Detach process-group peers and set `SIGHUP` to `SIG_IGN` on the grabbed process so closing the old terminal window does not kill the moved app or its child processes.
3. Migrate the controlling terminal (`setsid` + `TIOCSCTTY`), redirect terminal file descriptors (`dup2`), preserve `termios` and `O_NONBLOCK` flags, and re-register `epoll` terminal descriptors (`EPOLL_CTL_DEL` + `dup2` + `EPOLL_CTL_ADD`) so async TUIs (Node.js, Tokio, etc.) keep receiving input.
4. Resume `Ctrl+Z`-stopped processes and send `SIGWINCH` so the app repaints at the pane's exact dimensions.

## Permissions (`yama.ptrace_scope`)

Most Linux distros set `kernel.yama.ptrace_scope=1`, which blocks attaching to non-child processes without `CAP_SYS_PTRACE`. When that happens, `paneo grab` prompts to elevate just the short `ptrace` helper step with `sudo` (or you can pass `--sudo`).

To allow passwordless grabs without `sudo`:

```bash
sudo setcap cap_sys_ptrace=ep ~/.local/bin/paneo
```

Note that reinstalling or updating the binary replaces the file on disk, so you will need to re-run `setcap` after an update if you rely on it.
