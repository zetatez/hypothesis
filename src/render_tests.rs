use super::*;
use crate::font::{CellMetrics, Decorations};
use crate::region::{CoalesceScratch, coalesce_rects};
use crate::terminal::{CELL_COMB_CHARS_HI, CELL_COMB_CHARS_LO, CursorStyle, Terminal};
use std::ops::Range;

/// Render with every cell marked dirty - a full repaint. Wraps the
/// incremental [`render`]; `mark_all_dirty` makes it paint the whole grid.
/// Returns whether any blinking cell is present.
fn render_full(
    term: &mut Terminal,
    font: &Font,
    buf: &mut [u8],
    width: i32,
    height: i32,
    focused: bool,
    blink_on: bool,
) -> bool {
    // present() re-derives the per-cell `selected` bit before painting; mirror it
    // so a selection set up by the test is reflected in the render.
    term.selection_dirty_cells();
    term.mark_all_dirty();
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    // The text and cursor blink phases are independent in the renderer; these
    // tests drive both from one `blink_on` (the cursor and text cases never need
    // to differ within a single frame here).
    render_unthreaded(
        term,
        font,
        buf,
        width,
        height,
        0,
        0,
        focused,
        blink_on,
        blink_on,
        &mut scratch,
        &mut painted,
    )
}

/// [`render`](super::render) with no render threads: the rows are painted on the
/// calling thread, so a test drives one and reads back what it drew. The worker
/// path is checked against this one by `threaded_render_matches_one_thread`.
#[allow(clippy::too_many_arguments)]
fn render_unthreaded(
    term: &mut Terminal,
    font: &Font,
    buf: &mut [u8],
    width: i32,
    height: i32,
    margin_x: i32,
    margin_y: i32,
    focused: bool,
    blink_on: bool,
    cursor_blink_on: bool,
    scratch: &mut RenderScratch,
    painted: &mut PaintedCells,
) -> bool {
    painted.fit(term.rows, term.cols);
    render(
        term,
        font,
        buf,
        width,
        height,
        margin_x,
        margin_y,
        focused,
        blink_on,
        cursor_blink_on,
        scratch,
        painted,
        &mut Workers::new(0),
    )
}

/// [`render_unthreaded`] in a window's steady state: no margins, focused, and
/// both blink phases on.
fn render_steady(
    term: &mut Terminal,
    font: &Font,
    buf: &mut [u8],
    width: i32,
    height: i32,
    scratch: &mut RenderScratch,
    painted: &mut PaintedCells,
) -> bool {
    render_unthreaded(
        term, font, buf, width, height, 0, 0, true, true, true, scratch, painted,
    )
}

/// A [`Surface`] over a whole buffer. A production surface covers one row's band
/// (`Surface::new`'s `origin_y`); the tests below drive the drawing primitives
/// directly, with the frame as one band.
fn whole_surface(buf: &mut [u8], width: i32, height: i32, metrics: CellMetrics) -> Surface<'_> {
    Surface::new(buf, width, 0, height, metrics)
}

/// The pixel extent of a `cols` x `rows` grid, which is the whole buffer every
/// render in this file paints into: they all pass margin 0, where the window
/// sizes its own buffer to fit the margins around the grid.
fn grid_px(font: &Font, cols: i32, rows: i32) -> (i32, i32) {
    (
        cols * font.metrics.cell_width,
        rows * font.metrics.cell_height,
    )
}

/// The BGR bytes a `0x00rr_ggbb` colour lands in the buffer as, for comparing a
/// pixel against an expected colour.
fn px_bytes(color: u32) -> [u8; 3] {
    [color as u8, (color >> 8) as u8, (color >> 16) as u8]
}

/// The colour an unpainted cell shows, as buffer bytes.
fn background_px() -> [u8; 3] {
    px_bytes(Palette::default().bg)
}

/// The colour a cell's text is drawn in, as buffer bytes - and so the colour a
/// reverse-video cell fills its background with.
fn foreground_px() -> [u8; 3] {
    px_bytes(Palette::default().fg)
}

/// An OSC 12 sequence colouring the cursor `color`, in the `rgb:rr/gg/bb` form
/// foot's `osc_dispatch` parses. Spelled from the palette by callers that mean
/// "the colour the cell already is", which a literal stops being as soon as a
/// `config/user.rs` moves that colour.
fn osc12_cursor_color(color: u32) -> String {
    format!(
        "\x1b]12;rgb:{:02x}/{:02x}/{:02x}\x07",
        (color >> 16) & 0xff,
        (color >> 8) & 0xff,
        color & 0xff
    )
}

/// Pixels of the top-left cell that the renderer painted over the background -
/// the ink of a glyph, a cursor or a decoration. Callers compare two renderings
/// of that one cell, so what matters is the count, not where it landed.
///
/// Reads the background off the palette rather than assuming black: a
/// `config/user.rs` that sets `background` otherwise makes every pixel count as
/// ink, and a test measuring ink this way finds a full cell either side of the
/// comparison.
fn cell0_ink_px(buf: &[u8], w: i32, font: &Font) -> i32 {
    cell_ink_px(buf, w, font, 0)
}

/// Non-background pixels inside row 0's cell at column `col`.
fn cell_ink_px(buf: &[u8], w: i32, font: &Font, col: i32) -> i32 {
    let bg = background_px();
    let x0 = col * font.metrics.cell_width;
    let mut n = 0;
    for y in 0..font.metrics.cell_height {
        for x in x0..x0 + font.metrics.cell_width {
            let off = ((y * w + x) * 4) as usize;
            if buf[off..off + 3] != bg {
                n += 1;
            }
        }
    }
    n
}

/// The colour every cursor shape paints in: `cursor_colors_for_cell`'s fill for
/// a default cell, through the renderer's own function so a configured `cursor`
/// colour and the contrast guard are followed rather than restated here.
/// Callers put the cursor on an empty cell, so there is no glyph to recolour and
/// the whole shape is this one colour.
fn cursor_fill_px() -> [u8; 3] {
    let palette = Palette::default();
    let (fill, _text) =
        cursor_colors_for_cell(palette.cursor, palette.cursor_text, palette.fg, palette.bg);
    px_bytes(fill)
}

/// Whether foot's contrast guard fires on a cursor filled with `fill`. The guard
/// compares the fill against the cursor *text* colour and never against the cell
/// (`cursor_colors_for_cell`), rewriting the pair only where those two collide:
/// so it rescues a cursor coloured like the cell exactly where `cursor_text`
/// resolves to the background, and it discards a colour a test feeds where
/// `cursor_text` is pointed at that colour instead.
///
/// Read off the config rather than out of `cursor_colors_for_cell`, as
/// [`cursor_fill_px`] is. A precondition that asked the renderer whether its
/// cursor is visible would answer no for a renderer painting every cursor in the
/// background, and skip the tests that exist to catch exactly that.
fn contrast_guard_fires_on(fill: u32) -> bool {
    let palette = Palette::default();
    palette.cursor_text.unwrap_or(palette.bg) == fill
}

/// Whether the cursor can be told apart from the cell it sits on: it is not
/// coloured like the cell to begin with, or the guard above rescues it where it
/// is. A test that locates the cursor by colour otherwise has nothing to find
/// and skips - the colour counterpart to [`beam_cursor_fits_the_cell`] and
/// [`underline_cursor_fits_the_cell`].
///
/// An unset `cursor` takes the cell's foreground, so a build painting text in
/// the background colour reaches here too, not only one that colours the cursor
/// itself.
fn cursor_stands_out_from_the_cell() -> bool {
    let palette = Palette::default();
    palette.cursor.unwrap_or(palette.fg) != palette.bg || contrast_guard_fires_on(palette.bg)
}

/// Whether a glyph can be told apart from the cell it is drawn on. A build that
/// sets `foreground` to the background paints text - and the decorations foot
/// draws in the same colour - invisibly on screen as well as in the buffer, so a
/// test that locates either by colour has nothing to find and skips. The text
/// counterpart to [`cursor_stands_out_from_the_cell`].
fn text_stands_out_from_the_cell() -> bool {
    let palette = Palette::default();
    palette.fg != palette.bg
}

/// The colour foot draws an OSC-8 hyperlink underline in, as buffer bytes: the
/// `url_color` override, else foot's fallback of palette index 3. Spelled from
/// the config rather than taken off the renderer, for the reason
/// [`beam_cursor_width_px`] is - and index 3 is read through the palette, so a
/// build that retunes it (`ansi_colors`, `palette_overrides`) is followed.
fn url_underline_px() -> [u8; 3] {
    let palette = Palette::default();
    px_bytes(URL_COLOR.unwrap_or(palette.table[3]))
}

/// Whether an OSC-8 hyperlink underline is drawn at all and can be told apart
/// from the cell it sits on: `url.style=none` draws none, and a url colour
/// matching the background paints one invisible on screen as well as in the
/// buffer. A test that finds the underline by its colour - or that asserts an
/// unlinked cell carries none of it - then has nothing to go on and skips.
fn url_underline_stands_out_from_the_cell() -> bool {
    URL_STYLE != UnderlineStyle::None && url_underline_px() != background_px()
}

/// Whether the url underline leaves gaps in the row it draws on. `Single` and
/// `Double` fill that row solid, so a test reading the dots back out of the
/// buffer has no gaps to measure and skips.
fn url_underline_is_gapped() -> bool {
    !matches!(URL_STYLE, UnderlineStyle::Single | UnderlineStyle::Double)
}

/// Whether the build keeps foot's flash colour and alpha. `flash_overlay` reads
/// both through consts of its own, so a test cannot derive the tint it paints
/// without restating the blend - it checks foot's numbers instead, and has none
/// of foot's left to check once the build configures its own flash.
fn flash_matches_foot() -> bool {
    let cfg = crate::defaults::resolve();
    cfg.flash_color.is_none() && cfg.flash_alpha.is_none()
}

/// Whether the cursor fill is derived from the cell, i.e. no `cursor` colour is
/// configured. A configured colour is painted as-is, so the fill stops tracking
/// the cell's foreground - and with it the blink dim, which foot applies to the
/// fg *before* deriving the cursor colour. A test that watches the fill move
/// with the cell has nothing left to observe in such a build and skips.
fn cursor_fill_follows_the_cell() -> bool {
    Palette::default().cursor.is_none()
}

/// The beam cursor's width: `cursor.beam-thickness` at the font's display scale,
/// so a build overriding the 1.5pt default is followed rather than restated
/// here. Spelled out rather than calling [`beam_cursor_thickness`], as
/// [`underline_cursor_geometry_matches_foot`] spells out foot's `y_ofs` - a test
/// that asked the renderer what to expect would agree with it however wrong it
/// was.
fn beam_cursor_width_px(font: &Font) -> i32 {
    pt_to_px(BEAM_THICKNESS_PT, font.scale())
}

/// The underline cursor's thickness: the `cursor-underline-thickness` override
/// if the build sets one, else the cell face's own weight, which the text's
/// `underline-thickness` never touches. Spelled out for the same reason as
/// [`beam_cursor_width_px`].
fn underline_cursor_thickness_px(font: &Font) -> i32 {
    let font_weight = font.decorations(false, false).font_underline_thickness;
    CURSOR_UNDERLINE_THICKNESS_PT.map_or(font_weight, |pt| pt_to_px(pt, font.scale()))
}

/// Whether the beam inks a bar that still leaves some of the cell beside it.
/// The thickness is neither floored nor capped, matching foot, so a build can
/// configure a bar that rounds away to nothing or covers the cell whole - and a
/// test that locates the bar within the cell, or the glyph beside it, then has
/// nothing to find and skips. Measured at the font's current scale, which for
/// every caller is the one it loaded at.
fn beam_cursor_fits_the_cell(font: &Font) -> bool {
    (1..font.metrics.cell_width).contains(&beam_cursor_width_px(font))
}

/// [`beam_cursor_fits_the_cell`] for the underline cursor, whose thickness foot
/// leaves just as free.
fn underline_cursor_fits_the_cell(font: &Font) -> bool {
    (1..font.metrics.cell_height).contains(&underline_cursor_thickness_px(font))
}

/// Whether the glyph box the beam cursor spans lies inside the cell it is drawn
/// in. A configured `vertical-letter-offset` shifts the baseline within the cell
/// and `line-height` can shrink the cell under the box (`compute_metrics`), so
/// either can push it past an edge; the renderer clips the bar there, as foot
/// does, and a test comparing the bar against the whole box would read that clip
/// as a disagreement. Skipped rather than compared against the clipped box,
/// which would swallow a real one - the same reason the beam's width is asserted
/// unclipped in [`check_beam_box`].
fn glyph_box_fits_the_cell(font: &Font) -> bool {
    let m = font.metrics;
    m.baseline - m.ascent >= 0 && m.baseline + m.descent <= m.cell_height
}

/// Whether the strikeout inks a band that lies inside the cell. Its thickness is
/// neither floored nor capped, matching foot, and `strikeout_recentre` moves the
/// band's row with that weight, so a build can configure a band that rounds away
/// to nothing or is lifted off the cell top - and a test that reads the band's
/// rows back out of the buffer then has nothing to find and skips.
fn strikeout_fits_the_cell(font: &Font) -> bool {
    let d = font.decorations(false, false);
    let band = d.strikethrough_y..d.strikethrough_y + d.strikethrough_thickness;
    !band.is_empty() && band.start >= 0 && band.end <= font.metrics.cell_height
}

/// Render the same state on the blink on- and off-phases, checking on the way
/// that the terminal reports a blinking cell - without one the two frames are
/// identical and every dim test below compares nothing.
fn render_blink_phases(term: &mut Terminal, font: &Font, w: i32, h: i32) -> (Vec<u8>, Vec<u8>) {
    let mut on = vec![0u8; (w * h * 4) as usize];
    assert!(
        render_full(term, font, &mut on, w, h, true, true),
        "a blinking cell should be reported"
    );
    let mut off = vec![0u8; (w * h * 4) as usize];
    render_full(term, font, &mut off, w, h, true, false);
    (on, off)
}

/// Sum the red channel - the third of each pixel's ARGB8888 bytes - over a box
/// of the buffer. The default background is black, so that measures the ink in
/// the box, coverage x brightness, which is what the blink dim reduces. `w` is
/// the buffer width in pixels.
fn red_energy(buf: &[u8], w: i32, xs: Range<i32>, ys: Range<i32>) -> u64 {
    ys.flat_map(|y| xs.clone().map(move |x| ((y * w + x) * 4 + 2) as usize))
        .map(|off| buf[off] as u64)
        .sum()
}

/// Foot's incremental model must be pixel-identical to a full repaint. Render
/// a full frame, then mutate one cell and paint *only* the dirty cells into
/// the same (retained) buffer - exactly the steady-state `present()` path
/// (reconcile leaves the buffer holding the last frame; render touches only
/// dirty cells; `clear_render_dirty` resets the flags). The incremental
/// result must match a fresh full render of the new state, byte-for-byte.
#[test]
fn incremental_paint_equals_full() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (8, 4);
    let mut term = Terminal::new(rows, cols);
    // Hide the cursor so the only difference between the two states is cell
    // content (cursor dirtying is the window layer's `dirty_cursor`).
    term.feed(b"\x1b[?25l");
    term.feed(b"row0\r\nrow1\r\nrow2\r\nrow3");
    let (w, h) = grid_px(&font, cols, rows);

    // Full render of the initial state, then reset the flags as present() does.
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // Change one cell, then paint only the dirty cells into the SAME buffer.
    term.feed(b"\x1b[3;1HXX");
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    let damage = &scratch.damage;
    assert!(!damage.is_empty(), "a changed cell must produce damage");
    for b in damage {
        assert!(
            b.y1 >= 2 * font.metrics.cell_height && b.y2 <= 3 * font.metrics.cell_height,
            "damage must be confined to the changed row"
        );
    }
    term.clear_render_dirty();

    // A fresh full render of the new state must equal the incremental result.
    // A fresh record too: the kept one describes `buf`, and would leave cells of
    // a new buffer unpainted.
    let mut full = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(
        &mut term,
        &font,
        &mut full,
        w,
        h,
        &mut scratch,
        &mut PaintedCells::default(),
    );
    assert_eq!(buf, full, "incremental paint diverged from a full repaint");
}

/// A row written again with what it held is left alone: the frame paints and
/// damages none of it, and marks its cells clean as a paint would. A cell that
/// did change is still painted, and damaged alone.
#[test]
fn rewritten_cells_are_left_alone() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (8, 2);
    let mut term = Terminal::new(rows, cols);
    // Hidden, as the cell under the cursor is repainted whatever it holds.
    term.feed(b"\x1b[?25l");
    term.feed(b"abc\x1b[31mdef\x1b[m");
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let paint = |term: &mut Terminal,
                 buf: &mut [u8],
                 scratch: &mut RenderScratch,
                 painted: &mut PaintedCells| {
        render_steady(term, &font, buf, w, h, scratch, painted);
        term.clear_render_dirty();
    };
    term.mark_all_dirty();
    paint(&mut term, &mut buf, &mut scratch, &mut painted);

    // Erased and written again, as a program redrawing its output does.
    term.feed(b"\x1b[1;1H\x1b[2Kabc\x1b[31mdef\x1b[m");
    assert!(term.grid.row(0).dirty, "the rewrite left the row clean");
    let before = buf.clone();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    assert!(
        scratch.damage.is_empty(),
        "an unchanged row was damaged: {:?}",
        scratch.damage
    );
    assert!(buf == before, "an unchanged row was painted differently");
    assert!(
        term.grid.row(0).cells.iter().all(|c| c.attrs.clean()),
        "a cell left alone was not marked clean"
    );
    term.clear_render_dirty();

    // One cell changed.
    term.feed(b"\x1b[1;2HX");
    paint(&mut term, &mut buf, &mut scratch, &mut painted);
    let cw = font.metrics.cell_width;
    assert!(!scratch.damage.is_empty(), "a changed cell was not painted");
    for b in &scratch.damage {
        assert!(
            b.x1 >= cw && b.x2 <= 2 * cw,
            "damage reached past the changed cell: {b:?}"
        );
    }
}

