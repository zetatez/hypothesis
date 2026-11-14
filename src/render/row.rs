//! The frame loop: pick the rows to paint, then paint each one.

use super::{
    CellPaint, PaintColors, Painted, PaintedCells, PaintedRow, Palette, RenderScratch, RowPainter,
    Stop, Surface, URL_STYLE, WholeRow, Workers, beam_cursor_thickness, cursor_col_on,
    cursor_colors_for_cell, glyph_char, glyph_run_width, hollow_thickness, mark_reached,
    reached_into, shown_cursor, spare_run, underline_cursor_override,
};
use crate::font::{CellMetrics, Font, Glyph, GlyphView};
use crate::region::BoxI;
use crate::render::workers::RowJob;
use crate::terminal::{
    CELL_SPACER, Composed, Coord, CursorStyle, Row, Terminal, UnderlineStyle, is_placeholder,
};

/// Render the grid into `buf` (`width * height * 4` bytes). `blink_on` is the
/// current phase of the text-blink timer; on the off-phase (`false`) a blinking
/// cell's foreground is dimmed toward black (colour/emoji glyphs are hidden
/// outright), matching foot - the cell is not blanked. `cursor_blink_on` is the
/// (independent) cursor-blink phase, hiding a focused blinking cursor on its
/// off-phase. Painted-cell damage is written into
/// `scratch` (cleared first); the return value is whether any dirty cell carried
/// the blink attribute, painted this frame or left showing its last paint, so
/// the caller can arm the blink timer lazily - foot's `render_cell` arms the
/// timer when it paints a blink cell (render.c), rather than rescanning the
/// grid. See [`RenderScratch`].
///
/// Incremental, like foot's `grid_render`/`render_row`/`render_cell`: only rows
/// with `row.dirty` set, and within them only cells with `clean == false`, are
/// repainted. Untouched cells are left as-is in `buf`, which the caller has
/// already brought up to the last presented frame (`reapply_old_damage`). Unlike
/// foot, a dirty cell is left as-is too when `painted` says it already
/// shows what it would paint (`spare_cell`); the caller keeps that record in
/// step with `buf` (see [`PaintedCells`]).
///
/// Like foot's `render_cell`, this mutates the cell bookkeeping bits in place as
/// it draws: each painted row gets `row.dirty = false` (foot's `grid_render`,
/// render.c), each painted cell gets `clean = true` and `confined = true`
/// (render.c), and a glyph that bleeds past its box clears `confined` on
/// every column it occupies (render.c) so next frame's overflow
/// pre-pass repaints the run. The renderer does **not** clear the pixel buffer.
///
/// The rows themselves are painted by `workers`: on its threads when it has any,
/// on this one when it has none, which is foot's `grid_render` rendering the
/// rows itself when `term->render.workers.count` is 0. The set of rows, what
/// each one paints and the bookkeeping it writes are the same either way; only
/// who runs them differs (see [`Workers`]). A dirty row every cell of which is
/// left as it is goes to neither: it is found and marked here first
/// (`PaintedRow::spare_whole`).
#[allow(clippy::too_many_arguments)]
pub fn render(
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
    workers: &mut Workers,
) -> bool {
    // `height` is read by this assert alone: the frame is cut into per-row bands
    // below, and each band checks its own share (`Surface::new`).
    debug_assert_eq!(buf.len(), (width as usize) * (height as usize) * 4);

    let cursor = shown_cursor(term);
    let reverse_video = term.reverse_video;
    let cursor_style = term.cursor_style;
    let rows = term.rows;
    let cols = term.cols;
    // Frame-invariant cursor visibility: a blinking cursor is hidden on the "off"
    // phase, and only a focused window shows a solid cursor. Computed once - foot
    // tests `cursor_blink.state`/`kbd_focus` per frame when rendering the cursor
    // (render.c), not per cell. The per-cell `at_cursor` test still localises it.
    // The phase alone decides, as it does there: whether the timer is running is
    // not asked, a cursor that does not blink being kept in its visible phase.
    let cursor_visible = focused && cursor_blink_on;
    // The record sized to the grid by the caller (`PaintedCells::fit`); let it
    // see this frame's palette.
    debug_assert!(
        painted.rows.len() == rows as usize && painted.cols == cols as usize,
        "the painted-cell record is not sized to the grid"
    );
    painted.observe(&term.colors, reverse_video);
    // Split borrows: paint into the grid (mutable, to set the clean/confined bits
    // and clear row.dirty in place, like foot's render_cell) while reading the
    // colour palette and the combining-char table (shared, disjoint fields).
    let ctx = FrameCtx {
        palette: &term.colors,
        composed: &term.composed,
        font,
        width,
        cols,
        margin_x,
        margin_y,
        reverse_video,
        cursor,
        cursor_style,
        cursor_visible,
        focused,
        blink_on,
    };
    let grid = &mut term.grid;
    // Reuse the caller's scratch (foot keeps its damage region across frames):
    // clear last frame's contents but keep the capacity.
    let RenderScratch { damage, screen_row } = scratch;
    damage.clear();

    // The ring read backwards: which screen row each row *object* is showing at.
    // foot walks the view forward and resolves each row through the ring
    // (`grid_row_in_view`), which hands one row to one worker at a time; the rows
    // here are handed out as separate mutable borrows, all live at once, which
    // means walking the objects themselves - so the ring has to be read the other
    // way to label each object with the row it is painting.
    screen_row.clear();
    screen_row.resize(grid.rows.len(), NOT_ON_SCREEN);
    for row in 0..rows {
        screen_row[grid.row_identity(row)] = row;
    }

    // Hand each dirty row to the frame, foot's `grid_render` row loop: clear the
    // row's dirty flag and push the row onto the worker queue
    // (`tll_push_back(term->render.workers.queue, r)`). The frame puts them back
    // in screen order before painting. A dirty row that shows what painting it
    // would draw, every cell of it, is done here instead
    // (`PaintedRow::spare_whole`) and handed to no worker. foot hands every
    // dirty row to its workers, having nothing to spare; a row written again
    // as it was is then a wake-up spent on finding that out, and a program
    // rewriting its screen wakes one per row. In my tests a `rewrite` frame at
    // 200x50 took ~58 us with the pool's threads against ~31 us with none, the
    // difference being the wake-ups.
    let mut frame = workers.frame(&ctx, buf);
    let mut spared_blink = false;
    for (id, row) in grid.rows.iter_mut().enumerate() {
        if !row.dirty {
            continue;
        }
        // The ring is longer than the view, so a scroll can rotate a dirty row off
        // screen before the frame that would have painted it. foot's loop walks the
        // view, so such a row keeps its dirty flag until a scroll brings it back.
        let row_no = screen_row[id];
        if row_no == NOT_ON_SCREEN {
            continue;
        }
        // foot clears the row's dirty flag in `grid_render` before rendering it
        // (render.c); the cells are cleaned individually as they paint.
        row.dirty = false;
        let cursor_col = cursor_col_on(cursor, row_no);
        if painted.rows[row_no as usize].spare_whole(row, cursor_col, blink_on, &mut spared_blink)
            != WholeRow::Spared
        {
            frame.push(row_no, row);
        }
    }
    let painted_blink = frame.finish(damage, &mut painted.rows);
    // Kitty graphics placements go over the cells, in z-order, once the grid is
    // painted - the fork calls its `gfx_draw` from `xfinishdraw` for the same
    // reason: an image is a layer above the text, not a cell. Nothing records
    // them in the painted-cell record, so a placement that moves or disappears
    // forces the frame full (`Terminal::gfx_scroll` and friends).
    term.draw_graphics(buf, width, height, margin_x, margin_y);
    painted_blink | spared_blink
}

