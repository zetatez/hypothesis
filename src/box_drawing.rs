// SPDX-License-Identifier: MIT

//! Cell-exact glyphs for the box-drawing and block-element code points, braille,
//! and the sextants, wedges and octants of "Symbols for Legacy Computing", drawn
//! here rather than taken from the font: a port of foot's `box-drawing.c`
//! (port.rst: `box-drawing-rasterizer`).
//!
//! A font's own glyphs for these seldom fit the cell. In most monospace fonts
//! at most sizes a `U+2500` runs a pixel or more past its advance, so that
//! lines meet across cell borders without a seam, and one that stops short
//! leaves a gap. Drawn here, every glyph is exactly the cell's size, which is
//! what foot means by `box-drawings-uses-font-glyphs` being off: lines span the
//! cell and no more, with no antialiasing dimming their ends. It is also what
//! lets the painted-cell record leave a row of them alone when the row is
//! written again as it was (`render::PaintedCells`): a paint that bled into its
//! neighbour is never spared, so a full-width rule in a font whose glyph
//! overhangs was repainted whole on every rewrite.
//!
//! foot draws into a pixman image, `a1` for a font rendered without
//! antialiasing and `a8` otherwise; ST/RS antialiases every glyph, so the
//! buffer here is always 8-bit coverage, and the `a1` paths - the shades'
//! checker patterns, the arcs drawn without supersampling - set full-coverage
//! pixels in it, which is what their 1-bit image composites to. The pixman
//! primitives foot draws with are written out: a box fill, and for the
//! diagonals and wedges a rasterizer sampling the grid pixman samples an 8-bit
//! mask's edges on ([`rasterize`]).

use crate::font::{CellMetrics, Glyph};

/// The code points drawn here, foot's `GLYPH_*_FIRST`/`_LAST` (terminal.h):
/// the font keeps a glyph slot for each ([`crate::font::Font::custom_glyph`]).
pub const BOX_DRAWING_FIRST: u32 = 0x2500;
pub const BOX_DRAWING_LAST: u32 = 0x259f;
pub const BRAILLE_FIRST: u32 = 0x2800;
pub const BRAILLE_LAST: u32 = 0x28ff;
/// Unicode 16 "Symbols for Legacy Computing Supplement"; the block runs on to
/// U+1CEAF.
pub const OCTANTS_FIRST: u32 = 0x1cd00;
pub const OCTANTS_LAST: u32 = 0x1cde5;
/// Unicode 13 "Symbols for Legacy Computing"; the block runs on to U+1FBF9.
pub const LEGACY_FIRST: u32 = 0x1fb00;
pub const LEGACY_LAST: u32 = 0x1fb9b;

/// foot's `tweak.box-drawing-base-thickness`, in points: what a LIGHT line is
/// thick before the cell's size scales it ([`glyph`]).
const BASE_THICKNESS_PT: f32 = match crate::defaults::resolve().box_drawing_base_thickness {
    Some(pt) => pt,
    None => 0.04,
};

/// foot's `tweak.box-drawing-solid-shades`: the shades (U+2591..U+2593) as
/// solid blocks of a lightened foreground, rather than checker patterns of the
/// foreground as it is.
const SOLID_SHADES: bool = match crate::defaults::resolve().box_drawing_solid_shades {
    Some(on) => on,
    None => true,
};

/// foot's `enum thickness`: the index of a line weight in [`Buf::thickness`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Thick {
    Light = 0,
    Heavy = 1,
}

/// The glyph being drawn, foot's `struct buf`: 8-bit coverage, `width *
/// height`, row-major with no padding (the stride a [`Glyph`] is read by).
struct Buf {
    data: Vec<u8>,
    width: i32,
    height: i32,
    solid_shades: bool,
    /// By [`Thick`].
    thickness: [i32; 2],
    /// For octants, sextants and wedges: where the left half ends and the
    /// right begins, which overlap when the width is odd.
    x_halfs: [i32; 2],
    /// Where the first third ends and the second begins, and where the second
    /// ends and the last begins.
    y_thirds: [i32; 2],
    /// For octants.
    y_quads: [i32; 3],
}

impl Buf {
    /// A blank buffer of `width` by `height`, sized up for the cell as foot's
    /// `box_drawing` sizes its: `base_thickness` is the LIGHT line's.
    fn new(width: i32, height: i32, base_thickness: i32, solid_shades: bool) -> Self {
        let y_thirds = match height % 3 {
            0 => [height / 3, 2 * height / 3],
            1 => [height / 3, 2 * height / 3 + 1],
            _ => {
                let first = height / 3 + 1;
                [first, first + height / 3]
            }
        };
        // foot switches on `height % 4` here too, and every arm computes the
        // same quarters (marked TODO there).
        let y_quads = [height / 4, height / 2, 3 * height / 4];
        Self {
            data: vec![0; (width * height) as usize],
            width,
            height,
            solid_shades,
            thickness: [
                thickness(base_thickness, Thick::Light),
                thickness(base_thickness, Thick::Heavy),
            ],
            // Overlap when the width is odd.
            x_halfs: [
                // Endpoint of the first half.
                round(f64::from(width) / 2.0),
                // Start point of the second half.
                width / 2,
            ],
            y_thirds,
            y_quads,
        }
    }

    fn thickness(&self, thick: Thick) -> i32 {
        self.thickness[thick as usize]
    }

    /// foot's `pixman_image_fill_boxes(PIXMAN_OP_SRC, ..)` of one box, clamped
    /// to the buffer: every pixel of it set to `value`.
    fn fill(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, value: u8) {
        let x1 = x1.clamp(0, self.width);
        let x2 = x2.clamp(0, self.width);
        let y1 = y1.clamp(0, self.height);
        let y2 = y2.clamp(0, self.height);
        if x1 >= x2 {
            return;
        }
        for y in y1..y2 {
            let row = (y * self.width) as usize;
            self.data[row + x1 as usize..row + x2 as usize].fill(value);
        }
    }

    fn hline(&mut self, x1: i32, x2: i32, y: i32, thick: i32) {
        self.fill(x1, y, x2, y + thick, 0xff);
    }

    fn vline(&mut self, y1: i32, y2: i32, x: i32, thick: i32) {
        self.fill(x, y1, x + thick, y2, 0xff);
    }

    fn rect(&mut self, x1: i32, y1: i32, x2: i32, y2: i32) {
        self.fill(x1, y1, x2, y2, 0xff);
    }

    fn hline_middle(&mut self, thick: Thick) {
        let thick = self.thickness(thick);
        self.hline(0, self.width, (self.height - thick) / 2, thick);
    }

    fn hline_middle_left_mixed(&mut self, vthick: Thick, hthick: Thick) {
        let vthick = self.thickness(vthick);
        let hthick = self.thickness(hthick);
        self.hline(
            0,
            i32::midpoint(self.width, vthick),
            (self.height - hthick) / 2,
            hthick,
        );
    }

    fn hline_middle_left(&mut self, thick: Thick) {
        self.hline_middle_left_mixed(thick, thick);
    }

    fn hline_middle_right_mixed(&mut self, vthick: Thick, hthick: Thick) {
        let vthick = self.thickness(vthick);
        let hthick = self.thickness(hthick);
        self.hline(
            (self.width - vthick) / 2,
            self.width,
            (self.height - hthick) / 2,
            hthick,
        );
    }

    fn hline_middle_right(&mut self, thick: Thick) {
        self.hline_middle_right_mixed(thick, thick);
    }

    fn vline_middle(&mut self, thick: Thick) {
        let thick = self.thickness(thick);
        self.vline(0, self.height, (self.width - thick) / 2, thick);
    }

    fn vline_middle_up_mixed(&mut self, vthick: Thick, hthick: Thick) {
        let vthick = self.thickness(vthick);
        let hthick = self.thickness(hthick);
        self.vline(
            0,
            i32::midpoint(self.height, hthick),
            (self.width - vthick) / 2,
            vthick,
        );
    }

    fn vline_middle_up(&mut self, thick: Thick) {
        self.vline_middle_up_mixed(thick, thick);
    }

    fn vline_middle_down_mixed(&mut self, vthick: Thick, hthick: Thick) {
        let vthick = self.thickness(vthick);
        let hthick = self.thickness(hthick);
        self.vline(
            (self.height - hthick) / 2,
            self.height,
            (self.width - vthick) / 2,
            vthick,
        );
    }

    fn vline_middle_down(&mut self, thick: Thick) {
        self.vline_middle_down_mixed(thick, thick);
    }
}

/// foot's `_thickness`: a HEAVY line is three LIGHT ones.
fn thickness(base_thickness: i32, thick: Thick) -> i32 {
    let multiplier = thick as i32 * 2 + 1;
    debug_assert!(base_thickness >= 1);
    debug_assert!(matches!(
        (thick, multiplier),
        (Thick::Light, 1) | (Thick::Heavy, 3)
    ));
    base_thickness * multiplier
}

/// C's `round`, to the integer it is used as: half away from zero.
fn round(v: f64) -> i32 {
    v.round() as i32
}

/// How coverage rasterized onto the buffer combines with what it holds.
#[derive(Clone, Copy)]
enum Op {
    /// pixman's `pixman_rasterize_trapezoid`: added, saturating.
    Add,
    /// `PIXMAN_OP_OVER` of a white source through the coverage as its mask.
    Over,
}

/// Rasterize the shape `inside` tells apart, point by point, onto the buffer
/// under `op`. The points are pixman's for an 8-bit mask (`pixman-edge.c`,
/// `N_Y_FRAC(8)` by `N_X_FRAC(8)`): 15 rows of 17 a pixel, at the centres of
/// the sub-cells, each a 255th of the pixel's coverage. The shape's edges can
/// fall a level off pixman's exact spans at a pixel; nothing here depends on
/// that.
fn rasterize(buf: &mut Buf, op: Op, inside: impl Fn(f64, f64) -> bool) {
    const Y_SAMPLES: i32 = 15;
    const X_SAMPLES: i32 = 17;
    for py in 0..buf.height {
        for px in 0..buf.width {
            let mut hits: u32 = 0;
            for i in 0..Y_SAMPLES {
                let y = f64::from(py) + (f64::from(i) + 0.5) / f64::from(Y_SAMPLES);
                for j in 0..X_SAMPLES {
                    let x = f64::from(px) + (f64::from(j) + 0.5) / f64::from(X_SAMPLES);
                    hits += u32::from(inside(x, y));
                }
            }
            let coverage = hits as u8;
            let dst = &mut buf.data[(py * buf.width + px) as usize];
            *dst = match op {
                Op::Add => dst.saturating_add(coverage),
                Op::Over => {
                    let kept = (u32::from(*dst) * (255 - hits) + 127) / 255;
                    (hits + kept) as u8
                }
            };
        }
    }
}