/// The scan spares a cell under the conditions it was painted under alone: one
/// under the cursor, or a blink cell in the other phase, is repainted however
/// its content compares. It stops at the first cell it spares, from the right.
#[test]
fn settle_tests_the_cursor_and_the_blink_phase() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (2, 1);
    let mut term = Terminal::new(rows, cols);
    // The blink cell at column 1. The cursor hidden for the paint: a cell
    // painted under it is never spared again.
    term.feed(b"\x1b[?25l\x1b[1;2H\x1b[5mb\x1b[m\x1b[1;1Ha");
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    // Which of the two cells the scan spares with everything dirty again, the
    // cursor shown at `cursor` if any, in the blink phase `blink_on`.
    let mut spared = |cursor: Option<i32>, blink_on: bool| -> [bool; 2] {
        term.mark_all_dirty();
        term.hide_cursor = cursor.is_none();
        if let Some(col) = cursor {
            term.grid.cursor.point = crate::terminal::Coord { col, row: 0 };
        }
        let mut left_out = Vec::new();
        painted.settle_rows(&mut term, &[(0, 1)], &[0], blink_on, &mut left_out, false);
        assert!(left_out.is_empty(), "no cell spared");
        let cells = &term.grid.row(0).cells;
        [cells[0].attrs.clean(), cells[1].attrs.clean()]
    };
    assert_eq!(
        spared(None, true),
        [false, true],
        "the first from the right"
    );
    assert_eq!(spared(Some(1), true), [true, false], "under the cursor");
    assert_eq!(spared(None, false), [true, false], "the other blink phase");
}

/// A blinking cell the scan spares keeps the blink timer as one the paint
/// spares does: the scan reports it, foot having painted it, and the paint,
/// which passes over the cell as clean, does not.
#[test]
fn spared_blink_cell_is_reported() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (2, 1);
    let mut term = Terminal::new(rows, cols);
    // The blink cell at the right, where the scan starts; the cursor hidden.
    term.feed(b"\x1b[?25la\x1b[5mb\x1b[m");
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    term.mark_all_dirty();
    let mut left_out = Vec::new();
    let blink = painted.settle_rows(&mut term, &[(0, 1)], &[0], true, &mut left_out, false);
    assert!(
        term.grid.row(0).cells[1].attrs.clean(),
        "the scan did not spare the blink cell (test setup)"
    );
    assert!(blink, "the blink cell the scan spared was not reported");
    let blink = render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    assert!(!blink, "the paint reported a cell the scan spared");
}

/// A default colour change (OSC 10) drops the record: every cell it dirties
/// is repainted, as foot paints it, the cells in their own colours on the
/// default background included.
#[test]
fn default_color_change_repaints_every_dirty_cell() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (8, 2);
    let mut term = Terminal::new(rows, cols);
    // "abc" in the default foreground, "def" in red on the default background;
    // the cursor on the second row.
    term.feed(b"abc\x1b[31mdef\x1b[m\x1b[2;1H");
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    term.feed(b"\x1b]10;rgb:12/34/56\x07");
    let cells = &term.grid.row(0).cells;
    assert!(
        !cells[0].attrs.clean() && !cells[3].attrs.clean(),
        "the colour change left the cells clean (test setup)"
    );
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    let cw = font.metrics.cell_width;
    let ch = font.metrics.cell_height;
    let first_row: Vec<_> = scratch.damage.iter().filter(|b| b.y1 < ch).collect();
    assert!(
        first_row.iter().any(|b| b.x1 < 3 * cw),
        "the recoloured cells were not painted: {:?}",
        scratch.damage
    );
    assert!(
        first_row.iter().any(|b| b.x1 < 6 * cw && b.x2 > 3 * cw),
        "the cells in their own colours were left alone: {:?}",
        scratch.damage
    );
}

/// The scan keeps a row in the copy when it leaves alone one of its cells for
/// every two the copy brings into it, and otherwise puts it back as it was: the
/// cells it spared dirty again, the row's entries dropped.
#[test]
fn settle_keeps_a_row_for_one_cell_left_alone_per_two_copied() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (4, 1);
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25labcd");
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // The first cell changed: the other three are left alone, against the six
    // cells or seven the copy brings in.
    term.feed(b"\x1b[1;1HX");
    let mut left_out = Vec::new();
    let clean = |term: &Terminal| -> Vec<bool> {
        term.grid
            .row(0)
            .cells
            .iter()
            .map(|c| c.attrs.clean())
            .collect()
    };
    term.mark_all_dirty();
    painted.settle_rows(&mut term, &[(0, 1)], &[6], true, &mut left_out, false);
    assert!(
        left_out.is_empty(),
        "three cells for six copied left it out"
    );
    assert_eq!(clean(&term)[..], [false, true, true, true]);

    term.mark_all_dirty();
    painted.settle_rows(&mut term, &[(0, 1)], &[7], true, &mut left_out, false);
    assert_eq!(left_out, [(0, 1)], "three cells for seven copied kept it");
    assert_eq!(
        clean(&term)[..],
        [false; 4],
        "the cells spared were not put back"
    );
    assert!(!painted.rows[0].held, "the row's entries were kept");
}

/// The scan sees what the paint will do right of a cell: a wide glyph drawn
/// over a neighbour painted this frame (its spacer overwritten) is painted too,
/// its entry dropped by that paint, so a row whose one match it was is not kept
/// in the copy for nothing.
#[test]
fn settle_drops_a_wide_glyph_over_a_painted_neighbour() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    // No column past the pair, which the scan would spare first.
    let (cols, rows) = (2, 1);
    let mut term = Terminal::new(rows, cols);
    // The wide glyph's spacer overwritten, so its paint covers the cell that
    // took its place; the cursor hidden.
    term.feed("\x1b[?25l\u{65e5}\x1b[1;2Hx".as_bytes());
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // The neighbour changed, with every cell dirty: the wide glyph matches its
    // entry, and only the paint to its right rules it out.
    term.feed(b"\x1b[1;2Hy");
    term.mark_all_dirty();
    let mut left_out = Vec::new();
    painted.settle_rows(&mut term, &[(0, 1)], &[0], true, &mut left_out, false);
    assert_eq!(
        left_out,
        [(0, 1)],
        "the wide glyph was spared over a painted neighbour"
    );
    assert!(!term.grid.row(0).cells[0].attrs.clean());
}

/// Under the strict rule a row the copy brings every cell into is tested whole,
/// left to right, and the scan goes on past one not kept: the rows below a line
/// written anew are kept when they show what they would paint, and a row the
/// whole test does not decide, holding a wide glyph, is settled cell by cell.
#[test]
fn strict_settle_tests_every_row_whole() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (4, 4);
    let mut term = Terminal::new(rows, cols);
    // The last row a wide glyph and its spacer, then two cells; the cursor
    // hidden.
    term.feed("\x1b[?25labcd\r\nefgh\r\nijkl\r\n\u{65e5}mn".as_bytes());
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // The second row's first cell changed, every cell dirty and every row
    // brought in whole.
    term.feed(b"\x1b[2;1HX");
    term.mark_all_dirty();
    let mut left_out = Vec::new();
    let copied = [cols as u32; 4];
    painted.settle_rows(&mut term, &[(0, rows)], &copied, true, &mut left_out, true);
    assert_eq!(
        left_out,
        [(1, 2)],
        "the rows below the row left out were left out with it"
    );
    let clean = |term: &Terminal, r: i32| -> Vec<bool> {
        term.grid
            .row(r)
            .cells
            .iter()
            .map(|c| c.attrs.clean())
            .collect()
    };
    assert_eq!(
        clean(&term, 0),
        [true; 4],
        "a row written as it was was not spared whole"
    );
    assert_eq!(
        clean(&term, 1),
        [false; 4],
        "a cell of the row left out was spared"
    );
    assert!(
        !painted.rows[1].held,
        "the entries of a row left out were kept"
    );
    assert_eq!(
        clean(&term, 2),
        [true; 4],
        "a row below the one left out was not spared"
    );
    assert_eq!(
        clean(&term, 3),
        [true; 4],
        "a row holding a wide glyph was not settled"
    );
    assert!(
        painted.rows[3].held,
        "the entries of a row kept were dropped"
    );
    // A row spared whole has nothing left for the paint to find, so the scan
    // clears its flag; one left out, or settled cell by cell, keeps it.
    let dirty: Vec<bool> = (0..rows).map(|r| term.grid.row(r).dirty).collect();
    assert_eq!(
        dirty,
        [false, true, false, true],
        "a row spared whole was left dirty, or one not spared whole was cleared"
    );
}

/// A cursor colour change (OSC 12) keeps the record: it recolours the cursor
/// cell alone, and that cell is repainted whatever its entry says.
#[test]
fn cursor_color_change_keeps_rewritten_cells_skippable() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (8, 2);
    let mut term = Terminal::new(rows, cols);
    // On the second row, so the first holds no cursor cell.
    term.feed(b"abc\x1b[31mdef\x1b[m\x1b[2;1H");
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    term.feed(osc12_cursor_color(0x12_34_56).as_bytes());
    term.feed(b"\x1b[1;1H\x1b[2Kabc\x1b[31mdef\x1b[m\x1b[2;1H");
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    let cw = font.metrics.cell_width;
    let ch = font.metrics.cell_height;
    // Nothing on the first row painted; the cursor's row below may be.
    assert!(
        scratch.damage.iter().all(|b| b.y1 >= ch),
        "the rewritten row was painted after OSC 12: {:?}",
        scratch.damage
    );
    term.clear_render_dirty();

    // The same rewrite after a palette change paints the row: red resolves
    // through the table.
    term.feed(b"\x1b]4;1;rgb:00/80/ff\x07");
    term.feed(b"\x1b[1;1H\x1b[2Kabc\x1b[31mdef\x1b[m\x1b[2;1H");
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    assert!(
        scratch.damage.iter().any(|b| b.y1 < ch && b.x2 > 3 * cw),
        "the recoloured cells were not painted: {:?}",
        scratch.damage
    );
}

/// Empirical check that the selection dirty-set is complete: with a fixed
/// selection covering trailing never-written cells, writing/erasing content that
/// flips which empties are interior must leave the incrementally-painted buffer
/// byte-identical to a full repaint. foot force-repaints every empty selected
/// cell each frame; this port only dirties cells whose `selected` bit flips, so
/// if any flip were missed a stale pixel would survive here. Both directions
/// (trailing -> interior on write, interior -> trailing on erase) are exercised.
#[test]
fn incremental_selection_dirty_set_is_complete() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (8, 2);
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25l"); // hide cursor: isolate selection/content effects
    term.feed(b"ab"); // row 0: "ab" then cols 2..=7 never-written
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];

    // Select cols 0..=6 (spans "ab" and the trailing empties), full first paint.
    term.selection_start(0, 0, crate::terminal::SelectionKind::Char, false);
    term.selection_update(0, 6);
    term.selection_dirty_cells();
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // Each step mutates content under the *unchanged* selection, then paints
    // incrementally into the retained buffer and compares to a full repaint.
    let steps: &[&[u8]] = &[
        b"\x1b[1;7HX", // write col 6 -> cols 2..=5 become interior empties (lit)
        b"\x1b[1;7H ", // erase col 6 -> cols 2..=5 trailing again (unlit)
        b"\x1b[1;4HY", // write col 3 -> col 2 interior, cols 4..=6 still trailing
    ];
    for step in steps {
        term.feed(step);
        term.selection_dirty_cells();
        render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
        term.clear_render_dirty();

        // A fresh record: the kept one describes `buf`, not `full`.
        let mut full = vec![0u8; (w * h * 4) as usize];
        term.selection_dirty_cells();
        term.mark_all_dirty();
        render_steady(
            &mut term,
            &font,
            &mut full,
            w,
            h,
            &mut scratch,
            &mut PaintedCells::default(),
        );
        term.clear_render_dirty();
        assert_eq!(
            buf,
            full,
            "incremental selection paint diverged from full after {:?}",
            std::str::from_utf8(step).unwrap_or("?"),
        );
    }
}

/// A combining-character cluster renders as a shaped, composited glyph. A
/// base that has no precomposed form with its mark ('x' + COMBINING ACUTE,
/// which does not pre-compose) stays a cluster and is drawn via
/// `Font::cluster_glyph`; it must paint *more* foreground pixels than the
/// bare 'x' (the accent sits above the base). Self-skips with no font.
#[test]
fn combining_cluster_renders_over_base() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let (cols, rows) = (4, 2);
    let (w, h) = grid_px(&font, cols, rows);

    let count_cell0 = |term: &mut Terminal, font: &mut Font| -> i32 {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        render_full(term, font, &mut buf, w, h, false, true);
        cell0_ink_px(&buf, w, font)
    };

    let mut base = Terminal::new(rows, cols);
    base.feed(b"\x1b[?25lx");
    let base_px = count_cell0(&mut base, &mut font);

    let mut comb = Terminal::new(rows, cols);
    comb.feed(b"\x1b[?25l");
    comb.feed("x\u{0301}".as_bytes());
    // Confirm it really is a cluster cell (the shaping path), not a precompose.
    assert!(
        (CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&comb.grid.row(0).cells[0].wc),
        "'x' + acute should stay a cluster"
    );
    let comb_px = count_cell0(&mut comb, &mut font);

    assert!(base_px > 0, "base glyph should paint pixels");
    // The accent must paint ink above the base. With fontconfig the default font
    // is a capable system monospace, so assert it strictly (catches regressions).
    // Without fontconfig the default is the first monospace family found, which
    // may lack GPOS mark positioning for 'x' + acute, so only assert the weaker
    // invariant that the cluster never *drops* base pixels.
    #[cfg(feature = "fontconfig")]
    assert!(
        comb_px > base_px,
        "the combining accent should add pixels over the base (base={base_px}, combined={comb_px})"
    );
    #[cfg(not(feature = "fontconfig"))]
    assert!(
        comb_px >= base_px,
        "the cluster must not drop base pixels (base={base_px}, combined={comb_px})"
    );
}

/// An OSC-66 forced width caps a cluster's glyph run at that many glyphs (foot's
/// `render_cell`: `glyph_count = min(glyph_count, forced_width)`), so `w=1` over
/// two characters draws the first and not the second. Without the cap the second
/// glyph lands in the neighbouring column: the run measures wider than the cell,
/// the clip widens to let it bleed, and the cell is flagged for repaint every
/// frame. Self-skips with no font.
#[test]
fn forced_width_cluster_draws_only_that_many_glyphs() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let (cols, rows) = (4, 2);
    let (w, h) = grid_px(&font, cols, rows);

    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25l\x1b]66;w=1;xy\x1b\\");
    let wc = term.grid.row(0).cells[0].wc;
    assert!(
        (CELL_COMB_CHARS_LO..=CELL_COMB_CHARS_HI).contains(&wc),
        "a forced-width run should be a cluster cell"
    );
    assert_eq!(term.composed.width(wc), Some(1));

    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, true);
    assert!(
        cell_ink_px(&buf, w, &font, 0) > 0,
        "the first glyph should paint"
    );
    assert_eq!(
        cell_ink_px(&buf, w, &font, 1),
        0,
        "the glyph past the forced width must not be drawn into the next column"
    );
    assert!(
        term.grid.row(0).cells[0].attrs.confined(),
        "a run capped to its forced width does not bleed"
    );
}

/// Blinking text on the "off" phase is *dimmed*, not hidden - foot dims the
/// foreground toward black (render.c) rather than removing the glyph. So
/// the off-phase glyph is still present (non-background pixels), but darker
/// than the on-phase. Self-skips where no system font is installed.
#[test]
fn blink_dims_on_off_phase() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4);
    term.feed(b"\x1b[?25l"); // hide cursor (keep it out of cell (0,0))
    term.feed(b"\x1b[5mX"); // blinking 'X' at (0,0)

    let (w, h) = grid_px(&font, 4, 2);
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (on, off) = render_blink_phases(&mut term, &font, w, h);

    let ink = |buf: &[u8]| red_energy(buf, w, 0..cw, 0..ch);
    let (e_on, e_off) = (ink(&on), ink(&off));

    // The glyph must still be drawn on the off-phase (foot dims, not hides)...
    assert!(e_off > 0, "off-phase glyph was hidden, not dimmed");
    // ...but dimmer than on-phase. foot dims to 2/3, so allow margin.
    assert!(
        e_off < e_on,
        "off-phase glyph not dimmed (on={e_on}, off={e_off})"
    );
}

/// foot dims a blinking cell on the off-phase unconditionally, including the
/// cell under the cursor (render.c runs before the cursor is drawn).
/// Hypothesis used to exempt the cursor cell. A beam cursor draws over the cell
/// rather than repainting it, so what differs between the phases is the glyph
/// itself - the claim being made. A block cursor would compare its own fill
/// instead, which is `blink_off_dims_block_cursor_fill`'s job.
#[test]
fn blink_under_cursor_still_dims() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    if !beam_cursor_fits_the_cell(&font) {
        return;
    }
    let mut term = Terminal::new(2, 4);
    // Blinking 'X' at (0,0); CUB moves the cursor back onto that cell, where the
    // beam set below draws over the glyph without covering it.
    term.feed(b"\x1b[6 q\x1b[5mX\x1b[D");
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);

    let (on, off) = render_blink_phases(&mut term, &font, w, h);

    // Measure the glyph clear of the beam's own columns, so the cursor's ink
    // cannot stand in for the glyph's. Comparing whole frames instead would pass
    // on any difference at all - a cursor that blinked away between the phases
    // included, which is no evidence that the cell dimmed.
    let beam = beam_cursor_width_px(&font);
    let ink = |buf: &[u8]| red_energy(buf, w, beam..cw, 0..ch);
    let (e_on, e_off) = (ink(&on), ink(&off));
    assert!(e_off > 0, "off-phase glyph was hidden, not dimmed");
    assert!(
        e_off < e_on,
        "the cell under the cursor was not dimmed (on={e_on}, off={e_off})"
    );
}