/// Paint the whole viewport into an arbitrary [`RowPainter`], without the
/// damage-reuse machinery: every row is visited and every cell is emitted. The
/// GPU backend calls this because it owns no persistent framebuffer to spare a
/// clean cell against; the browser of cells is cheap relative to a swap, and
/// the same row paint keeps the two backends visually identical.
///
/// The caller must have sized `painted` (`PaintedCells::fit`) and must redraw
/// the frame from its own clear before calling, since no cell is spared.
#[allow(clippy::too_many_arguments)]
pub fn render_full_to<P: RowPainter>(
    term: &mut Terminal,
    font: &Font,
    painter: &mut P,
    margin_x: i32,
    margin_y: i32,
    focused: bool,
    blink_on: bool,
    cursor_blink_on: bool,
    scratch: &mut RenderScratch,
    painted: &mut PaintedCells,
    view: &mut GlyphView,
) -> bool {
    let cursor = shown_cursor(term);
    let cursor_visible = focused && cursor_blink_on;
    let rows = term.rows;
    let cols = term.cols;
    painted.observe(&term.colors, term.reverse_video);
    // No record survives a full repaint: every cell is painted below.
    painted.forget();
    term.mark_all_dirty();
    let ctx = FrameCtx {
        palette: &term.colors,
        composed: &term.composed,
        font,
        width: margin_x + cols * font.metrics.cell_width,
        cols,
        margin_x,
        margin_y,
        reverse_video: term.reverse_video,
        cursor,
        cursor_style: term.cursor_style,
        cursor_visible,
        focused,
        blink_on,
    };
    let grid = &mut term.grid;
    let RenderScratch { damage, screen_row } = scratch;
    damage.clear();
    screen_row.clear();
    screen_row.resize(grid.rows.len(), NOT_ON_SCREEN);
    for row in 0..rows {
        screen_row[grid.row_identity(row)] = row;
    }
    let mut painted_blink = false;
    for (id, &row_no) in screen_row.iter().enumerate() {
        if row_no == NOT_ON_SCREEN {
            continue;
        }
        let y = margin_y + row_no * font.metrics.cell_height;
        let row = &mut grid.rows[id];
        row.dirty = false;
        painted_blink |= paint_row_with(
            &ctx,
            row_no,
            row,
            y,
            &mut painted.rows[row_no as usize],
            view,
            damage,
            painter,
        );
    }
    painted_blink
}

