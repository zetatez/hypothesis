//! Colour resolution: the palette, the dim/bright blends, and the cursor and
//! selection overrides.

use crate::defaults::BoldInBright;
use crate::font::{Font, pt_to_px};
use crate::terminal::{Attributes, Cell, ColorSource, UnderlineStyle};

/// The colour palette: 256 indexed colours plus default fg/bg and cursor.
///
/// Lives on [`crate::terminal::Terminal`] (foot keeps it as `term->colors`) so OSC colour control
/// and the renderer share one instance. `cursor` is `None` for the default
/// reverse-video cursor; OSC 12 sets an explicit colour and OSC 112 resets it.
#[derive(Debug, Clone)]
pub struct Palette {
    pub table: [u32; 256],
    pub fg: u32,
    pub bg: u32,
    pub cursor: Option<u32>,
    /// Colour of the glyph under a block cursor (foot's `colors.cursor` text
    /// value). `None` keeps the reverse-video default (the glyph takes the cell
    /// background). Compile-time only - no OSC sets it, unlike `cursor`.
    pub cursor_text: Option<u32>,
    /// Selection highlight colours (OSC 17 = bg, 19 = fg; 117/119 reset).
    /// `None` keeps Hypothesis's default reverse-video highlight; OSC sets an
    /// explicit colour. foot's `colors.selection_{bg,fg}`.
    pub selection_fg: Option<u32>,
    pub selection_bg: Option<u32>,
}

impl Default for Palette {
    fn default() -> Self {
        // 0-15: standard + bright ANSI colours, matching the user's foot
        // `[colors-dark]` scheme (`~/.config/foot/foot.ini`).
        const BASE16: [u32; 16] = [
            0x22_22_22, 0xff_00_00, 0x00_c4_00, 0xff_ff_00, 0x30_30_ff, 0xff_00_ff, 0x00_ff_ff,
            0xcc_cc_cc, 0x66_66_66, 0xff_aa_aa, 0xaa_ff_aa, 0xff_ff_aa, 0xaa_aa_ff, 0xff_aa_ff,
            0xaa_ff_ff, 0xff_ff_ff,
        ];
        // The 6x6x6 colour-cube channel steps (entries 16-231).
        const STEPS: [u32; 6] = [0, 0x5f, 0x87, 0xaf, 0xd7, 0xff];

        let mut table = [0u32; 256];
        table[..16].copy_from_slice(&BASE16);

        // 16-231: 6x6x6 colour cube.
        let mut i = 16;
        for &r in &STEPS {
            for &g in &STEPS {
                for &b in &STEPS {
                    table[i] = r << 16 | g << 8 | b;
                    i += 1;
                }
            }
        }

        // 232-255: 24-step grayscale ramp.
        for step in 0..24 {
            let level = 8 + step as u32 * 10;
            table[232 + step] = level << 16 | level << 8 | level;
        }

        // Apply any compile-time overrides from `config/*.rs` (see `build.rs`);
        // `ansi_colors` overrides the whole 16-colour palette at once, then
        // `palette_overrides` retunes individual entries (foot's per-index `N=`,
        // any index 0-255), applied last so they win and can reach 16-255.
        let cfg = crate::defaults::resolve();
        if let Some(ansi_colors) = cfg.ansi_colors {
            table[..16].copy_from_slice(&ansi_colors);
        }
        if let Some(overrides) = cfg.palette_overrides {
            for &(index, color) in overrides {
                table[index as usize] = color;
            }
        }

        Self {
            table,
            fg: cfg.foreground.unwrap_or(0xdc_dc_dc),
            bg: cfg.background.unwrap_or(0x00_00_00),
            cursor: cfg.cursor,
            cursor_text: cfg.cursor_text,
            selection_fg: cfg.selection_fg,
            selection_bg: cfg.selection_bg,
        }
    }
}

impl Palette {
    pub fn resolve(&self, src: ColorSource, value: u32, default: u32) -> u32 {
        match src {
            ColorSource::Default => default,
            ColorSource::Base16 => self.table[(value & 0x0f) as usize],
            ColorSource::Base256 => self.table[(value & 0xff) as usize],
            ColorSource::Rgb => value & 0xff_ff_ff,
        }
    }

