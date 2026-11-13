#!/usr/bin/env python3
# SPDX-License-Identifier: MIT

"""Run st-rs inside its own temporary WESTON session.

This gives st-rs an isolated Wayland compositor that does not depend on (or open
windows on) the user's desktop. By default WESTON runs with its `headless`
backend, which renders off-screen with no GPU -- ideal for CI and for taking
deterministic screenshots of the terminal.

All trailing arguments are forwarded to st-rs, e.g.::

    _misc/headless_weston.py --window-state fullscreen -- sh -c 'echo hello; sleep 5'

Environment variables:

- `STRS_BIN`: the st-rs binary to run (defaults to the release build, then the
  debug build, under `<repo>/target/`).
- `WESTON_BIN`: the weston binary (defaults to `weston` on `PATH`).
- `USE_WINDOW`: when nonzero, run WESTON with its windowed (wayland) backend on
  the host compositor instead of `headless`, so the session is visible. Needs a
  running host Wayland session and GPU access.
- `STRS_SHOT`: when set to a path, st-rs is launched, a screenshot of the session
  is written to that path after `STRS_SHOT_DELAY` seconds, then st-rs is stopped.
  Without it, the script waits for st-rs to exit and forwards its exit code.
- `STRS_SHOT_DELAY`: seconds to wait before the screenshot (default `2.0`).
- `WESTON_WIDTH` / `WESTON_HEIGHT`: output size (default `1280` x `800`).
- `WESTON_SCALE`: integer output scale (default `1`); `2` exercises the HiDPI
  path -- st-rs then renders a buffer at `WESTON_WIDTH*scale` device pixels.
- `VERBOSE`: when nonzero, stream WESTON's output and print the commands run.

The headless backend exposes no input devices (no `wl_seat`), so this harness is
for rendering/screenshot verification, not input injection.

Modelled on wfm's `_misc/headless_weston.py`.
"""

__all__ = (
    "main",
)

import os
import signal
import subprocess
import sys
import tempfile
import time

from collections.abc import (
    Sequence,
)
from typing import (
    Any,
)


def _environ_nonzero(var: str) -> bool:
    return os.environ.get(var, "").lstrip("0") != ""


# Repository root: this file lives at `<repo>/_misc/headless_weston.py`.
_REPO_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def _default_strs_bin() -> str:
    """The release build if present, else the debug build (either may exist)."""
    release = os.path.join(_REPO_DIR, "target", "release", "st-rs")
    debug = os.path.join(_REPO_DIR, "target", "debug", "st-rs")
    return release if os.path.exists(release) else debug


_STRS_BIN = os.environ.get("STRS_BIN", "") or _default_strs_bin()
_WESTON_BIN = os.environ.get("WESTON_BIN", "weston")

_USE_WINDOW = _environ_nonzero("USE_WINDOW")
_VERBOSE = _environ_nonzero("VERBOSE")

_WESTON_WIDTH = os.environ.get("WESTON_WIDTH", "1280")
_WESTON_HEIGHT = os.environ.get("WESTON_HEIGHT", "800")
_WESTON_SCALE = os.environ.get("WESTON_SCALE", "1")


def _runtime_dir() -> str:
    xdg = os.environ.get("XDG_RUNTIME_DIR", "")
    if not xdg:
        xdg = "/run/user/{:d}".format(os.getuid())
    return xdg


def _wait_for_socket(socket: str, *, timeout: float) -> bool:
    """Poll `XDG_RUNTIME_DIR` until WESTON's socket appears, or `timeout`."""
    filepath = os.path.join(_runtime_dir(), socket)
    t_end = time.time() + timeout
    while True:
        if os.path.exists(filepath):
            return True
        if time.time() >= t_end:
            return False
        time.sleep(min(timeout / 100.0, 0.05))


def _weston_ini() -> str:
    """A minimal WESTON config: no panel, no background image.

    When `WESTON_SCALE` is not `1`, an `[output]` section sets the headless
    output's scale so st-rs sees a HiDPI output.
    """
    lines = [
        "[shell]",
        "background-color=0xff000000",
        "panel-position=none",
        "background-image=",
        "startup-animation=none",
    ]
    if _WESTON_SCALE not in ("", "1"):
        lines += ["", "[output]", "name=headless", "scale={:s}".format(_WESTON_SCALE)]
    return "\n".join(lines)


