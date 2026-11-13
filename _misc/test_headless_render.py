#!/usr/bin/env python3
# SPDX-License-Identifier: MIT

"""End-to-end render tests for st-rs in an isolated headless WESTON session.

Each test launches st-rs inside a private nested WESTON (via `headless_weston.py`)
on its own socket -- never the user's desktop -- feeds it bytes through a `sh -c`
payload, screenshots the compositor output, and asserts on the pixels. This
covers what only the full Wayland path can: the shm buffer format as the
compositor sees it, buffer-scale / HiDPI, window state, and that the real binary
survives torture input without panicking.

The headless backend has no `wl_seat`, so st-rs is never keyboard-focused and its
cursor always draws as the unfocused hollow outline; mouse/keyboard/clipboard and
focused cursor *shapes* are therefore not testable here (covered by unit tests).

Run directly or via `make test_headless`. Exit codes: 0 = all passed or the suite
was skipped (weston/Pillow/binary unavailable), 1 = a test failed.
"""

__all__ = (
    "main",
)

import sys

import strs_headless as h

ESC = "\033"


# -- payload helpers --------------------------------------------------------

def _fill(rgb: tuple[int, int, int], *, hide_cursor: bool = True) -> str:
    """Escape sequence that paints the whole screen the truecolor `rgb`."""
    r, g, b = rgb
    pre = ESC + "[?25l" if hide_cursor else ""
    return "{:s}{:s}[48;2;{:d};{:d};{:d}m{:s}[2J".format(pre, ESC, r, g, b, ESC)


def _osc(body: str) -> str:
    """An OSC sequence `ESC ] body ST` (ST = `ESC \\`)."""
    return ESC + "]" + body + ESC + "\\"


def _close(a: tuple[int, int, int], b: tuple[int, int, int], *, tol: int = 6) -> bool:
    return all(abs(x - y) <= tol for x, y in zip(a, b))


# -- Tier 1 -----------------------------------------------------------------

def test_color_fidelity() -> None:
    """Truecolor backgrounds reach the compositor as the exact RGB (no byte-order
    or shm-format corruption). This is invisible to the in-process buffer tests,
    which never round-trip through a real compositor."""
    for rgb in [(200, 30, 40), (30, 180, 60), (40, 60, 210), (220, 220, 220)]:
        img = h.render(h.emit(_fill(rgb)))
        dom = h.dominant_color(img)
        assert _close(dom, rgb), "fill {!s}: dominant {!s}".format(rgb, dom)


def test_hidpi_buffer_scale() -> None:
    """Under output scale=2 st-rs must render a 2x device buffer (reload the font
    at 2x + set_buffer_scale), not let the compositor upscale a 1x buffer. Assert
    the device screenshot is 2x logical AND a glyph is ~2x taller than at scale 1."""
    w, hgt = 400, 200
    one = h.render(h.emit(ESC + "[?25lHg"), width=w, height=hgt, scale=1)
    two = h.render(h.emit(ESC + "[?25lHg"), width=w, height=hgt, scale=2)
    assert one.size == (w, hgt), "scale 1 size {!s}".format(one.size)
    assert two.size == (w * 2, hgt * 2), "scale 2 size {!s}".format(two.size)
    b1, b2 = h.foreground_bbox(one), h.foreground_bbox(two)
    assert b1 and b2, "no glyph rendered"
    h1, h2 = b1[3] - b1[1], b2[3] - b2[1]
    ratio = h2 / h1
    assert 1.7 <= ratio <= 2.3, "glyph height ratio {:.2f} (h1={:d} h2={:d})".format(ratio, h1, h2)


