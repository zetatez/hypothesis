//! Drawing primitives: the cell clip and the glyph and decoration fills.

use super::{argb_pixel, blend_row, fill_rect, rgb};
use crate::font::{CellMetrics, Decorations, Glyph};
use crate::region::BoxI;
use crate::terminal::UnderlineStyle;

/// The cell being painted: where it sits, how many columns it runs across, plus
/// the foreground state its glyph and decorations share. Its height is always
/// one row, so that comes from [`CellMetrics`].
///
/// This is foot's `(x, y, cell_cols)` triple, which every one of its primitives
/// takes, with the paint state that travels with it folded in - less the `y`,
/// which every cell of a row shares with the band it paints into
/// ([`Surface::origin_y`]) and so belongs to the surface.
#[derive(Debug, Clone, Copy)]
pub struct CellPaint {
    pub x: i32,
    /// How many columns the cell paints across (foot's `cell_cols`): 1, or 2 for
    /// a double-width glyph. [`CellPaint::width`] turns it into pixels.
    pub cols: i32,
    /// The cell foreground, already through dim / bold-in-bright / blink-off and
    /// the block-cursor swap: the glyph's own colour. Each decoration takes its
    /// colour as an argument instead - an underline can be recoloured by SGR 58
    /// or the URL style, and the outline paints in the cursor colour.
    pub fg: u32,
    /// The blink off-phase: foot dims a mono glyph's foreground (`fg` above is
    /// already dimmed) but *hides* a colour (emoji) glyph outright (render.c),
    /// since it has no foreground to dim.
    pub hide_if_color: bool,
    /// Whether a right neighbour exists for an oversized glyph to bleed into
    /// (foot's `cols_left > cell_cols` in `render_cell`). The last cell on a row
    /// has none, and foot then leaves the render width at the cell box, so the
    /// glyph is clipped at the grid's right edge instead of reaching into the
    /// margin.
    pub has_right_neighbor: bool,
}

impl CellPaint {
    /// The cell's painted width in pixels, foot's `cols * term->cell_width`: the
    /// whole cell, both columns of a double-width one. Not
    /// [`CellMetrics::cell_width`] - sites that step or measure a single column
    /// want that one instead, and both are `i32`, so nothing but the name keeps
    /// the two apart.
    pub fn width(self, metrics: CellMetrics) -> i32 {
        self.cols * metrics.cell_width
    }
}

/// foot's `glyph_width` (`render_cell`): a glyph run's rightmost ink, in the
/// pen-relative frame. An `advance` runs across the sub-glyphs and the widest
/// `advance + x + width` wins.
///
/// Deliberately the *raw* advance: neither the one-cell-per-glyph step a
/// multi-column cell draws with, nor the combining pull-back, reaches the
/// measurement - as in foot.
///
/// This is what sizes the cell clip and decides `confined` - both from the
/// *unshifted* pen, as foot measures them, so `horizontal-letter-offset` does not
/// change whether a glyph is considered to fit.
pub fn glyph_run_width(glyphs: &[Glyph]) -> i32 {
    // The overwhelmingly common run is one glyph (every ASCII cell), where the
    // loop below only reproduces its ink box; return that without walking.
    if let [glyph] = glyphs {
        return glyph.left + glyph.width as i32;
    }
    let mut width = 0;
    let mut advance = 0;
    for g in glyphs {
        width = width.max(advance + g.left + g.width as i32);
        advance += g.advance;
    }
    width
}