/// foot dims the fg *before* deriving the cursor colour, so a focused block
/// cursor on a blinking cell (no OSC-12 cursor colour) dims its FILL on the
/// blink-off phase - not just the glyph. A blinking SPACE isolates the fill (no
/// glyph ink), so the cursor cell's pixels are exactly the fill colour.
#[test]
fn blink_off_dims_block_cursor_fill() {
    if !cursor_fill_follows_the_cell() {
        return;
    }
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4);
    // The fill read below is the block's; name the shape rather than inherit a
    // configured one, which may paint no pixel at the corner sampled.
    term.cursor_style = CursorStyle::Block;
    term.feed(b"\x1b[5m \x1b[D"); // blinking space at (0,0); cursor back onto it
    let (w, h) = grid_px(&font, 4, 2);
    // The cell-(0,0) fill colour is the top-left pixel (ARGB8888 bytes B,G,R,A).
    let fill = |buf: &[u8]| [buf[0], buf[1], buf[2]];

    let (on, off) = render_blink_phases(&mut term, &font, w, h);
    let (c_on, c_off) = (fill(&on), fill(&off));
    let bg = background_px();
    assert_ne!(c_on, bg, "the block cursor fills the cell (non-background)");
    assert_ne!(c_off, c_on, "blink-off must dim the block cursor fill");
    // dim_toward_black scales each channel to 2/3, so no channel brightens.
    for k in 0..3 {
        assert!(c_off[k] <= c_on[k], "each fill channel dims on blink-off");
    }
}

/// A focused window draws a solid block cursor; an unfocused one draws a
/// hollow outline (fewer non-background pixels, but more than zero).
#[test]
fn unfocused_cursor_is_hollow() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4); // cursor at (0,0), empty cell
    // The focused half of the comparison is a block; a configured beam or
    // underline inks less of the cell than the outline it is measured against.
    term.cursor_style = CursorStyle::Block;
    let (w, h) = grid_px(&font, 4, 2);

    let mut solid = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut solid, w, h, true, true);
    let mut hollow = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut hollow, w, h, false, true);

    let solid_n = cell0_ink_px(&solid, w, &font);
    let hollow_n = cell0_ink_px(&hollow, w, &font);
    assert!(hollow_n > 0, "hollow cursor must draw an outline");
    assert!(
        solid_n > hollow_n,
        "solid block must cover more than the outline"
    );
}

/// A focused window with a configured hollow cursor draws the 1px outline
/// (foot's `draw_hollow_block`), not a solid block - same shape as the unfocused
/// cursor, but while focused.
#[test]
fn focused_hollow_cursor_is_outline() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4); // cursor at (0,0), empty cell
    let (w, h) = grid_px(&font, 4, 2);

    // Focused block cursor fills the cell. Set rather than inherited, as the
    // hollow one below is: a configured beam or underline inks less than the
    // outline this is measured against.
    term.cursor_style = CursorStyle::Block;
    let mut block = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut block, w, h, true, true);

    // Focused hollow cursor: set the shape directly (config-only at run-time).
    term.cursor_style = CursorStyle::Hollow;
    let mut hollow = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut hollow, w, h, true, true);

    let block_n = cell0_ink_px(&block, w, &font);
    let hollow_n = cell0_ink_px(&hollow, w, &font);
    assert!(hollow_n > 0, "focused hollow cursor must draw an outline");
    assert!(
        block_n > hollow_n,
        "solid block must cover more than the hollow outline"
    );
}

/// Dim (SGR 2) must darken the foreground - `\x1b[2;37m` should render the
/// glyph darker than plain `\x1b[37m`, not identically. Mirrors foot's
/// `color_dim` (default: blend the fg two-thirds toward black).
#[test]
fn dim_darkens_foreground() {
    let mut base = Attributes::default();
    base.set_fg_src(ColorSource::Base16);
    base.set_fg(7); // white
    let bright = Palette::default().cell_colors(&base, false);
    let mut dim = base;
    dim.set_dim(true);
    let dimmed = Palette::default().cell_colors(&dim, false);
    assert_ne!(bright.0, dimmed.0, "dim must change the foreground");
    // Each channel should be ~2/3 of the original (towards black).
    let chan = |c: u32, s: u32| (c >> s) & 0xff;
    for s in [0, 8, 16] {
        assert!(
            chan(dimmed.0, s) < chan(bright.0, s),
            "channel {s} not dimmed"
        );
    }
}

/// Bold must NOT change the foreground colour - foot's `bold-text-in-bright`
/// defaults off, so a bold ANSI colour keeps its own palette entry (the bold
/// weight comes from the font face, not a brighter colour). `\x1b[1;31m` must
/// resolve to ANSI 1 (table[1]), not the bright variant ANSI 9 (table[9]).
#[test]
fn bold_keeps_color() {
    let palette = Palette::default();
    let mut plain = Attributes::default();
    plain.set_fg_src(ColorSource::Base16);
    plain.set_fg(1); // red
    let mut bold = plain;
    bold.set_bold(true);
    assert_eq!(
        palette.cell_colors(&plain, false).0,
        palette.cell_colors(&bold, false).0,
        "bold must not brighten the colour"
    );
    assert_eq!(
        palette.cell_colors(&bold, false).0,
        palette.table[1],
        "bold ANSI 1 must stay ANSI 1, not become ANSI 9"
    );
}

/// DECSCNM (terminal reverse video, `CSI ?5h`) must only swap the DEFAULT
/// colour source per channel, not blindly invert an explicitly-coloured cell.
/// foot resolves a default fg to the default *bg* under reverse and vice versa
/// (render.c), while a Base16/Base256/Rgb channel is left as-is. A cell
/// with an explicit fg+bg therefore keeps both colours under reverse video.
#[test]
fn decscnm_reverse_only_swaps_default_colors() {
    let palette = Palette::default();

    // Default-source cell: reverse swaps default fg <-> default bg.
    let plain = Attributes::default();
    assert_eq!(palette.base_colors(&plain, false), (palette.fg, palette.bg));
    assert_eq!(palette.base_colors(&plain, true), (palette.bg, palette.fg));

    // Explicitly-coloured cell: reverse must NOT touch it.
    let mut colored = Attributes::default();
    colored.set_fg_src(ColorSource::Base16);
    colored.set_fg(1); // red
    colored.set_bg_src(ColorSource::Base16);
    colored.set_bg(4); // blue
    let explicit = (palette.table[1], palette.table[4]);
    assert_eq!(palette.base_colors(&colored, false), explicit);
    assert_eq!(
        palette.base_colors(&colored, true),
        explicit,
        "reverse video must not invert an explicitly-coloured cell"
    );

    // Mixed: explicit fg, default bg. Only the default bg flips (to default fg).
    let mut mixed = Attributes::default();
    mixed.set_fg_src(ColorSource::Base16);
    mixed.set_fg(2); // green
    assert_eq!(
        palette.base_colors(&mixed, true),
        (palette.table[2], palette.fg),
        "only the default channel flips under reverse video"
    );
}

/// foot skips the underline/strikethrough/url decoration block (not just the
/// glyph) on empty (wc==0), tab, and spacer cells - its gate `goto draw_cursor`s
/// past both (render.c). A never-written cell that carries an
/// underline/strikethrough attribute must therefore draw no line, while a real
/// space (wc==0x20) is still decorated. Regression for A3.
#[test]
fn no_decoration_on_empty_cells() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let (cols, rows) = (4, 1);
    let (w, h) = grid_px(&font, cols, rows);

    // Baseline: an entirely blank grid (cursor hidden).
    let mut blank_term = Terminal::new(rows, cols);
    blank_term.feed(b"\x1b[?25l");
    let mut blank = vec![0u8; (w * h * 4) as usize];
    render_full(&mut blank_term, &font, &mut blank, w, h, true, true);

    // An empty cell (wc still 0) with the underline + strikethrough bits set.
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25l");
    {
        let cell = &mut term.grid.row_mut(0).cells[0];
        cell.attrs.set_underline(true);
        cell.attrs.set_strikethrough(true);
    }
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);
    assert_eq!(
        buf, blank,
        "an empty (wc==0) cell must not draw underline/strikethrough"
    );

    // Control: an underlined real space (wc==0x20) DOES draw a line.
    let mut space_term = Terminal::new(rows, cols);
    space_term.feed(b"\x1b[?25l\x1b[4m \x1b[m");
    let mut space = vec![0u8; (w * h * 4) as usize];
    render_full(&mut space_term, &font, &mut space, w, h, true, true);
    assert_ne!(space, blank, "an underlined space must draw a line");
}

/// A wide character's background must fill *both* its lead cell and its
/// continuation (spacer) cell, not just the lead - otherwise a reverse-video
/// / selected / coloured-bg CJK or emoji glyph shows a half-painted cell and
/// the glyph's right half gets clobbered. Mirrors foot filling the lead cell
/// across `cell_cols * cell_width`.
#[test]
fn wide_char_background_spans_both_cells() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4);
    term.feed("\x1b[7m\u{65e5}".as_bytes()); // reverse-video wide char at (0,0)

    let (w, h) = grid_px(&font, 4, 2);
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    // Under reverse video the background is the cell's foreground.
    let revbg = foreground_px();
    let count = |c0: i32| {
        let mut n = 0;
        for y in 0..ch {
            for x in (c0 * cw)..(c0 * cw + cw) {
                let off = ((y * w + x) * 4) as usize;
                if buf[off..off + 3] == revbg {
                    n += 1;
                }
            }
        }
        n
    };
    let cell_area = cw * ch;
    // The spacer cell (col 1) must be mostly the reverse-video background,
    // not the default (black) bg it would carry without the lead's fill.
    assert!(
        count(1) > cell_area / 2,
        "spacer cell background not filled: {}/{} px",
        count(1),
        cell_area
    );
}

/// Writing onto a wide char's *second* half (its spacer) leaves a "dangling
/// lead": a wide glyph whose right neighbour is now a real, narrower cell. The
/// renderer must still paint that neighbour - foot visits every column, so it
/// does. Regression for advancing the scan by the glyph's width (which skipped
/// the neighbour), checked on the incremental path where the wide lead is clean.
#[test]
fn dangling_wide_lead_still_paints_overwritten_neighbour() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4);
    term.feed("\u{65e5}".as_bytes()); // wide char at cols 0-1

    let (w, h) = grid_px(&font, 4, 2);
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    // Frame 1: paint the wide char, then reset dirty flags as present() does.
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // Overwrite the spacer (col 1) with a reverse-video 'x'; the wide lead at
    // col 0 stays clean. Incremental paint into the SAME buffer.
    term.feed(b"\r\x1b[1C\x1b[7mx");
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);

    let revbg = foreground_px();
    let mut n = 0;
    for y in 0..ch {
        for x in cw..(2 * cw) {
            let off = ((y * w + x) * 4) as usize;
            if buf[off..off + 3] == revbg {
                n += 1;
            }
        }
    }
    assert!(
        n > cw * ch / 2,
        "overwritten neighbour at col 1 was not painted ({}/{} px); the scan skipped it",
        n,
        cw * ch
    );
}

/// Overwriting a wide char's lead with a narrow one leaves the old continuation
/// spacer orphaned in the grid. foot (and Hypothesis) size a cell by the glyph's own
/// width, not by counting trailing spacers, so the narrow cell must paint only
/// its own column - the orphan renders blank. Regression for the "narrow glyph
/// stretched across the orphaned spacer" bug.
#[test]
fn narrow_overwrite_does_not_stretch_across_orphan_spacer() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let mut term = Terminal::new(2, 4);
    // Hide the cursor: after the overwrite it parks on col 1 (the orphaned
    // spacer), and a focused block cursor now fills a dirty spacer's background
    // (foot does the same), which would mask the glyph-width check below.
    term.feed(b"\x1b[?25l");
    term.feed("\u{65e5}".as_bytes()); // wide char at cols 0-1 (default attrs)
    term.feed(b"\r"); // cursor home
    term.feed(b"\x1b[7ma"); // reverse-video 'a' over the lead at col 0

    let (w, h) = grid_px(&font, 4, 2);
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    // 'a' under reverse video fills col 0's background with the cell's foreground.
    let revbg = foreground_px();
    let count = |c0: i32| {
        let mut n = 0;
        for y in 0..ch {
            for x in (c0 * cw)..(c0 * cw + cw) {
                let off = ((y * w + x) * 4) as usize;
                if buf[off..off + 3] == revbg {
                    n += 1;
                }
            }
        }
        n
    };
    let cell_area = cw * ch;
    // The narrow reverse-video cell fills its own column...
    assert!(
        count(0) > cell_area / 2,
        "lead cell not painted: {}",
        count(0)
    );
    // ...but the orphaned spacer column stays the default background, proving the
    // glyph was sized to 1 column rather than stretched across the stray spacer.
    assert!(
        count(1) < cell_area / 4,
        "orphan spacer wrongly filled by stretched cell: {}/{} px",
        count(1),
        cell_area
    );
}

/// A wide character whose spacer is overwritten in the same frame is painted over
/// the cell that overwrote it: cells are painted right to left, as foot's
/// `render_row` paints them, so the wide character lands last (see the note on
/// dangling leads in `paint_row`). That cell, written later with what it held
/// while the wide character stays clean, is painted again and shows its own
/// glyph. A frame leaving it alone because it was written with what it held kept
/// the wide character's half on screen instead - which no comparison with a full
/// render can catch, a full render painting the wide character over it too.
#[test]
fn cell_rewritten_under_a_dangling_wide_char_shows_itself() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (4, 1);
    let (w, h) = grid_px(&font, cols, rows);
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let size = (w * h * 4) as usize;
    // The pixels of column 1's box.
    let box_of = |buf: &[u8]| -> Vec<u8> {
        (0..ch)
            .flat_map(|y| {
                let start = ((y * w + cw) * 4) as usize;
                buf[start..start + (cw * 4) as usize].to_vec()
            })
            .collect()
    };
    let paint = |term: &mut Terminal,
                 buf: &mut [u8],
                 scratch: &mut RenderScratch,
                 painted: &mut PaintedCells| {
        render_steady(term, &font, buf, w, h, scratch, painted);
        term.clear_render_dirty();
    };

    // Column 1 painted with nothing to its left drawing into it.
    let alone = {
        let mut term = Terminal::new(rows, cols);
        term.feed(b"\x1b[?25l\x1b[1;2Hx");
        let mut buf = vec![0u8; size];
        term.mark_all_dirty();
        paint(
            &mut term,
            &mut buf,
            &mut RenderScratch::default(),
            &mut PaintedCells::default(),
        );
        box_of(&buf)
    };

    // The wide character, then `x` over its spacer, in one frame. Hidden, as the
    // cell under the cursor is repainted whatever it holds.
    let mut term = Terminal::new(rows, cols);
    term.feed("\x1b[?25l\u{65e5}\x1b[1;2Hx".as_bytes());
    let cells = &term.grid.row(0).cells;
    assert!(
        cells[0].wc == '\u{65e5}' as u32 && cells[1].wc == 'x' as u32,
        "the wide character's spacer was not overwritten"
    );
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; size];
    term.mark_all_dirty();
    paint(&mut term, &mut buf, &mut scratch, &mut painted);
    assert!(
        box_of(&buf) != alone,
        "the wide character was not painted over the cell beside it"
    );

    // `x` written again, the wide character left clean.
    term.feed(b"\x1b[1;2Hx");
    assert!(
        term.grid.row(0).cells[0].attrs.clean(),
        "the wide character was dirtied"
    );
    paint(&mut term, &mut buf, &mut scratch, &mut painted);
    assert!(
        box_of(&buf) == alone,
        "a cell written again under a dangling wide character kept the wide character's half"
    );
}

/// A *dirty* continuation spacer must repaint as a 1-column blank in the
/// retained-buffer (incremental) path, exactly as foot does (`render_cell`
/// paints a dirty spacer with `glyph_count = 0` / `cell_cols = 1`). Delete-char
/// shifts a wide glyph's spacer left, orphaning it from its (now deleted) lead
/// and marking it dirty; the incremental paint of that spacer must equal a fresh
/// full render of the new state. Regression for the unconditional spacer skip.
#[test]
fn dirty_spacer_repaints_blank_incrementally() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (4, 2);
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25l"); // hide cursor; content is the only difference
    term.feed("\u{65e5}".as_bytes()); // wide glyph at cols 0-1 (lead + spacer)
    assert!(term.grid.row(0).cells[1].wc >= crate::terminal::CELL_SPACER);
    let (w, h) = grid_px(&font, cols, rows);

    // Full render of the initial state, then reset flags as present() does.
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // Delete the lead: the spacer shifts to col 0, orphaned and dirty; col 0
    // must now paint blank, not retain the glyph's left half.
    term.feed(b"\x1b[H\x1b[P");
    assert!(term.grid.row(0).cells[0].wc >= crate::terminal::CELL_SPACER);
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // A fresh full render of the new state must equal the incremental result.
    // A fresh record: the kept one describes `buf`, not `full`.
    let mut full = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(
        &mut term,
        &font,
        &mut full,
        w,
        h,
        &mut scratch,
        &mut PaintedCells::default(),
    );
    assert_eq!(buf, full, "dirty spacer diverged from a full repaint");
}

/// A glyph that overhangs its cell to the right must remain visible over its
/// right neighbour, not be clobbered by the neighbour's background fill. foot
/// achieves this by painting each row right-to-left (`render.c` `render_row`)
/// so the overhang lands on top; we mirror that. Regression for the
/// "round glyph is right-clipped" bug. Uses italic 'W', which overhangs by
/// ~1px in the test fonts; skips gracefully if the loaded font's glyph happens
/// not to overhang.
#[test]
fn right_overhang_survives_neighbour_fill() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let cw = font.metrics.cell_width;
    // Only meaningful if italic 'W' actually overhangs the cell to the right.
    let overhangs = font
        .glyph('W', false, true)
        .raster
        .as_ref()
        .is_some_and(|g| g.left + g.width as i32 > cw);
    if !overhangs {
        return;
    }

    let mut term = Terminal::new(2, 4);
    term.feed(b"\x1b[?25l"); // hide cursor (keep it out of the inspected column)
    // Italic 'W' at col 0; a red-background blank at col 1. Without the fix,
    // col 1's red fill (painted after col 0, left-to-right) erases the W's
    // overhang in col 1's first pixel column.
    term.feed(b"\x1b[3mW\x1b[0m\x1b[41m \x1b[0m");

    let (w, h) = (4 * cw, 2 * font.metrics.cell_height);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, false);

    // Inspect the overhang column (the lead cell's right edge = col 1's first
    // pixel). With the overhang preserved, at least one row there is not the
    // pure red background (the light glyph bled in: G or B above the red bg's
    // zero). Without the fix every pixel in this column is pure red.
    let x = cw;
    let mut bled = false;
    for y in 0..h {
        let off = ((y * w + x) * 4) as usize;
        let (b, g) = (buf[off], buf[off + 1]);
        if b > 16 || g > 16 {
            bled = true;
            break;
        }
    }
    assert!(
        bled,
        "right overhang was clobbered by the neighbour's background fill"
    );
}