/// pixman's `pixman_rasterize_trapezoid`: the trapezoid between the scanlines
/// `top` and `bottom`, its left edge the line through `left` and its right the
/// line through `right`, each given as two points, added to the buffer.
fn rasterize_trapezoid(
    buf: &mut Buf,
    top: f64,
    bottom: f64,
    left: [(f64, f64); 2],
    right: [(f64, f64); 2],
) {
    // The edge's x at `y`.
    let at = |edge: [(f64, f64); 2], y: f64| {
        let [(x1, y1), (x2, y2)] = edge;
        x1 + (x2 - x1) * (y - y1) / (y2 - y1)
    };
    rasterize(buf, Op::Add, |x, y| {
        y >= top && y < bottom && x >= at(left, y) && x < at(right, y)
    });
}

/// pixman's `pixman_composite_triangles(PIXMAN_OP_OVER, white, ..)` of one
/// triangle: its coverage composited over the buffer.
//
// The edge function as written: a fused multiply-add gains nothing a sample
// could tell.
#[allow(clippy::suboptimal_flops)]
fn composite_triangle(buf: &mut Buf, p1: (i32, i32), p2: (i32, i32), p3: (i32, i32)) {
    let p = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    let (a, b, c) = (p(p1), p(p2), p(p3));
    // Which side of the directed edge `from -> to` the point lies, by sign.
    let side = |from: (f64, f64), to: (f64, f64), x: f64, y: f64| {
        (to.0 - from.0) * (y - from.1) - (to.1 - from.1) * (x - from.0)
    };
    rasterize(buf, Op::Over, |x, y| {
        let (d1, d2, d3) = (side(a, b, x, y), side(b, c, x, y), side(c, a, x, y));
        let negative = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
        let positive = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
        !(negative && positive)
    });
}

/// foot's `draw_box_drawings_dash_horizontal`: `count` dashes of `thick`
/// across the cell, `gap` apart, the leftover width shared between them.
fn draw_box_drawings_dash_horizontal(buf: &mut Buf, count: i32, thick: i32, mut gap: i32) {
    let width = buf.width;
    let height = buf.height;

    debug_assert!((2..=4).contains(&count));
    let gap_count = count - 1;

    let mut dash_width = (width - (gap_count * gap)) / count;
    while dash_width <= 0 && gap > 1 {
        gap -= 1;
        dash_width = (width - (gap_count * gap)) / count;
    }

    if dash_width <= 0 {
        buf.hline_middle(Thick::Light);
        return;
    }

    debug_assert!(count * dash_width + gap_count * gap <= width);

    let remaining = width - count * dash_width - gap_count * gap;

    let mut x = [0; 4];
    let mut w = [dash_width; 4];

    x[0] = 0;

    x[1] = x[0] + w[0] + gap;
    if count == 2 {
        w[1] = width - x[1];
    } else if count == 3 {
        w[1] += remaining;
    } else {
        w[1] += remaining / 2;
    }

    if count >= 3 {
        x[2] = x[1] + w[1] + gap;
        if count == 3 {
            w[2] = width - x[2];
        } else {
            w[2] += remaining - remaining / 2;
        }
    }

    if count >= 4 {
        x[3] = x[2] + w[2] + gap;
        w[3] = width - x[3];
    }

    buf.hline(x[0], x[0] + w[0], (height - thick) / 2, thick);
    buf.hline(x[1], x[1] + w[1], (height - thick) / 2, thick);
    if count >= 3 {
        buf.hline(x[2], x[2] + w[2], (height - thick) / 2, thick);
    }
    if count >= 4 {
        buf.hline(x[3], x[3] + w[3], (height - thick) / 2, thick);
    }
}

/// foot's `draw_box_drawings_dash_vertical`: the dashes down the cell.
fn draw_box_drawings_dash_vertical(buf: &mut Buf, count: i32, thick: i32, mut gap: i32) {
    let width = buf.width;
    let height = buf.height;

    debug_assert!((2..=4).contains(&count));
    let gap_count = count - 1;

    let mut dash_height = (height - (gap_count * gap)) / count;
    while dash_height <= 0 && gap > 1 {
        gap -= 1;
        dash_height = (height - (gap_count * gap)) / count;
    }

    if dash_height <= 0 {
        buf.vline_middle(Thick::Light);
        return;
    }

    debug_assert!(count * dash_height + gap_count * gap <= height);

    let remaining = height - count * dash_height - gap_count * gap;

    let mut y = [0; 4];
    let mut h = [dash_height; 4];

    y[0] = 0;

    y[1] = y[0] + h[0] + gap;
    if count == 2 {
        h[1] = height - y[1];
    } else if count == 3 {
        h[1] += remaining;
    } else {
        h[1] += remaining / 2;
    }

    if count >= 3 {
        y[2] = y[1] + h[1] + gap;
        if count == 3 {
            h[2] = height - y[2];
        } else {
            h[2] += remaining - remaining / 2;
        }
    }

    if count >= 4 {
        y[3] = y[2] + h[2] + gap;
        h[3] = height - y[3];
    }

    buf.vline(y[0], y[0] + h[0], (width - thick) / 2, thick);
    buf.vline(y[1], y[1] + h[1], (width - thick) / 2, thick);
    if count >= 3 {
        buf.vline(y[2], y[2] + h[2], (width - thick) / 2, thick);
    }
    if count >= 4 {
        buf.vline(y[3], y[3] + h[3], (width - thick) / 2, thick);
    }
}

fn draw_box_drawings_light_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
}

fn draw_box_drawings_heavy_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
}

fn draw_box_drawings_light_vertical(buf: &mut Buf) {
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_heavy_vertical(buf: &mut Buf) {
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_light_triple_dash_horizontal(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Light), buf.thickness(Thick::Light));
    draw_box_drawings_dash_horizontal(buf, 3, thick, gap);
}

fn draw_box_drawings_heavy_triple_dash_horizontal(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Heavy), buf.thickness(Thick::Light));
    draw_box_drawings_dash_horizontal(buf, 3, thick, gap);
}

fn draw_box_drawings_light_triple_dash_vertical(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Light), buf.thickness(Thick::Heavy));
    draw_box_drawings_dash_vertical(buf, 3, thick, gap);
}

fn draw_box_drawings_heavy_triple_dash_vertical(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Heavy), buf.thickness(Thick::Heavy));
    draw_box_drawings_dash_vertical(buf, 3, thick, gap);
}

fn draw_box_drawings_light_quadruple_dash_horizontal(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Light), buf.thickness(Thick::Light));
    draw_box_drawings_dash_horizontal(buf, 4, thick, gap);
}

fn draw_box_drawings_heavy_quadruple_dash_horizontal(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Heavy), buf.thickness(Thick::Light));
    draw_box_drawings_dash_horizontal(buf, 4, thick, gap);
}

fn draw_box_drawings_light_quadruple_dash_vertical(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Light), buf.thickness(Thick::Light));
    draw_box_drawings_dash_vertical(buf, 4, thick, gap);
}

fn draw_box_drawings_heavy_quadruple_dash_vertical(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Heavy), buf.thickness(Thick::Light));
    draw_box_drawings_dash_vertical(buf, 4, thick, gap);
}

