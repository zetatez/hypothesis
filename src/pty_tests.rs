use super::*;
use std::ffi::OsStr;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn preferred_cwd_prefers_symlinked_pwd() {
    // C13: when $PWD is a symlink resolving to the same directory as the canonical
    // cwd, foot keeps $PWD (so the user's symlinked path is preserved); a $PWD
    // that resolves elsewhere is ignored in favour of the real cwd.
    let base = std::env::temp_dir();
    let real = base.join("strs_pty_cwd_real");
    let link = base.join("strs_pty_cwd_link");
    let _ = std::fs::remove_dir_all(&real);
    let _ = std::fs::remove_file(&link);
    std::fs::create_dir(&real).expect("mkdir");
    if std::os::unix::fs::symlink(&real, &link).is_err() {
        let _ = std::fs::remove_dir_all(&real);
        return; // no symlink support
    }

    // canonical cwd == real; $PWD == link (resolves to real) -> prefer $PWD.
    let chosen = preferred_cwd_with(&real, Some(link.clone().into_os_string()));
    assert_eq!(
        chosen, link,
        "a symlinked $PWD resolving to cwd must be preferred"
    );

    // $PWD pointing elsewhere is ignored.
    let other = preferred_cwd_with(&real, Some(base.into_os_string()));
    assert_eq!(
        other, real,
        "a $PWD that does not resolve to cwd is ignored"
    );

    // No $PWD -> the cwd itself.
    assert_eq!(preferred_cwd_with(&real, None), real);

    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&real);
}

#[test]
fn terminate_hangs_up_running_child_promptly() {
    // C12: terminate() SIGHUPs a still-running child (which exits on the default
    // SIGHUP disposition), reaping it within the first grace period - not blocking
    // and not jumping straight to SIGKILL. foot's blocking teardown escalates
    // SIGHUP -> SIGTERM -> SIGKILL only if the child ignores each.
    let Ok(mut pty) = Pty::spawn(
        24,
        80,
        8,
        16,
        Some(&["sleep".into(), "30".into()]),
        false,
        None,
        OsStr::new("hypothesis"),
    ) else {
        return; // no PTY available in this environment
    };
    let start = Instant::now();
    pty.terminate();
    assert!(
        start.elapsed() < Duration::from_millis(900),
        "SIGHUP should reap the child within the first grace period (took {:?})",
        start.elapsed()
    );
}

