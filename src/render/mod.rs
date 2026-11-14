//! Software renderer: blit the terminal grid into an ARGB8888 shm buffer.
//!
//! Replaces foot's pixman-based `render.c` with a straightforward CPU blit of
//! `swash`-rasterized glyphs. Colours are resolved against the xterm 256-colour
//! palette. The buffer is `Argb8888` (little-endian `0xAARRGGBB`, bytes
//! `[B, G, R, A]`), matching `window.rs`.
//!
//! Split by responsibility: [`color`] resolves colours, [`scratch`] holds the
//! reused per-frame buffers, [`painted`] the record of what each cell shows,
//! [`row`] the frame loop, [`surface`] the drawing primitives and [`pixels`] the
//! raw ARGB packing. This module only declares and re-exports them.

mod color;
mod gpu;
mod painted;
mod pixels;
mod row;
mod scratch;
mod surface;
mod workers;

pub use color::Palette;
pub use gpu::GpuRenderer;
pub use painted::PaintedCells;
pub use pixels::{argb_pixel, fill_rect, flash_color_alpha, flash_overlay};
pub use row::render;
pub use row::render_full_to;
pub use scratch::RenderScratch;
pub use workers::{Task, Workers};

// Internal wiring between the submodules. Plain `use` (not a re-export): these
// names are reached from a sibling as `super::X`, which a child module may do,
// but nothing outside `render` sees them.
use crate::font::{Decorations, Glyph};
use crate::terminal::UnderlineStyle;

use color::{
    URL_COLOR, URL_STYLE, beam_cursor_thickness, cursor_colors_for_cell, dim_toward_black,
    glyph_char, hollow_thickness, selection_colors, underline_cursor_override,
};
use painted::{
    PaintColors, Painted, PaintedRow, Stop, WholeRow, cursor_col_on, mark_reached, reached_into,
    shown_cursor, spare_run,
};
use pixels::{blend_row, rgb};
use row::{FrameCtx, NOT_ON_SCREEN, paint_row};
use surface::{CellPaint, Surface, glyph_run_width};

/// The drawing calls one row's paint makes. Implemented by the CPU [`Surface`]
/// (the fallback) and by the GPU painter, so [`row::paint_row_with`] carries
/// every cell rule - overflow, cursor, decorations, blink - to either backend
/// unchanged.
pub trait RowPainter {
    /// Confine following draws to the cell; returns foot's `render_width`.
    fn set_cell_clip(&mut self, cell: CellPaint, glyph_width: i32) -> i32;
    fn clear_clip(&mut self);
    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32);
    fn blit_glyphs(&mut self, glyphs: &[Glyph], cell: CellPaint);
    /// The absolute y of the row being painted and the metrics its cells use.
    /// The CPU surface takes both when it is constructed for a row; the GPU
    /// painter is one long-lived object, so the row loop hands them over here.
    fn begin_row(&mut self, _y: i32, _metrics: crate::font::CellMetrics) {}
    fn origin_y(&self) -> i32;
    fn metrics(&self) -> crate::font::CellMetrics;

    /// Draw a rectangle outline `t` pixels thick (the hollow cursor). Mirrors
    /// foot's `draw_hollow_block`: four edge fills, the corners covered twice;
    /// `t` is `roundf(scale)` so the border thickens on HiDPI (1px at 1x).
    ///
    /// Shared geometry: both backends only supply [`RowPainter::fill`], so a
    /// cursor, underline or strikeout cannot drift between them.
    fn draw_outline(&mut self, cell: CellPaint, t: i32, color: u32) {
        let m = self.metrics();
        let (x, y) = (cell.x, self.origin_y());
        let paint_w = cell.width(m);
        let h = m.cell_height;
        self.fill(x, y, paint_w, t, color); // top
        self.fill(x, y + h - t, paint_w, t, color); // bottom
        self.fill(x, y, t, h, color); // left
        self.fill(x + paint_w - t, y, t, h, color); // right
    }

    /// Draw a strikeout across a cell, in the colour the caller passes - the cell
    /// foreground, as foot's `render_cell` passes it to `draw_strikeout`.
    fn draw_strikeout(&mut self, cell: CellPaint, decor: Decorations, color: u32) {
        self.fill(
            cell.x,
            self.origin_y() + decor.strikethrough_y,
            cell.width(self.metrics()),
            decor.strikethrough_thickness,
            color,
        );
    }

    /// Draw a styled underline across a cell. Mirrors foot's
    /// `draw_styled_underline` (single/double/dotted/dashed/curly).
    fn draw_underline(
        &mut self,
        style: UnderlineStyle,
        cell: CellPaint,
        decor: Decorations,
        color: u32,
    ) {
        let m = self.metrics();
        let (x, y) = (cell.x, self.origin_y());
        let paint_w = cell.width(m);
        debug_assert!(paint_w >= 1);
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
                let y0 = y + u_y(t * 3);
                self.fill(x, y0, paint_w, t, color);
                self.fill(x, y0 + t * 2, paint_w, t, color);
            }
            UnderlineStyle::Dotted => {
                self.draw_dots(x, y + u_y(t), m.cell_width, t, color);
            }
            UnderlineStyle::Dashed => {
                // Two dashes over the run, foot-style: the dash width is a
                // CEILING third of the run width, so when the width is not a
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
    /// Dots `t` square starting at the cell's left edge, which is what keeps them
    /// aligned cell to cell, over `cell_width` alone - foot reads that here and
    /// ignores `cols`, so a double-width cell is dotted across its left half.
    fn draw_dots(&mut self, x: i32, top: i32, cell_width: i32, t: i32, color: u32) {
        let per_cell = ((cell_width / t) / 2).max(1);
        let remaining = (cell_width - per_cell * 2 * t).max(0);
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
    /// row `top`. A pair of trapezoids running `bot` -> `top` -> `bot` across the
    /// run, both clipped to the band; their edges are straight lines, so foot's
    /// curl is itself a triangle wave.
    fn draw_curl(&mut self, x: i32, top: i32, paint_w: i32, t: i32, color: u32) {
        let band = t * 3;
        let th_2 = f64::from(t * t);
        let bt_2 = f64::from(band * band);
        let hx_2 = f64::from(paint_w * paint_w) / 4.0;
        let half_stroke = ((th_2 + th_2 * bt_2 / hx_2).sqrt() / 2.0).round() as i32;
        let peak = paint_w / 2;
        for (span, away) in [(peak, -1), (paint_w - peak, 1)] {
            if span == 0 {
                continue;
            }
            let over = (half_stroke * span + band - 1) / band;
            for dx in -over..paint_w + over {
                let from_peak = away * (dx - peak);
                let mid = (2 * band * from_peak + span).div_euclid(2 * span);
                let y0 = top + (mid - half_stroke).max(0);
                let y1 = top + (mid + half_stroke).min(band);
                if y0 < y1 {
                    self.fill(x + dx, y0, 1, y1 - y0, color);
                }
            }
        }
    }
}

// The in-tree tests pull these through `use super::*`, as they did when this
// module imported them itself; the submodules reach them directly. Test-only, so
// a plain build does not carry unused re-exports.
#[cfg(test)]
pub use crate::font::{Font, pt_to_px};
#[cfg(test)]
pub use crate::region::BoxI;
#[cfg(test)]
pub use crate::terminal::{Attributes, CELL_SPACER, ColorSource};
#[cfg(test)]
pub use color::{BEAM_THICKNESS_PT, CURSOR_UNDERLINE_THICKNESS_PT, blend_towards};

#[cfg(test)]
#[path = "../render_tests.rs"]
mod tests;