fn draw_box_drawings_light_down_and_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_light_and_right_heavy(buf: &mut Buf) {
    buf.hline_middle_right_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_heavy_and_right_light(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_down_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_heavy_down_and_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_light_down_and_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_light_and_left_heavy(buf: &mut Buf) {
    buf.hline_middle_left_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_heavy_and_left_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle_down_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_heavy_down_and_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_light_up_and_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_up_light_and_right_heavy(buf: &mut Buf) {
    buf.hline_middle_right_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_up_heavy_and_right_light(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_heavy_up_and_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
}

fn draw_box_drawings_light_up_and_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_up_light_and_left_heavy(buf: &mut Buf) {
    buf.hline_middle_left_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_up_heavy_and_left_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle_up_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_heavy_up_and_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
}

fn draw_box_drawings_light_vertical_and_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_vertical_light_and_right_heavy(buf: &mut Buf) {
    buf.hline_middle_right_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_up_heavy_and_right_down_light(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up_mixed(Thick::Heavy, Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_heavy_and_right_up_light(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_vertical_heavy_and_right_light(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_down_light_and_right_up_heavy(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_up_light_and_right_down_heavy(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_heavy_vertical_and_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_light_vertical_and_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_vertical_light_and_left_heavy(buf: &mut Buf) {
    buf.hline_middle_left_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_up_heavy_and_left_down_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle_up_mixed(Thick::Heavy, Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_heavy_and_left_up_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_vertical_heavy_and_left_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_down_light_and_left_up_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_up_light_and_left_down_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_heavy_vertical_and_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_light_down_and_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_left_heavy_and_right_down_light(buf: &mut Buf) {
    buf.hline_middle_left_mixed(Thick::Light, Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_right_heavy_and_left_down_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_light_and_horizontal_heavy(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_heavy_and_horizontal_light(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle_down_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_right_light_and_left_down_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_left_light_and_right_down_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_heavy_down_and_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_light_up_and_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_left_heavy_and_right_up_light(buf: &mut Buf) {
    buf.hline_middle_left_mixed(Thick::Light, Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_right_heavy_and_left_up_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_up_light_and_horizontal_heavy(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_up_heavy_and_horizontal_light(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle_up_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_right_light_and_left_up_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up(Thick::Heavy);
}

fn draw_box_drawings_left_light_and_right_up_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
}

fn draw_box_drawings_heavy_up_and_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
}

fn draw_box_drawings_light_vertical_and_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_left_heavy_and_right_vertical_light(buf: &mut Buf) {
    buf.hline_middle_left_mixed(Thick::Light, Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_right_heavy_and_left_vertical_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right_mixed(Thick::Light, Thick::Heavy);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_vertical_light_and_horizontal_heavy(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle(Thick::Light);
}

fn draw_box_drawings_up_heavy_and_down_horizontal_light(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle_up_mixed(Thick::Heavy, Thick::Light);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_down_heavy_and_up_horizontal_light(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down_mixed(Thick::Heavy, Thick::Light);
}

fn draw_box_drawings_vertical_heavy_and_horizontal_light(buf: &mut Buf) {
    buf.hline_middle(Thick::Light);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_left_up_heavy_and_right_down_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_right_up_heavy_and_left_down_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_left_down_heavy_and_right_up_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_right_down_heavy_and_left_up_light(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_down_light_and_up_horizontal_heavy(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle_up(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_up_light_and_down_horizontal_heavy(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_right_light_and_left_vertical_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_left_light_and_right_vertical_heavy(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right(Thick::Heavy);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_heavy_vertical_and_horizontal(buf: &mut Buf) {
    buf.hline_middle(Thick::Heavy);
    buf.vline_middle(Thick::Heavy);
}

fn draw_box_drawings_light_double_dash_horizontal(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Light), buf.thickness(Thick::Light));
    draw_box_drawings_dash_horizontal(buf, 2, thick, gap);
}

fn draw_box_drawings_heavy_double_dash_horizontal(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Heavy), buf.thickness(Thick::Light));
    draw_box_drawings_dash_horizontal(buf, 2, thick, gap);
}

fn draw_box_drawings_light_double_dash_vertical(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Light), buf.thickness(Thick::Heavy));
    draw_box_drawings_dash_vertical(buf, 2, thick, gap);
}

fn draw_box_drawings_heavy_double_dash_vertical(buf: &mut Buf) {
    let (thick, gap) = (buf.thickness(Thick::Heavy), buf.thickness(Thick::Heavy));
    draw_box_drawings_dash_vertical(buf, 2, thick, gap);
}

fn draw_box_drawings_double_horizontal(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let mid = (buf.height - thick * 3) / 2;

    buf.hline(0, buf.width, mid, thick);
    buf.hline(0, buf.width, mid + 2 * thick, thick);
}

fn draw_box_drawings_double_vertical(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let mid = (buf.width - thick * 3) / 2;

    buf.vline(0, buf.height, mid, thick);
    buf.vline(0, buf.height, mid + 2 * thick, thick);
}

fn draw_box_drawings_down_single_and_right_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick) / 2;

    buf.vline_middle_down(Thick::Light);

    buf.hline(vmid, buf.width, hmid, thick);
    buf.hline(vmid, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_down_double_and_right_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle_right(Thick::Light);

    buf.vline(hmid, buf.height, vmid, thick);
    buf.vline(hmid, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_down_and_right(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(hmid, buf.height, vmid, thick);
    buf.vline(hmid + 2 * thick, buf.height, vmid + 2 * thick, thick);

    buf.hline(vmid, buf.width, hmid, thick);
    buf.hline(vmid + 2 * thick, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_down_single_and_left_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = i32::midpoint(buf.width, thick);

    buf.vline_middle_down(Thick::Light);

    buf.hline(0, vmid, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
}

fn draw_box_drawings_down_double_and_left_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle_left(Thick::Light);

    buf.vline(hmid, buf.height, vmid, thick);
    buf.vline(hmid, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_down_and_left(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(hmid + 2 * thick, buf.height, vmid, thick);
    buf.vline(hmid, buf.height, vmid + 2 * thick, thick);

    buf.hline(0, vmid + 2 * thick, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
}

fn draw_box_drawings_up_single_and_right_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick) / 2;

    buf.vline_middle_up(Thick::Light);

    buf.hline(vmid, buf.width, hmid, thick);
    buf.hline(vmid, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_up_double_and_right_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = i32::midpoint(buf.height, thick);
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle_right(Thick::Light);

    buf.vline(0, hmid, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_up_and_right(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(0, hmid + 2 * thick, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);

    buf.hline(vmid + 2 * thick, buf.width, hmid, thick);
    buf.hline(vmid, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_up_single_and_left_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = i32::midpoint(buf.width, thick);

    buf.vline_middle_up(Thick::Light);

    buf.hline(0, vmid, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
}

fn draw_box_drawings_up_double_and_left_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = i32::midpoint(buf.height, thick);
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle_left(Thick::Light);

    buf.vline(0, hmid, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_up_and_left(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(0, hmid + thick, vmid, thick);
    buf.vline(0, hmid + 2 * thick + thick, vmid + 2 * thick, thick);

    buf.hline(0, vmid, hmid, thick);
    buf.hline(0, vmid + 2 * thick, hmid + 2 * thick, thick);
}

fn draw_box_drawings_vertical_single_and_right_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick) / 2;

    buf.vline_middle(Thick::Light);

    buf.hline(vmid, buf.width, hmid, thick);
    buf.hline(vmid, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_vertical_double_and_right_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline(vmid + 2 * thick, buf.width, (buf.height - thick) / 2, thick);

    buf.vline(0, buf.height, vmid, thick);
    buf.vline(0, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_vertical_and_right(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(0, buf.height, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);
    buf.vline(hmid + 2 * thick, buf.height, vmid + 2 * thick, thick);

    buf.hline(vmid + 2 * thick, buf.width, hmid, thick);
    buf.hline(vmid + 2 * thick, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_vertical_single_and_left_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = i32::midpoint(buf.width, thick);

    buf.vline_middle(Thick::Light);

    buf.hline(0, vmid, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
}

fn draw_box_drawings_vertical_double_and_left_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline(0, vmid, (buf.height - thick) / 2, thick);

    buf.vline(0, buf.height, vmid, thick);
    buf.vline(0, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_vertical_and_left(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(0, buf.height, vmid + 2 * thick, thick);
    buf.vline(0, hmid, vmid, thick);
    buf.vline(hmid + 2 * thick, buf.height, vmid, thick);

    buf.hline(0, vmid + thick, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
}

fn draw_box_drawings_down_single_and_horizontal_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;

    buf.vline(hmid + 2 * thick, buf.height, (buf.width - thick) / 2, thick);

    buf.hline(0, buf.width, hmid, thick);
    buf.hline(0, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_down_double_and_horizontal_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle(Thick::Light);

    buf.vline(hmid, buf.height, vmid, thick);
    buf.vline(hmid, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_down_and_horizontal(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline(0, buf.width, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
    buf.hline(vmid + 2 * thick, buf.width, hmid + 2 * thick, thick);

    buf.vline(hmid + 2 * thick, buf.height, vmid, thick);
    buf.vline(hmid + 2 * thick, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_up_single_and_horizontal_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick) / 2;

    buf.vline(0, hmid, vmid, thick);

    buf.hline(0, buf.width, hmid, thick);
    buf.hline(0, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_up_double_and_horizontal_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle(Thick::Light);

    buf.vline(0, hmid, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_up_and_horizontal(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.vline(0, hmid, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);

    buf.hline(0, vmid + thick, hmid, thick);
    buf.hline(vmid + 2 * thick, buf.width, hmid, thick);
    buf.hline(0, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_vertical_single_and_horizontal_double(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;

    buf.vline_middle(Thick::Light);

    buf.hline(0, buf.width, hmid, thick);
    buf.hline(0, buf.width, hmid + 2 * thick, thick);
}

fn draw_box_drawings_vertical_double_and_horizontal_single(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline_middle(Thick::Light);

    buf.vline(0, buf.height, vmid, thick);
    buf.vline(0, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_double_vertical_and_horizontal(buf: &mut Buf) {
    let thick = buf.thickness(Thick::Light);
    let hmid = (buf.height - thick * 3) / 2;
    let vmid = (buf.width - thick * 3) / 2;

    buf.hline(0, vmid, hmid, thick);
    buf.hline(vmid + 2 * thick, buf.width, hmid, thick);
    buf.hline(0, vmid, hmid + 2 * thick, thick);
    buf.hline(vmid + 2 * thick, buf.width, hmid + 2 * thick, thick);

    buf.vline(0, hmid + thick, vmid, thick);
    buf.vline(0, hmid, vmid + 2 * thick, thick);
    buf.vline(hmid + 2 * thick, buf.height, vmid, thick);
    buf.vline(hmid + 2 * thick, buf.height, vmid + 2 * thick, thick);
}

fn draw_box_drawings_light_diagonal_cross(buf: &mut Buf) {
    draw_box_drawings_light_diagonal_upper_right_to_lower_left(buf);
    draw_box_drawings_light_diagonal_upper_left_to_lower_right(buf);
}

fn draw_box_drawings_light_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
}

fn draw_box_drawings_light_up(buf: &mut Buf) {
    buf.vline_middle_up(Thick::Light);
}

fn draw_box_drawings_light_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Light);
}

fn draw_box_drawings_light_down(buf: &mut Buf) {
    buf.vline_middle_down(Thick::Light);
}

fn draw_box_drawings_heavy_left(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
}

fn draw_box_drawings_heavy_up(buf: &mut Buf) {
    buf.vline_middle_up(Thick::Heavy);
}

fn draw_box_drawings_heavy_right(buf: &mut Buf) {
    buf.hline_middle_right(Thick::Heavy);
}

fn draw_box_drawings_heavy_down(buf: &mut Buf) {
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_light_left_and_heavy_right(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Light);
    buf.hline_middle_right(Thick::Heavy);
}

fn draw_box_drawings_light_up_and_heavy_down(buf: &mut Buf) {
    buf.vline_middle_up(Thick::Light);
    buf.vline_middle_down(Thick::Heavy);
}

fn draw_box_drawings_heavy_left_and_light_right(buf: &mut Buf) {
    buf.hline_middle_left(Thick::Heavy);
    buf.hline_middle_right(Thick::Light);
}

fn draw_box_drawings_heavy_up_and_light_down(buf: &mut Buf) {
    buf.vline_middle_up(Thick::Heavy);
    buf.vline_middle_down(Thick::Light);
}

/// foot's `draw_box_drawings_light_arc`, for U+256D..U+2570: the two incoming
/// lines joined by a quarter circle, drawn supersampled four times over and
/// averaged down (foot does so for an `a8` image, and draws a 1-bit one at
/// pixel size).
//
// foot's arithmetic as written, the operations in its order, so the glyph is
// the one it draws: the fused and hypotenuse forms clippy asks for round
// differently.
#[allow(clippy::suboptimal_flops, clippy::imprecise_flops)]
fn draw_box_drawings_light_arc(buf: &mut Buf, wc: u32) {
    const SUPERSAMPLE: i32 = 4;
    let height = buf.height * SUPERSAMPLE;
    let width = buf.width * SUPERSAMPLE;
    let stride = width;
    let mut data = vec![0u8; (height * stride) as usize];

    let thick = buf.thickness(Thick::Light) * SUPERSAMPLE;

    let height_pixels = buf.height;
    let width_pixels = buf.width;
    let thick_pixels = buf.thickness(Thick::Light);

    // The general idea here is to connect the two incoming lines using a
    // circle, which is extended to the box edges with vertical/horizontal
    // lines.
    //
    // The radius of the quarter circle should be as big as possible, with some
    // restrictions: the radius should be the same for all of U+256D..U+2570 at
    // a given box size, which would not be the case if we chose the biggest
    // possible radius for a given box. Consider U+2570 (up and right): its
    // circle could be centred on the upper right corner of the box's lower
    // right quarter, but U+256F (up and left) can only use a two-pixel inner
    // radius there, so both are centred a line's thickness further in. As the
    // incoming lines always exactly fill pixels, and are rounded down (via
    // float->int), we can use this to get the radius of the inner (connecting
    // the left/upper edge of the lines) quarter circle.
    let circle_inner_edge = (width_pixels.min(height_pixels) - thick_pixels) / 2;

    // We want to draw the quarter circle by filling small circles (with r =
    // thickness/2) whose centres are on its edge. This means to get the radius
    // of the quarter circle, we add the exact half thickness to the radius of
    // the inner circle.
    let mut c_r = f64::from(circle_inner_edge) + f64::from(thick_pixels) / 2.0;

    // We need to draw short lines from the end of the quarter circle to the box
    // edges; store one endpoint (the other is the edge of the quarter circle)
    // in these.
    let vert_to;
    let hor_to;

    // Coordinates of the circle centre.
    let mut c_x;
    let mut c_y;

    // For a given y there are up to two solutions for the circle equation. -1
    // for the left, and 1 for the right hemisphere.
    let circle_hemisphere: f64;

    // The quarter circle only has to be evaluated for a small range of y
    // values.
    let mut y_min;
    let mut y_max;

    match wc {
        // U+256D, arc down and right.
        0x256d => {
            // Do not use supersampled coordinates yet, we want to align actual
            // pixels: the pixel coordinates of the lower edge of the right line
            // and the right edge of the bottom line.
            let right_bottom_edge = i32::midpoint(height_pixels, thick_pixels);
            let bottom_right_edge = i32::midpoint(width_pixels, thick_pixels);

            // Find the coordinates of the circle centre.
            c_y = right_bottom_edge + circle_inner_edge;
            c_x = bottom_right_edge + circle_inner_edge;

            // We want to render the left, not the right hemisphere of the
            // circle.
            circle_hemisphere = -1.0;

            // Do not evaluate beyond c_y, the vertical line is drawn there.
            y_min = 0;
            y_max = c_y;

            // The vertical line should extend to the bottom of the box, the
            // horizontal to the right.
            vert_to = height_pixels;
            hor_to = width_pixels;
        }
        // U+256E, arc down and left.
        0x256e => {
            let left_bottom_edge = i32::midpoint(height_pixels, thick_pixels);
            let bottom_left_edge = (width_pixels - thick_pixels) / 2;

            c_y = left_bottom_edge + circle_inner_edge;
            c_x = bottom_left_edge - circle_inner_edge;

            circle_hemisphere = 1.0;

            y_min = 0;
            y_max = c_y;

            vert_to = height_pixels;
            hor_to = 0;
        }
        // U+2570, arc up and right.
        0x2570 => {
            let right_top_edge = (height_pixels - thick_pixels) / 2;
            let top_right_edge = i32::midpoint(width_pixels, thick_pixels);

            c_y = right_top_edge - circle_inner_edge;
            c_x = top_right_edge + circle_inner_edge;

            circle_hemisphere = -1.0;

            y_min = c_y;
            y_max = height_pixels;

            vert_to = 0;
            hor_to = width_pixels;
        }
        // U+256F, arc up and left.
        0x256f => {
            let left_top_edge = (height_pixels - thick_pixels) / 2;
            let top_left_edge = (width_pixels - thick_pixels) / 2;

            c_y = left_top_edge - circle_inner_edge;
            c_x = top_left_edge - circle_inner_edge;

            circle_hemisphere = 1.0;

            y_min = c_y;
            y_max = height_pixels;

            vert_to = 0;
            hor_to = 0;
        }
        _ => unreachable!("not an arc"),
    }

    // Store for the horizontal and vertical line.
    let c_x_pixels = c_x;
    let c_y_pixels = c_y;

    // Bring the coordinates from the pixel grid to the supersampled grid.
    c_r *= f64::from(SUPERSAMPLE);
    c_x *= SUPERSAMPLE;
    c_y *= SUPERSAMPLE;

    y_min *= SUPERSAMPLE;
    y_max *= SUPERSAMPLE;

    let c_r2 = c_r * c_r;
    let (c_x, c_y) = (f64::from(c_x), f64::from(c_y));

    // To prevent gaps in the circle, each pixel is sampled multiple times. As
    // the quarter circle ends (vertically) in the middle of a pixel, an uneven
    // number helps hit that exactly.
    for i in y_min * 16..=y_max * 16 {
        let y = f64::from(i) / 16.0;

        // foot reads `errno` after the `sqrt` (see math_error(7)): a negative
        // argument is a row the circle does not reach.
        let radicand = c_r2 - (y - c_y) * (y - c_y);
        if radicand < 0.0 {
            continue;
        }
        let x = circle_hemisphere * radicand.sqrt() + c_x;

        let row = round(y);
        let col = round(x);

        if col < 0 {
            continue;
        }

        // A rectangle big enough to fit the entire circle with radius thick/2.
        let row1 = row - (thick / 2 + 1);
        let row2 = row + (thick / 2 + 1);
        let col1 = col - (thick / 2 + 1);
        let col2 = col + (thick / 2 + 1);

        let row_start = row1.min(row2);
        let row_end = row1.max(row2);
        let col_start = col1.min(col2);
        let col_end = col1.max(col2);

        debug_assert!(row_end > row_start);
        debug_assert!(col_end > col_start);

        // Draw a circle with radius thick/2 around x,y. This is accomplished by
        // rejecting pixels where the distance from their centre to x,y is
        // greater than thick/2.
        for r in row_start.max(0)..row_end.min(height).max(0) {
            let r_midpoint = f64::from(r) + 0.5;
            for c in col_start.max(0)..col_end.min(width).max(0) {
                let c_midpoint = f64::from(c) + 0.5;

                // The vector from the point on the quarter circle to the
                // midpoint of the current pixel.
                let center_midpoint_x = c_midpoint - x;
                let center_midpoint_y = r_midpoint - y;

                // The distance from the current point to the circle centre;
                // skip if the midpoint of the pixel is outside the circle.
                let dist = (center_midpoint_x * center_midpoint_x
                    + center_midpoint_y * center_midpoint_y)
                    .sqrt();
                if dist > f64::from(thick) / 2.0 {
                    continue;
                }
                data[(r * stride + c) as usize] = 0xff;
            }
        }
    }

    // Downsample.
    for r in 0..buf.height {
        for c in 0..buf.width {
            let mut total: u32 = 0;
            for i in 0..SUPERSAMPLE {
                for j in 0..SUPERSAMPLE {
                    total += u32::from(
                        data[((r * SUPERSAMPLE + i) * stride + c * SUPERSAMPLE + j) as usize],
                    );
                }
            }
            let average = (total / (SUPERSAMPLE * SUPERSAMPLE) as u32).min(0xff) as u8;
            buf.data[(r * buf.width + c) as usize] = average;
        }
    }

    // Draw the vertical/horizontal lines from the quarter circle's edge to the
    // box edge.
    buf.vline(
        c_y_pixels.min(vert_to),
        c_y_pixels.max(vert_to),
        (width_pixels - thick_pixels) / 2,
        thick_pixels,
    );
    buf.hline(
        c_x_pixels.min(hor_to),
        c_x_pixels.max(hor_to),
        (height_pixels - thick_pixels) / 2,
        thick_pixels,
    );
}

fn draw_box_drawings_light_diagonal_upper_right_to_lower_left(buf: &mut Buf) {
    let half = f64::from(buf.thickness(Thick::Light)) / 2.0;
    let (width, height) = (f64::from(buf.width), f64::from(buf.height));
    rasterize_trapezoid(
        buf,
        0.0,
        height,
        [(width - half, 0.0), (0.0 - half, height)],
        [(width + half, 0.0), (0.0 + half, height)],
    );
}

fn draw_box_drawings_light_diagonal_upper_left_to_lower_right(buf: &mut Buf) {
    let half = f64::from(buf.thickness(Thick::Light)) / 2.0;
    let (width, height) = (f64::from(buf.width), f64::from(buf.height));
    rasterize_trapezoid(
        buf,
        0.0,
        height,
        [(0.0 - half, 0.0), (width - half, height)],
        [(0.0 + half, 0.0), (width + half, height)],
    );
}

fn draw_upper_half_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, round(f64::from(buf.height) / 2.0));
}

fn draw_lower_one_eighth_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(f64::from(buf.height) / 8.0),
        buf.width,
        buf.height,
    );
}

fn draw_lower_one_quarter_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(f64::from(buf.height) / 4.0),
        buf.width,
        buf.height,
    );
}

fn draw_lower_three_eighths_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(3.0 * f64::from(buf.height) / 8.0),
        buf.width,
        buf.height,
    );
}

fn draw_lower_half_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(f64::from(buf.height) / 2.0),
        buf.width,
        buf.height,
    );
}

fn draw_lower_five_eighths_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(5.0 * f64::from(buf.height) / 8.0),
        buf.width,
        buf.height,
    );
}

fn draw_lower_three_quarters_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(3.0 * f64::from(buf.height) / 4.0),
        buf.width,
        buf.height,
    );
}

fn draw_lower_seven_eighths_block(buf: &mut Buf) {
    buf.rect(
        0,
        buf.height - round(7.0 * f64::from(buf.height) / 8.0),
        buf.width,
        buf.height,
    );
}

fn draw_upper_one_quarter_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, round(f64::from(buf.height) / 4.0));
}

fn draw_upper_three_eighths_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, round(3.0 * f64::from(buf.height) / 8.0));
}

fn draw_upper_five_eighths_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, round(5.0 * f64::from(buf.height) / 8.0));
}

fn draw_upper_three_quarters_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, round(3.0 * f64::from(buf.height) / 4.0));
}

fn draw_upper_seven_eighths_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, round(7.0 * f64::from(buf.height) / 8.0));
}

fn draw_full_block(buf: &mut Buf) {
    buf.rect(0, 0, buf.width, buf.height);
}

fn draw_left_seven_eighths_block(buf: &mut Buf) {
    buf.rect(0, 0, round(7.0 * f64::from(buf.width) / 8.0), buf.height);
}

fn draw_left_three_quarters_block(buf: &mut Buf) {
    buf.rect(0, 0, round(3.0 * f64::from(buf.width) / 4.0), buf.height);
}

fn draw_left_five_eighths_block(buf: &mut Buf) {
    buf.rect(0, 0, round(5.0 * f64::from(buf.width) / 8.0), buf.height);
}

fn draw_left_half_block(buf: &mut Buf) {
    buf.rect(0, 0, round(f64::from(buf.width) / 2.0), buf.height);
}

fn draw_left_three_eighths_block(buf: &mut Buf) {
    buf.rect(0, 0, round(3.0 * f64::from(buf.width) / 8.0), buf.height);
}

fn draw_left_one_quarter_block(buf: &mut Buf) {
    buf.rect(0, 0, round(f64::from(buf.width) / 4.0), buf.height);
}

/// The `n`th eighth of the cell's width, from the left.
fn draw_vertical_one_eighth_block_n(buf: &mut Buf, n: i32) {
    let x = round(f64::from(n) * f64::from(buf.width) / 8.0);
    let w = round(f64::from(buf.width) / 8.0);
    buf.rect(x, 0, x + w, buf.height);
}

fn draw_left_one_eighth_block(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 0);
}

fn draw_vertical_one_eighth_block_2(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 1);
}

fn draw_vertical_one_eighth_block_3(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 2);
}

fn draw_vertical_one_eighth_block_4(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 3);
}

fn draw_vertical_one_eighth_block_5(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 4);
}

fn draw_vertical_one_eighth_block_6(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 5);
}

fn draw_vertical_one_eighth_block_7(buf: &mut Buf) {
    draw_vertical_one_eighth_block_n(buf, 6);
}

fn draw_right_half_block(buf: &mut Buf) {
    buf.rect(round(f64::from(buf.width) / 2.0), 0, buf.width, buf.height);
}

/// foot's `draw_pixman_shade`: the whole cell at one coverage, the high byte
/// of the 16-bit alpha foot fills its `a8` image with.
fn draw_pixman_shade(buf: &mut Buf, v: u16) {
    buf.fill(0, 0, buf.width, buf.height, (v >> 8) as u8);
}

/// A full-coverage pixel of a checker pattern: foot's `set_a1_bit` in the
/// 1-bit image it switches the buffer to for a patterned shade.
fn set_pattern_pixel(buf: &mut Buf, row: i32, col: i32) {
    buf.data[(row * buf.width + col) as usize] = 0xff;
}

fn draw_light_shade(buf: &mut Buf) {
    if buf.solid_shades {
        draw_pixman_shade(buf, 0x4000);
    } else {
        for row in (0..buf.height).step_by(2) {
            for col in (0..buf.width).step_by(2) {
                set_pattern_pixel(buf, row, col);
            }
        }
    }
}

fn draw_medium_shade(buf: &mut Buf) {
    if buf.solid_shades {
        draw_pixman_shade(buf, 0x8000);
    } else {
        for row in 0..buf.height {
            for col in (row % 2..buf.width).step_by(2) {
                set_pattern_pixel(buf, row, col);
            }
        }
    }
}

fn draw_dark_shade(buf: &mut Buf) {
    if buf.solid_shades {
        draw_pixman_shade(buf, 0xc000);
    } else {
        for row in 0..buf.height {
            for col in (0..buf.width).step_by(1 + row as usize % 2) {
                set_pattern_pixel(buf, row, col);
            }
        }
    }
}

/// The `n`th eighth of the cell's height, from the top.
fn draw_horizontal_one_eighth_block_n(buf: &mut Buf, n: i32) {
    let y = round(f64::from(n) * f64::from(buf.height) / 8.0);
    let h = round(f64::from(buf.height) / 8.0);
    buf.rect(0, y, buf.width, y + h);
}

fn draw_upper_one_eighth_block(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 0);
}

fn draw_horizontal_one_eighth_block_2(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 1);
}

fn draw_horizontal_one_eighth_block_3(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 2);
}

fn draw_horizontal_one_eighth_block_4(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 3);
}

fn draw_horizontal_one_eighth_block_5(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 4);
}

fn draw_horizontal_one_eighth_block_6(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 5);
}

fn draw_horizontal_one_eighth_block_7(buf: &mut Buf) {
    draw_horizontal_one_eighth_block_n(buf, 6);
}

fn draw_right_one_eighth_block(buf: &mut Buf) {
    buf.rect(
        buf.width - round(f64::from(buf.width) / 8.0),
        0,
        buf.width,
        buf.height,
    );
}

fn quad_upper_left(buf: &mut Buf) {
    let (w, h) = (f64::from(buf.width), f64::from(buf.height));
    buf.rect(0, 0, (w / 2.0).ceil() as i32, (h / 2.0).ceil() as i32);
}

fn quad_upper_right(buf: &mut Buf) {
    let (w, h) = (f64::from(buf.width), f64::from(buf.height));
    buf.rect(
        (w / 2.0).floor() as i32,
        0,
        buf.width,
        (h / 2.0).ceil() as i32,
    );
}

fn quad_lower_left(buf: &mut Buf) {
    let (w, h) = (f64::from(buf.width), f64::from(buf.height));
    buf.rect(
        0,
        (h / 2.0).floor() as i32,
        (w / 2.0).ceil() as i32,
        buf.height,
    );
}

fn quad_lower_right(buf: &mut Buf) {
    let (w, h) = (f64::from(buf.width), f64::from(buf.height));
    buf.rect(
        (w / 2.0).floor() as i32,
        (h / 2.0).floor() as i32,
        buf.width,
        buf.height,
    );
}

/// The quadrants each of U+2596..U+259F fills, by bit.
const QUADRANT_UPPER_LEFT: u8 = 1 << 0;
const QUADRANT_UPPER_RIGHT: u8 = 1 << 1;
const QUADRANT_LOWER_LEFT: u8 = 1 << 2;
const QUADRANT_LOWER_RIGHT: u8 = 1 << 3;

const QUADRANT_MATRIX: [u8; 10] = {
    use self::{
        QUADRANT_LOWER_LEFT as LOWER_LEFT, QUADRANT_LOWER_RIGHT as LOWER_RIGHT,
        QUADRANT_UPPER_LEFT as UPPER_LEFT, QUADRANT_UPPER_RIGHT as UPPER_RIGHT,
    };
    [
        LOWER_LEFT,
        LOWER_RIGHT,
        UPPER_LEFT,
        UPPER_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT,
        UPPER_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | LOWER_LEFT | LOWER_RIGHT,
    ]
};

fn draw_quadrant(buf: &mut Buf, wc: u32) {
    debug_assert!((0x2596..=0x259f).contains(&wc));
    let idx = (wc - 0x2596) as usize;
    let encoded = QUADRANT_MATRIX[idx];

    if encoded & QUADRANT_UPPER_LEFT != 0 {
        quad_upper_left(buf);
    }

    if encoded & QUADRANT_UPPER_RIGHT != 0 {
        quad_upper_right(buf);
    }

    if encoded & QUADRANT_LOWER_LEFT != 0 {
        quad_lower_left(buf);
    }

    if encoded & QUADRANT_LOWER_RIGHT != 0 {
        quad_lower_right(buf);
    }
}

/// foot's `draw_braille`: two columns of four dots, the dot size, the spacing
/// and the margins fitted to the cell in that order of preference.
fn draw_braille(buf: &mut Buf, wc: u32) {
    let mut w = (buf.width / 4).min(buf.height / 8);
    let mut x_spacing = buf.width / 4;
    let mut y_spacing = buf.height / 8;
    let mut x_margin = x_spacing / 2;
    let mut y_margin = y_spacing / 2;

    let mut x_px_left = buf.width - 2 * x_margin - x_spacing - 2 * w;
    let mut y_px_left = buf.height - 2 * y_margin - 3 * y_spacing - 4 * w;

    // First, try hard to ensure the dot width is non-zero.
    if x_px_left >= 2 && y_px_left >= 4 && w == 0 {
        w += 1;
        x_px_left -= 2;
        y_px_left -= 4;
    }

    // Second, prefer a non-zero margin.
    if x_px_left >= 2 && x_margin == 0 {
        x_margin = 1;
        x_px_left -= 2;
    }
    if y_px_left >= 2 && y_margin == 0 {
        y_margin = 1;
        y_px_left -= 2;
    }

    // Third, increase the spacing.
    if x_px_left >= 1 {
        x_spacing += 1;
        x_px_left -= 1;
    }
    if y_px_left >= 3 {
        y_spacing += 1;
        y_px_left -= 3;
    }

    // Fourth, the margins ("spacing", but on the sides).
    if x_px_left >= 2 {
        x_margin += 1;
        x_px_left -= 2;
    }
    if y_px_left >= 2 {
        y_margin += 1;
        y_px_left -= 2;
    }

    // Last, increase the dot width.
    if x_px_left >= 2 && y_px_left >= 4 {
        w += 1;
        x_px_left -= 2;
        y_px_left -= 4;
    }

    debug_assert!(x_px_left <= 1 || y_px_left <= 1);
    debug_assert!(2 * x_margin + 2 * w + x_spacing <= buf.width);
    debug_assert!(2 * y_margin + 4 * w + 3 * y_spacing <= buf.height);

    let x = [x_margin, x_margin + w + x_spacing];
    let mut y = [y_margin, 0, 0, 0];
    y[1] = y[0] + w + y_spacing;
    y[2] = y[1] + w + y_spacing;
    y[3] = y[2] + w + y_spacing;

    debug_assert!((0x2800..=0x28ff).contains(&wc));
    let sym = (wc - 0x2800) as u8;

    // Left side.
    if sym & 1 != 0 {
        buf.rect(x[0], y[0], x[0] + w, y[0] + w);
    }
    if sym & 2 != 0 {
        buf.rect(x[0], y[1], x[0] + w, y[1] + w);
    }
    if sym & 4 != 0 {
        buf.rect(x[0], y[2], x[0] + w, y[2] + w);
    }

    // Right side.
    if sym & 8 != 0 {
        buf.rect(x[1], y[0], x[1] + w, y[0] + w);
    }
    if sym & 16 != 0 {
        buf.rect(x[1], y[1], x[1] + w, y[1] + w);
    }
    if sym & 32 != 0 {
        buf.rect(x[1], y[2], x[1] + w, y[2] + w);
    }

    // 8-dot patterns.
    if sym & 64 != 0 {
        buf.rect(x[0], y[3], x[0] + w, y[3] + w);
    }
    if sym & 128 != 0 {
        buf.rect(x[1], y[3], x[1] + w, y[3] + w);
    }
}

fn sextant_upper_left(buf: &mut Buf) {
    buf.rect(0, 0, buf.x_halfs[0], buf.y_thirds[0]);
}

fn sextant_middle_left(buf: &mut Buf) {
    buf.rect(0, buf.y_thirds[0], buf.x_halfs[0], buf.y_thirds[1]);
}

fn sextant_lower_left(buf: &mut Buf) {
    buf.rect(0, buf.y_thirds[1], buf.x_halfs[0], buf.height);
}

fn sextant_upper_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], 0, buf.width, buf.y_thirds[0]);
}

fn sextant_middle_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], buf.y_thirds[0], buf.width, buf.y_thirds[1]);
}

