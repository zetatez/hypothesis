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
//! antialiasing and `a8` otherwise; Hypothesis antialiases every glyph, so the
//! buffer here is always 8-bit coverage, and the `a1` paths - the shades'
//! checker patterns, the arcs drawn without supersampling - set full-coverage
//! pixels in it, which is what their 1-bit image composites to. The pixman
//! primitives foot draws with are written out: a box fill, and for the
//! diagonals and wedges a rasterizer sampling the grid pixman samples an 8-bit
//! mask's edges on ([`rasterize`]).

mod glyphs;

pub use glyphs::glyph;

#[cfg(test)]
#[path = "box_drawing_tests.rs"]
mod tests;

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
/// height`, row-major with no padding (the stride a [`crate::font::Glyph`] is
/// read by).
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
