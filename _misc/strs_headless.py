# SPDX-License-Identifier: MIT

"""Helpers for end-to-end st-rs render tests in an isolated headless WESTON.

Wraps `headless_weston.py` so a test reads as a few lines: launch st-rs in a
private nested compositor, feed it bytes via a `sh -c` payload, screenshot the
output, and assert on the resulting pixels. Assertions are kept coordinate-free
(dominant colour, foreground-pixel ratio, fractional sampling) so they survive
font and metric changes.

The headless backend exposes no `wl_seat`, so st-rs is never keyboard-focused;
its cursor always renders as the unfocused hollow outline. Anything driven by
keyboard/mouse/clipboard input cannot be tested here -- only output driven by
CLI args or bytes the child writes to the PTY.

Requires Pillow for pixel inspection; tests should `skip` when it (or weston) is
unavailable. See `headless_weston.py` for the underlying environment variables.
"""

__all__ = (
    "BG",
    "available_reason",
    "emit",
    "emit_repeat",
    "render",
    "dominant_color",
    "foreground_count",
    "foreground_bbox",
    "color_at",
    "mean_rgb",
    "esc",
)

import os
import shutil
import subprocess
import sys
import tempfile

_THIS_DIR = os.path.dirname(os.path.abspath(__file__))
_REPO_DIR = os.path.dirname(_THIS_DIR)
_HARNESS = os.path.join(_THIS_DIR, "headless_weston.py")

# The default background (st-rs and the weston shell both paint black), so a
# pixel above this summed-channel threshold counts as rendered foreground.
BG = 0
_FG_THRESHOLD = 48


def esc(seq: str) -> str:
    """Prefix a CSI/escape body with ESC, for readable payloads."""
    return "\033" + seq


class _RepeatingPayload(str):
    """A payload built by `emit_repeat` -- `render` requires one whenever
    `--window-state` is passed (see `emit`)."""

    __slots__ = ()


def emit(seq: str) -> str:
    """A payload that emits `seq` verbatim then idles so a frame is on screen.

    Not for a payload that has to cover cells a *resize* adds -- anything
    passing `--window-state` (`render` refuses that combination outright), or
    a non-default output size. Use `emit_repeat` there. The output-size half
    of the rule is a judgement call the caller keeps (a glyph assertion at the
    top-left never needs the added cells), so it is not enforced.
    """
    # `seq` holds real ESC bytes; single-quoting is safe (ESC is not shell-special).
    return "printf '%s' '{:s}'; exec sleep 30".format(seq)


def emit_repeat(seq: str, *, interval: float = 0.2) -> str:
    """A payload that re-emits `seq` on a loop, so the frame survives a resize.

    The child is spawned before the first `configure` arrives (as in foot, whose
    `term_init` forks the slave before `wayl_win_init`), so a one-shot paint can
    land while the PTY still holds the *initial* geometry.

    What decides whether that matters is not the reconfigure but whether it
    *creates* cells. A resize adds columns or rows that were never painted, and
    those come up in the default background, since a resize does not repaint
    with the last SGR background; a scale change only re-renders cells that are
    already there, which is why a one-shot `emit` is safe at `scale=2`.
    Repeating covers the first case: whatever size wins, the frame is filled.

    `seq` must be idempotent -- re-emitting a mode *toggle* (alt-screen
    enter/leave, say) would leave the shot free to land on either side of it.
    """
    return _RepeatingPayload(
        "while true; do printf '%s' '{:s}'; sleep {:g}; done".format(seq, interval))


def strs_bin() -> str | None:
    explicit = os.environ.get("STRS_BIN", "")
    if explicit:
        return explicit if os.path.exists(explicit) else None
    for profile in ("release", "debug"):
        path = os.path.join(_REPO_DIR, "target", profile, "st-rs")
        if os.path.exists(path):
            return path
    return None