fn sextant_lower_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], buf.y_thirds[1], buf.width, buf.height);
}

/// The sextants each of U+1FB00..U+1FB3B fills, by bit.
const SEXTANT_UPPER_LEFT: u8 = 1 << 0;
const SEXTANT_MIDDLE_LEFT: u8 = 1 << 1;
const SEXTANT_LOWER_LEFT: u8 = 1 << 2;
const SEXTANT_UPPER_RIGHT: u8 = 1 << 3;
const SEXTANT_MIDDLE_RIGHT: u8 = 1 << 4;
const SEXTANT_LOWER_RIGHT: u8 = 1 << 5;

const SEXTANT_MATRIX: [u8; 60] = {
    use self::{
        SEXTANT_LOWER_LEFT as LOWER_LEFT, SEXTANT_LOWER_RIGHT as LOWER_RIGHT,
        SEXTANT_MIDDLE_LEFT as MIDDLE_LEFT, SEXTANT_MIDDLE_RIGHT as MIDDLE_RIGHT,
        SEXTANT_UPPER_LEFT as UPPER_LEFT, SEXTANT_UPPER_RIGHT as UPPER_RIGHT,
    };
    [
        // U+1fb00 - U+1fb0f
        UPPER_LEFT,
        UPPER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT,
        MIDDLE_LEFT,
        UPPER_LEFT | MIDDLE_LEFT,
        UPPER_RIGHT | MIDDLE_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT,
        MIDDLE_RIGHT,
        UPPER_LEFT | MIDDLE_RIGHT,
        UPPER_RIGHT | MIDDLE_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_RIGHT,
        MIDDLE_LEFT | MIDDLE_RIGHT,
        UPPER_LEFT | MIDDLE_LEFT | MIDDLE_RIGHT,
        UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT,
        LOWER_LEFT,
        // U+1fb10 - U+1fb1f
        UPPER_LEFT | LOWER_LEFT,
        UPPER_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_LEFT,
        MIDDLE_LEFT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_LEFT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT | LOWER_LEFT,
        MIDDLE_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_RIGHT | LOWER_LEFT,
        MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT,
        LOWER_RIGHT,
        UPPER_LEFT | LOWER_RIGHT,
        // U+1fb20 - U+1fb2f
        UPPER_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_RIGHT,
        MIDDLE_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT | LOWER_RIGHT,
        MIDDLE_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_RIGHT | LOWER_RIGHT,
        MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_RIGHT,
        LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        // U+1fb30 - U+1fb3b
        UPPER_LEFT | UPPER_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_LEFT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_LEFT | MIDDLE_RIGHT | LOWER_LEFT | LOWER_RIGHT,
    ]
};