def test_window_modes() -> None:
    """--window-state fullscreen / maximize fill the whole output (every corner
    is the fill colour); --window-state normal with a small geometry does not
    (most of the output stays background). Placement of a normal toplevel is the
    compositor's choice, so we assert "does not fill", not a specific position.

    This is also the regression guard for the maximized-geometry protocol error:
    a non-cell-multiple output size must not crash the maximized/fullscreen path."""
    red = (220, 40, 40)
    for state in ("fullscreen", "maximize"):
        img = h.render(h.emit_repeat(_fill(red)), args=("--window-state", state))
        for fx, fy in ((0.02, 0.02), (0.98, 0.02), (0.5, 0.5), (0.98, 0.98)):
            assert _close(h.color_at(img, fx, fy), red), \
                "{:s}: not filled at ({:.2f},{:.2f})".format(state, fx, fy)
    # Small normal window in a large output: it renders red somewhere but the
    # output is dominated by background, i.e. it did not fill.
    small = h.render(h.emit_repeat(_fill(red)), args=("--window-state", "normal", "-g", "200x120"),
                     width=800, height=480)
    assert _close(h.dominant_color(small), (0, 0, 0)), \
        "normal window filled the output (expected a small window)"
    reds = sum(n for n, px in small.getcolors(small.width * small.height) if _close(px, red))
    assert reds > 1000, "normal window did not render its fill ({:d} red px)".format(reds)


def test_vt_robustness() -> None:
    """Feed a battery of escape sequences -- including malformed/truncated ones --
    and assert the real binary survives (no early exit / panic) and still renders.
    Catches VT parser/dispatch crashes the unit tests can miss."""
    seq = "".join([
        ESC + "[?25l",
        ESC + "[1;31;44mAAA", ESC + "[0m",          # SGR
        ESC + "[10;5HBBB",                          # cursor move
        ESC + "[2J", ESC + "[H",                    # ED + home
        ESC + "[3L", ESC + "[2M",                   # IL / DL
        ESC + "[2;10r", ESC + "[5;1H",              # scroll region
        ESC + "[?1049h", "alt-screen", ESC + "[?1049l",
        ESC + "]0;some title" + ESC + "\\",         # OSC title (ST-terminated)
        ESC + "]11;?" + ESC + "\\",                 # OSC color query
        ESC + "P$qm" + ESC + "\\",                  # DECRQSS
        ESC + "[1;1;5;10$z",                        # DECERA (rectangle erase)
        ESC + "[38;2;1;2;3;48;5;200mCCC", ESC + "[0m",
        ESC + "[",                                  # truncated CSI (no final byte)
        ESC + "]52;c;",                             # truncated OSC
        ESC + "[0mDONE-OK",                         # leave something visible
    ])
    img = h.render(h.emit(seq))
    assert h.foreground_count(img) > 0, "torture input left a blank frame (or crashed)"


# -- Tier 2 -----------------------------------------------------------------

def test_wide_char_spacer() -> None:
    """A wide (CJK) glyph's background must span BOTH cells -- the regression where
    the spacer column stayed blank. Reverse-video paints a bright block behind the
    glyph; assert that block is ~2x as wide as a single reverse-video space."""
    one = h.render(h.emit(ESC + "[?25l" + ESC + "[7m " + ESC + "[0m"))      # 1 cell
    two = h.render(h.emit(ESC + "[?25l" + ESC + "[7m中" + ESC + "[0m"))  # wide glyph
    b1, b2 = h.foreground_bbox(one), h.foreground_bbox(two)
    assert b1 and b2, "reverse-video block not rendered (CJK font missing?)"
    w1, w2 = b1[2] - b1[0], b2[2] - b2[0]
    ratio = w2 / w1
    assert 1.7 <= ratio <= 2.3, "wide block width ratio {:.2f} (w1={:d} w2={:d})".format(ratio, w1, w2)


def test_reverse_video() -> None:
    """DECSCNM (?5h) inverts the whole screen: an empty screen becomes the light
    default foreground colour. Exercises the full-repaint path end-to-end."""
    img = h.render(h.emit(ESC + "[?25l" + ESC + "[?5h"))
    dom = h.dominant_color(img)
    assert min(dom) > 150, "reverse video did not lighten the screen: {!s}".format(dom)