/// The screen row of a row object the ring is not showing - a ring slot past the
/// view. [`render`] skips those, as foot's view-walking row loop never sees them.
pub const NOT_ON_SCREEN: i32 = -1;

/// What every row's paint reads and no row's paint changes: the terminal tables
/// the cells resolve against, the font, the frame geometry, and the cursor and
/// blink decisions taken once for the whole frame.
///
/// foot's `render_row`/`render_cell` are handed the `terminal` and read all of
/// this off it as they go, on the worker thread. Hypothesis's row paint runs with no
/// terminal in hand - a worker holds one row and one band of the frame, nothing
/// else - so the same set is gathered here, once, and shared by every row.
///
/// WARNING: a dirty cell is left as it is when its entry in [`PaintedCells`]
/// says it already shows what its paint would draw, so whatever here can
/// change a cell's pixels from one frame to the next has to be accounted for
/// by its entry. The palette and the terminal-wide reverse are, by dropping
/// every entry when they change ([`PaintedCells::observe`]); the cursor and
/// its shape, the focus and the blink phases through [`Painted::conditions`];
/// the font, the geometry and the registry of clusters (whose keys are never
/// reused) change only with a full repaint, which drops every entry. A field
/// that changes a cell's pixels any other way has to go into the entry too, or
/// the cells left alone silently keep the old pixels.
/// `kept_painted_record_paints_as_a_fresh_one` is the check, once given frames
/// that change the new field.
#[derive(Clone, Copy)]
pub struct FrameCtx<'a> {
    pub palette: &'a Palette,
    pub composed: &'a Composed,
    /// Shared, as foot's four `fcft_font`s are shared by its render threads: a
    /// glyph lookup takes the font's own lock (see [`Font::glyph`]). The cell
    /// box and the cursor thicknesses are read off it where they are used, as
    /// foot's `draw_beam_cursor`, `draw_underline_cursor` and
    /// `draw_hollow_block` read theirs.
    pub font: &'a Font,
    /// The frame's width in pixels - its stride, and the bound every row's
    /// rightmost cell is clipped to.
    pub width: i32,
    pub cols: i32,
    pub margin_x: i32,
    pub margin_y: i32,
    pub reverse_video: bool,
    /// The cell the cursor is drawn at, if it is shown ([`shown_cursor`]).
    pub cursor: Option<Coord>,
    pub cursor_style: CursorStyle,
    pub cursor_visible: bool,
    pub focused: bool,
    pub blink_on: bool,
}