fn draw_sextant(buf: &mut Buf, wc: u32) {
    debug_assert!((0x1fb00..=0x1fb3b).contains(&wc));
    let idx = (wc - 0x1fb00) as usize;
    let encoded = SEXTANT_MATRIX[idx];

    if encoded & SEXTANT_UPPER_LEFT != 0 {
        sextant_upper_left(buf);
    }

    if encoded & SEXTANT_MIDDLE_LEFT != 0 {
        sextant_middle_left(buf);
    }

    if encoded & SEXTANT_LOWER_LEFT != 0 {
        sextant_lower_left(buf);
    }

    if encoded & SEXTANT_UPPER_RIGHT != 0 {
        sextant_upper_right(buf);
    }

    if encoded & SEXTANT_MIDDLE_RIGHT != 0 {
        sextant_middle_right(buf);
    }

    if encoded & SEXTANT_LOWER_RIGHT != 0 {
        sextant_lower_right(buf);
    }
}

fn octant_upper_left(buf: &mut Buf) {
    buf.rect(0, 0, buf.x_halfs[0], buf.y_quads[0]);
}

fn octant_middle_up_left(buf: &mut Buf) {
    buf.rect(0, buf.y_quads[0], buf.x_halfs[0], buf.y_quads[1]);
}

fn octant_middle_down_left(buf: &mut Buf) {
    buf.rect(0, buf.y_quads[1], buf.x_halfs[0], buf.y_quads[2]);
}