def _screenshot(socket: str, dest: str) -> bool:
    """Capture the WESTON output to `dest` using `weston-screenshooter`.

    `weston-screenshooter` writes a PNG into its working directory, so it is run
    in a temp directory and the resulting file is moved to `dest`.
    """
    shooter = os.environ.get("WESTON_SHOOTER_BIN", "weston-screenshooter")
    env = {**os.environ, "WAYLAND_DISPLAY": socket}
    with tempfile.TemporaryDirectory(prefix="strs_shot_") as shot_dir:
        try:
            proc = subprocess.run(
                [shooter],
                cwd=shot_dir,
                env=env,
                capture_output=True,
                timeout=15,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as ex:
            sys.stderr.write("screenshot failed to run: {!s}\n".format(ex))
            return False
        pngs = [
            os.path.join(shot_dir, name)
            for name in os.listdir(shot_dir)
            if name.endswith(".png")
        ]
        if not pngs:
            sys.stderr.write(
                "screenshot produced no PNG (exit {:d}):\n{:s}\n".format(
                    proc.returncode,
                    proc.stderr.decode("utf-8", "surrogateescape"),
                ),
            )
            return False
        os.makedirs(os.path.dirname(os.path.abspath(dest)), exist_ok=True)
        os.replace(pngs[0], dest)
    return True


def _run_strs_to_exit(strs_env: dict[str, str], strs_args: Sequence[str]) -> int:
    cmd = [_STRS_BIN, *strs_args]
    if _VERBOSE:
        print("Run st-rs:", cmd)
    with subprocess.Popen(cmd, env=strs_env) as proc:
        proc.communicate()
        return proc.returncode


def _run_strs_for_screenshot(
        strs_env: dict[str, str],
        strs_args: Sequence[str],
        *,
        socket: str,
        dest: str,
        delay: float,
) -> int:
    cmd = [_STRS_BIN, *strs_args]
    if _VERBOSE:
        print("Run st-rs (screenshot mode):", cmd)
    ok = False
    with subprocess.Popen(cmd, env=strs_env) as proc:
        try:
            # Give st-rs time to connect, map its window, and paint a frame.
            time.sleep(delay)
            if proc.poll() is not None:
                sys.stderr.write(
                    "st-rs exited early (code {:d}) before the screenshot\n".format(
                        proc.returncode,
                    ),
                )
            else:
                ok = _screenshot(socket, dest)
        finally:
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.communicate()
    if ok:
        print("wrote screenshot: {:s}".format(dest))
    return 0 if ok else 1


def main() -> int:
    if sys.platform != "linux":
        sys.stderr.write("headless_weston.py supports Linux/Wayland only\n")
        return 1

    strs_args = sys.argv[1:]
    if not os.path.exists(_STRS_BIN):
        sys.stderr.write(
            "st-rs binary not found: {:s}\n(build it, or set STRS_BIN)\n".format(_STRS_BIN),
        )
        return 1

    # A per-PID socket name so several sessions can run at once.
    socket = "wl-strs-{:d}".format(os.getpid())
    if _wait_for_socket(socket, timeout=0.0):
        sys.stderr.write("a server for socket {!r} is already running\n".format(socket))
        return 1

    weston_cmd = [
        _WESTON_BIN,
        "--socket={:s}".format(socket),
        "--width={:s}".format(_WESTON_WIDTH),
        "--height={:s}".format(_WESTON_HEIGHT),
        *(() if _USE_WINDOW else ("--backend=headless",)),
    ]
    # `--debug` enables the (otherwise privileged) output-capture protocol so
    # `weston-screenshooter` is authorised; without it screenshots come back
    # "unauthorized" / blank.
    if os.environ.get("STRS_SHOT"):
        weston_cmd.append("--debug")
    # The headless backend defaults to a no-op renderer that composites nothing
    # (so screenshots are blank / hang); force the software pixman renderer.
    if not _USE_WINDOW:
        weston_cmd.append("--renderer={:s}".format(os.environ.get("WESTON_RENDERER", "pixman")))
    weston_kw: dict[str, Any] = {}
    if not _VERBOSE:
        weston_kw["stdout"] = subprocess.PIPE
        weston_kw["stderr"] = subprocess.PIPE

    with tempfile.NamedTemporaryFile(
            prefix="weston_", suffix=".ini", mode="w", encoding="utf-8",
    ) as ini_file:
        ini_file.write(_weston_ini())
        ini_file.flush()
        full_cmd = [*weston_cmd, "--config={:s}".format(ini_file.name)]
        if _VERBOSE:
            print("Run weston:", full_cmd)

        with subprocess.Popen(full_cmd, **weston_kw) as server:
            if not _wait_for_socket(socket, timeout=5.0):
                sys.stderr.write("weston did not start (socket never appeared)\n")
                if server.stdout is not None and server.stderr is not None:
                    sys.stderr.write(server.stdout.read().decode("utf-8", "surrogateescape"))
                    sys.stderr.write(server.stderr.read().decode("utf-8", "surrogateescape"))
                server.send_signal(signal.SIGINT)
                server.communicate()
                return 1

            strs_env = {**os.environ, "WAYLAND_DISPLAY": socket}
            shot = os.environ.get("STRS_SHOT", "")
            try:
                if shot:
                    delay = float(os.environ.get("STRS_SHOT_DELAY", "2.0"))
                    exit_code = _run_strs_for_screenshot(
                        strs_env, strs_args, socket=socket, dest=shot, delay=delay,
                    )
                else:
                    exit_code = _run_strs_to_exit(strs_env, strs_args)
            finally:
                # Always shut the compositor down.
                server.send_signal(signal.SIGINT)
                server.communicate()

    return exit_code


if __name__ == "__main__":
    sys.exit(main())
