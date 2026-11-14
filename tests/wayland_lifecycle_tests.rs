//! Headless-compositor lifecycle tests. These spawn an isolated headless sway
//! (never the live session) and drive the real binary against it.
//!
//! They are opt-in: set `HYPOTHESIS_WAYLAND_TESTS=1` to run them, e.g.
//!
//! ```sh
//! HYPOTHESIS_WAYLAND_TESTS=1 cargo test --test wayland_lifecycle_tests
//! ```
//!
//! Without that variable, or when sway/bash is unavailable, each test skips
//! (returns early) so the default `cargo test` / pre-commit run stays fast and
//! compositor-free.

use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// A child process killed on drop, so a panicking assertion still tears down sway
/// and the terminal.
struct Reap(Option<Child>);

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn tool_present(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Poll `cond` until it holds or `budget` elapses.
fn wait_until(budget: Duration, cond: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() >= budget {
            return false;
        }
        sleep(Duration::from_millis(50));
    }
}

/// Removing the output a surface is on must recompute the screen size. On sway
/// there is no `wl_surface::leave` before the output's `global_remove`, so only the
/// removal-path recompute updates `CSI 15 t`; without it the stale size persists.
#[test]
fn output_removal_recomputes_screen_size() {
    if std::env::var_os("HYPOTHESIS_WAYLAND_TESTS").is_none() {
        eprintln!("skip: set HYPOTHESIS_WAYLAND_TESTS=1 to run headless-compositor tests");
        return;
    }
    if !tool_present("sway") || !tool_present("swaymsg") || !tool_present("bash") {
        eprintln!("skip: sway/swaymsg/bash not available");
        return;
    }

    let dir = std::env::temp_dir().join(format!("strs_wl_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    let disp_f = dir.join("disp");
    let sock_f = dir.join("sock");
    let qout = dir.join("qout");
    let cfg = dir.join("sway.cfg");

    // A single 800x600 headless output; report the assigned display + IPC socket.
    fs::write(
        &cfg,
        format!(
            "output HEADLESS-1 mode 800x600\n\
             exec sh -c 'echo \"$WAYLAND_DISPLAY\" > {disp}; echo \"$SWAYSOCK\" > {sock}'\n",
            disp = disp_f.display(),
            sock = sock_f.display(),
        ),
    )
    .expect("write sway config");

    let Ok(sway) = Command::new("sway")
        .arg("-c")
        .arg(&cfg)
        .env_remove("WAYLAND_DISPLAY")
        .env("WLR_BACKENDS", "headless")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("skip: could not spawn sway");
        return;
    };
    let _sway = Reap(Some(sway));

    // Wait for content, not existence: the shell's `> file` opens (creates)
    // the file before the value lands, so an exists() poll can read an empty
    // string from the race window.
    let read_value =
        |f: &std::path::Path| fs::read_to_string(f).unwrap_or_default().trim().to_owned();
    if !wait_until(Duration::from_secs(10), || {
        !read_value(&disp_f).is_empty() && !read_value(&sock_f).is_empty()
    }) {
        eprintln!("skip: headless sway did not come up");
        return;
    }
    let display = read_value(&disp_f);
    let swaysock = read_value(&sock_f);

    // Child: record the `CSI 15 t` (screen px) reply `[5;H;Wt` before and after the
    // output is unplugged. Both queries poll bounded (40 x 0.25 s): the baseline
    // until the reply is non-zero (the reply is `5;0;0` until the surface enters
    // the output - a fixed sleep flaked on loaded machines), the post-unplug one
    // until it *is* zero (the unplug lands at some point after `before=` appears).
    let script = format!(
        "for i in $(seq 40); do printf '\\033[15t'; IFS= read -r -d t a; \
           case \"$a\" in *'5;0;0'*) sleep 0.25;; *) break;; esac; done; \
         printf 'before=%s\\n' \"$a\" | tr -d '\\033' >> {q}; \
         for i in $(seq 40); do printf '\\033[15t'; IFS= read -r -d t b; \
           case \"$b\" in *'5;0;0'*) break;; *) sleep 0.25;; esac; done; \
         printf 'after=%s\\n' \"$b\" | tr -d '\\033' >> {q}; \
         sleep 5",
        q = qout.display(),
    );
    let Ok(term) = Command::new(env!("CARGO_BIN_EXE_hypothesis"))
        .env("WAYLAND_DISPLAY", &display)
        .args(["--", "bash", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("skip: could not spawn hypothesis");
        return;
    };
    let _term = Reap(Some(term));

    let read_q = || fs::read_to_string(&qout).unwrap_or_default();
    assert!(
        wait_until(Duration::from_secs(15), || read_q().contains("before=")),
        "no baseline screen-size report was produced"
    );
    let _ = Command::new("swaymsg")
        .env("SWAYSOCK", &swaysock)
        .args(["output", "HEADLESS-1", "unplug"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    assert!(
        wait_until(Duration::from_secs(15), || read_q().contains("after=")),
        "no post-unplug screen-size report was produced"
    );

    let out = read_q();
    let before = out.lines().find(|l| l.starts_with("before=")).unwrap_or("");
    let after = out.lines().find(|l| l.starts_with("after=")).unwrap_or("");
    // On the 800x600 output the screen size is 600x800; after the surface's only
    // output is gone a recompute reports 0x0, where the bug would keep 600x800.
    assert!(
        before.contains("5;600;800"),
        "baseline should reflect the output size, got {before:?}"
    );
    assert!(
        after.contains("5;0;0"),
        "screen size must recompute after output removal, got {after:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
