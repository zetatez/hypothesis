//! Pseudo-terminal: spawn `$SHELL` (or a command-line command) on a PTY.
//!
//! Mirrors the role of foot's `slave.c`/`spawn.c`. Uses `libc::openpty` +
//! `login_tty` (the platform syscall layer) rather than a heavyweight C library.
//! The master fd is read into [`Terminal::feed`](crate::terminal::Terminal::feed)
//! and written from the terminal's
//! [`reply`](crate::terminal::Terminal::reply) buffer and keyboard input.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Set by the SIGCHLD handler, read once per wait: foot's `received_signals[]`
/// (fdm.c), which its `signal_handler` sets and `fdm_poll` clears as it runs the
/// handler registered for each flag it finds set.
static GOT_SIGCHLD: AtomicBool = AtomicBool::new(false);

/// SIGCHLD handler, async-signal-safe by construction: one relaxed store and
/// nothing else, as foot's `signal_handler` is a pair of plain stores.
extern "C" fn on_sigchld(_signo: libc::c_int) {
    GOT_SIGCHLD.store(true, Ordering::Relaxed);
}

/// Route SIGCHLD through the poll wait, foot's `fdm_signal_add` (fdm.c): block it
/// everywhere, catch it with a flag, and hand the *unblocked* mask to the wait, so
/// the only place it can land is inside that wait. A child exiting then wakes the
/// loop wherever it is, which is what lets a reap happen without anything reading
/// the PTY - during an interactive resize, say, where the read is paused. Returns
/// the mask to wait under: the caller's, with SIGCHLD cleared.
///
/// Must run before any thread is spawned, the block being inherited: a render
/// worker with SIGCHLD unblocked could take the delivery instead, and the wait
/// would sleep through it. Nothing inherits it across an exec - every child
/// clears its mask in [`reset_child_signals`] first, as foot's `slave.c` and
/// `spawn.c` do.
pub fn block_sigchld() -> io::Result<libc::sigset_t> {
    // SAFETY: every out-param is a live, zeroed `sigset_t`/`sigaction` owned here.
    unsafe {
        let mut blocked: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut blocked);
        libc::sigaddset(&raw mut blocked, libc::SIGCHLD);
        let mut original: libc::sigset_t = std::mem::zeroed();
        if libc::sigprocmask(libc::SIG_BLOCK, &raw const blocked, &raw mut original) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigchld as *const () as libc::sighandler_t;
        libc::sigemptyset(&raw mut action.sa_mask);
        if libc::sigaction(libc::SIGCHLD, &raw const action, ptr::null_mut()) != 0 {
            let err = io::Error::last_os_error();
            libc::sigprocmask(libc::SIG_SETMASK, &raw const original, ptr::null_mut());
            return Err(err);
        }
        Ok(original)
    }
}

/// Whether a SIGCHLD has landed since the last call, clearing the flag: the
/// read foot's `fdm_poll` does of `received_signals[]` after its wait.
pub fn take_sigchld() -> bool {
    GOT_SIGCHLD.swap(false, Ordering::Relaxed)
}

/// Reset the signal disposition a child inherits, foot's `slave.c` and
/// `spawn.c`: an empty mask (SIGCHLD is blocked in this process, and a mask
/// survives exec) and `SIG_DFL` for SIGHUP and SIGPIPE (Rust's `Command` resets
/// SIGPIPE but not the mask or SIGHUP).
///
/// # Safety
/// Runs in the forked child, between fork and exec, so everything it calls must
/// be async-signal-safe. These three are.
pub unsafe fn reset_child_signals() -> io::Result<()> {
    // SAFETY: the caller's contract, plus live out-params owned here.
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut mask);
        if libc::sigprocmask(libc::SIG_SETMASK, &raw const mask, ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut dfl.sa_mask);
        if libc::sigaction(libc::SIGHUP, &raw const dfl, ptr::null_mut()) != 0
            || libc::sigaction(libc::SIGPIPE, &raw const dfl, ptr::null_mut()) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// How long [`Pty::terminate`] gives the child after each signal before the