/// Paint one dirty row into the band of the frame it owns - foot's `render_row`,
/// which a worker thread calls with its own pixman image over the same pixels
/// and its own damage region.
///
/// The row's cell bookkeeping is written in place as it draws (see [`render`]),
/// the boxes painted are appended to `damage`, and the return is whether any
/// dirty cell here carried the blink attribute, painted or left as it is.
/// `view` is the caller's own glyph view - foot's workers share one cache and
/// take its lock per cell (see [`GlyphView`]).
///
/// What a cell's paint reads besides the cell has to be accounted for by its
/// entry in the record, or a cell left as it is shows stale pixels (see the
/// warning on [`FrameCtx`]).
pub(super) fn paint_row(
    ctx: &FrameCtx<'_>,
    job: RowJob<'_>,
    view: &mut GlyphView,
    damage: &mut Vec<BoxI>,
) -> bool {
    let RowJob {
        row_no,
        row,
        band,
        // The grid origin: the band and the y it starts at are cut together, so
        // the paint takes the y rather than deriving it a second time.
        y,
        painted,
        ctx: _,
    } = job;
    let metrics = ctx.font.metrics;
    let mut surf = Surface::new(band, ctx.width, y, metrics.cell_height, metrics);
    paint_row_with(ctx, row_no, row, y, painted, view, damage, &mut surf)
}