#[test]
fn terminate_is_noop_for_already_exited_child() {
    // C12: an already-exited child is reaped without signalling (foot skips the
    // teardown when the client has already terminated), so terminate returns at
    // once.
    let Ok(mut pty) = Pty::spawn(
        24,
        80,
        8,
        16,
        Some(&["true".into()]),
        false,
        None,
        OsStr::new("hypothesis"),
    ) else {
        return;
    };
    // Wait for `true` to exit.
    for _ in 0..400 {
        if matches!(pty.child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let start = Instant::now();
    pty.terminate();
    assert!(
        start.elapsed() < Duration::from_millis(50),
        "terminate on an exited child must be immediate (took {:?})",
        start.elapsed()
    );
}

#[test]
fn shell_resolution_order() {
    // foot's get_shell tiers: $SHELL -> passwd login shell -> sh.
    // A set $SHELL wins verbatim, including an empty value (foot uses getenv
    // whenever it is non-NULL).
    assert_eq!(resolve_shell_from(Some("/bin/zsh".into())), "/bin/zsh");
    assert_eq!(resolve_shell_from(Some(String::new())), "");

    // An unset $SHELL falls through to the passwd login shell, else the
    // PATH-relative sh - tied to passwd_shell() so this is deterministic across
    // environments (a minimal container with no passwd entry -> sh).
    let expected = passwd_shell().unwrap_or_else(|| "sh".to_string());
    assert_eq!(resolve_shell_from(None), expected);
}

#[test]
fn child_env_uses_process_cwd_for_pwd_and_child_cwd() {
    // With no `-D`, the child's cwd and $PWD both come from the process cwd.
    // Handed to `set_child_cwd` rather than read from the process: `Pty::spawn`
    // chdir's to `/`, and the tests that spawn one run beside this one, so
    // reading it here would pass or fail on thread scheduling.
    let cwd = std::env::temp_dir();
    let expect = preferred_cwd(&cwd);
    let mut cmd = Command::new("/bin/sh");

    set_child_cwd(&mut cmd, None, Some(cwd));

    assert_eq!(cmd.get_current_dir(), Some(expect.as_path()));
    let pwd = cmd
        .get_envs()
        .find_map(|(key, value)| (key == OsStr::new("PWD")).then_some(value))
        .flatten();
    assert_eq!(pwd, Some(expect.as_os_str()));
}

#[test]
fn child_env_working_directory_overrides_cwd() {
    // `-D`/`--working-directory` (foot's custom_cwd) sets the child cwd and PWD,
    // in place of the process cwd. `/` is guaranteed to exist and differ from the
    // test's cwd, and its $PWD reconciliation is a no-op (the real $PWD differs).
    let dir = Path::new("/");
    let mut cmd = Command::new("/bin/sh");
    set_child_env(
        &mut cmd,
        OsStr::new("/bin/sh"),
        Some(dir),
        OsStr::new("hypothesis"),
    );
    assert_eq!(cmd.get_current_dir(), Some(dir));
    let pwd = cmd
        .get_envs()
        .find_map(|(key, value)| (key == OsStr::new("PWD")).then_some(value))
        .flatten();
    assert_eq!(pwd, Some(OsStr::new("/")));
}

#[test]
fn child_env_term_is_configurable() {
    // TERM defaults to hypothesis but `-t`/`--term` (foot's conf->term) overrides it.
    let mut cmd = Command::new("/bin/sh");
    set_child_env(
        &mut cmd,
        OsStr::new("/bin/sh"),
        None,
        OsStr::new("xterm-256color"),
    );
    let term = cmd
        .get_envs()
        .find_map(|(key, value)| (key == OsStr::new("TERM")).then_some(value))
        .flatten();
    assert_eq!(term, Some(OsStr::new("xterm-256color")));
}

#[test]
fn terminfo_pin_treats_empty_as_unset() {
    // foot only defines FOOT_TERMINFO_PATH for a non-empty custom location; an
    // absent or empty build value leaves TERMINFO unset.
    assert_eq!(resolve_terminfo_path(None), None);
    assert_eq!(resolve_terminfo_path(Some("")), None);
    assert_eq!(
        resolve_terminfo_path(Some("/opt/hypothesis/share/terminfo")),
        Some("/opt/hypothesis/share/terminfo")
    );
}

#[test]
fn login_shell_prefixes_arg0() {
    // foot prepends `-` to the whole argv[0] for a login shell; off otherwise.
    assert_eq!(
        login_arg0(OsStr::new("/bin/bash"), true).as_deref(),
        Some(OsStr::new("-/bin/bash"))
    );
    assert_eq!(login_arg0(OsStr::new("/bin/bash"), false), None);
}

#[test]
fn make_winsize_reports_text_area_pixels() {
    // foot's tiocswinsz fills the pixel fields with cols*cell_width by
    // rows*cell_height; Hypothesis used to leave them 0.
    let ws = make_winsize(24, 80, 8, 16);
    assert_eq!((ws.ws_col, ws.ws_row), (80, 24));
    assert_eq!(ws.ws_xpixel, 80 * 8);
    assert_eq!(ws.ws_ypixel, 24 * 16);
}

#[test]
fn spawn_winsize_pixels_reach_kernel() {
    // The pixel fields must actually reach the kernel so a child's TIOCGWINSZ sees
    // them - the bug was a hard-coded 0x0 pixel size.
    let Ok(mut pty) = Pty::spawn(
        24,
        80,
        8,
        16,
        Some(&["sleep".into(), "30".into()]),
        false,
        None,
        OsStr::new("hypothesis"),
    ) else {
        return; // no PTY available in this environment
    };
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(pty.master.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
    pty.terminate();
    assert_eq!(rc, 0, "TIOCGWINSZ on the master must succeed");
    assert_eq!((ws.ws_col, ws.ws_row), (80, 24));
    assert_eq!(ws.ws_xpixel, 80 * 8, "ws_xpixel must be cols*cell_w");
    assert_eq!(ws.ws_ypixel, 24 * 16, "ws_ypixel must be rows*cell_h");
}

#[test]
fn child_env_terminfo_matches_pin() {
    // set_child_env sets TERMINFO exactly when a path was baked in (None in a
    // plain build, so no TERMINFO; Some when built with HYPOTHESIS_TERMINFO_PATH).
    let mut cmd = Command::new("/bin/sh");
    set_child_env(
        &mut cmd,
        OsStr::new("/bin/sh"),
        None,
        OsStr::new("hypothesis"),
    );
    let terminfo = cmd
        .get_envs()
        .find_map(|(key, value)| (key == OsStr::new("TERMINFO")).then_some(value))
        .flatten();
    assert_eq!(terminfo, terminfo_path().map(OsStr::new));
}

#[test]
fn child_exit_code_propagates_status_and_signal() {
    // foot's term_destroy: a normal exit propagates the process's own code
    // (WEXITSTATUS), a signal death propagates the RAW signal number (WTERMSIG),
    // not the shell's 128 + signal convention.
    let status = std::process::Command::new("sh")
        .args(["-c", "exit 3"])
        .status()
        .expect("spawn sh");
    assert_eq!(child_exit_code(status), 3);

    // Self-terminate with SIGTERM (15): foot reports 15, not 128 + 15.
    let status = std::process::Command::new("sh")
        .args(["-c", "kill -TERM $$"])
        .status()
        .expect("spawn sh");
    assert_eq!(child_exit_code(status), 15);
}

#[test]
fn sigchld_is_delivered_inside_the_wait() {
    // The reaper rests on this: SIGCHLD blocked everywhere, caught by a flag, and
    // unblocked only for the wait (foot's `fdm_signal_add` + the sigmask it hands
    // `epoll_pwait`). Raised while blocked, the signal must stay pending until the
    // wait takes it - which is also why the wait has to be able to *sleep*: a
    // permanently-ready fd would return from it without ever delivering.
    let mask = block_sigchld().expect("install the SIGCHLD handler");
    take_sigchld();
    unsafe { libc::raise(libc::SIGCHLD) };
    // Pending on this thread, not delivered. Asked of the kernel rather than of
    // the flag: the handler is process-wide, and a sibling test's child exiting
    // on another thread sets the same flag.
    let pending = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigpending(&raw mut set);
        libc::sigismember(&raw const set, libc::SIGCHLD)
    };
    assert_eq!(pending, 1, "blocked, so the signal waits");
    let ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    let rc = unsafe { libc::ppoll(ptr::null_mut(), 0, &raw const ts, &raw const mask) };
    assert_eq!(rc, -1, "the wait is interrupted by the signal it unblocks");
    assert!(take_sigchld(), "the handler ran");
}