    /// Resolve a cell's palette `(fg, bg)` with the terminal-wide reverse-video
    /// mode (DECSCNM) applied, but NOT the cell's own SGR-7 `reverse` or dim.
    /// foot resolves colours this way (terminal reverse at resolution time,
    /// render.c) before its selection branch, which keys off the
    /// pre-(cell-reverse) colours. The selected paint path uses this directly;
    /// `cell_colors` layers the cell reverse and dim on top for the common
    /// (unselected) path.
    pub fn base_colors(&self, attrs: &Attributes, reverse_video: bool) -> (u32, u32) {
        // Bold here only selects the bold font face (`face_index` in font.rs).
        // foot's `bold-text-in-bright` brighten is applied later, in the render
        // loop (`brighten_bold`), to match foot's dim -> brighten -> blink order;
        // by default it is off and a bold cell keeps its own colour.
        //
        // DECSCNM (terminal reverse) only affects cells using the DEFAULT colour
        // source, and it does so per channel: a default fg resolves to the default
        // *bg* and vice versa (foot render.c,
        // `_fg = term->reverse ? colors.bg : colors.fg`). An explicitly-coloured
        // channel (Base16/Base256/Rgb) is left untouched, so it is NOT a blanket
        // swap of the resolved pair.
        let fg = match attrs.fg_src() {
            ColorSource::Default if reverse_video => self.bg,
            src => self.resolve(src, attrs.fg(), self.fg),
        };
        let bg = match attrs.bg_src() {
            ColorSource::Default if reverse_video => self.fg,
            src => self.resolve(src, attrs.bg(), self.bg),
        };
        (fg, bg)
    }

    /// Resolve a cell's (fg, bg) for the common (unselected) paint path: palette
    /// colours and the terminal-wide reverse (via `base_colors`), then the cell's
    /// own SGR-7 `reverse`, then dim. The two reverses compose to the original
    /// `attrs.reverse() ^ reverse_video` (a double swap when both are set).
    pub fn cell_colors(&self, attrs: &Attributes, reverse_video: bool) -> (u32, u32) {
        let (mut fg, mut bg) = self.base_colors(attrs, reverse_video);
        if attrs.reverse() {
            std::mem::swap(&mut fg, &mut bg);
        }
        // Dim (SGR 2) darkens the foreground (foot's `color_dim`, render.c).
        // Applied after reverse so it acts on the displayed foreground. NOTE:
        // matches foot's `color_dim` only for the dark theme - see
        // `dim_toward_black` for foot's theme-dependent / custom-dim variants.
        if attrs.dim() {
            fg = dim_toward_black(fg);
        }
        // Conceal is *not* folded into the colours here (foot's render.c does
        // the same): instead the renderer skips drawing the glyph when the cell
        // is concealed and unselected, so selecting concealed text reveals it.
        (fg, bg)
    }

    /// foot's `color_brighten` for `bold-text-in-bright`: in `Palette` mode remap
    /// an ANSI 0-7 colour to its bright 8-15 variant (no-op if `color` is not one
    /// of the eight base entries), in `Brighten` mode blend it toward white by the
    /// configured amount. `Off` returns the colour unchanged. The caller gates on
    /// the cell being bold.
    pub fn brighten_bold(&self, color: u32) -> u32 {
        match BOLD_IN_BRIGHT {
            BoldInBright::Off => color,
            BoldInBright::Palette => {
                for i in 0..8 {
                    if self.table[i] == color {
                        return self.table[i + 8];
                    }
                }
                color
            }
            BoldInBright::Brighten => blend_towards(color, 0xff_ff_ff, BOLD_IN_BRIGHT_AMOUNT),
        }
    }
}