/// A glyph that overflows into a CLEAN right neighbour must damage the overhang
/// cell on the SAME frame (foot's `render_cell` extends `render_width` and unions it),
/// not a frame late via the next-frame overflow pre-pass. Uses italic 'W'
/// (overhangs ~1px in the test fonts); skips if it does not overhang.
#[test]
fn overflow_damages_overhang_same_frame() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let cw = font.metrics.cell_width;
    let overhangs = font
        .glyph('W', false, true)
        .raster
        .as_ref()
        .is_some_and(|g| g.left + g.width as i32 > cw);
    if !overhangs {
        return;
    }

    let (cols, rows) = (4, 2);
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25l"); // hide cursor (keep it out of the inspected columns)
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];

    // Full paint of the blank screen, then reset flags as present() does.
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // Print an italic 'W' at col 0 only; col 1 (its overhang neighbour) stays
    // clean, so the damage run leaves it out. The incremental damage must still
    // reach past the W's cell box into col 1.
    term.feed(b"\x1b[H\x1b[3mW\x1b[0m");
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);

    assert!(
        scratch.damage.iter().any(|b| b.x2 > cw),
        "the overhang past the W's cell box must be damaged this frame"
    );
}

/// Every pixel an incremental render changes must lie inside the frame's
/// coalesced damage, or the compositor is never told to show it. Pinned on the
/// one grid state where a damage run built from the cells' own widths can come
/// up short: an OSC 66 lead forced three columns wide whose spacer at col 1 was
/// overwritten (a "dangling lead"), then the lead re-dirtied by a blink flip
/// while its last column stays clean. The lead still paints all three columns
/// (foot's `render_cell` damages that whole `render_width`), so the run must
/// reach the third even though the narrower cell beside it also joined the run.
/// Self-skips with no font, or where text is invisible.
#[test]
fn incremental_damage_covers_every_changed_pixel() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let (cols, rows) = (5, 2);
    let mut term = Terminal::new(rows, cols);
    // Cursor hidden; a blinking cluster forced three columns wide at cols 0-2.
    term.feed(b"\x1b[?25l\x1b[5m\x1b]66;w=3;abc\x1b\\\x1b[0m");
    assert_eq!(term.composed.width(term.grid.row(0).cells[0].wc), Some(3));
    assert!(term.grid.row(0).cells[2].wc >= CELL_SPACER);

    let (w, h) = grid_px(&font, cols, rows);
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    // Full paint on the blink on-phase, then reset flags as present() does.
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    term.clear_render_dirty();

    // Overwrite the spacer at col 1, leaving the lead dangling over col 2, then
    // flip the blink phase: that dirties the lead (spacers carry no blink
    // attribute, so col 2 stays clean) and dims its glyphs on the off-phase.
    term.feed(b"\x1b[1;2Hx");
    assert!(term.dirty_blink_cells());
    assert!(term.grid.row(0).cells[2].attrs.clean());
    let before = buf.clone();
    render_unthreaded(
        &mut term,
        &font,
        &mut buf,
        w,
        h,
        0,
        0,
        true,
        false,
        false,
        &mut scratch,
        &mut painted,
    );

    let mut region = Vec::new();
    coalesce_rects(
        &scratch.damage,
        &mut CoalesceScratch::default(),
        &mut region,
    );
    let changed = |x: i32, y: i32| {
        let off = ((y * w + x) * 4) as usize;
        buf[off..off + 4] != before[off..off + 4]
    };
    // The case only proves something if the lead's third glyph did change.
    assert!(
        (0..ch).any(|y| (2 * cw..3 * cw).any(|x| changed(x, y))),
        "dimming the lead must change pixels in its third column"
    );
    for y in 0..h {
        for x in 0..w {
            if changed(x, y) {
                assert!(
                    region
                        .iter()
                        .any(|b| b.x1 <= x && x < b.x2 && b.y1 <= y && y < b.y2),
                    "changed pixel ({x}, {y}) lies outside the damage {region:?}"
                );
            }
        }
    }
}

/// The visual-bell / OSC-555 overlay tints every pixel toward foot's flash colour
/// (`0x7f_7f_00`) at ~50% alpha: red and green rise equally, blue is pulled toward
/// 0, and the buffer stays opaque. Self-skips where the build configures its own
/// flash.
#[test]
fn flash_overlay_tints_buffer() {
    if !flash_matches_foot() {
        return;
    }
    // Two black pixels (ARGB8888 bytes: B, G, R, A). blend(0, 0x7f, 0x7f) = 0x3f.
    let mut buf = vec![0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0xff];
    flash_overlay(&mut buf);
    for px in buf.as_chunks::<4>().0 {
        assert_eq!(
            px[2], 0x3f,
            "red rises to foot's 0x7f flash channel at ~50%"
        );
        assert_eq!(
            px[1], 0x3f,
            "green matches red (foot's flash is 0x7f_7f_00)"
        );
        assert_eq!(px[0], 0x00, "blue stays 0 (foot's flash has no blue)");
        assert_eq!(px[3], 0xff, "buffer stays opaque");
    }
}

/// DECSCUSR cursor shapes: a beam/underline draws far fewer cursor-cell
/// pixels than a solid block, and a blinking cursor vanishes on the off
/// phase. (Focused, empty cursor cell at (0,0).)
#[test]
fn cursor_shapes_and_blink() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    if !beam_cursor_fits_the_cell(&font) || !underline_cursor_fits_the_cell(&font) {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);
    let cursor_px = cursor_fill_px();
    let count_cursor_px = |buf: &[u8]| {
        let mut n = 0;
        for y in 0..ch {
            for x in 0..cw {
                let off = ((y * w + x) * 4) as usize;
                if buf[off..off + 3] == cursor_px {
                    n += 1;
                }
            }
        }
        n
    };
    // Pixels in the cursor cell that are neither the cursor fill nor the
    // background - nothing else should ever appear there, the cell being empty.
    let bg_px = px_bytes(Palette::default().bg);
    let count_other_px = |buf: &[u8]| {
        let mut n = 0;
        for y in 0..ch {
            for x in 0..cw {
                let off = ((y * w + x) * 4) as usize;
                let px = &buf[off..off + 3];
                if px != cursor_px && px != bg_px {
                    n += 1;
                }
            }
        }
        n
    };
    let render_with = |term: &mut Terminal, font: &mut Font, blink_on: bool| {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        render_full(term, font, &mut buf, w, h, true, blink_on);
        assert_eq!(count_other_px(&buf), 0, "only cursor fill or background");
        count_cursor_px(&buf)
    };

    let mut term = Terminal::new(2, 4);
    // The block the bars are measured against, named rather than inherited -
    // `2 q` would keep a configured hollow cursor (foot's `deccsusr`).
    term.cursor_style = CursorStyle::Block;
    let block = render_with(&mut term, &mut font, true);

    term.feed(b"\x1b[6 q"); // steady beam
    let beam = render_with(&mut term, &mut font, true);

    term.feed(b"\x1b[4 q"); // steady underline
    let underline = render_with(&mut term, &mut font, true);

    assert!(beam > 0 && underline > 0, "beam/underline must draw a bar");
    assert!(block > beam, "block must cover more than a beam");
    assert!(block > underline, "block must cover more than an underline");

    // Blinking beam: visible on the on-phase, gone on the off-phase.
    term.feed(b"\x1b[5 q"); // blinking beam
    assert!(render_with(&mut term, &mut font, true) > 0);
    // No cursor fill on the off-phase, and `render_with` has just checked there
    // is nothing else either - so the cell is entirely background, which is the
    // claim: blink-off draws nothing, not merely nothing cursor-coloured.
    assert_eq!(
        render_with(&mut term, &mut font, false),
        0,
        "blink-off hides the cursor"
    );
}

/// The underline cursor geometry is foot's `draw_underline_cursor`: a bar at the
/// cursor's underline thickness (not 2x), positioned its own thickness below
/// `underline_offset` and clamped into the cell bottom - NOT flush at the cell
/// bottom and double-thick (the old behaviour). That thickness is the cell
/// face's own weight unless `cursor-underline-thickness` overrides it; the
/// text's `underline-thickness` touches neither.
#[test]
fn underline_cursor_geometry_matches_foot() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    if !underline_cursor_fits_the_cell(&font) {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);
    let cursor_px = cursor_fill_px();

    let mut term = Terminal::new(2, 4);
    term.feed(b"\x1b[4 q"); // steady underline cursor on the empty cell (0,0)
    let t = underline_cursor_thickness_px(&font);
    // foot: y_ofs = min(underline_offset + thickness, cell_height - thickness).
    let expected_top = (font.decorations(false, false).underline_offset + t).min(ch - t);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    // The inked rows of cell (0,0) are exactly the cursor bar (the cell is empty).
    let row_has_ink = |y: i32| {
        (0..cw).any(|x| {
            let off = ((y * w + x) * 4) as usize;
            buf[off..off + 3] == cursor_px
        })
    };
    let inked: Vec<i32> = (0..ch).filter(|&y| row_has_ink(y)).collect();
    assert!(!inked.is_empty(), "underline cursor must draw a bar");
    let (first, last) = (*inked.first().unwrap(), *inked.last().unwrap());
    // A contiguous band of exactly `t` rows starting at foot's y_ofs.
    assert_eq!(first, expected_top, "underline cursor top row (foot y_ofs)");
    assert_eq!(
        inked.len() as i32,
        t,
        "bar height == the cursor's thickness"
    );
    assert_eq!(last, first + t - 1, "the bar is one contiguous band");
}

/// The hollow outline itself: foot's `draw_hollow_block` traces the cell edge
/// `min(roundf(scale), cell_width, cell_height)` pixels thick, in the same
/// `cursor_colors_for_cell` fill the focused shapes use.
/// `unfocused_cursor_is_hollow` compares pixel *counts* with the focused block,
/// which a wrongly-coloured or wrongly-sized outline still satisfies; this pins
/// the outline itself.
#[test]
fn hollow_cursor_outline_traces_the_cell_edge() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);
    let cursor_px = cursor_fill_px();
    // `render_full` leaves the font at its load scale of 1, so the formula above
    // gives 1.
    let t = 1i32;

    let mut term = Terminal::new(2, 4);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, true);

    for y in 0..ch {
        for x in 0..cw {
            let off = ((y * w + x) * 4) as usize;
            let border = y < t || y >= ch - t || x < t || x >= cw - t;
            assert_eq!(
                buf[off..off + 3] == cursor_px,
                border,
                "pixel ({x}, {y}) of the hollow outline"
            );
        }
    }
}

/// Render a frame with the beam cursor on cell (0, 0) and check the bar it
/// leaves against foot's glyph box: rows `[baseline - ascent, baseline +
/// descent)`, `width` px wide. The box is read off `font`, so a caller that has
/// moved it within the cell is checked where it moved it. `width` must fit the
/// cell, which every thickness reaching here does. `what` names the pass in the
/// assert messages.
fn check_beam_box(term: &mut Terminal, font: &Font, width: i32, what: &str) {
    let CellMetrics {
        cell_width: cw,
        cell_height: ch,
        baseline,
        ascent,
        descent,
        ..
    } = font.metrics;
    let (w, h) = (term.cols * cw, term.rows * ch);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(term, font, &mut buf, w, h, true, true);

    let cursor_px = cursor_fill_px();
    // Cursor-coloured pixels across the first cell's columns on row `yy`: zero on
    // a row the bar misses, the bar's width on a row it covers.
    let row_ink = |yy: i32| {
        (0..cw)
            .filter(|&xx| {
                let off = ((yy * w + xx) * 4) as usize;
                buf[off..off + 3] == cursor_px
            })
            .count() as i32
    };

    // Compare the inked rows against the glyph box as a whole: one assert for the
    // top, the bottom and every row between, and a failure prints both spans
    // rather than the first number that differs.
    let top = baseline - ascent;
    let inked: Vec<i32> = (0..ch).filter(|&yy| row_ink(yy) > 0).collect();
    assert_eq!(
        inked,
        (top..top + ascent + descent).collect::<Vec<i32>>(),
        "{what}: beam rows = the glyph box"
    );
    // Width: the bar occupies the leftmost `width` columns on an inked row. The
    // renderer clips it to the cell as foot does, but no thickness this test
    // renders comes near that, so assert the case is the unclipped one instead of
    // clamping here, which would swallow a real disagreement.
    assert!(width <= cw, "{what}: beam wider than the cell");
    assert_eq!(row_ink(top), width, "{what}: beam width");
}

/// foot's `draw_beam_cursor` draws the beam over the GLYPH box (ascent + descent
/// tall, at baseline - ascent), not the full cell - so any line gap above is not
/// covered.
///
/// The glyph box only reaches the cell bottom at the default line height, where
/// `cell_height - baseline` happens to be the descent. That coincidence is what
/// let the old expectation here pass, so the second pass below moves the glyph
/// box off the cell bottom and checks the bar follows it.
///
/// A last pass moves the display scale, where the width must follow
/// `cursor.beam-thickness` rather than the font's line weight; the two grow
/// together, so it takes a scale that parts them to tell the sources apart.
#[test]
fn beam_cursor_spans_glyph_box() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    if !beam_cursor_fits_the_cell(&font) || !glyph_box_fits_the_cell(&font) {
        return;
    }
    // At the scale the font loaded at; the scale pass below moves it.
    let beam = beam_cursor_width_px(&font);

    let mut term = Terminal::new(2, 4);
    term.feed(b"\x1b[6 q"); // steady beam cursor on the empty cell (0,0)
    check_beam_box(&mut term, &font, beam, "default cell");

    // `line-height` pads the cell and centres the glyph box in it, and
    // `vertical-letter-offset` shifts the baseline within the cell
    // (`compute_metrics`); either one parts the glyph box from the cell
    // box. Both are compile-time (`defaults_glue.rs`), so stand in for them by
    // padding the cell here and taking half the pad above the glyph. Where the
    // box lands does not matter - that it no longer reaches the cell bottom
    // does, since that is the whole of what separates foot's `ascent + descent`
    // from the `cell_height - baseline` this test once expected. The face
    // decorations keep the offsets they were derived at (`face_decorations` takes
    // the baseline), which nothing a beam on an empty cell draws reads.
    let pad = 8;
    let cell_box = (font.metrics.cell_height, font.metrics.baseline);
    font.metrics.cell_height += pad;
    font.metrics.baseline += pad / 2;
    assert_ne!(
        font.metrics.baseline + font.metrics.descent,
        font.metrics.cell_height,
        "a padded cell must part the glyph box from the cell bottom"
    );
    check_beam_box(&mut term, &font, beam, "padded cell");
    (font.metrics.cell_height, font.metrics.baseline) = cell_box;

    // The width tracks the display scale (foot's term_pt_or_px_as_pixels), not
    // the font's line weight. The font scales with the display - `reload_font`
    // sizes it `base_px * scale` - so one scale cannot separate the two
    // candidates: both grow. Two can, as long as they leave the beam and the
    // weight out of proportion, which the cross-multiplication below looks for.
    //
    // Which pairs do is a property of whichever font `FontSpec::default()`
    // resolved to: a weight that stays a fixed fraction of the em holds the ratio
    // at every scale. So try a second scale until one parts them.

    // Move the font to a display scale as `reload_font` does, and hand back the
    // two candidates at that scale: the beam width expected of the renderer, and
    // the font's underline weight.
    let resize = |font: &mut Font, scale: f32| {
        font.set_pixel_size(16.0 * scale, scale);
        (
            beam_cursor_width_px(font),
            font.decorations(false, false).font_underline_thickness,
        )
    };
    let base = 1.5_f32;
    let (base_beam, base_weight) = resize(&mut font, base);
    // A font that parts `base` from none of them leaves this test unable to tell
    // the two sources apart, and says nothing about the beam being wrong - so the
    // pass below is skipped, not failed.
    let Some(partner) = [2.0_f32, 2.5, 3.0].into_iter().find(|&scale| {
        let (beam, weight) = resize(&mut font, scale);
        base_beam * weight != beam * base_weight
    }) else {
        return;
    };
    for scale in [base, partner] {
        let (want, _) = resize(&mut font, scale);
        // A configured letter offset scales with the font, so a box that fitted
        // at the loaded size can leave the cell at another.
        if !glyph_box_fits_the_cell(&font) {
            continue;
        }
        check_beam_box(&mut term, &font, want, &format!("scale {scale}"));
    }
}

/// The cursor contrast guard: an OSC-12 cursor colour equal to the cell
/// background must not make the block invisible - the renderer falls back so
/// the cursor cell still differs from the plain background.
#[test]
fn cursor_color_contrast_guard() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !contrast_guard_fires_on(Palette::default().bg) {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);

    let mut term = Terminal::new(2, 4);
    // Set the cursor colour to the background; the block would otherwise vanish.
    // Cursor sits on the empty cell (0,0).
    term.feed(osc12_cursor_color(Palette::default().bg).as_bytes());

    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    assert!(
        cell0_ink_px(&buf, w, &font) > 0,
        "cursor must stay visible when coloured like the bg"
    );
}

/// `pt_to_px` ports foot's `term_pt_or_px_as_pixels` (pt path): a point value
/// resolves to `round(pt * scale * 96/72)` device pixels.
#[test]
fn pt_to_px_matches_foot() {
    // foot's beam default 1.5pt at scale 1 == round(1.5 * 96/72) == 2 px.
    assert_eq!(pt_to_px(1.5, 1.0), 2);
    // ... and doubles with the display scale.
    assert_eq!(pt_to_px(1.5, 2.0), 4);
    // Zero points is zero pixels (the default for letter-spacing/offsets).
    assert_eq!(pt_to_px(0.0, 1.5), 0);
}