fn octant_lower_left(buf: &mut Buf) {
    buf.rect(0, buf.y_quads[2], buf.x_halfs[0], buf.height);
}

fn octant_upper_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], 0, buf.width, buf.y_quads[0]);
}

fn octant_middle_up_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], buf.y_quads[0], buf.width, buf.y_quads[1]);
}

fn octant_middle_down_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], buf.y_quads[1], buf.width, buf.y_quads[2]);
}

fn octant_lower_right(buf: &mut Buf) {
    buf.rect(buf.x_halfs[1], buf.y_quads[2], buf.width, buf.height);
}

/// The octants each of U+1CD00..U+1CDE5 fills, by bit.
const OCTANT_UPPER_LEFT: u8 = 1 << 0;
const OCTANT_MIDDLE_UP_LEFT: u8 = 1 << 1;
const OCTANT_MIDDLE_DOWN_LEFT: u8 = 1 << 2;
const OCTANT_LOWER_LEFT: u8 = 1 << 3;
const OCTANT_UPPER_RIGHT: u8 = 1 << 4;
const OCTANT_MIDDLE_UP_RIGHT: u8 = 1 << 5;
const OCTANT_MIDDLE_DOWN_RIGHT: u8 = 1 << 6;
const OCTANT_LOWER_RIGHT: u8 = 1 << 7;

/// One entry per code point; foot checks in a debug build that no two are the
/// same, which the tests do here.
const OCTANT_MATRIX: [u8; 230] = {
    use self::{
        OCTANT_LOWER_LEFT as LOWER_LEFT, OCTANT_LOWER_RIGHT as LOWER_RIGHT,
        OCTANT_MIDDLE_DOWN_LEFT as MIDDLE_DOWN_LEFT, OCTANT_MIDDLE_DOWN_RIGHT as MIDDLE_DOWN_RIGHT,
        OCTANT_MIDDLE_UP_LEFT as MIDDLE_UP_LEFT, OCTANT_MIDDLE_UP_RIGHT as MIDDLE_UP_RIGHT,
        OCTANT_UPPER_LEFT as UPPER_LEFT, OCTANT_UPPER_RIGHT as UPPER_RIGHT,
    };
    [
        // U+1CD00 - U+1CD0F
        MIDDLE_UP_LEFT,
        MIDDLE_UP_LEFT | UPPER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | UPPER_RIGHT,
        MIDDLE_UP_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT,
        MIDDLE_DOWN_LEFT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT,
        // U+1CD10 - U+1CD1F
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT,
        MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT,
        // U+1CD20 - U+1CD2F
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT,
        MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        // U+1CD30 - U+1CD3F
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT,
        UPPER_LEFT | LOWER_LEFT,
        UPPER_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_LEFT,
        MIDDLE_UP_LEFT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | LOWER_LEFT,
        MIDDLE_UP_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        // U+1CD40 - U+1CD4F
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        // U+1CD50 - U+1CD5F
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT,
        MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        // U+1CD60 - U+1CD6F
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT,
        MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT,
        UPPER_LEFT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT,
        UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT,
        // U+1CD70 - U+1CD7F
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT,
        UPPER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_RIGHT,
        // U+1CD80 - U+1CD8F
        MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | LOWER_RIGHT,
        // U+1CD90 - U+1CD9F
        UPPER_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        // U+1CDA0 - U+1CDAF
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_RIGHT,
        UPPER_LEFT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_RIGHT,
        UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_RIGHT,
        UPPER_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | LOWER_LEFT | LOWER_RIGHT,
        // U+1CDB0 - U+1CDBF
        UPPER_LEFT | MIDDLE_UP_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        // U+1CDC0 - U+1CDCF
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | LOWER_LEFT
            | LOWER_RIGHT,
        MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        // U+1CDD0 - U+1CDDF
        UPPER_LEFT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_UP_RIGHT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT | UPPER_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        MIDDLE_UP_LEFT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        // U+1CDE0 - U+1CDE5
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        MIDDLE_UP_RIGHT | MIDDLE_DOWN_LEFT | MIDDLE_DOWN_RIGHT | LOWER_LEFT | LOWER_RIGHT,
        UPPER_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_LEFT
            | UPPER_RIGHT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_LEFT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
        UPPER_RIGHT
            | MIDDLE_UP_LEFT
            | MIDDLE_UP_RIGHT
            | MIDDLE_DOWN_LEFT
            | MIDDLE_DOWN_RIGHT
            | LOWER_LEFT
            | LOWER_RIGHT,
    ]
};

fn draw_octant(buf: &mut Buf, wc: u32) {
    debug_assert!((0x1cd00..=0x1cde5).contains(&wc));
    let idx = (wc - 0x1cd00) as usize;
    let encoded = OCTANT_MATRIX[idx];

    if encoded & OCTANT_UPPER_LEFT != 0 {
        octant_upper_left(buf);
    }

    if encoded & OCTANT_MIDDLE_UP_LEFT != 0 {
        octant_middle_up_left(buf);
    }

    if encoded & OCTANT_MIDDLE_DOWN_LEFT != 0 {
        octant_middle_down_left(buf);
    }

    if encoded & OCTANT_LOWER_LEFT != 0 {
        octant_lower_left(buf);
    }

    if encoded & OCTANT_UPPER_RIGHT != 0 {
        octant_upper_right(buf);
    }

    if encoded & OCTANT_MIDDLE_UP_RIGHT != 0 {
        octant_middle_up_right(buf);
    }

    if encoded & OCTANT_MIDDLE_DOWN_RIGHT != 0 {
        octant_middle_down_right(buf);
    }

    if encoded & OCTANT_LOWER_RIGHT != 0 {
        octant_lower_right(buf);
    }
}