/// next: foot's 30 s (`term_shutdown`'s terminate timer, which sends SIGTERM
/// on its first expiry and SIGKILL on its second; `term_destroy`'s `alarm(30)`
/// keeps the same steps for a loop that ends with the child alive).
const TERMINATE_GRACE: Duration = Duration::from_secs(30);

/// A spawned child on a PTY. The master side is `master`.
pub struct Pty {
    pub master: OwnedFd,
    pub child: Child,
    /// The child's exit code once it has been reaped - foot's
    /// `shutdown.client_has_terminated` and `shutdown.exit_status`, which its
    /// reaper writes from SIGCHLD. Knowing the status does not close the master:
    /// under `-H`/`--hold` the remains of the child's output are still there to
    /// be read, as they are for foot, whose `ptmx` outlives the same callback.
    exit_code: Option<u8>,
    /// Whether the master has been given up - foot's `ptmx = -1`, which its
    /// `fdm_ptmx` writes with the `fdm_del` it does on the hangup it reads. It is
    /// then dropped from the poll set, not read, and refuses slave output
    /// ([`Self::live_master`]).
    master_dead: bool,
    /// Whether the master has reported a hangup on a wake the read could not act
    /// on (paused by a drag-resize). Sticky, as the hangup is: it is what keeps
    /// the master out of the poll set for the rest of the pause, and the resumed
    /// read gives the master up for good. foot has no such note, which is the
    /// spin it keeps (port.rst: `hold-drag-hup-spin`).
    hangup_seen: bool,
}

/// Build a `winsize` whose pixel fields report the text-area size, like foot's
/// `tiocswinsz` (render.c): `cols * cell_width` by `rows * cell_height`, in device
/// pixels. Some clients (image protocols, layout-aware TUIs) read these for the
/// pixels-per-cell ratio - leaving them 0 hides that. The fields are `unsigned
/// short`, so a huge grid wraps the low 16 bits, exactly as foot's `int ->
/// unsigned short` assignment (unreachable at any real cell size).
fn make_winsize(rows: u16, cols: u16, cell_w: u16, cell_h: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: cols.wrapping_mul(cell_w),
        ws_ypixel: rows.wrapping_mul(cell_h),
    }
}