/// The cursor blink runs on its own phase, independent of the text-blink phase
/// (foot keeps two timers; Hypothesis no longer shares one). With the text phase held
/// ON, flipping only the cursor phase must show/hide the cursor.
#[test]
fn cursor_blink_phase_independent_of_text() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !cursor_stands_out_from_the_cell() {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (2 * cw, ch);
    let mut term = Terminal::new(1, 2);
    term.feed(b"\x1b[?12h"); // enable cursor blink (att610 / DECSET 12)
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut on = vec![0u8; (w * h * 4) as usize];
    let mut off = vec![0u8; (w * h * 4) as usize];
    // Text phase ON in both; only the cursor phase differs. A fresh record for
    // the second: the kept one describes `on`, and would leave the cell beside
    // the cursor unpainted in `off` - differing from `on` whatever the cursor
    // did.
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut on, w, h, &mut scratch, &mut painted);
    term.mark_all_dirty();
    render_unthreaded(
        &mut term,
        &font,
        &mut off,
        w,
        h,
        0,
        0,
        true,
        true,
        false,
        &mut scratch,
        &mut PaintedCells::default(),
    );
    assert_ne!(
        on, off,
        "cursor must follow its own phase, not the text-blink phase"
    );
}

/// `blend_towards` ports foot's `color_blend_towards` (used by
/// `bold-text-in-bright` Brighten mode): lerp each channel toward the target by
/// `t = 1 - 1/amount`, truncated like foot's `i_lerp`.
#[test]
fn blend_towards_matches_foot() {
    // amount 0 is a no-op (foot's early return).
    assert_eq!(blend_towards(0x12_34_56, 0xff_ff_ff, 0.0), 0x12_34_56);
    // toward white by 1.3: t = 0.2307..; 0x80 -> 128 + 127*0.2307 = 157.3 -> 157.
    assert_eq!(blend_towards(0x80_80_80, 0xff_ff_ff, 1.3), 0x9d_9d_9d);
    // toward black by 1.5 equals the `dim_toward_black` x2/3 (t = 1/3, truncated).
    assert_eq!(
        blend_towards(0xc0_c0_c0, 0x00_00_00, 1.5),
        dim_toward_black(0xc0_c0_c0)
    );
    // amount < 1 makes t negative (here 0.5 -> t = -1), extrapolating each channel
    // out of range: 0 + (255-0)*-1 = -255. foot's `i_lerp` truncates to a signed
    // int then narrows to uint8_t, so -255 wraps to 1 (not saturated to 0).
    assert_eq!(blend_towards(0x00_00_00, 0xff_ff_ff, 0.5), 0x01_01_01);
    // A mixed target wraps per channel: -0x80 -> 0x80, -0x40 -> 0xc0, -0x20 -> 0xe0.
    assert_eq!(blend_towards(0x00_00_00, 0x80_40_20, 0.5), 0x80_c0_e0);
}

/// `cursor_colors_for_cell` ports foot's two-colour result: the block fill and
/// the glyph on top of it, with the same contrast guard.
#[test]
fn cursor_text_color_matches_foot() {
    let (fg, bg) = (0xdc_dc_dc, 0x00_00_00);
    // Default (no configured cursor pair): reverse video - fill is the cell fg,
    // glyph is the cell bg.
    assert_eq!(cursor_colors_for_cell(None, None, fg, bg), (fg, bg));
    // A configured cursor text colour recolours only the glyph; the fill stays
    // the cell fg (no block colour configured).
    assert_eq!(
        cursor_colors_for_cell(None, Some(0x00_ff_00), fg, bg),
        (fg, 0x00_ff_00)
    );
    // Configured block colour + text colour pass through untouched when distinct.
    assert_eq!(
        cursor_colors_for_cell(Some(0xff_00_00), Some(0x00_ff_00), fg, bg),
        (0xff_00_00, 0x00_ff_00)
    );
    // Collision (text == fill) falls back to foot's (bg glyph, fg fill).
    assert_eq!(
        cursor_colors_for_cell(Some(0x12_34_56), Some(0x12_34_56), fg, bg),
        (fg, bg)
    );
    // Last-resort invert when the fallback still collides (fg == bg).
    assert_eq!(
        cursor_colors_for_cell(Some(0x80_80_80), Some(0x80_80_80), 0x80_80_80, 0x80_80_80),
        (!0x80_80_80u32 & 0xff_ff_ff, 0x80_80_80)
    );
}

/// The contrast guard applies to the beam/underline cursors too, not just the
/// block: foot's `cursor_colors_for_cell` runs for every style, so an OSC-12
/// cursor colour equal to the cell bg must still paint a visible bar.
#[test]
fn cursor_contrast_guard_applies_to_bar_cursors() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !contrast_guard_fires_on(Palette::default().bg) {
        return;
    }
    if !beam_cursor_fits_the_cell(&font) || !underline_cursor_fits_the_cell(&font) {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);

    // Beam (DECSCUSR 6) and underline (4): the cursor colour set to the
    // background must still paint a visible bar (before the fix these vanished).
    for seq in [b"\x1b[6 q".as_slice(), b"\x1b[4 q"] {
        let mut term = Terminal::new(2, 4);
        term.feed(osc12_cursor_color(Palette::default().bg).as_bytes());
        term.feed(seq);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        render_full(&mut term, &font, &mut buf, w, h, true, true);
        assert!(
            cell0_ink_px(&buf, w, &font) > 0,
            "a bar cursor must stay visible when coloured like the bg"
        );
    }
}

/// A selected cell is drawn reversed: its background fills with what was
/// the foreground colour, so a selected blank cell differs from an
/// unselected one.
#[test]
fn selection_highlights_cells() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let mut term = Terminal::new(2, 4);
    term.feed(b"ab");
    let (w, h) = grid_px(&font, 4, 2);
    let mut plain = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut plain, w, h, false, true);

    term.selection_start(0, 0, crate::terminal::SelectionKind::Char, false);
    term.selection_update(0, 1);
    let mut sel = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut sel, w, h, false, true);

    assert_ne!(plain, sel, "selecting cells must change the rendering");

    // OSC 17 gives the selection an explicit highlight background; the
    // selected blank cell (0,2) must fill with that colour, not reverse fg.
    term.feed(b"\x1b]17;rgb:00/80/ff\x1b\\");
    term.selection_update(0, 2);
    let mut colored = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut colored, w, h, false, true);
    let off = (2 * 4) as usize; // (row 0, col 2); ARGB8888 bytes: B, G, R, A
    assert_eq!(&colored[off..off + 3], &[0xff, 0x80, 0x00]);

    // Only the foreground overridden (OSC 19, bg reset): the highlight keeps
    // the cell's own background, not the reversed fg - matching foot.
    term.feed(b"\x1b]117\x1b\\\x1b]19;rgb:00/ff/00\x1b\\");
    let mut fg_only = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut fg_only, w, h, false, true);
    assert_eq!(
        &fg_only[off..off + 3],
        &background_px(),
        "bg stays the cell's"
    );
}

/// foot's neither-custom selection branch swaps the cell's PRE-reverse colours
/// unconditionally and ignores `cell->attrs.reverse` (render.c), so a
/// selected cell with SGR-7 reverse highlights identically to one without it.
/// A single custom channel (OSC 17/19) keeps the other channel's cell colour
/// and DOES honour the cell reverse for it. Regression for M-REN-2: hypothesis used
/// to apply the cell reverse twice (in `cell_colors` then again here),
/// cancelling it and inverting foot for a reversed selected cell.
#[test]
fn selection_colors_match_foot_for_reversed_cell() {
    const RED: u32 = 0xff_00_00;
    const BLUE: u32 = 0x00_00_ff;
    const GREEN: u32 = 0x00_ff_00;

    // Neither OSC 17 nor OSC 19 set: the highlight is the pre-reverse swap
    // (BLUE, RED) whether or not the cell carries SGR-7 reverse.
    let plain = Palette {
        selection_fg: None,
        selection_bg: None,
        ..Palette::default()
    };
    let no_rev = selection_colors(&plain, RED, BLUE, false);
    let with_rev = selection_colors(&plain, RED, BLUE, true);
    assert_eq!(
        no_rev, with_rev,
        "cell reverse must not change the highlight"
    );
    assert_eq!(
        no_rev,
        (BLUE, RED),
        "highlight swaps the pre-reverse colours"
    );

    // OSC 19 (custom fg only): bg keeps the cell colour and flips with reverse.
    let fg_only = Palette {
        selection_fg: Some(GREEN),
        selection_bg: None,
        ..Palette::default()
    };
    assert_eq!(
        selection_colors(&fg_only, RED, BLUE, false),
        (GREEN, BLUE),
        "kept bg is the cell bg"
    );
    assert_eq!(
        selection_colors(&fg_only, RED, BLUE, true),
        (GREEN, RED),
        "reverse flips the kept channel"
    );
}

/// The renderer reads colours from `term.colors`, so OSC colour changes are
/// reflected without any extra plumbing. OSC 11 repaints the background and
/// OSC 12 gives the focused block cursor an explicit colour.
#[test]
fn osc_colors_reach_the_renderer() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    // The guard would replace the colour fed as OSC 12 below, leaving the cursor
    // no colour of its own to follow.
    if contrast_guard_fires_on(0xab_cd_ef) {
        return;
    }
    let mut term = Terminal::new(2, 4); // cursor at (0,0)
    // The OSC 12 colour is read off the cursor cell's centre, which only a block
    // paints; name the shape rather than inherit a configured bar.
    term.cursor_style = CursorStyle::Block;
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);

    // Background away from the cursor: pick a cell in the last row.
    let bg_px = |buf: &[u8]| {
        let off = (((h - 1) * w + (w - 1)) * 4) as usize;
        [buf[off + 2], buf[off + 1], buf[off]] // R, G, B
    };
    // Cursor cell (0,0) centre pixel.
    let cursor_px = |buf: &[u8]| {
        let off = (((ch / 2) * w + cw / 2) * 4) as usize;
        [buf[off + 2], buf[off + 1], buf[off]]
    };

    let mut before = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut before, w, h, true, true);

    term.feed(b"\x1b]11;rgb:12/34/56\x07"); // background
    term.feed(b"\x1b]12;rgb:ab/cd/ef\x07"); // cursor colour
    let mut after = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut after, w, h, true, true);

    assert_eq!(
        bg_px(&after),
        [0x12, 0x34, 0x56],
        "OSC 11 should repaint bg"
    );
    assert_ne!(bg_px(&before), bg_px(&after));
    assert_eq!(
        cursor_px(&after),
        [0xab, 0xcd, 0xef],
        "OSC 12 should colour cursor"
    );
}

/// Render `sgr` followed by a space into a 2x4 grid, and report whether the
/// first cell holds a pure-green pixel. The space has no glyph, so any green can
/// only come from a decoration. `None` where no font loaded and the caller must
/// skip, as `font_gated_tests_are_not_silently_skipped` describes.
fn green_under_a_blank(sgr: &[u8]) -> Option<bool> {
    let font = Font::load(&crate::args::FontSpec::default(), 16.0).ok()?;
    let mut term = Terminal::new(2, 4);
    term.feed(sgr);
    term.feed(b" ");
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, true);

    // Pixels are (B, G, R, A).
    Some((0..ch).any(|y| {
        (0..cw).any(|x| {
            let off = ((y * w + x) * 4) as usize;
            buf[off] == 0x00 && buf[off + 1] == 0xff && buf[off + 2] == 0x00
        })
    }))
}

/// A coloured curly underline draws pixels in its own colour (not the text
/// fg) somewhere in the lower part of the cell.
#[test]
fn colored_styled_underline_draws() {
    // Curly underline (4:3) in pure green (58:2).
    let Some(green) = green_under_a_blank(b"\x1b[4:3;58:2::0:255:0m") else {
        return;
    };
    assert!(green, "a green curly underline should draw green pixels");
}

/// A styled underline with no colour of its own draws in the text foreground.
/// The run records `ColorSource::Default`, which resolves to the cell fg - the
/// renderer must not fall back to a fixed colour.
#[test]
fn styled_underline_without_a_color_takes_the_text_fg() {
    // Curly underline (4:3) with the text fg set to pure green (38:2) and no
    // `58:` of its own.
    let Some(green) = green_under_a_blank(b"\x1b[4:3;38:2::0:255:0m") else {
        return;
    };
    assert!(
        green,
        "an uncoloured curly underline should draw in the text fg"
    );
}

/// Blit a synthetic glyph run into a `w`x`h` buffer over a background, and hand
/// back the pixels. Drives `blit_glyphs` directly: the geometry and channel work
/// below is exact and font-independent, where the reference-image tests can only
/// see it through whatever the loaded font happens to draw.
fn blit(
    glyphs: &[Glyph],
    w: i32,
    cell_x: i32,
    cell_w: i32,
    glyph_x_ofs: i32,
    hide_if_color: bool,
    fg: u32,
) -> Vec<u8> {
    // One buffer row per glyph row, and a run's glyphs all sit on that one row
    // here: every case is about horizontal geometry or channel order, so the
    // vertical extent only has to not clip.
    let first = &glyphs[0];
    let h = first.height as i32;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut surf = whole_surface(
        &mut buf,
        w,
        h,
        CellMetrics {
            cell_width: cell_w,
            cell_height: h,
            baseline: first.top,
            font_x_ofs: glyph_x_ofs,
            // The decoration metrics play no part in a glyph blit.
            ..CellMetrics::default()
        },
    );
    // Every case here is a single-column cell.
    let cell = CellPaint {
        x: cell_x,
        cols: 1,
        fg,
        hide_if_color,
        // A neighbour to bleed into, so these cases exercise the widening gate
        // rather than the last-column clamp, which `render` covers.
        has_right_neighbor: true,
    };
    // The clip is the caller's, as in `render_full` - a glyph blitted without one
    // would be bounded only by the buffer.
    surf.set_cell_clip(cell, glyph_run_width(glyphs));
    surf.blit_glyphs(glyphs, cell);
    buf
}

/// The columns a blit painted, by their alpha byte.
fn painted_columns(buf: &[u8], w: i32) -> Vec<i32> {
    (0..w).filter(|&x| buf[(x * 4) as usize + 3] != 0).collect()
}

/// The decoration metrics an underline test paints with: a band `thickness` tall
/// whose unclamped top is `offset`, which is all any underline style reads.
fn underline_decor(offset: i32, thickness: i32) -> Decorations {
    Decorations {
        underline_offset: offset,
        underline_thickness: thickness,
        ..Default::default()
    }
}

/// The rows a curly underline paints in each column: `t` thick, its band's
/// unclamped top at `offset`, over a cell `run` wide.
///
/// The buffer is a column wider than the run, so the first column the curl leans
/// onto past its end is testable, and runs `t` past the band's bottom. Nothing
/// should reach there - `draw_curl` cuts the stroke at the band - which is the
/// point: ink that escaped would land in the buffer instead of being clipped
/// away by `fill`. Room above the band, for the same purpose, is the caller's
/// `offset`.
fn curl_columns(run: i32, offset: i32, t: i32) -> Vec<Vec<i32>> {
    let (w, h) = (run + 1, offset + t * 4);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut surf = whole_surface(
        &mut buf,
        w,
        h,
        CellMetrics {
            cell_width: run,
            cell_height: h,
            ..CellMetrics::default()
        },
    );
    surf.draw_underline(
        UnderlineStyle::Curly,
        CellPaint {
            x: 0,
            cols: 1,
            fg: 0,
            hide_if_color: false,
            // Unread here: only `set_cell_clip` looks at it, and no underline
            // style consults it.
            has_right_neighbor: false,
        },
        underline_decor(offset, t),
        0xff_ff_ff,
    );
    (0..w)
        .map(|x| {
            (0..h)
                .filter(|&y| buf[((y * w + x) * 4) as usize] != 0)
                .collect()
        })
        .collect()
}

/// A fully-covered mono glyph one row tall, on the baseline. For the cases about
/// pen geometry - where a run's ink lands, rather than what it is made of.
fn ink(left: i32, width: u32, advance: i32) -> Glyph {
    Glyph {
        id: crate::font::Glyph::next_id(),
        left,
        top: 1,
        width,
        height: 1,
        advance,
        data: vec![0xff; width as usize],
        color: false,
    }
}

/// A colour (emoji) bitmap composites its own pixels and ignores the cell
/// foreground. Its data is RGBA where the buffer is BGRA, so the blit reverses
/// the three colour channels - the one place that ordering is written out.
#[test]
fn colour_glyph_composites_in_channel_order() {
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: 0,
        top: 1,
        width: 1,
        height: 1,
        advance: 1,
        data: vec![0x11, 0x22, 0x33, 0xff], // R, G, B, A
        color: true,
    };
    // `fg` is deliberately a different colour: a colour glyph must not use it.
    let buf = blit(std::slice::from_ref(&glyph), 1, 0, 1, 0, false, 0xee_ee_ee);
    assert_eq!(buf, [0x33, 0x22, 0x11, 0xff]);
}

/// The blink off-phase hides colour glyphs (foot's `render.c`): the cell
/// background is already painted, so the glyph is skipped entirely rather than
/// drawn dimmed.
#[test]
fn blink_off_phase_hides_colour_glyphs() {
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: 0,
        top: 1,
        width: 1,
        height: 1,
        advance: 1,
        data: vec![0x11, 0x22, 0x33, 0xff],
        color: true,
    };
    let buf = blit(std::slice::from_ref(&glyph), 1, 0, 1, 0, true, 0xff_ff_ff);
    assert_eq!(buf, [0, 0, 0, 0], "nothing drawn");
    // A mono glyph is unaffected by the same flag.
    let mono = Glyph {
        color: false,
        data: vec![0xff],
        ..glyph
    };
    let buf = blit(std::slice::from_ref(&mono), 1, 0, 1, 0, true, 0xff_ff_ff);
    assert_eq!(buf, [0xff, 0xff, 0xff, 0xff]);
}