def test_alt_screen() -> None:
    """Entering the alternate screen (?1049h) shows new content; leaving it
    restores the original screen. Verifies the grid swap through a real present."""
    a, b = (200, 40, 40), (40, 40, 200)
    in_alt = h.render(h.emit(_fill(a) + ESC + "[?1049h" + _fill(b)))
    assert _close(h.dominant_color(in_alt), b), "alt screen did not show new content"
    restored = h.render(h.emit(_fill(a) + ESC + "[?1049h" + _fill(b) + ESC + "[?1049l"))
    assert _close(h.dominant_color(restored), a), "leaving alt screen did not restore content"


def test_resize_multisize() -> None:
    """st-rs renders correctly across different output sizes (the grid is sized
    from the compositor's configure). A multi-size smoke for the resize path."""
    for w, hgt in [(400, 240), (1000, 600)]:
        img = h.render(h.emit_repeat(_fill((30, 120, 180))), args=("--window-state", "fullscreen"),
                       width=w, height=hgt)
        assert img.size == (w, hgt), "size {!s} != {!s}".format(img.size, (w, hgt))
        assert _close(h.dominant_color(img), (30, 120, 180)), "did not fill at {:d}x{:d}".format(w, hgt)


# -- Tier 3 -----------------------------------------------------------------

def test_cursor_visibility() -> None:
    """DECTCEM (?25): with the cursor enabled the (hollow, unfocused) cursor is
    drawn on an otherwise blank screen; disabling it (?25l) leaves nothing. We
    cannot test cursor *shape* headlessly (no focus), but visibility is exact."""
    shown = h.render(h.emit(ESC + "[?25h"))
    hidden = h.render(h.emit(ESC + "[?25l"))
    fg_shown, fg_hidden = h.foreground_count(shown), h.foreground_count(hidden)
    assert fg_hidden == 0, "cursor hidden but {:d} foreground pixels".format(fg_hidden)
    assert fg_shown > 0, "cursor shown but screen is blank"


def test_visual_bell() -> None:
    """OSC 555 arms a brief warm flash overlay. Emit it continuously so the flash
    is always active during the shot, and assert the frame is tinted warm (red
    channel above blue), versus a blank-screen baseline where they match.

    Driven by OSC 555 rather than `BEL`: foot's `osc_flash` calls `term_flash`
    unconditionally, whereas the `BEL` flash is gated on the visual-bell config,
    which defaults off to match foot's `bell.flash`. A `BEL` here would therefore
    assert on a feature that is off in a default build."""
    base = h.render(h.emit(ESC + "[?25l"))
    # Hiding the cursor is idempotent, so it rides along inside the loop.
    bell = h.render(h.emit_repeat(ESC + "[?25l" + _osc("555"), interval=0.03))
    br, bg, bb = h.mean_rgb(base)
    fr, fg, fb = h.mean_rgb(bell)
    assert abs(br - bb) < 2.0, "baseline not neutral: R={:.1f} B={:.1f}".format(br, bb)
    assert fr - fb > 4.0, "no warm bell tint: R={:.1f} B={:.1f}".format(fr, fb)


# -- additional coverage: paths not exercised above -------------------------

def test_osc_background_color() -> None:
    """OSC 11 sets the default background colour; a subsequent erase fills the
    screen with it. Exercises the OSC dispatch path (parsed from the PTY byte
    stream, distinct from SGR 48;2) through to the rendered background."""
    seq = ESC + "[?25l" + _osc("11;rgb:11/aa/33") + ESC + "[2J"
    img = h.render(h.emit(seq))
    assert _close(h.dominant_color(img), (0x11, 0xaa, 0x33)), \
        "OSC 11 background not applied: {!s}".format(h.dominant_color(img))