/// Blend a colour to 2/3 of each channel toward black. This is foot's
/// `color_blend_towards(c, 0x00_00_00, 1.5)` (`render.c`): `t = 1 - 1/1.5 = 1/3`,
/// so each channel becomes `c * 2/3`. Used both for the SGR dim attribute
/// (`color_dim`) and the blink off-phase (`render.c`), which foot applies
/// cumulatively, so a dim+blink cell on the off-phase darkens twice.
///
/// CAVEAT: this matches foot's `color_dim` only for the dark theme. foot blends
/// toward black OR white per `theme->dim_blend_towards` (black for dark, white
/// for light), and can instead map a regular palette entry to an explicit custom
/// dim colour when `use_custom.dim` is set (render.c, config.c). The blink-off
/// path always blends toward literal black in foot (`render.c`), so this is exact
/// there regardless of theme.
pub fn dim_toward_black(c: u32) -> u32 {
    let ch = |s: u32| ((c >> s) & 0xff) * 2 / 3;
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// foot's `bold-text-in-bright` mode (`config/user.rs` `bold_in_bright`), default
/// off so a bold cell keeps its own colour.
pub const BOLD_IN_BRIGHT: BoldInBright = match crate::defaults::resolve().bold_in_bright {
    Some(v) => v,
    None => BoldInBright::Off,
};
/// Blend factor for the `Brighten` mode (foot's `bold-text-in-bright-amount`,
/// default 1.3).
pub const BOLD_IN_BRIGHT_AMOUNT: f32 = match crate::defaults::resolve().bold_in_bright_amount {
    Some(a) => a,
    None => 1.3,
};
/// Underline style under OSC-8 hyperlinks (foot's `url.style`, default dotted);
/// `UnderlineStyle::None` draws none.
pub const URL_STYLE: UnderlineStyle = match crate::defaults::resolve().url_style {
    Some(v) => v,
    None => UnderlineStyle::Dotted,
};
/// OSC-8 hyperlink underline colour (foot's `colors.url`); `None` uses foot's
/// fallback of palette index 3.
pub const URL_COLOR: Option<u32> = crate::defaults::resolve().url_color;
/// Cursor beam width in points (foot's `cursor.beam-thickness`, default 1.5).
pub const BEAM_THICKNESS_PT: f32 = match crate::defaults::resolve().beam_thickness {
    Some(v) => v,
    None => 1.5,
};
/// Underline-cursor thickness in points (foot's `cursor.underline-thickness`),
/// `None` where the build sets none - see [`underline_cursor_override`] for what
/// that falls back to.
pub const CURSOR_UNDERLINE_THICKNESS_PT: Option<f32> =
    crate::defaults::resolve().cursor_underline_thickness;

/// Beam-cursor width in device pixels: foot's `draw_beam_cursor` takes
/// `cursor.beam_thickness` through `term_pt_or_px_as_pixels`, and Hypothesis sizes the
/// font by display scale at 96 dpi, so that is `round(pt * scale * 96/72)` (the
/// 1.5pt default == `round(2 * scale)`). Not clamped to a visible pixel: foot
/// rounds and hands the result straight to pixman, so a 0 px bar draws nothing
/// there and does the same here.
///
/// That parity covers zero alone. A negative point value survives foot's config
/// parser and wraps through pixman's `uint16_t` width, where it is dropped here
/// (port.rst: negative-thickness-uint16-wrap).
pub fn beam_cursor_thickness(font: &Font) -> i32 {
    pt_to_px(BEAM_THICKNESS_PT, font.scale())
}

/// Hollow-cursor outline thickness - foot's `draw_hollow_block`:
/// `min(roundf(scale), cell_width, cell_height)`, so the outline grows with the
/// display scale and stays a single pixel at 1x. Drawn by both the configured
/// hollow cursor and the unfocused-window outline, as foot draws both with
/// `draw_hollow_block`.
pub fn hollow_thickness(font: &Font) -> i32 {
    let m = font.metrics;
    (font.scale().round() as i32)
        .min(m.cell_width)
        .min(m.cell_height)
}

/// The `cursor.underline-thickness` override in device pixels; `None` where the
/// build sets none, and the draw site then falls back per cell to the *font*
/// metric of that cell's face (foot's `draw_underline_cursor`), since
/// `underline-thickness` resizes the text underline and leaves the cursor alone.
/// A negative override is dropped rather than wrapped (port.rst:
/// negative-thickness-uint16-wrap).
pub fn underline_cursor_override(font: &Font) -> Option<i32> {
    CURSOR_UNDERLINE_THICKNESS_PT.map(|pt| pt_to_px(pt, font.scale()))
}

/// foot's `color_blend_towards(from, to, amount)` (`render.c`): lerp each channel
/// toward `to` by `t = 1 - 1/amount`. foot's `i_lerp` truncates the float toward
/// zero into a signed `int`, then narrows the result to `uint8_t`, so a channel
/// extrapolated out of range by a negative `t` *wraps* mod 256 rather than
/// clamping. Reproduced with `as i32 as u8` (signed truncate, then wrap), not a
/// saturating `as u32` - which would floor a negative channel to 0 and diverge
/// from foot whenever `bold-text-in-bright-amount < 1` makes `t` negative.
pub fn blend_towards(from: u32, to: u32, amount: f32) -> u32 {
    if amount == 0.0 {
        return from;
    }
    let t = 1.0 - 1.0 / amount;
    let ch = |s: u32| {
        let (a, b) = (((from >> s) & 0xff) as f32, ((to >> s) & 0xff) as f32);
        (b - a).mul_add(t, a) as i32 as u8 as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// The scalar a cell's `wc` resolves a glyph for; `None` for a combining-cluster
/// key or a spacer, which sit above `char::MAX`.
///
/// A tab is a scalar and resolves like any other, as foot's `render_cell`
/// rasterizes whatever `wc` a cell holds: no font claims U+0009, so fcft falls
/// through to the primary and gets its `.notdef`, which is measured for the
/// overflow test and then not drawn (the tab gate). Screening controls out here
/// would leave a tab cell measured as empty where foot measures the tofu box.
pub fn glyph_char(cell: &Cell) -> Option<char> {
    char::from_u32(cell.wc)
}

/// Apply the selection highlight to a cell's *pre-(cell-reverse)* `(fg, bg)`,
/// mirroring foot's selection branch (render.c). With neither OSC 17/19
/// colour set the highlight is reverse-video - an unconditional swap of the
/// pre-reverse colours that, like foot, ignores the cell's own SGR-7 `reverse`.
/// A custom bg (OSC 17) or fg (OSC 19) overrides only that channel and keeps the
/// cell's own colour for the other, honouring the cell `reverse` for that kept
/// channel exactly as foot does (`cell->attrs.reverse ? cell_bg : cell_fg`). A
/// final guard inverts bg if fg and bg collapse to the same colour.
///
/// `fg`/`bg` must be the colours BEFORE the cell's own reverse is applied (the
/// caller passes `base_colors`, i.e. palette + terminal-wide reverse only), and
/// `cell_reverse` is `attrs.reverse()`. This matches foot, which captures
/// `cell_fg`/`cell_bg` before its non-selected `if (reverse) swap`. (Previously
/// hypothesis passed post-reverse colours and swapped again here, cancelling the cell
/// reverse and inverting foot for a reversed selected cell - see M-REN-2.)
pub fn selection_colors(palette: &Palette, fg: u32, bg: u32, cell_reverse: bool) -> (u32, u32) {
    let (sel_fg, mut sel_bg) = match (palette.selection_fg, palette.selection_bg) {
        // custom_both: both channels overridden; the cell reverse is ignored.
        (Some(cfg), Some(cbg)) => (cfg, cbg),
        // custom_fg only (OSC 19): bg keeps the cell colour, honouring reverse.
        (Some(cfg), None) => (cfg, if cell_reverse { fg } else { bg }),
        // custom_bg only (OSC 17): fg keeps the cell colour, honouring reverse.
        (None, Some(cbg)) => (if cell_reverse { bg } else { fg }, cbg),
        // neither: plain reverse-video swap of the pre-reverse colours, which
        // (like foot's `_bg = cell_fg; _fg = cell_bg`) ignores the cell reverse.
        (None, None) => (bg, fg),
    };
    if sel_fg == sel_bg {
        sel_bg = !sel_bg & 0xff_ff_ff;
    }
    (sel_fg, sel_bg)
}

/// foot's `cursor_colors_for_cell`: the `(cursor_color, text_color)` a block
/// cursor paints with - the fill and the glyph on top of it. `cursor_bg` is the
/// OSC-12 / configured block colour (else the cell fg, i.e. reverse video);
/// `cursor_fg` is the configured cursor *text* colour (else the cell bg). A
/// contrast guard keeps the glyph readable on the fill: if the two collide, fall
/// back to (bg glyph, fg fill), and if those still collide (fg == bg) invert the
/// fill as a last resort. Beam/underline/hollow shapes only use `cursor_color`;
/// the block branch also recolours the glyph with `text_color`.
pub fn cursor_colors_for_cell(
    cursor_bg: Option<u32>,
    cursor_fg: Option<u32>,
    fg: u32,
    bg: u32,
) -> (u32, u32) {
    let mut cursor_color = cursor_bg.unwrap_or(fg);
    let mut text_color = cursor_fg.unwrap_or(bg);
    if text_color == cursor_color {
        text_color = bg;
        cursor_color = fg;
        if text_color == cursor_color {
            cursor_color = !cursor_color & 0xff_ff_ff;
        }
    }
    (cursor_color, text_color)
}