/// A fully transparent glyph pixel leaves the destination alone - including its
/// alpha byte, which is set per painted pixel rather than per glyph.
#[test]
fn glyph_skips_fully_transparent_pixels() {
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: 0,
        top: 1,
        width: 2,
        height: 1,
        advance: 2,
        data: vec![0x00, 0xff],
        color: false,
    };
    let buf = blit(std::slice::from_ref(&glyph), 2, 0, 2, 0, false, 0xff_ff_ff);
    assert_eq!(&buf[0..4], [0, 0, 0, 0], "alpha-0 pixel untouched");
    assert_eq!(&buf[4..8], [0xff, 0xff, 0xff, 0xff]);
}

/// A glyph is clipped at the cell's left edge, so a negative bearing cannot draw
/// into the neighbour - which the right-only overflow pre-pass never repaints.
#[test]
fn glyph_clips_at_the_cell_left_edge() {
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: -1, // one pixel of the glyph sits left of the cell
        top: 1,
        width: 2,
        height: 1,
        advance: 2,
        data: vec![0xff, 0xff],
        color: false,
    };
    // Cell starts at x=1 in a 2px buffer, so the overhang would land on x=0.
    let buf = blit(std::slice::from_ref(&glyph), 2, 1, 1, 0, false, 0xff_ff_ff);
    assert_eq!(&buf[0..4], [0, 0, 0, 0], "left neighbour untouched");
    assert_eq!(&buf[4..8], [0xff, 0xff, 0xff, 0xff]);
}

/// foot measures a cluster's ink as `max(advance + x + width)` over its glyphs
/// (`render_cell`) - not the last glyph's edge, nor the summed advances: a
/// combining mark can sit well inside the widest sub, and each sub's `x` is read
/// against the pen the advances before it have reached. This is what sizes the
/// clip and decides `confined`.
///
/// The pen shift is absent by construction: `glyph_run_width` is handed glyphs
/// and nothing else, so `horizontal-letter-offset` cannot reach the measurement -
/// which is what keeps a fitting glyph fitting (see
/// `letter_offset_cannot_push_a_fitting_glyph_into_the_neighbour` for the
/// consequence on screen).
#[test]
fn glyph_run_width_is_the_cluster_maximum() {
    // A base advancing 2, then two zero-advance marks offset 2 past the pen. The
    // furthest reach is the MIDDLE sub, at 2 + 2 + 3. Taking the last sub's edge
    // would read 5, the summed widths 6, the widest single width 3, and ignoring
    // the base's advance 5 - so none of those can be mistaken for the answer.
    assert_eq!(
        glyph_run_width(&[ink(0, 2, 2), ink(2, 3, 0), ink(2, 1, 0)]),
        7
    );
    // A cell with no glyph measures zero, which is what stops `set_cell_clip`
    // widening for it.
    assert_eq!(glyph_run_width(&[]), 0);
}

/// A glyph that exactly fills its cell must stay inside it even when
/// `horizontal-letter-offset` shifts the pen. foot widens `render_width` only
/// when the glyph reaches past the cell box (`render_cell`), so the shifted
/// column is clipped at the cell edge instead of painting into the right
/// neighbour. Hypothesis widened on the neighbour alone, and since the overflow test
/// reads the unshifted pen the cell still counted as confined - so the bled
/// column was never scrubbed.
#[test]
fn letter_offset_cannot_push_a_fitting_glyph_into_the_neighbour() {
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: 0,
        top: 1,
        width: 2,
        height: 1,
        advance: 2,
        data: vec![0xff, 0xff],
        color: false,
    };
    // A 2px glyph in a 2px cell with the pen shifted one column right, in a
    // 4px buffer - so a bleed would land on x=2 where it can be seen.
    let buf = blit(std::slice::from_ref(&glyph), 4, 0, 2, 1, false, 0xff_ff_ff);
    assert_eq!(
        painted_columns(&buf, 4),
        [1],
        "the shifted column is clipped at the cell's edge"
    );
}

/// A base plus a combining mark, drawn as foot draws a run: a pen crosses the
/// glyphs, and each mark's offset is read against it.
///
/// A font *should* offset a mark back from the pen, which by then sits after the
/// base. One that offsets forward from zero instead would have its mark drawn
/// over the *next* cell, so foot pulls a non-negative offset back by a cell
/// (`render_cell`: `if (i > 0 && glyph->x >= 0 && cell_cols == 1)`). Hypothesis had no
/// equivalent - and Kiwari Mono's U+0301 is exactly such a mark (zero advance,
/// positive bearing, no GPOS), so `e` + U+0301 accented the neighbour.
#[test]
fn combining_mark_offset_forward_is_pulled_back_a_cell() {
    // A 1px base in a 4px cell advancing a full cell, then a 1px mark. The buffer
    // is two cells wide, so a mark that missed its cell can be seen landing in
    // the neighbour.
    let mark_at = |left: i32| -> Vec<i32> {
        let run = [ink(0, 1, 4), ink(left, 1, 0)];
        let buf = blit(&run, 8, 0, 4, 0, false, 0xff_ff_ff);
        painted_columns(&buf, 8)
    };
    // Offset back from the pen: drawn where it asks, one column left of the pen.
    assert_eq!(
        mark_at(-3),
        [0, 1],
        "a negative offset is taken as it comes"
    );
    // Offset forward from zero: pulled back a cell, so it accents the base
    // instead of the neighbour's column 4.
    assert_eq!(
        mark_at(1),
        [0, 1],
        "a non-negative offset is pulled back a cell"
    );
}

/// `horizontal-letter-offset` shifts the run's first glyph only (foot's
/// `letter_x_ofs = i == 0 ? term->font_x_ofs : 0` in `render_cell`): the knob
/// moves the cell's ink as a whole, and a mark is already placed against the pen
/// its base advanced. Hypothesis shifted every glyph, which kept the mark aligned with
/// the base where foot separates them.
#[test]
fn letter_offset_shifts_only_the_first_glyph_of_a_run() {
    // A 1px base advancing a 4px cell, and a mark asking for the pen's column.
    let run = [ink(0, 1, 4), ink(-4, 1, 0)];
    let buf = blit(&run, 8, 0, 4, 0, false, 0xff_ff_ff);
    assert_eq!(
        painted_columns(&buf, 8),
        [0],
        "unshifted, the mark sits on the base"
    );
    let buf = blit(&run, 8, 0, 4, 2, false, 0xff_ff_ff);
    assert_eq!(
        painted_columns(&buf, 8),
        [0, 2],
        "the offset moves the base and leaves the mark"
    );
}

/// A multi-column cell steps its pen one column per glyph, whatever the glyph
/// advanced by, and takes no combining pull-back - foot's `pen_x += cell_cols >
/// 1 ? term->cell_width : glyph->advance.x`, and the `cell_cols == 1` gate on the
/// pull-back, which the wider step has already made unnecessary.
///
/// Built on its own cell rather than through `blit`, which is single-column by
/// construction.
#[test]
fn wide_cell_steps_its_pen_one_column_per_glyph() {
    // A 1px base advancing wider than its own cell, then a mark asking for the
    // pen. The mark belongs on the cell's second column, not out at the base's
    // advance - and not pulled back onto the base either.
    let run = [ink(0, 1, 9), ink(0, 1, 0)];
    let (w, cell_w) = (12, 4);
    let mut buf = vec![0u8; (w * 4) as usize];
    let mut surf = whole_surface(
        &mut buf,
        w,
        1,
        CellMetrics {
            cell_width: cell_w,
            cell_height: 1,
            baseline: 1,
            ..CellMetrics::default()
        },
    );
    let cell = CellPaint {
        x: 0,
        cols: 2,
        fg: 0xff_ff_ff,
        hide_if_color: false,
        has_right_neighbor: true,
    };
    surf.set_cell_clip(cell, glyph_run_width(&run));
    surf.blit_glyphs(&run, cell);
    assert_eq!(
        painted_columns(&buf, w),
        [0, cell_w],
        "the mark sits one column along, where the pen stepped"
    );
}

/// A bold cell's underline comes from the BOLD face. foot's `render_cell` picks
/// `attrs_to_font(term, &cell->attrs)` - the face it also draws the glyph from -
/// and hands it to `draw_underline`, which reads `font->underline.*` off it. So a
/// family whose bold master carries different `post` metrics underlines bold text
/// at its own row and weight; Hypothesis drew every cell at the regular face's.
///
/// Liberation Mono is such a family (in my tests its bold underline sits a row
/// higher and is twice as thick). Self-skips where it is absent, or where the two
/// faces agree and the case cannot be told apart.
#[test]
fn bold_cell_underlines_with_the_bold_face() {
    let spec = crate::args::FontSpec {
        fonts: vec![crate::args::FontEntry {
            family: Some("Liberation Mono".to_string()),
            size_px: None,
            ..Default::default()
        }],
    };
    let Ok(font) = Font::load(&spec, 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    let (regular, bold) = (
        font.decorations(false, false),
        font.decorations(true, false),
    );
    if (regular.underline_offset, regular.underline_thickness)
        == (bold.underline_offset, bold.underline_thickness)
    {
        return;
    }
    // Two underlined SPACES, the second bold: a space is decorated like any other
    // cell (foot skips only wc 0, tab and spacers), and paints no glyph ink of its
    // own, so every lit row in a cell belongs to its underline.
    let mut term = Terminal::new(1, 2);
    term.feed(b"\x1b[?25l\x1b[4m \x1b[1m ");
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (2 * cw, ch);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, true);

    // The lit rows of one cell, as (top, count).
    let band = |cell: i32| -> (i32, i32) {
        let lit: Vec<i32> = (0..h)
            .filter(|&y| {
                (0..cw).any(|x| {
                    let off = ((y * w + cell * cw + x) * 4) as usize;
                    buf[off..off + 3] != background_px()
                })
            })
            .collect();
        (lit.first().copied().unwrap_or(-1), lit.len() as i32)
    };
    // foot's `draw_underline` bottom clamp, with each face's own thickness.
    let want = |d: Decorations| {
        (
            d.underline_offset.min(ch - d.underline_thickness),
            d.underline_thickness,
        )
    };
    assert_eq!(band(0), want(regular), "regular cell");
    assert_eq!(
        band(1),
        want(bold),
        "bold cell drawn at the regular face's line"
    );
}

/// A mono glyph is tinted by the cell's foreground, and the channels must reach
/// the buffer in the order it lays them out. Driven with a synthetic one-pixel
/// glyph, so it needs no font and no reference image - the render tests that do
/// use a font all paint white or grey, where a red/blue swap is invisible.
#[test]
fn mono_glyph_is_tinted_in_channel_order() {
    // 1x1 fully-covered mono glyph sitting on the baseline at the cell origin.
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: 0,
        top: 1,
        width: 1,
        height: 1,
        advance: 1,
        data: vec![0xff],
        color: false,
    };
    let buf = blit(std::slice::from_ref(&glyph), 1, 0, 1, 0, false, 0x11_22_33);
    // Buffers are little-endian ARGB: blue, green, red, alpha. Full coverage, so
    // the blend lands on the foreground exactly.
    assert_eq!(buf, [0x33, 0x22, 0x11, 0xff]);
}

/// With no cell being painted the clip is the whole buffer, so `Surface::fill`
/// is bounded by it - and a rect the clip leaves nothing of is dropped. Both
/// halves matter: `Surface::clipped`'s `None` exists because taking a width from
/// an inverted range wraps it to a huge slice length and panics mid-frame, and
/// nothing in the render path had ever handed it an off-buffer rect. Expected
/// pixels are written out rather than derived, so this does not restate the
/// clamping it checks.
#[test]
fn fill_clips_to_the_buffer() {
    const W: i32 = 8;
    const H: i32 = 4;
    // `fill` is the one primitive that reads no cell metrics, but a `Surface`
    // still wants a cell box its invariants accept: one cell, the whole buffer.
    let metrics = CellMetrics {
        cell_width: W,
        cell_height: H,
        ..CellMetrics::default()
    };
    let painted = |x: i32, y: i32, w: i32, h: i32| -> Vec<(i32, i32)> {
        let mut buf = vec![0u8; (W * H * 4) as usize];
        let mut surf = whole_surface(&mut buf, W, H, metrics);
        surf.fill(x, y, w, h, 0xff_ff_ff);
        let mut on = Vec::new();
        for py in 0..H {
            for px in 0..W {
                if buf[((py * W + px) * 4) as usize] != 0 {
                    on.push((px, py));
                }
            }
        }
        on
    };

    // Wholly inside: painted as given.
    assert_eq!(painted(2, 1, 2, 2), [(2, 1), (3, 1), (2, 2), (3, 2)]);
    // Off the left edge: the part at x >= 0 survives.
    assert_eq!(painted(-2, 0, 4, 1), [(0, 0), (1, 0)]);
    // Off the right edge: the part at x < W survives.
    assert_eq!(painted(6, 3, 4, 1), [(6, 3), (7, 3)]);
    // Off the top: the part at y >= 0 survives.
    assert_eq!(painted(0, -1, 1, 3), [(0, 0), (0, 1)]);
    // Off the bottom.
    assert_eq!(painted(7, 3, 1, 9), [(7, 3)]);

    // Wholly outside on each side, and degenerate extents: nothing, no panic.
    // The inverted pairs are also the negative-thickness divergence: a negative
    // configured thickness paints nothing here where foot wraps it through
    // pixman's `uint16_t` (port.rst: negative-thickness-uint16-wrap).
    for (x, y, w, h) in [
        (20, 0, 4, 1),
        (-20, 0, 4, 1),
        (0, 20, 1, 4),
        (0, -20, 1, 4),
        (1, 1, 0, 2),
        (1, 1, 2, 0),
        (4, 1, -2, 1),
        (4, 1, 2, -1),
    ] {
        assert!(painted(x, y, w, h).is_empty(), "({x},{y},{w},{h}) painted");
    }
}

/// foot's `render_cell` sets a clip region over the cell before the background
/// fill and drops it only after the cursor, so the glyph, the underline, the
/// strikeout AND the cursor are all bounded by the cell. Hypothesis applied that
/// bound inside the glyph blit alone and left `fill` clipped to the buffer, so
/// a primitive whose geometry overhangs the cell painted into the neighbouring
/// row or column. The beam cursor is the reachable case: its bar spans the font
/// glyph box, which a positive `vertical-letter-offset` pushes below the cell,
/// and the row it bleeds into is clean and outside the frame's damage - the
/// stripe then survives until something else dirties that row.
///
/// Every primitive bounds itself through [`Surface::clipped`], so pinning `fill`
/// here pins all of them; the fill below overhangs in both axes the way the beam
/// cursor does.
#[test]
fn cell_clip_confines_every_draw_to_the_cell() {
    const W: i32 = 4;
    const H: i32 = 4;
    // A 2x2 cell in a buffer four cells large, so ink escaping in any direction
    // lands somewhere testable.
    let metrics = CellMetrics {
        cell_width: 2,
        cell_height: 2,
        ..CellMetrics::default()
    };
    // The cell at (0, 0); only its right neighbour varies.
    let cell = |has_right_neighbor: bool| CellPaint {
        x: 0,
        cols: 1,
        fg: 0,
        hide_if_color: false,
        has_right_neighbor,
    };
    // Fill the whole buffer through that cell's clip, and report which pixels
    // took ink.
    let painted = |has_right_neighbor: bool, glyph_width: i32| -> Vec<(i32, i32)> {
        let mut buf = vec![0u8; (W * H * 4) as usize];
        let mut surf = whole_surface(&mut buf, W, H, metrics);
        surf.set_cell_clip(cell(has_right_neighbor), glyph_width);
        surf.fill(0, 0, W, H, 0xff_ff_ff);
        let mut on = Vec::new();
        for py in 0..H {
            for px in 0..W {
                if buf[((py * W + px) * 4) as usize] != 0 {
                    on.push((px, py));
                }
            }
        }
        on
    };
    let cell_box = [(0, 0), (1, 0), (0, 1), (1, 1)];
    let two_cells = [
        (0, 0),
        (1, 0),
        (2, 0),
        (3, 0),
        (0, 1),
        (1, 1),
        (2, 1),
        (3, 1),
    ];
    // An overflowing glyph with nowhere to bleed: still the cell box.
    assert_eq!(
        painted(false, 4),
        cell_box,
        "the cell box, and nothing of the row below or the column beside"
    );
    // foot widens on BOTH conditions, so a neighbour alone is not enough.
    assert_eq!(
        painted(true, 2),
        cell_box,
        "a glyph that fits its cell keeps the cell-box clip, neighbour or not"
    );
    assert_eq!(
        painted(true, 4),
        two_cells,
        "an overflowing glyph with a neighbour widens the clip by one cell \
         (foot's `render_width`), never by a row"
    );
    // ... and never past the ink itself: a 3px glyph reaches one column in.
    assert_eq!(
        painted(true, 3),
        [(0, 0), (1, 0), (2, 0), (0, 1), (1, 1), (2, 1)],
        "the widening stops at the glyph's own width"
    );

    // Between cells the buffer is the only bound again.
    let mut buf = vec![0u8; (W * H * 4) as usize];
    let mut surf = whole_surface(&mut buf, W, H, metrics);
    surf.set_cell_clip(cell(false), 0);
    surf.clear_clip();
    surf.fill(0, 0, W, H, 0xff_ff_ff);
    assert!(
        buf.chunks(4).all(|px| px[0] != 0),
        "`clear_clip` restores the buffer bound"
    );
}