/// The target every drawing primitive writes into: an ARGB8888 pixel buffer with
/// its dimensions, plus the frame's font metrics they all read. Bundling them
/// here leaves each primitive with only the geometry that varies per call, rather
/// than a preamble of buffer and metric arguments sitting ahead of the
/// easily-transposed `x, y, w, h`.
pub struct Surface<'a> {
    /// The band, viewed as pixels rather than bytes: the view is taken once
    /// here so neither the fill nor the glyph blit re-chunks it or carries the
    /// `* 4` through its offsets.
    pub buf: &'a mut [[u8; 4]],
    /// The *frame's* width, which is also the band's: a band is whole
    /// scanlines, so one stride serves both.
    pub width: i32,
    /// The absolute y of the band's first scanline, and the count of scanlines
    /// below it. Everything else here is in frame coordinates - the cells, the
    /// clip and the damage all are - and this is what rebases a write onto
    /// `buf`.
    pub origin_y: i32,
    pub height: i32,
    /// The cell box and baseline every primitive below reads, taken off the
    /// [`crate::font::Font`] once per frame. foot's primitives take `(term, pix, font, color,
    /// x, y, cols)` and read each metric they need off `term`/`font` (render.c
    /// `draw_underline`, `draw_styled_underline`, `draw_hollow_block`,
    /// `draw_beam_cursor`); this is the `term` half of that. The `font` half is
    /// per cell, so it stays an argument: see [`Decorations`].
    pub metrics: CellMetrics,
    /// The box every draw is confined to, foot's clip region on the pixman image
    /// (`pixman_image_set_clip_region32`). Always already intersected with the
    /// buffer, so it is the only bound a primitive has to test against. The whole
    /// buffer between cells; [`Surface::set_cell_clip`] narrows it to the cell.
    pub clip: BoxI,
}

impl<'a> Surface<'a> {
    /// A surface over `buf`, the `height` scanlines of the frame that start at
    /// `origin_y`, clipped to them until a cell narrows it further.
    pub fn new(
        buf: &'a mut [u8],
        width: i32,
        origin_y: i32,
        height: i32,
        metrics: CellMetrics,
    ) -> Self {
        // Every primitive below derives its geometry from the cell box, which
        // `compute_metrics` floors at a pixel each way; a test that builds its
        // own metrics is held to the same floor.
        debug_assert!(metrics.cell_width >= 1 && metrics.cell_height >= 1);
        debug_assert_eq!(buf.len(), (width as usize) * (height as usize) * 4);
        Self {
            buf: buf.as_chunks_mut::<4>().0,
            width,
            origin_y,
            height,
            metrics,
            clip: BoxI::from_xywh(0, origin_y, width, height),
        }
    }

    /// The rectangle this surface covers: the whole band, which is what a draw
    /// is bounded by when no cell is being painted.
    pub fn surface_box(&self) -> BoxI {
        BoxI::from_xywh(0, self.origin_y, self.width, self.height)
    }

    /// Confine every following draw to the cell, foot's
    /// `pixman_image_set_clip_region32(pix, {x, y, render_width, cell_height})`
    /// at the head of `render_cell`. foot sets it before the background fill and
    /// drops it only after the cursor, so the glyph, the underline, the strikeout
    /// AND the cursor are all bounded by the cell. That is what lets each
    /// primitive be written as its own plain geometry: nothing below has to
    /// re-derive the cell box to keep its ink off the neighbouring row or column.
    ///
    /// Paired with [`Surface::clear_clip`] at the end of the cell.
    ///
    /// `glyph_width` is the cell's rightmost glyph ink, foot's `glyph_width`; a
    /// cell with no glyph passes 0. Returns the clip's width, foot's
    /// `render_width`: the cell's own width, or more when it bleeds into its
    /// right neighbour. That is also foot's `!confined`, which `render_cell` sets
    /// inside the very `if` that widens the clip; the two are one decision and are
    /// kept that way by having the caller read the flag off this width rather
    /// than re-derive it, which could drift from the clip it has to agree with -
    /// the bug this gate exists to fix.
    pub fn set_cell_clip(&mut self, cell: CellPaint, glyph_width: i32) -> i32 {
        // Cells do not nest, so the last one's `clear_clip` must have run. Catches
        // a draw path that leaves the loop without dropping its clip, which would
        // otherwise only show up as ink missing from a later frame.
        debug_assert_eq!(self.clip, self.surface_box());
        let m = self.metrics;
        // foot's `render_width` (`render_cell`): the cell's painted width, widened
        // only when a right neighbour exists to bleed into
        // (`cols_left > cell_cols`) AND the glyph actually reaches past it - then
        // by at most one cell, and never past the ink itself
        // (`min(glyph_width, render_width + width)`).
        //
        // Both halves of that gate matter. Widening a cell whose glyph fits would
        // leave it a two-cell clip, and `horizontal-letter-offset` shifts the pen
        // inside the clip while the box stays at the cell origin: a glyph that
        // exactly fills its cell would then paint its last column into the
        // neighbour, where foot clips it off. The overflow test is measured from
        // the unshifted pen, so the cell would still count as confined and nothing
        // would ever scrub that column.
        let paint_w = cell.width(m);
        let render_width = if cell.has_right_neighbor {
            glyph_width.clamp(paint_w, paint_w + m.cell_width)
        } else {
            paint_w
        };
        // Narrowing the clip rather than replacing it is what keeps it inside the
        // buffer, so a primitive can treat it as its only bound.
        self.clip = self.clip.intersect(BoxI::from_xywh(
            cell.x,
            self.origin_y,
            render_width,
            m.cell_height,
        ));
        render_width
    }