def available_reason() -> str | None:
    """Return why the headless suite cannot run, or `None` if it can."""
    if sys.platform != "linux":
        return "not Linux/Wayland"
    if shutil.which(os.environ.get("WESTON_BIN", "weston")) is None:
        return "weston not found on PATH"
    if shutil.which(os.environ.get("WESTON_SHOOTER_BIN", "weston-screenshooter")) is None:
        return "weston-screenshooter not found on PATH"
    try:
        import PIL  # noqa: F401
    except ImportError:
        return "Pillow not installed"
    if strs_bin() is None:
        return "st-rs binary not built (run `cargo build`, or set STRS_BIN)"
    return None


def render(
        payload: str,
        *,
        args: tuple[str, ...] = (),
        width: int = 800,
        height: int = 480,
        scale: int = 1,
        delay: float = 1.5,
        font: str | None = None,
):
    """Run st-rs in headless weston and return a PIL RGB Image of the output.

    `payload` is the body of `sh -c '<payload>'` (build it with `emit` /
    `emit_repeat`); end it with `exec sleep N` so a frame is on screen when the
    shot is taken. `args` are st-rs CLI args (e.g.
    `("--window-state", "fullscreen")`). Raises `RuntimeError` if st-rs exits early or
    the screenshot fails.
    """
    # `--window-state` resizes the window after the child starts, and a
    # one-shot paint races that resize (resize-added cells come up unpainted -
    # a flake that has broken tests more than once). Enforced here, at the
    # chokepoint every caller passes through; a payload degraded to a plain
    # str (concatenation, hand-building) is refused the same way.
    if "--window-state" in args and not isinstance(payload, _RepeatingPayload):
        raise AssertionError(
            "--window-state races a one-shot payload; build it with "
            "emit_repeat (and an idempotent seq)")
    from PIL import Image

    binary = strs_bin()
    if binary is None:
        raise RuntimeError("st-rs binary not found")

    strs_args = list(args)
    if font is not None:
        strs_args += ["--font", font]
    strs_args += ["--", "sh", "-c", payload]

    with tempfile.TemporaryDirectory(prefix="strs_render_") as work:
        shot = os.path.join(work, "shot.png")
        env = {
            **os.environ,
            "STRS_BIN": binary,
            "STRS_SHOT": shot,
            "STRS_SHOT_DELAY": str(delay),
            "WESTON_WIDTH": str(width),
            "WESTON_HEIGHT": str(height),
            "WESTON_SCALE": str(scale),
        }
        proc = subprocess.run(
            [sys.executable, _HARNESS, *strs_args],
            env=env,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0 or not os.path.exists(shot):
            raise RuntimeError(
                "render failed (exit {:d}):\n{:s}{:s}".format(
                    proc.returncode, proc.stdout, proc.stderr,
                ),
            )
        with Image.open(shot) as img:
            return img.convert("RGB").copy()


def dominant_color(img) -> tuple[int, int, int]:
    """The most common pixel colour."""
    return max(img.getcolors(img.width * img.height), key=lambda kv: kv[0])[1]


def foreground_count(img, *, threshold: int = _FG_THRESHOLD) -> int:
    """Number of non-background (rendered) pixels."""
    hist = img.convert("L").histogram()
    return sum(hist[max(1, threshold // 3):])


def foreground_bbox(img, *, threshold: int = _FG_THRESHOLD):
    """Bounding box (left, upper, right, lower) of foreground, or `None`."""
    gray = img.convert("L")
    masked = gray.point(lambda v: 255 if v >= threshold // 3 else 0)
    return masked.getbbox()


def color_at(img, fx: float, fy: float) -> tuple[int, int, int]:
    """Sample the pixel at fractional position (fx, fy) in [0, 1]."""
    x = min(img.width - 1, max(0, round(fx * (img.width - 1))))
    y = min(img.height - 1, max(0, round(fy * (img.height - 1))))
    return img.getpixel((x, y))


def mean_rgb(img) -> tuple[float, float, float]:
    """Per-channel mean over all pixels."""
    n = img.width * img.height
    r = g = b = 0
    for count, (pr, pg, pb) in img.getcolors(n):
        r += count * pr
        g += count * pg
        b += count * pb
    return (r / n, g / n, b / n)