/// foot's dashed underline (`draw_styled_underline`) is two dashes, each a CEILING
/// third of the run width, the second at `2*dash`. For a width not divisible by 3
/// the dash is 1px wider than a floor third and the second dash sits 2px further
/// right (the dashed-underline-ceil fix). Width 8 -> ceil(8/3) = 3 (floor was 2).
#[test]
fn dashed_underline_uses_ceil_dash_width() {
    let (w, h, t) = (8i32, 2i32, 1i32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut surf = whole_surface(
        &mut buf,
        w,
        h,
        CellMetrics {
            cell_width: w,
            cell_height: h,
            ..CellMetrics::default()
        },
    );
    // One cell exactly `w` wide, so the run width is `w` too.
    surf.draw_underline(
        UnderlineStyle::Dashed,
        CellPaint {
            x: 0,
            cols: 1,
            fg: 0,
            hide_if_color: false,
            has_right_neighbor: true,
        },
        underline_decor(0, t),
        0xff_ff_ff,
    );
    let on = |x: i32| buf[(x * 4) as usize] != 0;
    // dash = ceil(8/3) = 3: first dash cols 0..=2, gap 3..=5, second dash cols 6,7.
    assert!(
        on(0) && on(1) && on(2),
        "first dash is a ceil third (3px), not 2"
    );
    assert!(!on(3) && !on(4) && !on(5), "gap between the two dashes");
    assert!(on(6) && on(7), "second dash starts at 2*dash = 6");
}

/// foot's dotted underline is a fixed per-cell pattern of `per_cell` square
/// `t`-sized dots evenly spread across the cell (render.c
/// `draw_styled_underline`, `UNDERLINE_DOTTED`), drawn once per cell. Hypothesis used
/// a free-running `t`-on/`t`-off scan that could leave a truncated dot at the
/// cell's right edge.
///
/// Swept over cell width, thickness and column span, and compared pixel for
/// pixel against foot's algorithm transcribed below - so the expectation comes
/// from foot's C, not from a second copy of the code under test. The buffer is
/// wider than the cell and left unclipped, so a dot placed past the cell shows
/// up instead of being trimmed away (confinement is
/// `cell_clip_confines_every_draw_to_the_cell`'s job). What has no other
/// coverage: that the dots are square, so the fill's height is `t` and not 1;
/// that the dotted arm is the one style ignoring `cols`, painting a single
/// cell's pattern under a double-width cell where foot's `ceil_w` drives the
/// others; and the cells too narrow for a dot and its gap, which fall to the
/// `per_cell` floor that Hypothesis needs for a divisor foot does not have (it
/// computes the leftover spread where foot walks a scratch array).
#[test]
fn dotted_underline_pattern_matches_foot_across_the_domain() {
    // foot's `draw_styled_underline` UNDERLINE_DOTTED arm, transcribed: the dot
    // rects it fills for one cell. Note it reads `cell_width`, never `ceil_w`.
    let foot_dots = |cw: i32, t: i32| -> Vec<(i32, i32)> {
        let mut per_cell = (cw / t) / 2;
        if per_cell == 0 {
            per_cell = 1;
        }
        let mut spacing = vec![t; per_cell as usize];
        let mut remaining = cw - (per_cell * 2) * t;
        let mut i = 0usize;
        while remaining > 0 {
            spacing[i] += 1;
            i = (i + 1) % per_cell as usize;
            remaining -= 1;
        }
        let mut dots = Vec::new();
        let mut dot_x = 0;
        for &gap in &spacing {
            dots.push((dot_x, t));
            dot_x += t + gap;
        }
        dots
    };

    for t in 1..=4 {
        for cw in 1..=24 {
            for cols in [1, 2] {
                // Room past the run for any stray dot to land in, and a spare
                // row under the band for any stray row. `u_y(t)` clamps to
                // `min(0, cell_height - t)`, so the dots start at row 0.
                let (w, h) = (cw * cols + 4 * t + 4, t + 2);
                let mut buf = vec![0u8; (w * h * 4) as usize];
                let mut surf = whole_surface(
                    &mut buf,
                    w,
                    h,
                    CellMetrics {
                        cell_width: cw,
                        cell_height: h,
                        ..CellMetrics::default()
                    },
                );
                surf.draw_underline(
                    UnderlineStyle::Dotted,
                    CellPaint {
                        x: 0,
                        cols,
                        fg: 0,
                        hide_if_color: false,
                        has_right_neighbor: false,
                    },
                    underline_decor(0, t),
                    0xff_ff_ff,
                );

                let mut wanted = vec![false; w as usize];
                for (dot_x, dot_w) in foot_dots(cw, t) {
                    for x in dot_x..dot_x + dot_w {
                        wanted[x as usize] = true;
                    }
                }
                for y in 0..h {
                    for x in 0..w {
                        let on = buf[((y * w + x) * 4) as usize] != 0;
                        let want = y < t && wanted[x as usize];
                        assert_eq!(
                            on, want,
                            "pixel ({x}, {y}) at cell_width={cw}, t={t}, cols={cols}"
                        );
                    }
                }
            }
        }
    }
}

/// foot's curly underline peaks *toward the text* at the middle of the run and
/// sits at the bottom of its band at the run's edges: its enabled trapezoid pair
/// (`draw_styled_underline`, `UNDERLINE_CURLY`, the branch commented "characters
/// sit on top of the curlies") runs `bot` -> `top` -> `bot`. Hypothesis draws the
/// same wave, and had it half a period out of step - peaking at the cell edges
/// instead. Pins the phase, which the reference-image tests cannot see (they
/// only check that curly ink of the right colour appears).
#[test]
fn curly_underline_peaks_at_the_run_middle() {
    let run = 8;
    // Band top at row 0, so the wave spans rows 0..=2 (`3 * thickness`).
    let cols = curl_columns(run, 0, 1);
    let first = |x: i32| cols[x as usize].first().copied();
    assert_eq!(first(0), Some(2), "the wave starts at the band's bottom");
    assert_eq!(
        first(run / 2),
        Some(0),
        "and peaks toward the text at mid-run"
    );
}

/// foot's curl is a pair of trapezoids, each clipped by pixman to its own
/// `top`/`bot` (`draw_styled_underline`, `UNDERLINE_CURLY`), so no part of it
/// can leave the `3 * thickness` band - and between them they carry the wave
/// from one band edge to the other at every run width, the 1px run included,
/// where the rise is foot's degenerate zero-width trapezoid and the fall draws
/// the column on its own.
///
/// Checks the wave's shape, not only that it is bounded: a flat line at either
/// edge of the band would satisfy the bound. Sweeps the width to take in the
/// 1px run, the odd ones whose two halves are unequal, and the narrow ones a
/// thick stroke fills solid.
#[test]
fn curly_underline_stays_inside_its_band() {
    // Room above the band, so ink escaping upward lands in the buffer rather
    // than being clipped away by `fill`; `curl_columns` leaves a stroke of room
    // below it.
    const OFFSET: i32 = 2;
    for t in [1, 4] {
        let band = OFFSET..OFFSET + t * 3;
        for w in 1..=12 {
            let cols = curl_columns(w, OFFSET, t);
            // The highest and lowest row the run reaches, over every column.
            let (mut crest, mut trough) = (i32::MAX, i32::MIN);
            // The run's own columns; the lean past its end has a test of its own.
            for (x, rows) in cols.iter().take(w as usize).enumerate() {
                let ctx = format!("w={w} t={t} column {x}");
                assert!(!rows.is_empty(), "{ctx}: paints nothing");
                let (first, last) = (rows[0], rows[rows.len() - 1]);
                assert_eq!(
                    *rows,
                    (first..=last).collect::<Vec<_>>(),
                    "{ctx}: one contiguous stroke"
                );
                assert!(
                    band.contains(&first) && band.contains(&last),
                    "{ctx}: rows {first}..={last} leave the band {band:?}"
                );
                crest = crest.min(first);
                trough = trough.max(last);
            }
            assert_eq!(
                crest, band.start,
                "w={w} t={t}: the wave rises to the band's top"
            );
            assert_eq!(
                trough,
                band.end - 1,
                "w={w} t={t}: the wave falls to the band's bottom"
            );
        }
    }
}

/// foot's curl is a stroke `thickness` wide measured across the diagonal, not
/// straight down a column: `draw_styled_underline`'s `UNDERLINE_CURLY` arm
/// offsets each trapezoid's two edges by `+/- th` vertically, and derives `th`
/// from the run's width and the band's height so that what the stroke measures
/// perpendicular to itself is `thickness`. So a column paints more than
/// `thickness` rows once the wave is steep, where Hypothesis painted exactly
/// `thickness` at every width.
///
/// Two runs a factor of four apart in width at one thickness: the narrow one's
/// wave is steep enough that its stroke has to be twice as tall.
#[test]
fn curly_underline_stroke_thickens_with_the_slope() {
    // The tallest column of a curl `t` thick over a `run`-wide cell, its band a
    // stroke below the buffer's top edge and the lean past its end not counted.
    let tallest = |run: i32, t: i32| {
        curl_columns(run, t, t)
            .iter()
            .take(run as usize)
            .map(|rows| rows.len() as i32)
            .max()
            .unwrap()
    };
    let t = 2;
    assert_eq!(tallest(40, t), t, "a shallow wave keeps to the thickness");
    assert_eq!(tallest(10, t), t * 2, "four times the slope doubles it");
}

/// foot bounds each trapezoid by the band and not by the run, so at the end
/// where a trapezoid meets `bot` it leans past it: its second one runs `half_x`
/// -> `full_x`, and at the band's bottom scanline that edge is already past
/// `full_x` (`draw_styled_underline`, `UNDERLINE_CURLY`). What trims the lean is
/// the cell clip, which foot sets around the same draw - so Hypothesis draws the
/// column and leaves it to `fill`, rather than stopping at the run's last one.
#[test]
fn curly_underline_leans_past_the_run_end() {
    // An odd run, so the lean also pins which span the fall is measured over:
    // taken over the rise's span instead, it would reach `bot` a column early
    // and never leave the run.
    let run = 9;
    // Band top at row 0, so the wave spans rows 0..=2 (`3 * thickness`).
    let cols = curl_columns(run, 0, 1);
    assert_eq!(
        cols[run as usize],
        vec![2],
        "the fall leans past the run at the band's bottom"
    );
}

/// foot clamps its unclamped `underline_offset` at each draw site, with that
/// site's own thickness: `cell_height - thickness` for a single line
/// (`draw_underline`), `cell_height - thickness * 3` for the double and curly
/// styles, which need room for the whole band (`draw_styled_underline`). Hypothesis
/// used to pre-clamp once on `Font` with the underline thickness, which silently
/// gave the underline *cursor* the wrong base.
#[test]
fn underline_is_clamped_into_the_cell() {
    let (w, h, t) = (8i32, 8i32, 1i32);
    // An offset far below the cell, so only the clamp decides where ink lands.
    let metrics = CellMetrics {
        cell_width: w,
        cell_height: h,
        ..CellMetrics::default()
    };
    let rows_painted = |style: UnderlineStyle| -> Vec<i32> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut surf = whole_surface(&mut buf, w, h, metrics);
        surf.draw_underline(
            style,
            CellPaint {
                x: 0,
                cols: 1,
                fg: 0,
                hide_if_color: false,
                has_right_neighbor: true,
            },
            underline_decor(100, t),
            0xff_ff_ff,
        );
        (0..h)
            .filter(|&y| buf[((y * w) * 4) as usize] != 0)
            .collect()
    };
    assert_eq!(
        rows_painted(UnderlineStyle::Single),
        [h - t],
        "a single line is clamped to `cell_height - thickness`"
    );
    assert_eq!(
        rows_painted(UnderlineStyle::Double),
        [h - t * 3, h - t],
        "a double line is clamped to `cell_height - thickness * 3`, so both fit"
    );
    // The curl's first column is the rise's `bot` end, so it lands on the band's
    // last row - the cell's own last row, once the whole band has been fitted.
    assert_eq!(
        rows_painted(UnderlineStyle::Curly),
        [h - 1],
        "a curl is clamped to `cell_height - thickness * 3` as well"
    );
}

/// foot leaves the render width at the cell box for a cell with no right
/// neighbour (`render_cell`: the widening is gated on `cols_left > cell_cols`),
/// so a glyph in the last column is clipped at the grid's right edge rather than
/// bleeding into the margin. Hypothesis widened the clip unconditionally.
#[test]
fn last_column_glyph_is_clipped_at_the_grid_edge() {
    // A 2px glyph in a 1px cell: it wants to bleed one pixel to the right.
    let glyph = Glyph {
        id: crate::font::Glyph::next_id(),
        left: 0,
        top: 1,
        width: 2,
        height: 1,
        advance: 2,
        data: vec![0xff, 0xff],
        color: false,
    };
    let painted = |has_right_neighbor: bool| -> Vec<bool> {
        let mut buf = vec![0u8; (4 * 4) as usize];
        let mut surf = whole_surface(
            &mut buf,
            4,
            1,
            CellMetrics {
                cell_width: 1,
                cell_height: 1,
                baseline: 1,
                ..CellMetrics::default()
            },
        );
        let cell = CellPaint {
            x: 0,
            cols: 1,
            fg: 0xff_ff_ff,
            hide_if_color: false,
            has_right_neighbor,
        };
        // `has_right_neighbor` reaches the glyph through the clip, so the cell
        // has to be set up the way `render_full` sets it up.
        surf.set_cell_clip(cell, glyph_run_width(std::slice::from_ref(&glyph)));
        surf.blit_glyphs(std::slice::from_ref(&glyph), cell);
        (0..4).map(|x| buf[(x * 4) as usize] != 0).collect()
    };
    assert_eq!(
        painted(true),
        [true, true, false, false],
        "with a neighbour the glyph bleeds exactly one cell"
    );
    assert_eq!(
        painted(false),
        [true, false, false, false],
        "without one it is clipped at the cell edge"
    );
}

#[test]
fn osc8_link_underline_follows_config() {
    let Ok(mut font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !url_underline_stands_out_from_the_cell() {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);

    // Open a hyperlink, print a space (no glyph) under it, close the link, print
    // another space. foot draws the OSC-8 link underline in the url colour - so
    // that colour in cell 0 means the link is underlined; cell 1 (after the
    // link) never is.
    let feed = b"\x1b]8;;http://x\x1b\\ \x1b]8;;\x1b\\ ";
    let render = |term: &mut Terminal, font: &mut Font| -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        render_full(term, font, &mut buf, w, h, false, true);
        buf
    };
    let has_url_color = |buf: &[u8], col: i32| {
        for y in 0..ch {
            for x in (col * cw)..(col * cw + cw) {
                let off = ((y * w + x) * 4) as usize;
                if buf[off..off + 3] == url_underline_px() {
                    return true;
                }
            }
        }
        false
    };

    // Default (foot's `url-mode`, and Hypothesis has no URL mode): the link is NOT
    // underlined, but it stays clickable (the URI is still stored). Spelled out,
    // as the always case below is - a build that configures the flag on would
    // otherwise seed this terminal with it.
    let mut term = Terminal::new(2, 4);
    term.osc8_underline = false;
    term.feed(feed);
    let buf = render(&mut term, &mut font);
    assert!(
        !has_url_color(&buf, 0),
        "default config must not underline links"
    );
    assert!(
        term.osc8_uri_at(0, 0).is_some(),
        "the link must stay clickable even when not underlined"
    );

    // `url.osc8-underline=always`: the linked cell is underlined in the url
    // colour, the next is not.
    let mut term = Terminal::new(2, 4);
    term.osc8_underline = true;
    term.feed(feed);
    let buf = render(&mut term, &mut font);
    assert!(
        has_url_color(&buf, 0),
        "always: the linked cell is underlined in the url colour"
    );
    assert!(
        !has_url_color(&buf, 1),
        "the cell after the link should not be underlined"
    );
}

/// foot's `draw_strikeout` paints in the colour `render_cell` hands it - the
/// cell foreground, the same `fg` the glyph is drawn in. Only the negative case
/// was covered (an empty `wc == 0` cell decorates nothing), so the colour had no
/// test: painting the strikeout in an arbitrary one passed the suite.
#[test]
fn strikeout_is_drawn_in_the_cell_foreground() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !strikeout_fits_the_cell(&font) {
        return;
    }
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);
    let mut term = Terminal::new(2, 4);
    // A struck-through space in palette red: no glyph ink, so the only thing in
    // the cell is the strikeout, and the colour is unambiguous.
    term.feed(b"\x1b[9;31m \x1b[m");
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, true);

    let fg = Palette::default().table[1];
    let want = px_bytes(fg);
    let px = |x: i32, y: i32| -> [u8; 3] {
        let off = ((y * w + x) * 4) as usize;
        [buf[off], buf[off + 1], buf[off + 2]]
    };

    let d = font.decorations(false, false);
    let (sy, t) = (d.strikethrough_y, d.strikethrough_thickness);
    for y in sy..sy + t {
        for x in 0..cw {
            assert_eq!(px(x, y), want, "strikeout pixel ({x}, {y}) is the fg");
        }
    }
    // Exactly `thickness` rows: the ones bracketing the band are background.
    for y in [sy - 1, sy + t] {
        if (0..ch).contains(&y) {
            assert_ne!(px(0, y), want, "row {y} is outside the strikeout band");
        }
    }
    // The strikeout stops at the cell, and the next cell is undecorated.
    assert_ne!(px(cw, sy), want, "the strikeout must not cross into cell 1");
}

/// The strikeout's rect is foot's `{x, y + baseline - position, cols *
/// cell_width, thickness}` (`draw_strikeout`). The default face's strikeout is a
/// single pixel and a test cell is one column, which hides both the thickness and
/// the `cols` multiplication - a `1`-tall fill of `cell_width` looks identical -
/// so drive the primitive with synthetic metrics, as the dotted and dashed tests
/// do.
#[test]
fn strikeout_fills_the_run_at_its_thickness() {
    let (t, cols, cell_w) = (3i32, 2i32, 5i32);
    let (w, h) = (cols * cell_w + 3, 9);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut surf = whole_surface(
        &mut buf,
        w,
        h,
        CellMetrics {
            cell_width: cell_w,
            cell_height: h,
            ..CellMetrics::default()
        },
    );
    surf.draw_strikeout(
        CellPaint {
            x: 0,
            cols,
            fg: 0,
            hide_if_color: false,
            has_right_neighbor: false,
        },
        Decorations {
            strikethrough_y: 2,
            strikethrough_thickness: t,
            ..Default::default()
        },
        0xff_ff_ff,
    );
    for y in 0..h {
        for x in 0..w {
            let on = buf[((y * w + x) * 4) as usize] != 0;
            let want = (2..2 + t).contains(&y) && x < cols * cell_w;
            assert_eq!(on, want, "pixel ({x}, {y})");
        }
    }
}