/// foot's `draw_wedge_triangle`: the triangle of the wedge `wc`, its vertices
/// on the cell's edges, halves and thirds, composited over the buffer.
fn draw_wedge_triangle(buf: &mut Buf, wc: u32) {
    let width = buf.width;
    let height = buf.height;

    let halfs0 = buf.x_halfs[0];
    let halfs1 = buf.x_halfs[1];
    let thirds0 = buf.y_thirds[0];
    let thirds1 = buf.y_thirds[1];

    // The three vertices, as `(p1_x, p1_y, p2_x, p2_y, p3_x, p3_y)`.
    let (p1_x, p1_y, p2_x, p2_y, p3_x, p3_y) = match wc {
        0x1fb3c | 0x1fb52 => (0, thirds1, 0, height, halfs0, height),
        0x1fb3d | 0x1fb53 => (0, thirds1, 0, height, width, height),
        0x1fb3e | 0x1fb54 => (0, thirds0, 0, height, halfs0, height),
        0x1fb3f | 0x1fb55 => (0, thirds0, 0, height, width, height),
        0x1fb40 | 0x1fb56 => (0, 0, 0, height, halfs0, height),
        0x1fb47 | 0x1fb5d => (width, thirds1, width, height, halfs1, height),
        0x1fb48 | 0x1fb5e => (width, thirds1, width, height, 0, height),
        0x1fb49 | 0x1fb5f => (width, thirds0, width, height, halfs1, height),
        0x1fb4a | 0x1fb60 => (width, thirds0, width, height, 0, height),
        0x1fb4b | 0x1fb61 => (width, 0, width, height, halfs1, height),
        0x1fb57 | 0x1fb41 => (0, 0, 0, thirds0, halfs0, 0),
        0x1fb58 | 0x1fb42 => (0, 0, 0, thirds0, width, 0),
        0x1fb59 | 0x1fb43 => (0, 0, 0, thirds1, halfs0, 0),
        0x1fb5a | 0x1fb44 => (0, 0, 0, thirds1, width, 0),
        0x1fb5b | 0x1fb45 => (0, 0, 0, height, halfs0, 0),
        0x1fb62 | 0x1fb4c => (width, 0, width, thirds0, halfs1, 0),
        0x1fb63 | 0x1fb4d => (width, 0, width, thirds0, 0, 0),
        0x1fb64 | 0x1fb4e => (width, 0, width, thirds1, halfs1, 0),
        0x1fb65 | 0x1fb4f => (width, 0, width, thirds1, 0, 0),
        0x1fb66 | 0x1fb50 => (width, 0, width, height, halfs1, 0),
        0x1fb46 => (0, thirds1, width, thirds0, width, thirds1),
        0x1fb51 => (0, thirds0, 0, thirds1, width, thirds1),
        0x1fb5c => (0, thirds0, 0, thirds1, width, thirds0),
        0x1fb67 => (0, thirds0, width, thirds0, width, thirds1),
        0x1fb6c | 0x1fb68 => (0, 0, halfs0, height / 2, 0, height),
        0x1fb6d | 0x1fb69 => (0, 0, halfs1, height / 2, width, 0),
        0x1fb6e | 0x1fb6a => (width, 0, halfs1, height / 2, width, height),
        0x1fb6f | 0x1fb6b => (0, height, halfs1, height / 2, width, height),
        _ => unreachable!("unimplemented Unicode codepoint"),
    };

    composite_triangle(buf, (p1_x, p1_y), (p2_x, p2_y), (p3_x, p3_y));
}

/// foot's `draw_wedge_triangle_inverted`: everything but the triangle. foot
/// composites a white source `PIXMAN_OP_OUT` over the drawn triangle, which
/// leaves each pixel's coverage inverted.
fn draw_wedge_triangle_inverted(buf: &mut Buf, wc: u32) {
    draw_wedge_triangle(buf, wc);

    for px in &mut buf.data {
        *px = 0xff - *px;
    }
}

fn draw_wedge_triangle_and_box(buf: &mut Buf, wc: u32) {
    draw_wedge_triangle(buf, wc);

    let width = buf.width;
    let height = buf.height;

    let (x1, y1, x2, y2) = match wc {
        0x1fb46 | 0x1fb51 => (0, buf.y_thirds[1], width, height),
        0x1fb5c | 0x1fb67 => (0, 0, width, buf.y_thirds[0]),
        _ => unreachable!("not a wedge with a box"),
    };

    buf.rect(x1, y1, x2, y2);
}

fn draw_left_and_lower_one_eighth_block(buf: &mut Buf) {
    draw_left_one_eighth_block(buf);
    draw_lower_one_eighth_block(buf);
}

fn draw_left_and_upper_one_eighth_block(buf: &mut Buf) {
    draw_left_one_eighth_block(buf);
    draw_upper_one_eighth_block(buf);
}

fn draw_right_and_upper_one_eighth_block(buf: &mut Buf) {
    draw_right_one_eighth_block(buf);
    draw_upper_one_eighth_block(buf);
}

fn draw_right_and_lower_one_eighth_block(buf: &mut Buf) {
    draw_right_one_eighth_block(buf);
    draw_lower_one_eighth_block(buf);
}

fn draw_upper_and_lower_one_eighth_block(buf: &mut Buf) {
    draw_upper_one_eighth_block(buf);
    draw_lower_one_eighth_block(buf);
}

fn draw_horizontal_one_eighth_1358_block(buf: &mut Buf) {
    draw_upper_one_eighth_block(buf);
    draw_horizontal_one_eighth_block_3(buf);
    draw_horizontal_one_eighth_block_5(buf);
    draw_lower_one_eighth_block(buf);
}

fn draw_right_one_quarter_block(buf: &mut Buf) {
    buf.rect(
        buf.width - round(f64::from(buf.width) / 4.0),
        0,
        buf.width,
        buf.height,
    );
}

fn draw_right_three_eighths_block(buf: &mut Buf) {
    buf.rect(
        buf.width - round(3.0 * f64::from(buf.width) / 8.0),
        0,
        buf.width,
        buf.height,
    );
}

fn draw_right_five_eighths_block(buf: &mut Buf) {
    buf.rect(
        buf.width - round(5.0 * f64::from(buf.width) / 8.0),
        0,
        buf.width,
        buf.height,
    );
}

fn draw_right_three_quarters_block(buf: &mut Buf) {
    buf.rect(
        buf.width - round(3.0 * f64::from(buf.width) / 4.0),
        0,
        buf.width,
        buf.height,
    );
}

fn draw_right_seven_eighths_block(buf: &mut Buf) {
    buf.rect(
        buf.width - round(7.0 * f64::from(buf.width) / 8.0),
        0,
        buf.width,
        buf.height,
    );
}

