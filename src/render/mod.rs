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
mod painted;
mod pixels;
mod row;
mod scratch;
mod surface;
mod workers;

pub use color::Palette;
pub use painted::PaintedCells;
pub use pixels::{argb_pixel, fill_rect, flash_overlay};
pub use row::render;
pub use scratch::RenderScratch;
pub use workers::{Task, Workers};

// Internal wiring between the submodules. Plain `use` (not a re-export): these
// names are reached from a sibling as `super::X`, which a child module may do,
// but nothing outside `render` sees them.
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

// The in-tree tests pull these through `use super::*`, as they did when this
// module imported them itself; the submodules reach them directly. Test-only, so
// a plain build does not carry unused re-exports.
#[cfg(test)]
pub use crate::font::{Font, Glyph, pt_to_px};
#[cfg(test)]
pub use crate::region::BoxI;
#[cfg(test)]
pub use crate::terminal::{Attributes, CELL_SPACER, ColorSource, UnderlineStyle};
#[cfg(test)]
pub use color::{BEAM_THICKNESS_PT, CURSOR_UNDERLINE_THICKNESS_PT, blend_towards};

#[cfg(test)]
#[path = "../render_tests.rs"]
mod tests;