def test_osc_palette_redefine() -> None:
    """OSC 4 redefines a palette index; SGR then selects it by number. Verifies
    the indexed-palette mutation path end-to-end (OSC 4 -> colors.table -> SGR)."""
    seq = ESC + "[?25l" + _osc("4;1;rgb:cc/22/88") + ESC + "[41m" + ESC + "[2J"
    img = h.render(h.emit(seq))
    assert _close(h.dominant_color(img), (0xcc, 0x22, 0x88)), \
        "OSC 4 palette redefine not applied: {!s}".format(h.dominant_color(img))


def test_color_emoji() -> None:
    """A colour emoji renders through the RGBA colour-glyph path (its own bitmap
    composite + the ARGB blit branch), not as a mono glyph -- assert the frame
    has saturated, non-grayscale colour. Needs a colour-emoji fallback font.

    Also covers the emoji-presentation steering: fontconfig ranks DejaVu Sans
    (which carries monochrome outlines for most of the emoji block) above the
    colour emoji font here, so without the `und-zsye` filter this renders as line
    art and the frame has no saturated pixels at all.

    The font is `:size=32` -- size only, no family. A bare `32` would be parsed
    as a *family* name, silently leaving the default font at its default size."""
    img = h.render(h.emit(ESC + "[?25l\U0001F600"), font=":size=32")
    colors = img.getcolors(img.width * img.height) or []
    saturated = sum(n for n, px in colors if max(px) - min(px) > 60 and max(px) > 80)
    assert saturated > 300, "emoji did not render in colour ({:d} saturated px)".format(saturated)


def test_underline_decoration() -> None:
    """SGR underline (4m) adds a decoration line below the glyphs, so underlined
    text paints strictly more foreground than the same text plain. Exercises the
    decoration path on top of glyph rendering."""
    plain = h.render(h.emit(ESC + "[?25lABC"))
    under = h.render(h.emit(ESC + "[?25l" + ESC + "[4mABC" + ESC + "[0m"))
    fg_plain, fg_under = h.foreground_count(plain), h.foreground_count(under)
    assert fg_under > fg_plain + 10, \
        "underline added no ink (plain={:d} under={:d})".format(fg_plain, fg_under)


def test_autowrap() -> None:
    """With DECAWM (default on), a line longer than the column count wraps onto
    following rows. A long run of glyphs spans many rows where one glyph spans a
    single cell -- assert the foreground is several rows tall."""
    one = h.render(h.emit(ESC + "[?25l#"), width=400, height=300)
    many = h.render(h.emit(ESC + "[?25l" + "#" * 500), width=400, height=300)
    b1, bm = h.foreground_bbox(one), h.foreground_bbox(many)
    assert b1 and bm, "nothing rendered"
    h1, hm = b1[3] - b1[1], bm[3] - bm[1]
    assert hm > 2 * h1, "line did not wrap to multiple rows (one={:d} many={:d})".format(h1, hm)


_TESTS = (
    test_color_fidelity,
    test_hidpi_buffer_scale,
    test_window_modes,
    test_vt_robustness,
    test_wide_char_spacer,
    test_reverse_video,
    test_alt_screen,
    test_resize_multisize,
    test_cursor_visibility,
    test_visual_bell,
    test_osc_background_color,
    test_osc_palette_redefine,
    test_color_emoji,
    test_underline_decoration,
    test_autowrap,
)


def main() -> int:
    reason = h.available_reason()
    if reason is not None:
        sys.stderr.write("SKIP: headless render suite ({:s})\n".format(reason))
        return 0

    failed = []
    for test in _TESTS:
        name = test.__name__
        try:
            test()
        except Exception as ex:  # noqa: BLE001 - report any failure, keep going
            failed.append(name)
            print("FAIL {:s}: {!s}".format(name, ex))
        else:
            print("ok   {:s}".format(name))

    total = len(_TESTS)
    if failed:
        print("\n{:d}/{:d} headless tests FAILED: {:s}".format(
            len(failed), total, ", ".join(failed)))
        return 1
    print("\nall {:d} headless tests passed".format(total))
    return 0


if __name__ == "__main__":
    sys.exit(main())