/// foot draws the OSC-8 link underline as a SEPARATE dotted pass in the url
/// colour, stacking on any SGR underline - not folded into the SGR-underline
/// branch (where an SGR underline would replace it).
#[test]
fn osc8_link_underline_is_dotted_and_stacks_on_sgr() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    if !text_stands_out_from_the_cell() {
        return;
    }
    if !url_underline_stands_out_from_the_cell() || !url_underline_is_gapped() {
        return;
    }
    let mut term = Terminal::new(2, 4);
    term.osc8_underline = true;
    // col 0: url-tagged space (no SGR underline); col 1: url + SGR single underline.
    term.feed(b"\x1b]8;;http://x\x1b\\ \x1b[4m \x1b]8;;\x1b\\");
    let (cw, ch) = (font.metrics.cell_width, font.metrics.cell_height);
    let (w, h) = (4 * cw, 2 * ch);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, false, true);

    // Where a single underline lands: foot's `draw_underline` bottom clamp.
    let d = font.decorations(false, false);
    let uy = d
        .underline_offset
        .min(font.metrics.cell_height - d.underline_thickness);
    let scan = |cell: i32| -> (i32, i32) {
        let (mut url_n, mut ink_n) = (0, 0);
        for xx in 0..cw {
            let off = ((uy * w + cell * cw + xx) * 4) as usize;
            let px = &buf[off..off + 3];
            if px != background_px() {
                ink_n += 1;
            }
            if px == url_underline_px() {
                url_n += 1;
            }
        }
        (url_n, ink_n)
    };

    // col 0 (url only): a dotted underline in the url colour, with background gaps.
    let (url0, ink0) = scan(0);
    assert!(url0 > 0, "the url underline is drawn in the url colour");
    assert!(
        ink0 < cw,
        "the url underline is dotted (has gaps), not solid"
    );

    // col 1 (url + SGR underline): the SGR underline fills the row solid and the
    // dotted url underline stacks on top - so the row is fully inked AND yellow.
    let (url1, ink1) = scan(1);
    assert!(
        url1 > 0,
        "the url underline still draws over an SGR underline"
    );
    assert!(
        ink1 > ink0,
        "the SGR underline fills more of the row than the dots alone"
    );
}

/// The render threads paint what the calling thread paints.
///
/// Rows are independent - each writes only its own cells' bookkeeping and its
/// own band of the frame - which is the property that lets foot spread them over
/// workers, and this is the check of it: one grid, painted both ways, compared
/// pixel for pixel, damage box for damage box, and cell bit for cell bit.
///
/// The content reaches the paths that touch state the workers share: the same
/// glyphs repeated down the rows (so the threads race for one cache entry), a
/// combining cluster and a wide char (the other cache, and the one whose column
/// span comes off the entry), a colour pair, a blinking cell, an underline, a
/// selection and the cursor.
#[test]
fn threaded_render_matches_one_thread() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (24, 12);
    let (w, h) = grid_px(&font, cols, rows);
    let paint = |threads: usize| -> (Vec<u8>, Vec<BoxI>, bool, Terminal) {
        let mut term = Terminal::new(rows, cols);
        for row in 1..=rows {
            // One `\x1b[<row>;1H` per row, so every row is written and dirty.
            term.feed(format!("\x1b[{row};1H").as_bytes());
            match row {
                3 => term.feed(b"\x1b[5mblinking\x1b[m"),
                4 => term.feed(b"\x1b[4munderlined\x1b[m"),
                5 => term.feed(b"\x1b[31;46mcoloured\x1b[m"),
                6 => term.feed("\u{6f22}\u{5b57} wide".as_bytes()),
                7 => term.feed("x\u{0332}y\u{0301} marks".as_bytes()),
                _ => term.feed(b"the quick brown fox"),
            }
        }
        // A selection over part of two rows, and the cursor left inside it.
        term.selection_start(8, 2, crate::terminal::SelectionKind::Char, false);
        term.selection_update(9, 15);
        term.selection_dirty_cells();
        term.feed(b"\x1b[9;6H");
        term.mark_all_dirty();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut scratch = RenderScratch::default();
        let mut painted = PaintedCells::default();
        painted.fit(term.rows, term.cols);
        let blink = render(
            &mut term,
            &font,
            &mut buf,
            w,
            h,
            0,
            0,
            true,
            true,
            true,
            &mut scratch,
            &mut painted,
            &mut Workers::new(threads),
        );
        // The workers hand their damage back a worker at a time, so the boxes
        // arrive in a different order than one thread emits them; the region pass
        // every frame's damage goes through sorts, so compare the same way.
        let mut damage = scratch.damage.clone();
        damage.sort_unstable_by_key(|b| (b.y1, b.x1, b.y2, b.x2));
        (buf, damage, blink, term)
    };

    // The threaded frame first, on a font whose caches are still empty, so the
    // painters reach `Font::glyph`'s miss path at once rather than all hitting
    // what the reference frame put there - the concurrent case is the one with a
    // lock order to get wrong. More threads than rows would leave some idle;
    // four is enough for several rows each, and for two threads to want the same
    // glyph at once.
    let (buf_n, damage_n, blink_n, term_n) = paint(4);
    let (buf_1, damage_1, blink_1, term_1) = paint(0);

    assert_eq!(buf_1, buf_n, "the threaded frame differs pixel for pixel");
    assert_eq!(damage_1, damage_n, "the threaded frame damages other boxes");
    assert!(blink_1, "the blinking cell must be reported (test setup)");
    assert_eq!(
        blink_1, blink_n,
        "the threaded frame loses the blink report"
    );
    for row in 0..rows {
        let (one, many) = (term_1.grid.row(row), term_n.grid.row(row));
        assert!(!one.dirty && !many.dirty, "every row was painted");
        for col in 0..cols as usize {
            let (a, b) = (one.cells[col].attrs, many.cells[col].attrs);
            assert_eq!(
                (a.clean(), a.confined()),
                (b.clean(), b.confined()),
                "cell ({row}, {col}) came out with other bookkeeping"
            );
        }
    }
}

/// The same, on frames with fewer dirty rows than the pool has threads.
///
/// That is the shape typing produces, and the one the dispatch treats specially:
/// a frame wakes a worker only for each row beyond the first and paints the rest
/// on the calling thread, so a one-row frame wakes none at all. The rows below
/// take both branches (one dirty row, then two) over a retained buffer, so a row
/// painted by the wrong thread - or by nobody - shows up in the pixels.
#[test]
fn threaded_render_matches_one_thread_on_a_small_frame() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (24, 8);
    let (w, h) = grid_px(&font, cols, rows);
    let paint = |threads: usize| -> (Vec<u8>, Vec<BoxI>) {
        // The cursor hidden, so a frame's dirty rows are only the ones written.
        let mut term = Terminal::new(rows, cols);
        term.feed(b"\x1b[?25l");
        for row in 1..=rows {
            term.feed(format!("\x1b[{row};1H").as_bytes());
            term.feed(b"the quick brown fox");
        }
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut scratch = RenderScratch::default();
        let mut painted = PaintedCells::default();
        let mut workers = Workers::new(threads);
        let mut frame = |term: &mut Terminal,
                         scratch: &mut RenderScratch,
                         painted: &mut PaintedCells,
                         workers: &mut Workers| {
            painted.fit(term.rows, term.cols);
            render(
                term, &font, &mut buf, w, h, 0, 0, true, true, true, scratch, painted, workers,
            );
            term.clear_render_dirty();
        };
        // The whole grid, then one row (no worker woken), then two (one woken).
        term.mark_all_dirty();
        frame(&mut term, &mut scratch, &mut painted, &mut workers);
        // A window or font change would ask the threads to drop what they hold
        // (`Workers::reclaim`), which wakes every one of them for the next frame
        // however few rows it paints - the branch the one-row frame below then
        // takes. What they paint must not change with it.
        workers.reclaim();
        term.feed(b"\x1b[4;1Hone row changed");
        frame(&mut term, &mut scratch, &mut painted, &mut workers);
        term.feed(b"\x1b[2;1Hand\x1b[7;1Htwo more");
        frame(&mut term, &mut scratch, &mut painted, &mut workers);
        let mut damage = scratch.damage.clone();
        damage.sort_unstable_by_key(|b| (b.y1, b.x1, b.y2, b.x2));
        (buf, damage)
    };

    let (buf_1, damage_1) = paint(0);
    // More threads than the frames have rows, which is the case in hand.
    let (buf_n, damage_n) = paint(8);
    assert_eq!(buf_1, buf_n, "the threaded frame differs pixel for pixel");
    assert_eq!(damage_1, damage_n, "the threaded frame damages other boxes");
}

/// A frame too small to want a worker still delivers a reclaim to one.
///
/// `Workers::reclaim` wakes the whole pool whatever the row count, so that a
/// thread a small grid would not wake again drops what it holds. An ordinary
/// small frame takes back the join slots no worker claimed rather than wait out
/// their wake-ups (`Frame::join`), and this is the frame that must not: the
/// request would go undelivered, and an undelivered request is exactly what
/// makes the next frame wake the pool - so every frame after it would wake every
/// thread, for good.
///
/// One worker and a frame with nothing dirty at all: the pool is woken for the
/// request alone, so the calling thread reaches the wait with nothing to paint
/// in between - which is the frame a slot taken back would leave the worker
/// asleep through.
#[test]
fn a_small_frame_still_delivers_a_reclaim() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 16.0) else {
        return;
    };
    let (cols, rows) = (24, 8);
    let (w, h) = grid_px(&font, cols, rows);
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[?25l");
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut workers = Workers::new(1);
    assert_eq!(workers.count(), 1, "the pool did not start its thread");
    let mut frame = |term: &mut Terminal,
                     scratch: &mut RenderScratch,
                     painted: &mut PaintedCells,
                     workers: &mut Workers| {
        painted.fit(term.rows, term.cols);
        render(
            term, &font, &mut buf, w, h, 0, 0, true, true, true, scratch, painted, workers,
        );
        term.clear_render_dirty();
    };
    term.mark_all_dirty();
    frame(&mut term, &mut scratch, &mut painted, &mut workers);
    assert!(
        !workers.reclaim_pending(),
        "a reclaim was outstanding already"
    );

    workers.reclaim();
    assert!(
        workers.reclaim_pending(),
        "the request did not reach the queue"
    );
    frame(&mut term, &mut scratch, &mut painted, &mut workers);
    assert!(
        !workers.reclaim_pending(),
        "the frame came back without waiting for the worker it woke"
    );
}

/// A posted job runs on a render thread, and the wait does not return until it
/// has: `Workers::post_task` / `wait_task`, foot's `-3` queue entry and
/// `render_wait_for_preapply_damage`.
///
/// The window layer's one user of it is the pre-applied frame damage, whose
/// whole premise is that the copy has finished before the frame that reuses the
/// buffer touches it.
#[test]
fn a_posted_task_runs_on_a_render_thread_before_the_wait_returns() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    /// Announces that it is in, then takes long enough that a wait which did not
    /// wait would come back ahead of it.
    struct Probe {
        started: Arc<(Mutex<bool>, Condvar)>,
        runs: Arc<AtomicUsize>,
        ran_on: Arc<Mutex<Option<std::thread::ThreadId>>>,
    }
    impl Task for Probe {
        fn run(self: Box<Self>) {
            let (lock, cond) = &*self.started;
            *lock.lock().unwrap() = true;
            cond.notify_all();
            std::thread::sleep(std::time::Duration::from_millis(20));
            *self.ran_on.lock().unwrap() = Some(std::thread::current().id());
            self.runs.fetch_add(1, Ordering::Release);
        }
    }

    let started = Arc::new((Mutex::new(false), Condvar::new()));
    let runs = Arc::new(AtomicUsize::new(0));
    let ran_on = Arc::new(Mutex::new(None));
    let mut workers = Workers::new(2);
    let probe = || {
        Box::new(Probe {
            started: Arc::clone(&started),
            runs: Arc::clone(&runs),
            ran_on: Arc::clone(&ran_on),
        })
    };
    // Block until a thread is inside the job. Without this the wait below races
    // the post to the queue's lock and usually finds the job still queued, which
    // is not the state that has to hold - a job already being run is.
    let await_start = || {
        let (lock, cond) = &*started;
        let mut inside = lock.lock().unwrap();
        while !*inside {
            inside = cond.wait(inside).unwrap();
        }
        *inside = false;
    };

    workers.post_task(probe());
    await_start();
    workers.wait_task();
    assert_eq!(runs.load(Ordering::Acquire), 1, "the wait outran the job");
    assert_ne!(
        *ran_on.lock().unwrap(),
        Some(std::thread::current().id()),
        "the job ran on the calling thread, not a render thread"
    );

    // The slot is free again: a second job goes through the same way, which is
    // what a compositor releasing a buffer every frame asks for.
    workers.post_task(probe());
    await_start();
    workers.wait_task();
    assert_eq!(
        runs.load(Ordering::Acquire),
        2,
        "the second job did not run"
    );
}

/// Render a sampler of styles to a PPM for manual inspection. Gated on the
/// `HYPOTHESIS_DUMP` env var so the normal test run doesn't touch the filesystem.
/// Run: `HYPOTHESIS_DUMP=1 cargo test dump_styles_ppm`
#[test]
fn dump_styles_ppm() {
    if std::env::var_os("HYPOTHESIS_DUMP").is_none() {
        return;
    }
    let font = Font::load(&crate::args::FontSpec::default(), 18.0).expect("font");
    let (cols, rows) = (44, 7);
    let mut term = Terminal::new(rows, cols);
    term.feed(b"\x1b[1mBOLD\x1b[0m \x1b[3mITALIC\x1b[0m \x1b[1;3mBOLD-ITALIC\x1b[0m\r\n");
    term.feed(b"\x1b[4mUNDERLINE\x1b[0m \x1b[9mSTRIKETHRU\x1b[0m \x1b[4;9mBOTH\x1b[0m\r\n");
    term.feed(b"\x1b[1;31mbold-red\x1b[0m \x1b[3;32mital-green\x1b[0m\r\n");
    term.feed(b"\x1b[5mBLINKING\x1b[0m steady\r\n");
    // Styled + coloured underlines (4:1..4:5, 58 colour).
    term.feed(
        b"\x1b[4:1mSINGLE\x1b[0m \x1b[4:2mDOUBLE\x1b[0m \x1b[4:3;58:2::255:64:64mCURLY\x1b[0m ",
    );
    term.feed(b"\x1b[4:4mDOTTED\x1b[0m \x1b[4:5mDASHED\x1b[0m\r\n");

    let w = cols * font.metrics.cell_width;
    let h = rows * font.metrics.cell_height;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    // ARGB8888 buffer (bytes B,G,R,A) -> binary PPM (P6).
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for px in buf.as_chunks::<4>().0 {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    std::fs::write("/tmp/strs_styles.ppm", out).unwrap();
}

/// Dump CJK + emoji fallback to a PPM for manual inspection (needs the Noto
/// fallback fonts present). Run: `HYPOTHESIS_DUMP=1 cargo test dump_fallback_ppm`
#[test]
fn dump_fallback_ppm() {
    if std::env::var_os("HYPOTHESIS_DUMP").is_none() {
        return;
    }
    let font = Font::load(&crate::args::FontSpec::default(), 24.0).expect("font");
    let (cols, rows) = (20, 3);
    let mut term = Terminal::new(rows, cols);
    term.feed("ASCII \u{65e5}\u{672c}\u{8a9e} \u{4e2d}\u{6587}\r\n".as_bytes());
    term.feed("\u{d55c}\u{ad6d}\u{c5b4} emoji: \u{1f600}\u{1f389}\u{1f980}\r\n".as_bytes());

    let w = cols * font.metrics.cell_width;
    let h = rows * font.metrics.cell_height;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for px in buf.as_chunks::<4>().0 {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    std::fs::write("/tmp/strs_fallback.ppm", out).unwrap();
}

/// Dump combining-character clusters for manual inspection.
/// Run: `HYPOTHESIS_DUMP=1 cargo test dump_combining_ppm`
#[test]
fn dump_combining_ppm() {
    if std::env::var_os("HYPOTHESIS_DUMP").is_none() {
        return;
    }
    let font = Font::load(&crate::args::FontSpec::default(), 24.0).expect("font");
    let (cols, rows) = (24, 3);
    let mut term = Terminal::new(rows, cols);
    // Combining vs precomposed: should look identical per pair.
    term.feed("e\u{0301} vs \u{00e9}   a\u{0300} vs \u{00e0}\r\n".as_bytes());
    // Stacked marks and a combining ring / cedilla.
    term.feed("o\u{0302}\u{0323}  n\u{0303}  c\u{0327}  u\u{0308}\r\n".as_bytes());

    let w = cols * font.metrics.cell_width;
    let h = rows * font.metrics.cell_height;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    render_full(&mut term, &font, &mut buf, w, h, true, true);

    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for px in buf.as_chunks::<4>().0 {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    std::fs::write("/tmp/strs_combining.ppm", out).unwrap();
}

/// A row of box-drawing glyphs is confined to its cells whatever the font's own
/// glyphs would do, so written again as it was the strict scan keeps it: an
/// input box's border under a spinner. At 32 px the default font's U+2500
/// overhangs its cell, a paint the record could never spare.
#[cfg(feature = "box-drawing")]
#[test]
fn box_drawing_rows_are_confined_and_spared() {
    let Ok(font) = Font::load(&crate::args::FontSpec::default(), 32.0) else {
        return;
    };
    let (cols, rows) = (4, 1);
    let mut term = Terminal::new(rows, cols);
    let border = "\x1b[H\u{256d}\u{2500}\u{2500}\u{256e}";
    term.feed(format!("\x1b[?25l{border}").as_bytes());
    let (w, h) = grid_px(&font, cols, rows);
    let mut scratch = RenderScratch::default();
    let mut painted = PaintedCells::default();
    let mut buf = vec![0u8; (w * h * 4) as usize];
    term.mark_all_dirty();
    render_steady(&mut term, &font, &mut buf, w, h, &mut scratch, &mut painted);
    assert!(
        term.grid.row(0).cells.iter().all(|c| c.attrs.confined()),
        "a box-drawing glyph bled into its neighbour"
    );
    term.clear_render_dirty();

    term.feed(border.as_bytes());
    term.mark_all_dirty();
    let mut left_out = Vec::new();
    painted.settle_rows(
        &mut term,
        &[(0, 1)],
        &[cols as u32],
        true,
        &mut left_out,
        true,
    );
    assert!(
        left_out.is_empty(),
        "a row of box-drawing glyphs written again as it was was not kept"
    );
}