/// The row paint behind [`paint_row`], over any [`RowPainter`]: the CPU
/// [`Surface`] on the fallback path, the GPU painter otherwise. Every draw goes
/// through the trait, so both backends paint the same cells, in the same order,
/// with the same bookkeeping.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_row_with<P: RowPainter>(
    ctx: &FrameCtx<'_>,
    row: i32,
    grid_row: &mut Row,
    y: i32,
    painted: &mut PaintedRow,
    view: &mut GlyphView,
    damage: &mut Vec<BoxI>,
    surf: &mut P,
) -> bool {
    let FrameCtx {
        palette,
        composed,
        font,
        width: _,
        cols,
        margin_x,
        // The row's own y already carries it: `Frame::finish` adds it where it
        // cuts the band, and the two must not be derived apart.
        margin_y: _,
        reverse_video,
        cursor,
        cursor_style,
        cursor_visible,
        focused,
        blink_on,
    } = *ctx;
    let metrics = font.metrics;
    let cw = metrics.cell_width;
    let ch = metrics.cell_height;
    surf.begin_row(y, metrics);
    // A row whose entries were dropped has nothing to spare a cell against:
    // every dirty cell of it is painted, untested.
    let held = painted.held;
    let entries = painted.entries();
    // Whether any cell painted here carries the blink attribute. foot arms
    // its blink timer from `render_cell` when it paints a blinking cell
    // (render.c), not by rescanning the whole grid each frame; we mirror that
    // by reporting it from the paint loop below. A frame that paints no blink cell
    // does *not* stop blinking - only a blink tick that finds none remaining does
    // (foot's `fdm_blink` self-disarm; Hypothesis's `on_blink_tick`). A cell left
    // alone counts as painted, foot having painted it; the composer's scan
    // reports the ones it spared itself (`PaintedCells::settle_rows`).
    let mut painted_blink = false;
    let cursor_col = cursor_col_on(cursor, row);
    // Coalesce consecutive painted cells in this row into one damage rect:
    // the run currently open, if any. A clean cell breaks it and the row's
    // end closes it; both hand it to `damage` as it stands.
    let mut run: Option<BoxI> = None;
    // foot renders each row *right-to-left* (`render.c` `render_row`,
    // `for col = cols-1; col >= 0`) so a glyph's right overhang is painted
    // *after* (on top of, via alpha-over) its right neighbour - the overflow
    // survives instead of being clobbered by the neighbour's background fill.
    // We walk the same way, and crucially visit **every dirty column** like
    // foot's loop - never stepping by a cell's glyph width - so a wide glyph
    // whose drawn width exceeds the columns it actually occupies (a
    // "dangling lead" left by overwriting its spacer) does not skip the real
    // cell beside it.
    //
    // Note: in that "dangling lead" state - a wide glyph whose right column
    // holds a real, separately-painted cell rather than a spacer - this order
    // paints the wide glyph *over* that neighbour. That only arises from a
    // grid corrupted by overwriting a wide char's second half (normal output
    // never produces it), and it is exactly foot's behaviour (its
    // `render_row` paints col-1 over col, same overpaint), so it is left
    // as-is rather than special-cased.
    //
    // Clean cells are passed over (foot's `render_cell` early-out): they
    // already hold correct pixels (from the caller's reconcile copy), and only
    // break the damage run. A clean spacer is passed over just like a clean
    // cell - and we never compute its span, which is wasted work on the common
    // incremental frame where most cells in a dirty row are clean. So is a
    // dirty cell that already shows what painting it would draw; foot repaints
    // every dirty cell (port.rst: render-skip-unchanged-cells). Both are found
    // by a scan of their own (`spare_run`) rather than by the loop below,
    // whose body is large enough that stepping through it cost every such
    // cell several times what the scan does.
    let mut next = cols as usize;
    while let Some(Stop {
        col: c,
        conditions,
        ranged,
    }) = spare_run(
        grid_row,
        entries,
        next,
        held,
        cursor_col,
        blink_on,
        &mut painted_blink,
    ) {
        if c + 1 != next {
            damage.extend(run.take());
        }
        next = c;
        let col = c as i32;
        let cell = grid_row.cells[c];
        let attrs = cell.attrs;
        // Whether the cell is under the cursor and in the blink off-phase are
        // read back from its conditions for the colours below.
        let at_cursor = conditions & Painted::CURSOR != 0;
        let blink_off = conditions & Painted::BLINK_OFF != 0;
        // The decoration rows and weights of the cell's style face - foot's
        // `attrs_to_font(term, &cell->attrs)`. The style primary, even where
        // the glyph below resolves to a fallback font, as foot's are.
        let decor = font.decorations(attrs.bold(), attrs.italic());
        // A paintable cell: its glyphs and the columns it paints across, one
        // resolution for both, as foot's `render_cell` reads `cell_cols` off
        // the glyph it has just resolved (`single->cols`, `composed->width`).
        //
        // An empty cell (`wc == 0`) and a continuation spacer (or any stray
        // spacer left by overwriting a wider char) carry no glyph and paint
        // as a 1-column blank with no lookup at all - foot's `base != 0`
        // guard, and its `cell_cols = 1`, `glyph_count = 0` for
        // `>= CELL_SPACER`. A *dirty* spacer thus repaints blank, a clean one
        // was skipped above.
        //
        // Otherwise a scalar resolves to a single glyph and a combining-cluster
        // key to the shaped cluster's sub-glyphs, both reaching the blitter as
        // a plain slice, and the span is the glyph's *own* display width
        // (fcft's `glyph->cols`, the cluster registry's width) clamped to the
        // row's remaining columns - never derived by counting trailing
        // spacers, so an orphaned spacer beside a now-narrow cell does not
        // stretch it. Resolved before the clip is sized, because the widening
        // is measured from the glyphs, and above the conceal/tab gate below,
        // so a concealed or tab cell is measured even though it draws nothing
        // (a tab resolves to the primary's `.notdef`, see `glyph_char`).
        //
        // Both lookups go through this thread's own view of the font's caches,
        // which holds the entry (and so the glyphs it hands out) for as long as
        // the cell paints. fcft hands foot a bare pointer instead, valid for the
        // life of the `fcft_font`.
        let (cell_cols, glyphs): (i32, &[Glyph]) = if is_placeholder(cell.wc, composed) {
            // A kitty Unicode placeholder is not text: its cell is painted by
            // the graphics layer, and drawing the font's .notdef box here would
            // show through wherever the image is transparent.
            (1, &[])
        } else if cell.wc == 0 || cell.wc >= CELL_SPACER {
            (1, &[])
        } else if let Some(entry) = font.custom_glyph(cell.wc) {
            // The box-drawing, block, braille and legacy-computing code points,
            // drawn to fit the cell exactly rather than taken from the font, as
            // foot's `render_cell` takes them from `term->custom_glyphs` ahead
            // of its font lookup (`box_drawing`, port.rst:
            // `box-drawing-rasterizer`).
            (entry.cols, entry.raster.as_slice())
        } else if let Some(glyph_ch) = glyph_char(&cell) {
            let entry = view.glyph(font, glyph_ch, attrs.bold(), attrs.italic());
            (entry.cols, entry.raster.as_slice())
        } else if let Some(slot) = Composed::slot(cell.wc) {
            // The key resolved once, where foot likewise looks its `composed`
            // up once and reads the run, the forced width and the span off
            // the one node.
            let subs = match view.cluster_glyph(
                font,
                cell.wc,
                composed.chars(slot),
                attrs.bold(),
                attrs.italic(),
            ) {
                Some(entry) => {
                    // An OSC-66 forced width caps the run at that many glyphs
                    // (foot's `glyph_count = min(glyph_count, forced_width)`):
                    // the text was told how many cells it gets, so a glyph
                    // past them is not drawn over the neighbour, nor measured
                    // as a bleed that would repaint it every frame.
                    let subs = entry.subs.as_slice();
                    let forced = composed.forced_width_at(slot);
                    if forced > 0 {
                        &subs[..subs.len().min(forced as usize)]
                    } else {
                        subs
                    }
                }
                None => &[],
            };
            // The cluster's own display width (foot's `composed->width`),
            // at least 1 by construction of the registry.
            (composed.width_at(slot), subs)
        } else {
            // Neither a scalar nor a cluster key: a surrogate, or a value in
            // the gap between `char::MAX` and `CELL_COMB_CHARS_LO`. Nothing
            // writes either, so this is foot's `single == NULL` arm: one
            // blank column, no glyph.
            (1, &[])
        };
        let cell_cols = cell_cols.min(cols - col);
        let glyph_width = glyph_run_width(glyphs);
        let x = margin_x + col * cw;
        // foot's `render_cell` entry (render.c): this cell is being
        // painted, so mark it clean and assume its glyph is confined to its
        // box; the overflow check after the blit clears `confined` if it
        // actually bleeds.
        grid_row.cells[col as usize].attrs.set_clean(true);
        grid_row.cells[col as usize].attrs.set_confined(true);
        // foot's per-cell blink-timer arm (render.c): a painted blink
        // cell keeps the timer alive. Spacers carry default (non-blink) attrs.
        painted_blink |= attrs.blink();

        // The cell's colours up to the cursor's (see `PaintColors`).
        let colors = PaintColors::of(palette, attrs, reverse_video, blink_off);
        let (mut fg, mut bg) = (colors.fg, colors.bg);
        let selected = attrs.selected();

        // The cursor fill and glyph colours: an OSC-12 / configured block colour
        // (else the blink-dimmed fg), and the configured cursor *text* colour
        // (else the cell bg), through foot's cursor_colors_for_cell contrast
        // guard so they stay visible when they collide with the cell. The fill is
        // shared by every shape below; only the block branch uses the glyph
        // colour.
        let (cursor_paint, cursor_text) = if at_cursor {
            cursor_colors_for_cell(palette.cursor, palette.cursor_text, fg, bg)
        } else {
            (0, 0)
        };
        // `cursor_visible` (frame-invariant, hoisted above) folds in the
        // blink-off phase and focus; an unfocused window draws a steady hollow
        // outline instead (the `at_cursor && !focused` branch below).
        let cursor_shown = at_cursor && cursor_visible;
        // A focused block cursor recolours the cell: the glyph becomes the
        // guarded cursor *text* colour (the cell background by default, foot's
        // reverse-video block) and the fill the guarded cursor colour.
        // Beam/underline/hollow draw over the cell below.
        if cursor_shown && cursor_style == CursorStyle::Block {
            (fg, bg) = (cursor_text, cursor_paint);
        }

        // foot's `cols_left > cell_cols` (`render_cell`): with no right
        // neighbour, an oversized glyph is neither allowed to bleed nor
        // recorded as overflowing - there is nothing beside it to repaint.
        let has_right_neighbor = col + cell_cols < cols;
        // Every draw below is placed and coloured from this.
        let cell_paint = CellPaint {
            x,
            cols: cell_cols,
            fg,
            hide_if_color: blink_off,
            has_right_neighbor,
        };
        let paint_w = cell_paint.width(metrics);
        // Confine the cell's paint to its own box; dropped at the end of the
        // cell, below.
        let render_width = surf.set_cell_clip(cell_paint, glyph_width);
        let bleeds = render_width > paint_w;
        // Damage the cell where foot does (`render_cell` unions its
        // `render_width` right before the background fill): the clip just set,
        // which reaches into the next column when the glyph bleeds so the
        // overhang shows on THIS frame rather than when
        // `dirty_overflow_neighbors` repaints the neighbour.
        //
        // The run is the bounding box of the cells it covers, not the last one
        // extended: a dangling lead (see the loop head) paints wider than the
        // narrower cell visited before it, and foot damages every cell's own
        // `render_width`, so those columns must not be lost here.
        let cell_box = BoxI::from_xywh(x, y, render_width, ch);
        run = Some(run.map_or(cell_box, |open| open.union(cell_box)));
        surf.fill(x, y, paint_w, ch, bg);

        // foot's `confined` (`render_cell`): the widening and this flag are one
        // decision, taken together inside the same `if`, so the flag is read
        // off the width `set_cell_clip` handed back rather than re-derived from
        // the glyph and left free to drift from the clip it must agree with.
        // Every column the cell covers is marked unconfined, and next frame's
        // overflow pre-pass repaints the run.
        if bleeds {
            for i in 0..cell_cols {
                grid_row.cells[(col + i) as usize].attrs.set_confined(false);
            }
        }

        // Concealed (SGR 8) cells draw no glyph/underline/strikethrough -
        // unless selected, which reveals them (foot's `render_cell`). Its
        // gate also `goto draw_cursor`s (skipping glyph AND the decoration
        // block) for an empty cell (wc == 0), a tab (wc == '\t'), and a
        // wide-char spacer (wc >= CELL_SPACER), so a never-written or tab
        // cell carrying an underline/strikethrough/url attribute draws no
        // line. A real space (wc == 0x20) is none of these
        // and is still decorated.
        if (!attrs.conceal() || selected)
            && cell.wc != 0
            && cell.wc != '\t' as u32
            && cell.wc < CELL_SPACER
        {
            surf.blit_glyphs(glyphs, cell_paint);
            // SGR underline (foot's render_cell `if (cell->attrs.underline)`):
            // gated on the cell underline bit alone. A non-trivial SGR
            // style/colour is recorded as a row range; the default is a plain
            // single underline in the cell fg.
            if attrs.underline() {
                let (style, uline) = ranged.map_or((UnderlineStyle::Single, fg), |d| {
                    (d.style, palette.resolve(d.color_src, d.color, fg))
                });
                surf.draw_underline(style, cell_paint, decor, uline);
            }
            if attrs.strikethrough() {
                surf.draw_strikeout(cell_paint, decor, fg);
            }
            // OSC-8 hyperlink underline: a SEPARATE pass that STACKS on any SGR
            // underline above (foot's render_cell `if (cell->attrs.url &&
            // url.style != NONE)`), in the configured `url.style` (default
            // DOTTED) and the colour resolved with the cell's (`PaintColors`).
            // The terminal sets the `url` bit only when the `osc8_underline`
            // config is on (foot's `url.osc8-underline=always`); Hypothesis has no
            // URL mode, so the default leaves it unset and links are not
            // underlined here.
            if attrs.url() && URL_STYLE != UnderlineStyle::None {
                surf.draw_underline(URL_STYLE, cell_paint, decor, colors.url);
            }
        }

        // Beam / underline cursor: a bar over the rendered cell. The block
        // cursor was already applied above.
        if cursor_shown {
            match cursor_style {
                // Beam: foot's draw_beam_cursor - a vertical bar spanning the
                // GLYPH box (ascent + descent tall, at baseline - ascent), not
                // the full cell, so the line gap above and any padding are not
                // covered. Width is foot's 1.5pt default (`beam_thickness`,
                // hoisted above), not the font line thickness.
                CursorStyle::Beam => {
                    // Sized from the *font's* copy of the display scale rather
                    // than `term.scale` (see `Font::scale`): it is the copy the
                    // cell box the cursor is drawn into was built at, so the
                    // cursor cannot end up sized for one scale over a grid laid
                    // out at another. Both come off `layout.scale_120` by the
                    // same conversion (`reload_font` writes one, `relayout` the
                    // other), so it is the same number either way - as it is for
                    // the two branches below.
                    let beam_thickness = beam_cursor_thickness(font);
                    let CellMetrics {
                        baseline,
                        ascent,
                        descent,
                        ..
                    } = metrics;
                    // The bar spans the glyph box, `ascent + descent`, taken
                    // from the *font* - and from the regular face even under a
                    // bold cell, where the decorations above take the cell's
                    // own: foot's `draw_beam_cursor` is handed the cell's
                    // `font` and pointedly reads `term->fonts[0]->ascent` /
                    // `->descent` instead.
                    //
                    // Deriving the descent from the cell as
                    // `cell_height - baseline` instead only agrees at the
                    // default line height with no vertical letter offset:
                    // `line-height` pads the cell and `vertical-letter-offset`
                    // shifts the baseline within it, and either one would
                    // stretch or shrink the bar away from foot's.
                    let top = baseline - ascent; // glyph box top (foot's y_ofs)
                    let height = ascent + descent;
                    surf.fill(x, y + top, beam_thickness, height, cursor_paint);
                }
                // Underline: foot's draw_underline_cursor - a bar sitting one
                // of its own thicknesses below `underline_offset`, clamped to
                // stay inside the cell bottom
                // (y_ofs = min(underline_offset + t, cell_height - t)).
                CursorStyle::Underline => {
                    let t =
                        underline_cursor_override(font).unwrap_or(decor.font_underline_thickness);
                    let y_ofs = (decor.underline_offset + t).min(ch - t);
                    surf.fill(x, y + y_ofs, paint_w, t, cursor_paint);
                }
                // Hollow: an outline over the otherwise-normal cell (foot's
                // draw_hollow_block), the same primitive the unfocused cursor
                // uses below. Only reached while focused - an unfocused cursor
                // is drawn hollow regardless of style.
                CursorStyle::Hollow => {
                    surf.draw_outline(cell_paint, hollow_thickness(font), cursor_paint);
                }
                CursorStyle::Block => {}
            }
        }

        if at_cursor && !focused {
            surf.draw_outline(cell_paint, hollow_thickness(font), cursor_paint);
        }

        surf.clear_clip();
        // Nothing reaches into a painted cell any more: the entries that did
        // were dropped when it was found to need painting (`spare_cell`), or
        // with the row.
        debug_assert!(!reached_into(entries, c));
        entries[c] = Painted::new(cell, cell_cols, bleeds, conditions);
        mark_reached(entries, c);
    }
    // Close the run left open at the row's left edge.
    damage.extend(run);
    painted_blink
}