impl Pty {
    /// Open a PTY sized `rows`x`cols` and spawn the shell, or `command` if given.
    /// With `login_shell`, the program is launched as a login shell (a `-` arg0
    /// prefix), like foot's `login_shell`. `working_directory` overrides the child
    /// cwd (foot's `-D`); `term` is its `TERM` value (foot's `conf->term`).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        rows: u16,
        cols: u16,
        cell_w: u16,
        cell_h: u16,
        command: Option<&[OsString]>,
        login_shell: bool,
        working_directory: Option<&Path>,
        term: &OsStr,
    ) -> io::Result<Self> {
        let mut master_raw: RawFd = -1;
        let mut slave_raw: RawFd = -1;
        // foot opens the slave with a placeholder 24x80 / no-pixels winsize and
        // overwrites it via `tiocswinsz` once the window configures; Hypothesis already
        // knows the real grid and cell size here, so seed both up front (the child
        // gets correct pixels even if the first configure keeps the grid unchanged).
        let winsize = make_winsize(rows, cols, cell_w, cell_h);

        // SAFETY: out-params are valid; null name/termios are accepted.
        let rc = unsafe {
            libc::openpty(
                &raw mut master_raw,
                &raw mut slave_raw,
                ptr::null_mut(),
                ptr::null(),
                &raw const winsize,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: openpty handed us ownership of both fds. Own them up front so
        // they close on every error path below; `pre_exec` only needs the raw
        // slave fd (a Copy `RawFd`), since `login_tty` runs in the forked child.
        let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
        set_nonblocking(master_raw)?;
        set_cloexec(master_raw)?; // closed on exec so the child can't reach it
        // foot sets IUTF8 on the slave (`slave.c`) so the kernel line discipline
        // treats input as UTF-8 and erases multibyte characters as single units
        // in canonical mode. Best-effort, like foot (a failure just falls back to
        // byte-wise erase).
        set_iutf8(slave_raw);

        let shell;
        let (program, args): (&OsStr, &[OsString]) = match command {
            Some(argv) if !argv.is_empty() => (&argv[0], &argv[1..]),
            _ => {
                shell = resolve_shell();
                (OsStr::new(&shell), &[])
            }
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        set_child_env(&mut cmd, program, working_directory, term);
        // Login shell: prepend `-` to argv[0] so the shell sources its login
        // profile (foot's slave.c `"-" + argv[0]`).
        if let Some(arg0) = login_arg0(program, login_shell) {
            cmd.arg0(arg0);
        }

        // SAFETY: every call here is async-signal-safe. Porting foot's `slave.c`,
        // the child first restores default signal handling, then `login_tty`
        // makes the slave the controlling terminal and dups it to
        // stdin/stdout/stderr.
        unsafe {
            cmd.pre_exec(move || {
                reset_child_signals()?;
                if libc::login_tty(slave_raw) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd.spawn()?;

        // The parent has no use for the slave; dropping the owner closes it.
        drop(slave);

        // Don't keep the parent pinned to the original cwd - it may be an
        // ephemeral path (e.g. a removable mount), and holding it open would block
        // the user from unmounting it. foot's parent chdir("/")s after the fork
        // for the same reason; the child's cwd was already set on `cmd` above.
        let _ = std::env::set_current_dir("/");

        Ok(Self {
            master,
            child,
            exit_code: None,
            master_dead: false,
            hangup_seen: false,
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }

    /// The master to write slave output to, or `None` once it has been given up:
    /// foot's `ptmx < 0` guard ("We're probably in "hold"") in `term_to_slave` /
    /// `term_paste_data_to_slave`. Nothing can drain a queue then, so writers
    /// refuse bytes at the source.
    pub fn live_master(&self) -> Option<BorrowedFd<'_>> {
        (!self.master_dead).then(|| self.master.as_fd())
    }

    /// Collect the child if it has exited, without waiting, recording its exit
    /// code as [`reap`](Self::reap) would. Returns whether it is now reaped.
    ///
    /// Called from the SIGCHLD pass, where the child is known to be reapable -
    /// foot's reaper calls `waitpid(-1, WNOHANG)` at the same point (`fdm_reap`,
    /// reaper.c) and dispatches by pid.
    pub fn try_reap(&mut self) -> bool {
        if self.exit_code.is_some() {
            return true;
        }
        // Err means already reaped or unwaitable: nothing useful to report.
        let Ok(Some(status)) = self.child.try_wait() else {
            return false;
        };
        self.exit_code = Some(child_exit_code(status));
        true
    }

    /// Give up the master, foot's `ptmx = -1`: the hangup has been read, so there
    /// is nothing left to read and nothing that could drain a write.
    pub fn close_master(&mut self) {
        self.master_dead = true;
    }

    /// Record a hangup the read could not act on. See [`Self::hung_up`].
    pub fn note_hangup(&mut self) {
        self.hangup_seen = true;
    }

    /// Whether the master has reported a hangup that has not been read yet: it
    /// has nothing more to say, so a poll set with nothing else to watch it for
    /// leaves it out.
    pub fn hung_up(&self) -> bool {
        self.hangup_seen
    }

    /// Reap the child, once, and return the exit code to propagate (foot's
    /// reaper: the process's own exit status, or the raw signal number when
    /// killed by a signal; see [`child_exit_code`]). Reached when the main loop
    /// ends: because the child exited, in which case the SIGCHLD pass has
    /// already collected it and the stored code comes back, or because the
    /// window was closed with the child still running, in which case
    /// `terminate` gracefully hangs it up (SIGHUP, escalating to TERM/KILL) so
    /// the wait does not block.
    pub fn reap(&mut self) -> u8 {
        if let Some(code) = self.exit_code {
            return code;
        }
        self.terminate();
        // An Err means already reaped or unwaitable: nothing useful to report.
        let code = self.child.wait().map_or(0, child_exit_code);
        self.exit_code = Some(code);
        code
    }

    /// Read available output. Returns `Ok(0)` on EOF (child exited).
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe {
            libc::read(
                self.master.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    /// Inform the kernel of a new window size (so the child gets SIGWINCH). The
    /// `cell_w`/`cell_h` device-pixel cell metrics fill the winsize pixel fields,
    /// like foot's `tiocswinsz`.
    pub fn set_winsize(&self, rows: u16, cols: u16, cell_w: u16, cell_h: u16) {
        let winsize = make_winsize(rows, cols, cell_w, cell_h);
        // Best-effort, like foot: a failed TIOCSWINSZ just means the child
        // misses one SIGWINCH. Make the discard explicit (no bare-expr lint).
        let _ = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &winsize) };
    }
}

impl Pty {
    /// Gracefully terminate the child, foot's teardown of its slave: if the child
    /// has already exited, do nothing; otherwise SIGHUP the process *group*
    /// (`login_tty` made the child a session leader, so its PGID equals its PID
    /// and `-pid` signals the group), letting a cooperative shell exit cleanly,
    /// and escalate to SIGTERM then SIGKILL only if it ignores the signal,
    /// [`TERMINATE_GRACE`] apart. foot's window close does this asynchronously
    /// (`term_shutdown`: the SIGHUP, then a 30 s timer for the rest, the event
    /// loop running on until the reaper reports the child gone); `term_destroy`
    /// blocks in `waitpid` under an `alarm` with the same steps when the loop
    /// ends with the child alive. This blocks and polls, which a wait this long
    /// does not notice: the loop has nothing left to service once the window
    /// is down.
    ///
    /// Blocking, so the caller must have taken the window down first - a client
    /// that ignores SIGHUP holds the process for a minute.
    pub(crate) fn terminate(&mut self) {
        // Already exited (the common case: the shell exited -> EOF): foot skips
        // signalling when `client_has_terminated`.
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = self.child.id() as libc::pid_t;
        for (sig, grace) in [
            (libc::SIGHUP, TERMINATE_GRACE),
            (libc::SIGTERM, TERMINATE_GRACE),
            (libc::SIGKILL, Duration::ZERO),
        ] {
            // Negative pid -> the whole process group.
            unsafe { libc::kill(-pid, sig) };
            if grace.is_zero() {
                break; // after SIGKILL the wait below reaps it
            }
            let start = Instant::now();
            while start.elapsed() < grace {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return; // exited within the grace period
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Gracefully hang up the child so it doesn't linger after the window
        // closes (a no-op if it already exited), then reap it.
        self.terminate();
        let _ = self.child.wait();
    }
}

/// The shell to spawn when no command was given. Ports foot's `get_shell`: use
/// `$SHELL` whenever it is set (verbatim, even if empty), else the user's login
/// shell from the passwd database (`getpwuid(getuid())->pw_shell`), else `sh`.
fn resolve_shell() -> String {
    resolve_shell_from(std::env::var("SHELL").ok())
}

/// [`resolve_shell`] with the `$SHELL` value injected, so the tier order is
/// testable without mutating the (process-global, test-racy) environment.
fn resolve_shell_from(env_shell: Option<String>) -> String {
    // foot's `get_shell` uses `getenv("SHELL")` whenever it is non-NULL -
    // including an empty string - and falls through only when it is unset, with a
    // PATH-relative `sh` as the final fallback.
    if let Some(shell) = env_shell {
        return shell;
    }
    passwd_shell().unwrap_or_else(|| "sh".to_string())
}

/// The login shell from the passwd database (`getpwuid(getuid())->pw_shell`).
/// `None` only when the lookup fails, so the caller falls back to `sh`; an empty
/// `pw_shell` is returned verbatim, as in foot's `get_shell`.
fn passwd_shell() -> Option<String> {
    // SAFETY: getpwuid returns a pointer to a static/thread-local passwd buffer
    // (or NULL). We read pw_shell and copy the C string before any other libc
    // call could overwrite the buffer.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() {
            return None;
        }
        let shell = (*pw).pw_shell;
        if shell.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr(shell).to_str().ok()?.to_string())
    }
}

/// Set up the child's environment, porting foot's `slave.c`.
///
/// - `TERM=<term>`, foot's `conf->term` (default `hypothesis`, overridable with
///   `-t`/`--term`). At the default value the matching terminfo
///   (`terminfo/hypothesis.info`, installed by `make install`) is what tmux and other
///   apps read for Hypothesis's capabilities; the entry must be installed
///   (`make install`, or `tic -x terminfo/hypothesis.info`) and there is no fallback.
///   A `-t` override (e.g. `xterm-256color`) is for hosts lacking that entry.
/// - `TERMINFO`, only when a directory was baked in at build time (foot's
///   `FOOT_TERMINFO_PATH`, from its `custom-terminfo-install-location`). It pins
///   the terminfo search dir so `TERM=hypothesis` resolves under a non-standard
///   `PREFIX` ncurses would not search; unset by default (a plain `cargo build`),
///   exactly as foot leaves it undefined unless a packager opts in.
/// - `COLORTERM=truecolor`: many apps gate 24-bit colour on `$COLORTERM` rather
///   than terminfo, so this must be set for them to emit truecolor.
/// - `PWD`: the working directory. foot sets `PWD=cwd` after `chdir`-ing the
///   child there; Hypothesis uses the same directory for the child cwd and `PWD`. The
///   base is `working_directory` (foot's `-D`) when given, else the process cwd;
///   the `$PWD` reconciliation below applies to whichever it is.
/// - `SHELL`: the spawned `program`, but only when it is a login shell listed in
///   `/etc/shells` (foot's `is_valid_shell` gate) - so `-- some-command` does not
///   masquerade as the user's shell.
/// - Unset other terminals' identifying variables, so that launching Hypothesis from
///   within another terminal does not leak that terminal's identity to the child
///   (which would make apps misdetect the terminal).
fn set_child_env(
    cmd: &mut Command,
    program: &OsStr,
    working_directory: Option<&Path>,
    term: &OsStr,
) {
    cmd.env("TERM", term);
    cmd.env("COLORTERM", "truecolor");
    // Pin TERMINFO when a custom install location was baked in at build time
    // (foot's `#if defined(FOOT_TERMINFO_PATH)`); unset otherwise, so the child
    // uses ncurses' standard search - foot's default and Hypothesis's prior behaviour.
    if let Some(path) = terminfo_path() {
        cmd.env("TERMINFO", path);
    }
    set_child_cwd(cmd, working_directory, std::env::current_dir().ok());

    // foot's `slave.c` scrub list (terminal-specific variables from the parent).
    for var in [
        "TERM_PROGRAM",         // Wezterm, Ghostty
        "TERM_PROGRAM_VERSION", // Wezterm, Ghostty
        "TERMINAL_NAME",        // Contour
        "TERMINAL_VERSION_STRING",
        "TERMINAL_VERSION_TRIPLE",
        "XTERM_SHELL",
        "XTERM_VERSION",
        "XTERM_LOCALE",
        "MLTERM",
        "ZUTTY_VERSION",
        "GHOSTTY_BIN_DIR",
        "GHOSTTY_SHELL_INTEGRATION_NO_SUDO",
        "GHOSTTY_RESOURCES_DIR",
        "KITTY_WINDOW_ID",
        "KITTY_PID",
        "KITTY_PUBLIC_KEY",
        "KITTY_INSTALLATION_DIR",
        "CONTOUR_PROFILE",
        "WEZTERM_PANE",
        "WEZTERM_EXECUTABLE",
        "WEZTERM_CONFIG_FILE",
        "WEZTERM_EXECUTABLE_DIR",
        "WEZTERM_UNIX_SOCKET",
        "WEZTERM_CONFIG_DIR",
        "ALACRITTY_LOG",
        "ALACRITTY_WINDOW_ID",
        "ALACRITTY_SOCKET",
        "VTE_VERSION",
        "GNOME_TERMINAL_SERVICE",
        "GNOME_TERMINAL_SCREEN",
    ] {
        cmd.env_remove(var);
    }

    // foot's `[environment]` section: user-specified variables, applied after the
    // scrub above so they win over the inherited environment (foot's `slave.c`
    // loops `add_to_env` over `extra_env_vars`). An empty value *unsets* the
    // variable rather than defining it empty - foot takes the `del_from_env`
    // branch when `strlen(value) == 0`, so the `FOO=` idiom removes an inherited
    // `FOO` instead of leaving it defined-but-empty (which programs that test
    // for an absent vs empty variable would treat differently).
    if let Some(env) = crate::defaults::resolve().environment {
        for &(name, value) in env {
            if value.is_empty() {
                cmd.env_remove(name);
            } else {
                cmd.env(name, value);
            }
        }
    }

    // SHELL is set last, after `[environment]`, so the resolved login shell wins
    // over any `SHELL` placed in `[environment]` - foot adds it via `add_to_env`
    // after the `extra_env_vars` loop (`slave.c`). Only a real login shell listed
    // in `/etc/shells` is exported (foot's `is_valid_shell` gate), so a
    // `-- some-command` never masquerades as the user's shell. `/etc/shells` is
    // read as text, so a program that isn't valid UTF-8 can't be listed there.
    if program.to_str().is_some_and(is_valid_shell) {
        cmd.env("SHELL", program);
    }
}

/// The terminfo directory to pin `TERMINFO` to, or `None` to leave it unset.
/// Mirrors foot's build-time `FOOT_TERMINFO_PATH`: read at compile time from
/// `HYPOTHESIS_TERMINFO_PATH` (set by `make install PIN_TERMINFO=1` to the install
/// `TERMINFODIR`), `None` in a plain `cargo build` so the default behaviour is
/// unchanged. See [`resolve_terminfo_path`] for the empty-is-unset rule.
fn terminfo_path() -> Option<&'static str> {
    resolve_terminfo_path(option_env!("HYPOTHESIS_TERMINFO_PATH"))
}

/// Apply foot's `#if defined(FOOT_TERMINFO_PATH)` semantics to a baked-in value:
/// an absent OR empty string is "unset" (foot only defines the macro for a
/// non-empty `custom-terminfo-install-location`). Split from the `option_env!`
/// read so it is testable without depending on the build-time environment.
fn resolve_terminfo_path(raw: Option<&'static str>) -> Option<&'static str> {
    raw.filter(|s| !s.is_empty())
}

/// The `argv[0]` for a login shell, or `None` to leave it as the program path.
/// foot's `slave.c` prepends `-` to the whole `argv[0]` (e.g. `-/bin/bash`) when
/// `login_shell` is set; the leading `-` is the convention shells check to run as
/// a login shell.
fn login_arg0(program: &OsStr, login_shell: bool) -> Option<OsString> {
    login_shell.then(|| {
        let mut arg0 = OsString::from("-");
        arg0.push(program);
        arg0
    })
}

/// Point the child at its working directory, as both the cwd and `$PWD`:
/// `-D`/`--working-directory` when given (foot's `custom_cwd`), else the process
/// cwd. foot's `main.c` uses `custom_cwd ?: getcwd()`.
///
/// The process cwd is passed in rather than read here, for the same reason
/// [`preferred_cwd_with`] takes `$PWD`: it makes this testable without reading a
/// process global. That matters more than usual here - [`Pty::spawn`] chdir's
/// the process to `/` once the child is running, so a test reading the cwd
/// itself would race every test that spawns one.
fn set_child_cwd(
    cmd: &mut Command,
    working_directory: Option<&Path>,
    process_cwd: Option<PathBuf>,
) {
    let Some(cwd) = working_directory.map(Path::to_path_buf).or(process_cwd) else {
        return;
    };
    // Prefer $PWD over the canonical cwd when both resolve to the same
    // directory (foot's main.c): `current_dir` returns the symlink-resolved
    // path, but $PWD holds the (possibly symlinked) path the user actually
    // cd'd through, so honouring it keeps that path for the child's cwd + PWD.
    let dir = preferred_cwd(&cwd);
    cmd.current_dir(&dir);
    cmd.env("PWD", dir);
}

/// The working directory to hand the child: `$PWD` when it is set and resolves
/// (via `canonicalize`) to the same directory as `cwd`, else `cwd` itself.
/// Mirrors foot's `main.c` (`realpath($PWD) == realpath(cwd) -> use $PWD`): the
/// canonical `cwd` loses any symlink the user cd'd through, but `$PWD` preserves
/// it, so honouring it keeps the path the user expects.
fn preferred_cwd(cwd: &Path) -> PathBuf {
    preferred_cwd_with(cwd, std::env::var_os("PWD"))
}

/// [`preferred_cwd`] with `$PWD` passed in, so it is testable without mutating
/// the process-global environment.
fn preferred_cwd_with(cwd: &Path, pwd: Option<std::ffi::OsString>) -> PathBuf {
    if let Some(pwd) = pwd {
        let pwd = PathBuf::from(pwd);
        if let (Ok(rc), Ok(rp)) = (cwd.canonicalize(), pwd.canonicalize())
            && rc == rp
        {
            return pwd;
        }
    }
    cwd.to_path_buf()
}

/// Whether `path` is a login shell listed in `/etc/shells`. Ports foot's
/// `is_valid_shell`: each line is whitespace-trimmed, `#` comment lines are
/// skipped, and the comparison is exact. Returns `false` if `/etc/shells` is
/// missing or unreadable.
fn is_valid_shell(path: &str) -> bool {
    let Ok(contents) = std::fs::read_to_string("/etc/shells") else {
        return false;
    };
    contents.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#') && line == path
    })
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Enable `IUTF8` on the slave termios, porting foot's `slave.c`: the kernel
/// line discipline then erases multibyte (UTF-8) characters as single units in
/// canonical mode. Best-effort - a failure leaves the default (byte-wise erase).
fn set_iutf8(fd: RawFd) {
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &raw mut tio) } != 0 {
        return;
    }
    tio.c_iflag |= libc::IUTF8;
    let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const tio) };
}

