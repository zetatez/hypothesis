//! ARGB8888 pixel packing and the raw blend and fill helpers.

use crate::region::BoxI;

/// The in-memory ARGB8888 pixel for a packed `0xRRGGBB` colour, opaque. The
/// buffers are little-endian ARGB, so the bytes run blue, green, red, alpha -
/// unpacking the channels by name and reordering them at each fill site is
/// where a swap would hide, so do it once here.
#[inline]
pub fn argb_pixel(color: u32) -> [u8; 4] {
    [
        (color & 0xff) as u8,
        ((color >> 8) & 0xff) as u8,
        ((color >> 16) & 0xff) as u8,
        0xff,
    ]
}

/// Unpack a packed `0xRRGGBB` colour into its `(r, g, b)` channels (0-255 each).
#[inline]
pub fn rgb(c: u32) -> (u32, u32, u32) {
    ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff)
}

/// Alpha-blend `src` over `dst` (both 0-255) with coverage `alpha` (0-255).
///
/// Division by 255 is the shift-add form (`x / 255 == (x + 1 + (x >> 8)) >> 8`
/// for every `x` a blend can produce, `0..=65025`): the divider was the only
/// instruction in this helper that the compiler could not keep in a register,
/// and it sits under every glyph pixel of a blended row.
#[inline]
pub fn blend(dst: u32, src: u32, alpha: u32) -> u32 {
    let sum = src * alpha + dst * (255 - alpha);
    (sum + 1 + (sum >> 8)) >> 8
}

/// Composite one row of glyph pixels over one row of the buffer. `src` yields
/// each pixel's coverage and colour, the latter in the buffer's B, G, R order.
/// A transparent pixel is left alone and a fully covered one stored outright:
/// both are exactly what [`blend`] would produce, without its multiplies, and
/// most glyph pixels are one or the other - which is why a branchless loop
/// that blends every pixel measured slower even though it vectorises. Generic
/// over the source, so the constant colour of a coverage mask and the
/// per-pixel decode of a colour bitmap each compile to their own loop.
#[inline]
pub fn blend_row(dst: &mut [[u8; 4]], src: impl Iterator<Item = (u8, [u8; 3])>) {
    for (px, (alpha, [b, g, r])) in dst.iter_mut().zip(src) {
        match alpha {
            0 => {}
            0xff => *px = [b, g, r, 0xff],
            a => {
                let a = a as u32;
                px[0] = blend(px[0] as u32, b as u32, a) as u8;
                px[1] = blend(px[1] as u32, g as u32, a) as u8;
                px[2] = blend(px[2] as u32, r as u32, a) as u8;
                px[3] = 0xff;
            }
        }
    }
}

/// Fill the box `r` of an ARGB8888 frame `width` pixels wide with one pixel
/// value; `r` lies within the frame. Each row is one slice fill: a cell is only
/// a few pixels wide, so the per-row setup is a real share of the cost, and this
/// is as little of it as there is. Also the margin fill in `window.rs`.
pub fn fill_rect(pixels: &mut [[u8; 4]], width: i32, r: BoxI, px: [u8; 4]) {
    let stride = width as usize;
    debug_assert!(
        r.x1 >= 0 && r.x1 <= r.x2 && r.x2 <= width,
        "box columns within the buffer"
    );
    debug_assert!(
        r.y1 >= 0 && r.y1 <= r.y2 && r.y2 as usize * stride <= pixels.len(),
        "box rows within the buffer"
    );
    let w = (r.x2 - r.x1) as usize;
    for py in r.y1..r.y2 {
        let start = py as usize * stride + r.x1 as usize;
        pixels[start..start + w].fill(px);
    }
}

/// Tint the whole buffer for the visual-bell / OSC-555 flash. `window.rs` applies
/// it after [`super::render`] while the flash timer is active, so the renderer itself
/// stays flash-agnostic. foot does not draw the flash here: `term_flash`
/// (terminal.c) only arms the timer, and the tint lives in `render_overlay`
/// (render.c), which fills the overlay sub-surface with `colors_dark.flash` at
/// `flash_alpha`, composited premultiplied-OVER. `blend` is that same lerp toward
/// the tint, and both blend in non-linear sRGB (foot's `gamma_correct` defaults
/// off), so reusing foot's defaults reproduces its flash exactly.
pub fn flash_overlay(buf: &mut [u8]) {
    let (color, alpha) = flash_color_alpha();
    let (r, g, b) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
    let alpha = u32::from(alpha);
    for px in buf.as_chunks_mut::<4>().0 {
        px[0] = blend(px[0] as u32, b, alpha) as u8;
        px[1] = blend(px[1] as u32, g, alpha) as u8;
        px[2] = blend(px[2] as u32, r, alpha) as u8;
    }
}

/// The flash tint and its 8-bit coverage, shared by the CPU overlay above and the
/// GPU quad. foot's config.c [colors-dark] defaults apply when `config/user.rs`
/// leaves `flash_color`/`flash_alpha` `None`: flash = `0x7f_7f_00`, `flash_alpha` =
/// 0x7fff. foot stores the alpha as 16-bit and composites it at full precision;
/// Hypothesis blends with 8-bit coverage, so scale 16->8 by rounding,
/// `round(a * 255 / 0xffff)`. A plain `>> 8` would floor any alpha below 0x0100
/// to 0, silently dropping a faint configured flash that foot would still show
/// (0x7fff still maps to 0x7f).
pub fn flash_color_alpha() -> (u32, u8) {
    const COLOR: u32 = match crate::defaults::resolve().flash_color {
        Some(c) => c,
        None => 0x7f_7f_00,
    };
    const ALPHA: u32 = match crate::defaults::resolve().flash_alpha {
        Some(a) => (a as u32 * 255 + 0x7fff) / 0xffff,
        None => 0x7f,
    };
    (COLOR, ALPHA as u8)
}