    /// Drop the cell clip, foot's `pixman_image_set_clip_region32(pix, NULL)` at
    /// the end of `render_cell`. Draws are bounded by the buffer again.
    pub fn clear_clip(&mut self) {
        self.clip = self.surface_box();
    }

    /// The rectangle `(x, y, w, h)` intersected with [`Surface::clip`], or `None`
    /// when nothing of it survives. Every write this type makes is bounded
    /// through here, so the clip is applied in one place instead of at each
    /// primitive.
    ///
    /// `None` also covers a degenerate rect: taking a width from an inverted
    /// range would wrap it to a huge length and panic mid-frame.
    pub fn clipped(&self, x: i32, y: i32, w: i32, h: i32) -> Option<BoxI> {
        let r = self.clip.intersect(BoxI::from_xywh(x, y, w, h));
        (!r.is_empty()).then_some(r)
    }

    /// Fill an axis-aligned rectangle with a solid colour, clipped to
    /// [`Surface::clip`].
    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        let Some(r) = self.clipped(x, y, w, h) else {
            return;
        };
        // Frame coordinates onto the band's own rows.
        let r = BoxI {
            y1: r.y1 - self.origin_y,
            y2: r.y2 - self.origin_y,
            ..r
        };
        fill_rect(self.buf, self.width, r, argb_pixel(color));
    }

    /// Draw a rectangle outline `t` pixels thick (the hollow cursor). Mirrors
    /// foot's `draw_hollow_block`: four edge fills, the corners covered twice;
    /// `t` is `roundf(scale)` so the border thickens on HiDPI (1px at 1x).
    pub fn draw_outline(&mut self, cell: CellPaint, t: i32, color: u32) {
        let m = self.metrics;
        let (x, y) = (cell.x, self.origin_y);
        let paint_w = cell.width(m);
        let h = m.cell_height;
        self.fill(x, y, paint_w, t, color); // top
        self.fill(x, y + h - t, paint_w, t, color); // bottom
        self.fill(x, y, t, h, color); // left
        self.fill(x + paint_w - t, y, t, h, color); // right
    }

    /// Draw a strikeout across a cell, in the colour the caller passes - the cell
    /// foreground, as foot's `render_cell` passes it to `draw_strikeout`. `decor`
    /// is the cell face's row and weight, foot's `font` argument.
    pub fn draw_strikeout(&mut self, cell: CellPaint, decor: Decorations, color: u32) {
        self.fill(
            cell.x,
            self.origin_y + decor.strikethrough_y,
            cell.width(self.metrics),
            decor.strikethrough_thickness,
            color,
        );
    }

    /// Draw a styled underline across a cell. Mirrors foot's `draw_styled_underline`
    /// (single/double/dotted/dashed/curly), adapted to the CPU `fill` blitter.
    ///
    /// `decor` is the cell face's row and weight, foot's `font` argument.
    pub fn draw_underline(
        &mut self,
        style: UnderlineStyle,
        cell: CellPaint,
        decor: Decorations,
        color: u32,
    ) {
        let m = self.metrics;
        let (x, y) = (cell.x, self.origin_y);
        let paint_w = cell.width(m);
        // The cell box is checked at `Surface::new`; what this adds is the
        // column span, at least one where it is resolved (the glyph-cache
        // entry's `cols`, a cluster's registered width). The dash, dot and curl
        // geometry all lean on the painted width being at least a pixel.
        debug_assert!(paint_w >= 1);
        // `face_decorations` derives both the font and the configured thickness
        // through a `max(1)`, so the line is always at least a pixel.
        debug_assert!(decor.underline_thickness >= 1);
        let t = decor.underline_thickness;
        // The underline's top edge, clamped so `band` pixels still fit above the
        // cell bottom. foot clamps at each draw site with that site's own band
        // (`draw_underline` / `draw_styled_underline`): one thickness for a
        // single, dashed or dotted line, the full `thickness * 3` for the double
        // and curly styles, which have to fit a whole wave.
        let u_y = |band: i32| decor.underline_offset.min(m.cell_height - band);
        match style {
            UnderlineStyle::None => {}
            UnderlineStyle::Single => {
                self.fill(x, y + u_y(t), paint_w, t, color);
            }
            UnderlineStyle::Double => {
                // Two lines a gap apart; keep them inside the cell.
                let y0 = y + u_y(t * 3);
                self.fill(x, y0, paint_w, t, color);
                self.fill(x, y0 + t * 2, paint_w, t, color);
            }
            UnderlineStyle::Dotted => {
                self.draw_dots(x, y + u_y(t), m.cell_width, t, color);
            }
            UnderlineStyle::Dashed => {
                // Two dashes over the run, foot-style (`draw_styled_underline`): the
                // dash width is a CEILING third of the run width
                // (`dash_w = ceil_w/3 + (ceil_w%3 > 0)`), so when the width isn't a
                // multiple of 3 the dash is 1px wider than a floor third and the
                // second dash sits 2px further right.
                let dash = paint_w / 3 + i32::from(paint_w % 3 > 0);
                let dash_y = y + u_y(t);
                self.fill(x, dash_y, dash, t, color);
                self.fill(x + dash * 2, dash_y, dash, t, color);
            }
            UnderlineStyle::Curly => {
                self.draw_curl(x, y + u_y(t * 3), paint_w, t, color);
            }
        }
    }

    /// Draw foot's dotted underline across one cell, its dots' top row at `top`.
    /// Mirrors `draw_styled_underline`'s `UNDERLINE_DOTTED` arm: dots `t` square
    /// starting at the cell's left edge, which is what keeps them aligned cell to
    /// cell, over `cell_width` alone - foot reads that here and ignores `cols`, so
    /// a double-width cell is dotted across its left half.
    ///
    /// The pixels the dots leave over are spread round-robin across the gaps
    /// between them, so they fill the cell evenly. foot walks a `spacing[]` array
    /// a pixel at a time; the same distribution falls out of a divide and its
    /// remainder.
    pub fn draw_dots(&mut self, x: i32, top: i32, cell_width: i32, t: i32, color: u32) {
        // A dot and a gap of its own width take `2 * t`, so that is how many fit;
        // a cell too narrow for one still gets one.
        let per_cell = ((cell_width / t) / 2).max(1);
        // Floored at zero for that narrow cell, the case foot's
        // `while remaining > 0` walks straight past.
        let remaining = (cell_width - per_cell * 2 * t).max(0);
        // The first `extra_count` gaps take a pixel more than the rest.
        let base_extra = remaining / per_cell;
        let extra_count = remaining % per_cell;
        let mut dot_x = x;
        for i in 0..per_cell {
            self.fill(dot_x, top, t, t, color);
            let gap = t + base_extra + i32::from(i < extra_count);
            dot_x += t + gap;
        }
    }

    /// Draw foot's curl over a run `paint_w` wide, its `t * 3` band starting at
    /// row `top`. Mirrors `draw_styled_underline`'s `UNDERLINE_CURLY` arm: a pair
    /// of trapezoids running `bot` -> `top` -> `bot` across the run, both clipped
    /// by pixman to the band. Their edges are straight lines, so foot's curl is
    /// itself a triangle wave.
    ///
    /// What a trapezoid adds over a wave drawn a pixel per column is the stroke's
    /// extent. Its two edges are one line offset vertically, by an amount foot
    /// derives so the stroke measures `t` across the diagonal rather than straight
    /// down the column: the steeper the wave, the taller each column's run, until
    /// a steep enough one fills the band solid.
    ///
    /// Only the antialiasing is left to foot - pixman feathers the trapezoid
    /// edges, and `fill` has no coverage to feather with (port.rst:
    /// curly-underline).
    pub fn draw_curl(&mut self, x: i32, top: i32, paint_w: i32, t: i32, color: u32) {
        let band = t * 3;
        // Half the stroke's vertical extent, foot's `th`, combined as foot
        // combines its `th_2`, `bt_2` and `hx_2`: the squares of the thickness,
        // of the band's height (foot's `bot - top`), and of half the run's width.
        let th_2 = f64::from(t * t);
        let bt_2 = f64::from(band * band);
        let hx_2 = f64::from(paint_w * paint_w) / 4.0;
        let half_stroke = ((th_2 + th_2 * bt_2 / hx_2).sqrt() / 2.0).round() as i32;
        // The peak's column, foot's `half_x` (`x + ceil_w / 2.0`, which it
        // truncates to an int).
        let peak = paint_w / 2;
        // The rise, then the fall. Their spans are NOT equal for an odd run:
        // foot's second trapezoid runs `half_x` -> `full_x`, so the fall is a
        // column longer than the rise.
        for (span, away) in [(peak, -1), (paint_w - peak, 1)] {
            // `half_x` lands on `x` for a 1px run, leaving foot's first trapezoid
            // with both edges on the same vertical line: it has no area, and the
            // fall draws the column by itself.
            if span == 0 {
                continue;
            }
            // How far the trapezoid leans past the run at the end where it meets
            // `bot`, rounded up to a whole column. foot leaves that lean to the
            // cell clip rather than trimming it, so the columns are drawn here
            // too and `fill` clips them the same way.
            let over = (half_stroke * span + band - 1) / band;
            for dx in -over..paint_w + over {
                // Columns from the peak, signed positive in this segment's own
                // half. Read across the whole run rather than that half alone,
                // because foot bounds its trapezoids by the band and not by
                // `half_x`: each reaches a little way past the peak before the
                // band cuts it off.
                let from_peak = away * (dx - peak);
                // The wave's centre row, rounded to the nearest whole one -
                // `floor(n / span + 1/2)`, in integers. foot has no such
                // rounding: pixman spreads a line falling between two rows over
                // both of them.
                let mid = (2 * band * from_peak + span).div_euclid(2 * span);
                // Rows `mid - half_stroke .. mid + half_stroke`, less whatever
                // the band cuts, moved onto the buffer.
                let y0 = top + (mid - half_stroke).max(0);
                let y1 = top + (mid + half_stroke).min(band);
                if y0 < y1 {
                    self.fill(x + dx, y0, 1, y1 - y0, color);
                }
            }
        }
    }

    /// Blit a cell's rasterized glyphs in its foreground colour, alpha-blending
    /// over what's there, running the pen across them as foot's `render_cell`
    /// does. One glyph for an ordinary scalar; a combining cluster hands over its
    /// sub-glyphs (foot's per-glyph cluster loop, render.c) so a mono mark is
    /// tinted by the cell foreground while a colour glyph draws from its own
    /// pixels.
    ///
    /// An empty slice is a cell with no drawable glyph, and paints nothing.
    pub fn blit_glyphs(&mut self, glyphs: &[Glyph], cell: CellPaint) {
        let CellMetrics {
            cell_width,
            font_x_ofs,
            ..
        } = self.metrics;
        // foot's two `cell_cols` tests below (the combining pull-back, and
        // `pen_x += cell_cols > 1 ? term->cell_width : glyph->advance.x`) are one
        // decision: a wide cell steps its pen a column at a time, which lands a
        // mark on the base without the pull-back a single-column cell needs.
        let single_col = cell.cols == 1;
        let mut pen = 0;
        for (i, glyph) in glyphs.iter().enumerate() {
            // `horizontal-letter-offset` shifts the run's *first* glyph only
            // (foot's `letter_x_ofs = i == 0 ? term->font_x_ofs : 0`): the knob
            // moves the cell's ink as a whole, so a mark stays where shaping put
            // it over its base rather than being nudged a second time.
            let letter_x_ofs = if i == 0 { font_x_ofs } else { 0 };
            // A font *should* offset a combining mark back from the pen, which by
            // then sits after the base. Not every font does, and one that offsets
            // forward from zero would have its mark drawn over the next cell, so
            // draw it from a pen pulled back a cell (foot takes the cell width off
            // the glyph's own offset instead, which lands in the same place: `if
            // (i > 0 && glyph->x >= 0 && cell_cols == 1)`). Kiwari Mono's U+0301
            // is such a mark: zero advance, positive bearing, no GPOS.
            let mut pen_x = pen + letter_x_ofs;
            if i > 0 && glyph.left >= 0 && single_col {
                pen_x -= cell_width;
            }
            self.blit_glyph_image(glyph, cell, pen_x);
            pen += if single_col {
                glyph.advance
            } else {
                cell_width
            };
        }
    }

    /// Blit one already-rasterized [`Glyph`] into the buffer, alpha-blending over
    /// what's there.
    ///
    /// The glyph is bounded by [`Surface::clip`], which the caller has narrowed
    /// to the cell ([`Surface::set_cell_clip`]): a glyph may bleed at most **one
    /// cell to the right**, one in the last column is clipped at the grid edge
    /// rather than reaching into the margin, leftward overhang is clipped at the
    /// cell's left edge, and a glyph taller than its cell is clipped rather than
    /// spilling into the neighbouring row. Bounding the rightward bleed to one
    /// cell is what keeps the single-neighbour overflow pre-pass
    /// ([`Terminal::dirty_overflow_neighbors`]) sufficient.
    ///
    /// `pen_x` is the pen this glyph draws from, relative to the cell's left
    /// edge: foot's `pen_x + letter_x_ofs`, with the combining pull-back already
    /// taken off by [`Surface::blit_glyphs`]. The glyph's own bearing is added
    /// here. The clip stays at the cell origin regardless, so a shifted glyph is
    /// clipped exactly as foot clips it - a negative offset cannot draw into the
    /// left neighbour, which the right-only overflow pre-pass never repaints.
    ///
    /// [`Terminal::dirty_overflow_neighbors`]: crate::terminal::Terminal::dirty_overflow_neighbors
    pub fn blit_glyph_image(&mut self, glyph: &Glyph, cell: CellPaint, pen_x: i32) {
        // Hoisted: read for every pixel in the blend loop below.
        let width = self.width;
        let origin_y = self.origin_y;
        let CellMetrics { baseline, .. } = self.metrics;
        let CellPaint {
            x: cell_x,
            fg,
            hide_if_color,
            ..
        } = cell;
        let (fr, fg_, fb) = rgb(fg);
        let gx = cell_x + pen_x + glyph.left;
        let gy = origin_y + baseline - glyph.top;
        let gw = glyph.width as i32;

        // Blink off-phase hides colour glyphs (foot's render.c); the cell
        // background was already painted, so just skip the glyph.
        if hide_if_color && glyph.color {
            return;
        }

        // Pre-clip the loop bounds to the visible sub-rectangle - foot's pixman
        // composite fills only the clipped region - instead of testing every glyph
        // pixel against the clip box. `x`/`y` in the loop are glyph-local, so the
        // clipped rect is rebased off the pen; a glyph the clip drops entirely
        // paints nothing.
        let Some(r) = self.clipped(gx, gy, gw, glyph.height as i32) else {
            return;
        };
        let (x_min, x_max) = (r.x1 - gx, r.x2 - gx);
        let (y_min, y_max) = (r.y1 - gy, r.y2 - gy);
        // One destination slice and one source slice per row, composited by
        // `blend_row`: walking a row that way, rather than indexing each pixel
        // of the buffer and the bitmap by hand, takes the per-pixel bounds
        // checks out of the loop that is the largest single cost of a text
        // frame.
        let span = (x_max - x_min) as usize;
        let ink = [fb as u8, fg_ as u8, fr as u8];
        for y in y_min..y_max {
            // `- origin_y`: frame coordinates onto the band's own rows.
            let start = ((gy + y - origin_y) * width + gx + x_min) as usize;
            let dst = &mut self.buf[start..start + span];
            let s = (y * gw + x_min) as usize;
            if glyph.color {
                // RGBA colour bitmap (emoji): its own colour through its
                // straight alpha; the cell `fg` is ignored. The bitmap's
                // channels run R, G, B, A where the buffer's run B, G, R, A.
                let src = glyph.data[s * 4..(s + span) * 4].as_chunks::<4>().0;
                blend_row(dst, src.iter().map(|p| (p[3], [p[2], p[1], p[0]])));
            } else {
                // 8-bit coverage: the cell foreground through the glyph's alpha.
                blend_row(dst, glyph.data[s..s + span].iter().map(move |&a| (a, ink)));
            }
        }
    }
}