/// The exit code to propagate for a reaped child, matching foot's `term_destroy`:
/// the process's own status when it exited normally (`WEXITSTATUS`), the raw
/// signal number when it was killed by a signal (`WTERMSIG` - NOT the shell's
/// `128 + signal` convention), and `EXIT_FAILURE` (1) if it did neither.
/// Truncated to `u8` (the process exit-code range).
fn child_exit_code(status: std::process::ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    // `code()` is `Some` only for a normal exit; `signal()` is `Some` only for a
    // signal death. foot reports the signal number directly in the latter case.
    status
        .code()
        .or_else(|| status.signal())
        .map_or(1, |v| v as u8)
}

/// Attempt a single non-blocking write to `master`, returning how many bytes
/// were accepted (may be fewer than `data.len()`). Returns `Ok(0)` when the fd
/// is not writable right now (`EAGAIN`); the caller should retry on the next
/// `POLLOUT`. Never blocks (the master is `O_NONBLOCK`), so it cannot busy-spin
/// or deadlock the event loop. Takes the fd rather than the [`Pty`] so the
/// output queue can be exercised against a pipe.
pub fn write_some(master: BorrowedFd, data: &[u8]) -> io::Result<usize> {
    if data.is_empty() {
        return Ok(0);
    }
    let n = unsafe {
        libc::write(
            master.as_raw_fd(),
            data.as_ptr().cast::<libc::c_void>(),
            data.len(),
        )
    };
    if n < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Ok(0);
        }
        return Err(err);
    }
    Ok(n as usize)
}

#[cfg(test)]
#[path = "pty_tests.rs"]
mod tests;