/// foot's `draw_glyph`: `wc` into the buffer. A code point in the ranges with
/// no drawing (U+1FB8C..U+1FB99) leaves it blank, as foot's switch does.
fn draw_glyph(buf: &mut Buf, wc: u32) {
    match wc {
        0x2500 => draw_box_drawings_light_horizontal(buf),
        0x2501 => draw_box_drawings_heavy_horizontal(buf),
        0x2502 => draw_box_drawings_light_vertical(buf),
        0x2503 => draw_box_drawings_heavy_vertical(buf),
        0x2504 => draw_box_drawings_light_triple_dash_horizontal(buf),
        0x2505 => draw_box_drawings_heavy_triple_dash_horizontal(buf),
        0x2506 => draw_box_drawings_light_triple_dash_vertical(buf),
        0x2507 => draw_box_drawings_heavy_triple_dash_vertical(buf),
        0x2508 => draw_box_drawings_light_quadruple_dash_horizontal(buf),
        0x2509 => draw_box_drawings_heavy_quadruple_dash_horizontal(buf),
        0x250a => draw_box_drawings_light_quadruple_dash_vertical(buf),
        0x250b => draw_box_drawings_heavy_quadruple_dash_vertical(buf),
        0x250c => draw_box_drawings_light_down_and_right(buf),
        0x250d => draw_box_drawings_down_light_and_right_heavy(buf),
        0x250e => draw_box_drawings_down_heavy_and_right_light(buf),
        0x250f => draw_box_drawings_heavy_down_and_right(buf),

        0x2510 => draw_box_drawings_light_down_and_left(buf),
        0x2511 => draw_box_drawings_down_light_and_left_heavy(buf),
        0x2512 => draw_box_drawings_down_heavy_and_left_light(buf),
        0x2513 => draw_box_drawings_heavy_down_and_left(buf),
        0x2514 => draw_box_drawings_light_up_and_right(buf),
        0x2515 => draw_box_drawings_up_light_and_right_heavy(buf),
        0x2516 => draw_box_drawings_up_heavy_and_right_light(buf),
        0x2517 => draw_box_drawings_heavy_up_and_right(buf),
        0x2518 => draw_box_drawings_light_up_and_left(buf),
        0x2519 => draw_box_drawings_up_light_and_left_heavy(buf),
        0x251a => draw_box_drawings_up_heavy_and_left_light(buf),
        0x251b => draw_box_drawings_heavy_up_and_left(buf),
        0x251c => draw_box_drawings_light_vertical_and_right(buf),
        0x251d => draw_box_drawings_vertical_light_and_right_heavy(buf),
        0x251e => draw_box_drawings_up_heavy_and_right_down_light(buf),
        0x251f => draw_box_drawings_down_heavy_and_right_up_light(buf),

        0x2520 => draw_box_drawings_vertical_heavy_and_right_light(buf),
        0x2521 => draw_box_drawings_down_light_and_right_up_heavy(buf),
        0x2522 => draw_box_drawings_up_light_and_right_down_heavy(buf),
        0x2523 => draw_box_drawings_heavy_vertical_and_right(buf),
        0x2524 => draw_box_drawings_light_vertical_and_left(buf),
        0x2525 => draw_box_drawings_vertical_light_and_left_heavy(buf),
        0x2526 => draw_box_drawings_up_heavy_and_left_down_light(buf),
        0x2527 => draw_box_drawings_down_heavy_and_left_up_light(buf),
        0x2528 => draw_box_drawings_vertical_heavy_and_left_light(buf),
        0x2529 => draw_box_drawings_down_light_and_left_up_heavy(buf),
        0x252a => draw_box_drawings_up_light_and_left_down_heavy(buf),
        0x252b => draw_box_drawings_heavy_vertical_and_left(buf),
        0x252c => draw_box_drawings_light_down_and_horizontal(buf),
        0x252d => draw_box_drawings_left_heavy_and_right_down_light(buf),
        0x252e => draw_box_drawings_right_heavy_and_left_down_light(buf),
        0x252f => draw_box_drawings_down_light_and_horizontal_heavy(buf),

        0x2530 => draw_box_drawings_down_heavy_and_horizontal_light(buf),
        0x2531 => draw_box_drawings_right_light_and_left_down_heavy(buf),
        0x2532 => draw_box_drawings_left_light_and_right_down_heavy(buf),
        0x2533 => draw_box_drawings_heavy_down_and_horizontal(buf),
        0x2534 => draw_box_drawings_light_up_and_horizontal(buf),
        0x2535 => draw_box_drawings_left_heavy_and_right_up_light(buf),
        0x2536 => draw_box_drawings_right_heavy_and_left_up_light(buf),
        0x2537 => draw_box_drawings_up_light_and_horizontal_heavy(buf),
        0x2538 => draw_box_drawings_up_heavy_and_horizontal_light(buf),
        0x2539 => draw_box_drawings_right_light_and_left_up_heavy(buf),
        0x253a => draw_box_drawings_left_light_and_right_up_heavy(buf),
        0x253b => draw_box_drawings_heavy_up_and_horizontal(buf),
        0x253c => draw_box_drawings_light_vertical_and_horizontal(buf),
        0x253d => draw_box_drawings_left_heavy_and_right_vertical_light(buf),
        0x253e => draw_box_drawings_right_heavy_and_left_vertical_light(buf),
        0x253f => draw_box_drawings_vertical_light_and_horizontal_heavy(buf),

        0x2540 => draw_box_drawings_up_heavy_and_down_horizontal_light(buf),
        0x2541 => draw_box_drawings_down_heavy_and_up_horizontal_light(buf),
        0x2542 => draw_box_drawings_vertical_heavy_and_horizontal_light(buf),
        0x2543 => draw_box_drawings_left_up_heavy_and_right_down_light(buf),
        0x2544 => draw_box_drawings_right_up_heavy_and_left_down_light(buf),
        0x2545 => draw_box_drawings_left_down_heavy_and_right_up_light(buf),
        0x2546 => draw_box_drawings_right_down_heavy_and_left_up_light(buf),
        0x2547 => draw_box_drawings_down_light_and_up_horizontal_heavy(buf),
        0x2548 => draw_box_drawings_up_light_and_down_horizontal_heavy(buf),
        0x2549 => draw_box_drawings_right_light_and_left_vertical_heavy(buf),
        0x254a => draw_box_drawings_left_light_and_right_vertical_heavy(buf),
        0x254b => draw_box_drawings_heavy_vertical_and_horizontal(buf),
        0x254c => draw_box_drawings_light_double_dash_horizontal(buf),
        0x254d => draw_box_drawings_heavy_double_dash_horizontal(buf),
        0x254e => draw_box_drawings_light_double_dash_vertical(buf),
        0x254f => draw_box_drawings_heavy_double_dash_vertical(buf),

        0x2550 => draw_box_drawings_double_horizontal(buf),
        0x2551 => draw_box_drawings_double_vertical(buf),
        0x2552 => draw_box_drawings_down_single_and_right_double(buf),
        0x2553 => draw_box_drawings_down_double_and_right_single(buf),
        0x2554 => draw_box_drawings_double_down_and_right(buf),
        0x2555 => draw_box_drawings_down_single_and_left_double(buf),
        0x2556 => draw_box_drawings_down_double_and_left_single(buf),
        0x2557 => draw_box_drawings_double_down_and_left(buf),
        0x2558 => draw_box_drawings_up_single_and_right_double(buf),
        0x2559 => draw_box_drawings_up_double_and_right_single(buf),
        0x255a => draw_box_drawings_double_up_and_right(buf),
        0x255b => draw_box_drawings_up_single_and_left_double(buf),
        0x255c => draw_box_drawings_up_double_and_left_single(buf),
        0x255d => draw_box_drawings_double_up_and_left(buf),
        0x255e => draw_box_drawings_vertical_single_and_right_double(buf),
        0x255f => draw_box_drawings_vertical_double_and_right_single(buf),

        0x2560 => draw_box_drawings_double_vertical_and_right(buf),
        0x2561 => draw_box_drawings_vertical_single_and_left_double(buf),
        0x2562 => draw_box_drawings_vertical_double_and_left_single(buf),
        0x2563 => draw_box_drawings_double_vertical_and_left(buf),
        0x2564 => draw_box_drawings_down_single_and_horizontal_double(buf),
        0x2565 => draw_box_drawings_down_double_and_horizontal_single(buf),
        0x2566 => draw_box_drawings_double_down_and_horizontal(buf),
        0x2567 => draw_box_drawings_up_single_and_horizontal_double(buf),
        0x2568 => draw_box_drawings_up_double_and_horizontal_single(buf),
        0x2569 => draw_box_drawings_double_up_and_horizontal(buf),
        0x256a => draw_box_drawings_vertical_single_and_horizontal_double(buf),
        0x256b => draw_box_drawings_vertical_double_and_horizontal_single(buf),
        0x256c => draw_box_drawings_double_vertical_and_horizontal(buf),
        0x256d..=0x2570 => draw_box_drawings_light_arc(buf, wc),

        0x2571 => draw_box_drawings_light_diagonal_upper_right_to_lower_left(buf),
        0x2572 => draw_box_drawings_light_diagonal_upper_left_to_lower_right(buf),
        0x2573 => draw_box_drawings_light_diagonal_cross(buf),
        0x2574 => draw_box_drawings_light_left(buf),
        0x2575 => draw_box_drawings_light_up(buf),
        0x2576 => draw_box_drawings_light_right(buf),
        0x2577 => draw_box_drawings_light_down(buf),
        0x2578 => draw_box_drawings_heavy_left(buf),
        0x2579 => draw_box_drawings_heavy_up(buf),
        0x257a => draw_box_drawings_heavy_right(buf),
        0x257b => draw_box_drawings_heavy_down(buf),
        0x257c => draw_box_drawings_light_left_and_heavy_right(buf),
        0x257d => draw_box_drawings_light_up_and_heavy_down(buf),
        0x257e => draw_box_drawings_heavy_left_and_light_right(buf),
        0x257f => draw_box_drawings_heavy_up_and_light_down(buf),

        0x2580 => draw_upper_half_block(buf),
        0x2581 => draw_lower_one_eighth_block(buf),
        0x2582 => draw_lower_one_quarter_block(buf),
        0x2583 => draw_lower_three_eighths_block(buf),
        0x2584 => draw_lower_half_block(buf),
        0x2585 => draw_lower_five_eighths_block(buf),
        0x2586 => draw_lower_three_quarters_block(buf),
        0x2587 => draw_lower_seven_eighths_block(buf),
        0x2588 => draw_full_block(buf),
        0x2589 => draw_left_seven_eighths_block(buf),
        0x258a => draw_left_three_quarters_block(buf),
        0x258b => draw_left_five_eighths_block(buf),
        0x258c => draw_left_half_block(buf),
        0x258d => draw_left_three_eighths_block(buf),
        0x258e => draw_left_one_quarter_block(buf),
        0x258f => draw_left_one_eighth_block(buf),

        0x2590 => draw_right_half_block(buf),
        0x2591 => draw_light_shade(buf),
        0x2592 => draw_medium_shade(buf),
        0x2593 => draw_dark_shade(buf),
        0x2594 => draw_upper_one_eighth_block(buf),
        0x2595 => draw_right_one_eighth_block(buf),
        0x2596..=0x259f => draw_quadrant(buf, wc),

        0x2800..=0x28ff => draw_braille(buf, wc),

        0x1cd00..=0x1cde5 => draw_octant(buf, wc),
        0x1fb00..=0x1fb3b => draw_sextant(buf, wc),

        0x1fb3c..=0x1fb40
        | 0x1fb47..=0x1fb4b
        | 0x1fb57..=0x1fb5b
        | 0x1fb62..=0x1fb66
        | 0x1fb6c..=0x1fb6f => {
            draw_wedge_triangle(buf, wc);
        }

        0x1fb41..=0x1fb45
        | 0x1fb4c..=0x1fb50
        | 0x1fb52..=0x1fb56
        | 0x1fb5d..=0x1fb61
        | 0x1fb68..=0x1fb6b => {
            draw_wedge_triangle_inverted(buf, wc);
        }

        0x1fb46 | 0x1fb51 | 0x1fb5c | 0x1fb67 => {
            draw_wedge_triangle_and_box(buf, wc);
        }

        0x1fb9a => {
            draw_wedge_triangle(buf, 0x1fb6d);
            draw_wedge_triangle(buf, 0x1fb6f);
        }

        0x1fb9b => {
            draw_wedge_triangle(buf, 0x1fb6c);
            draw_wedge_triangle(buf, 0x1fb6e);
        }

        0x1fb70 => draw_vertical_one_eighth_block_2(buf),
        0x1fb71 => draw_vertical_one_eighth_block_3(buf),
        0x1fb72 => draw_vertical_one_eighth_block_4(buf),
        0x1fb73 => draw_vertical_one_eighth_block_5(buf),
        0x1fb74 => draw_vertical_one_eighth_block_6(buf),
        0x1fb75 => draw_vertical_one_eighth_block_7(buf),

        0x1fb76 => draw_horizontal_one_eighth_block_2(buf),
        0x1fb77 => draw_horizontal_one_eighth_block_3(buf),
        0x1fb78 => draw_horizontal_one_eighth_block_4(buf),
        0x1fb79 => draw_horizontal_one_eighth_block_5(buf),
        0x1fb7a => draw_horizontal_one_eighth_block_6(buf),
        0x1fb7b => draw_horizontal_one_eighth_block_7(buf),

        0x1fb82 => draw_upper_one_quarter_block(buf),
        0x1fb83 => draw_upper_three_eighths_block(buf),
        0x1fb84 => draw_upper_five_eighths_block(buf),
        0x1fb85 => draw_upper_three_quarters_block(buf),
        0x1fb86 => draw_upper_seven_eighths_block(buf),

        0x1fb7c => draw_left_and_lower_one_eighth_block(buf),
        0x1fb7d => draw_left_and_upper_one_eighth_block(buf),
        0x1fb7e => draw_right_and_upper_one_eighth_block(buf),
        0x1fb7f => draw_right_and_lower_one_eighth_block(buf),
        0x1fb80 => draw_upper_and_lower_one_eighth_block(buf),
        0x1fb81 => draw_horizontal_one_eighth_1358_block(buf),

        0x1fb87 => draw_right_one_quarter_block(buf),
        0x1fb88 => draw_right_three_eighths_block(buf),
        0x1fb89 => draw_right_five_eighths_block(buf),
        0x1fb8a => draw_right_three_quarters_block(buf),
        0x1fb8b => draw_right_seven_eighths_block(buf),
        _ => {}
    }
}

/// foot's `box_drawing`: the glyph for `wc`, a code point in one of the ranges
/// above, for a cell of `metrics` at the display `scale`. The glyph is the
/// cell's size exactly, placed at the cell's origin whatever the letter offset
/// shifts the pen by (`x = -font_x_ofs`) and sat on the baseline so that its top
/// is the cell's; it advances a cell and spans one column.
///
/// The LIGHT line is [`BASE_THICKNESS_PT`] points, converted at the DPI the
/// font is sized by and multiplied by the cell's diagonal, so a larger font
/// draws thicker lines. foot takes the DPI from the output when it sizes the
/// font by DPI (`dpi-aware=yes`) and 96 with the output's scale otherwise;
/// ST/RS sizes its font by the scale alone, as foot's default does, so this is
/// the latter.
pub fn glyph(wc: u32, metrics: CellMetrics, scale: f32) -> Glyph {
    let width = metrics.cell_width;
    let height = metrics.cell_height;

    let dpi = 96.0;
    // foot's `sqrt(pow(w, 2) + pow(h, 2))`: the squares and their sum are
    // exact, so this rounds as foot's does, which `hypot` need not.
    let cell_size = f64::from(width * width + height * height).sqrt();

    let base_thickness =
        (f64::from(BASE_THICKNESS_PT) * f64::from(scale) * cell_size * dpi / 72.0) as i32;
    let base_thickness = base_thickness.max(1);

    let mut buf = Buf::new(width, height, base_thickness, SOLID_SHADES);
    draw_glyph(&mut buf, wc);

    Glyph {
        left: -metrics.font_x_ofs,
        top: metrics.baseline,
        width: width as u32,
        height: height as u32,
        advance: width,
        data: buf.data,
        color: false,
    }
}

#[cfg(test)]
#[path = "box_drawing_tests.rs"]
mod tests;
