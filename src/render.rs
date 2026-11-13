// SPDX-License-Identifier: MIT

//! Software renderer: blit the terminal grid into an ARGB8888 shm buffer.
//!
//! Replaces foot's pixman-based `render.c` with a straightforward CPU blit of
//! `swash`-rasterized glyphs. Colours are resolved against the xterm 256-colour
//! palette. The buffer is `Argb8888` (little-endian `0xAARRGGBB`, bytes
//! `[B, G, R, A]`), matching `window.rs`.

mod workers;

use workers::RowJob;
pub use workers::{Task, Workers};

use crate::defaults::BoldInBright;
use crate::font::{CellMetrics, Decorations, Font, Glyph, GlyphView, pt_to_px};
use crate::region::BoxI;
use crate::terminal::{
    Attributes, CELL_SPACER, Cell, ColorSource, Composed, Coord, CursorStyle, MAX_CELL_COLS, Row,
    ScrollDamage, Terminal, UnderlineRangeData, UnderlineStyle, push_row_interval,
};

/// The colour palette: 256 indexed colours plus default fg/bg and cursor.
///
/// Lives on [`Terminal`] (foot keeps it as `term->colors`) so OSC colour control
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
    /// `None` keeps ST/RS's default reverse-video highlight; OSC sets an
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
    fn resolve(&self, src: ColorSource, value: u32, default: u32) -> u32 {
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
    fn base_colors(&self, attrs: &Attributes, reverse_video: bool) -> (u32, u32) {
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
    fn cell_colors(&self, attrs: &Attributes, reverse_video: bool) -> (u32, u32) {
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
    fn brighten_bold(&self, color: u32) -> u32 {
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
fn dim_toward_black(c: u32) -> u32 {
    let ch = |s: u32| ((c >> s) & 0xff) * 2 / 3;
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// foot's `bold-text-in-bright` mode (`config/user.rs` `bold_in_bright`), default
/// off so a bold cell keeps its own colour.
const BOLD_IN_BRIGHT: BoldInBright = match crate::defaults::resolve().bold_in_bright {
    Some(v) => v,
    None => BoldInBright::Off,
};
/// Blend factor for the `Brighten` mode (foot's `bold-text-in-bright-amount`,
/// default 1.3).
const BOLD_IN_BRIGHT_AMOUNT: f32 = match crate::defaults::resolve().bold_in_bright_amount {
    Some(a) => a,
    None => 1.3,
};
/// Underline style under OSC-8 hyperlinks (foot's `url.style`, default dotted);
/// `UnderlineStyle::None` draws none.
const URL_STYLE: UnderlineStyle = match crate::defaults::resolve().url_style {
    Some(v) => v,
    None => UnderlineStyle::Dotted,
};
/// OSC-8 hyperlink underline colour (foot's `colors.url`); `None` uses foot's
/// fallback of palette index 3.
const URL_COLOR: Option<u32> = crate::defaults::resolve().url_color;
/// Cursor beam width in points (foot's `cursor.beam-thickness`, default 1.5).
const BEAM_THICKNESS_PT: f32 = match crate::defaults::resolve().beam_thickness {
    Some(v) => v,
    None => 1.5,
};
/// Underline-cursor thickness in points (foot's `cursor.underline-thickness`),
/// `None` where the build sets none - see [`underline_cursor_override`] for what
/// that falls back to.
const CURSOR_UNDERLINE_THICKNESS_PT: Option<f32> =
    crate::defaults::resolve().cursor_underline_thickness;

/// Beam-cursor width in device pixels: foot's `draw_beam_cursor` takes
/// `cursor.beam_thickness` through `term_pt_or_px_as_pixels`, and ST/RS sizes the
/// font by display scale at 96 dpi, so that is `round(pt * scale * 96/72)` (the
/// 1.5pt default == `round(2 * scale)`). Not clamped to a visible pixel: foot
/// rounds and hands the result straight to pixman, so a 0 px bar draws nothing
/// there and does the same here.
///
/// That parity covers zero alone. A negative point value survives foot's config
/// parser and wraps through pixman's `uint16_t` width, where it is dropped here
/// (port.rst: negative-thickness-uint16-wrap).
fn beam_cursor_thickness(font: &Font) -> i32 {
    pt_to_px(BEAM_THICKNESS_PT, font.scale())
}

/// Hollow-cursor outline thickness - foot's `draw_hollow_block`:
/// `min(roundf(scale), cell_width, cell_height)`, so the outline grows with the
/// display scale and stays a single pixel at 1x. Drawn by both the configured
/// hollow cursor and the unfocused-window outline, as foot draws both with
/// `draw_hollow_block`.
fn hollow_thickness(font: &Font) -> i32 {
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
fn underline_cursor_override(font: &Font) -> Option<i32> {
    CURSOR_UNDERLINE_THICKNESS_PT.map(|pt| pt_to_px(pt, font.scale()))
}

/// foot's `color_blend_towards(from, to, amount)` (`render.c`): lerp each channel
/// toward `to` by `t = 1 - 1/amount`. foot's `i_lerp` truncates the float toward
/// zero into a signed `int`, then narrows the result to `uint8_t`, so a channel
/// extrapolated out of range by a negative `t` *wraps* mod 256 rather than
/// clamping. Reproduced with `as i32 as u8` (signed truncate, then wrap), not a
/// saturating `as u32` - which would floor a negative channel to 0 and diverge
/// from foot whenever `bold-text-in-bright-amount < 1` makes `t` negative.
fn blend_towards(from: u32, to: u32, amount: f32) -> u32 {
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
fn glyph_char(cell: &Cell) -> Option<char> {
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
/// st-rs passed post-reverse colours and swapped again here, cancelling the cell
/// reverse and inverting foot for a reversed selected cell - see M-REN-2.)
fn selection_colors(palette: &Palette, fg: u32, bg: u32, cell_reverse: bool) -> (u32, u32) {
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
fn cursor_colors_for_cell(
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

/// Reusable per-frame scratch the renderer writes into, hoisted out of [`render`]
/// so a steady stream of frames allocates nothing - foot keeps its damage region
/// and per-buffer dirty regions across frames rather than mallocing each one.
/// Owned by the windowing layer and passed in by `&mut`. [`render`] clears it and
/// refills it each call; the caller reads `damage` afterwards. What does carry
/// from one frame to the next is kept apart ([`PaintedCells`]).
/// Capacities are reclaimed to the grid on resize ([`RenderScratch::resize`]) so
/// idle memory tracks the window down as well as up, matching foot's
/// realloc-on-resize (no process-lifetime high-water mark).
#[derive(Default)]
pub struct RenderScratch {
    /// Device-pixel boxes painted this frame, for damage.
    pub damage: Vec<BoxI>,
    /// The ring read backwards: the screen row each row object is showing at,
    /// or [`NOT_ON_SCREEN`]. Rebuilt each frame (see [`render`]).
    screen_row: Vec<i32>,
}

impl RenderScratch {
    /// Reclaim/right-size the scratch to a `rows`x`cols` grid: release any
    /// high-water capacity left by a previously larger window and re-reserve a
    /// grid-derived baseline. Called from the resize path so idle memory follows
    /// the current window size, the way foot reallocates its size-dependent
    /// buffers on resize instead of keeping the largest-ever allocation.
    pub fn resize(&mut self, rows: i32, cols: i32) {
        debug_assert!(rows >= 1 && cols >= 1);
        let rows = rows as usize;
        let cols = cols as usize;
        // A row emits one rect per run of painted cells (at most one per
        // column); damage also carries the scroll-region rects (<= rows). These
        // are baselines - a pathological frame may still grow them, but the next
        // resize reclaims the excess.
        self.damage = Vec::with_capacity(rows + cols);
        // Exactly one entry per row object, so this one is a fit, not a baseline.
        self.screen_row = vec![NOT_ON_SCREEN; rows];
    }
}

/// What the frame shows at each cell: the cell it was last painted from, and
/// what else that paint did that the cell alone does not decide. [`render`]
/// reads it to leave a dirty cell alone when painting it would draw the same
/// pixels ([`spare_cell`]), and a dirty row whole ([`PaintedRow::spare_whole`]),
/// as does the scan the frame's composer runs ahead of it
/// ([`PaintedCells::settle_rows`]) (port.rst: `render-skip-unchanged-cells`).
///
/// Kept by screen position, as the pixels are, rather than with the grid's rows:
/// what counts is what the buffer shows at a place. So it has to follow the
/// pixels. The frame's composer moves it as it moves them
/// ([`PaintedCells::scroll`]) and drops it where it cannot vouch for them
/// ([`PaintedCells::forget`]): a full repaint, a buffer not brought up to the
/// last frame, a tint drawn over every cell, and a change of the colours the
/// cells resolve through - a palette entry, the default foreground (OSC 4, 10
/// and their resets) - seen once a frame ([`PaintedCells::observe`]). The
/// cursor's colour (OSC 12) reaches only the cursor cell, which is repainted
/// whatever its entry says. The default background and the selection's (OSC
/// 11, 17, 19) force a full repaint.
///
/// An entry holding a paint promises that the cell's box shows what that paint
/// drew, unless the entry is marked as reached: a cell to its left has drawn into
/// the box since, a wide cell's box covering it or a glyph bleeding into it.
/// Each paint marks the columns it drew into right of its own, with how far back
/// it is. Painting over a marked column wipes what the cell that reached it drew
/// there, so that cell's entry is dropped there and then ([`forget_reaching`]).
///
/// All of it describes the last frame, which only holds for the buffer being
/// painted once it has been brought up to that frame, as every incremental
/// frame's is (`reapply_old_damage`). Owned by the windowing layer beside
/// [`RenderScratch`] and passed to [`render`] apart from it, as it carries from
/// one frame to the next where the scratch does not: a render into a buffer it
/// does not describe takes a fresh one.
#[derive(Default)]
pub struct PaintedCells {
    /// A row of entries per screen row, each boxed so a scroll moves pointers
    /// rather than entries - the same reason the grid keeps its rows in a ring.
    rows: Vec<PaintedRow>,
    cols: usize,
    /// The palette the entries were painted through, and with `reverse_video`
    /// the terminal-wide reverse ([`PaintedCells::observe`]): every entry is
    /// dropped when either changes.
    ///
    /// NOTE: the palette is compared whole once a frame rather than the record
    /// dropped where it is written: the writes are spread over the OSC, CSI and
    /// reset paths, and one missed would leave cells in stale colours with
    /// nothing to catch it. The comparison is ~1 KB, in my tests about 190
    /// instructions a frame.
    palette: Palette,
    reverse_video: bool,
}

/// The colours a cell's paint takes from the palette, resolved: its box is
/// filled with `bg`, its glyph, strikethrough and plain underline are drawn in
/// `fg`, and its OSC-8 underline in `url` (zero where none is drawn). That is
/// all a paint reads of the palette besides the cursor's colours and the colour
/// of a styled or coloured underline held on the row (`Row::underline_at`),
/// which reach only cells repainted whatever their entry says
/// ([`Painted::REPAINTED`]). A selected cell's highlight is among them, resolved
/// through the selection's colours (`selection_colors`).
///
/// NOTE: not held in the entry. The record is dropped whole when the palette
/// changes ([`PaintedCells::observe`]), so a spared cell's colours are what its
/// paint resolved. Holding them, and comparing them for an entry painted
/// through another palette, spared the cells a colour change dirtied without
/// recolouring (`Terminal::dirty_color`) - after an OSC 10, the cells in their
/// own colours on the default background - and kept the rest of the record
/// across the change. That cost every entry 12 bytes and a stamp of the
/// palette, and every test of a spared cell a check of the stamp.
#[derive(Clone, Copy)]
struct PaintColors {
    fg: u32,
    bg: u32,
    url: u32,
}

impl PaintColors {
    /// Resolve the colours `attrs` is painted in, `blink_off` being whether the
    /// paint falls in the text-blink off-phase: foot's `render_cell` up to its
    /// cursor colours, in its order.
    fn of(palette: &Palette, attrs: Attributes, reverse_video: bool, blink_off: bool) -> Self {
        // Selected cells are highlighted before the cursor so the cursor
        // still stands out within a selection (see `selection_colors`). The
        // `selected` bit is maintained per cell by foot's `mark_selected_region`
        // (`selection_modify`/`selection_dirty_cells`) and read here like
        // foot's `render.c`.
        let (mut fg, bg) = if attrs.selected() {
            // foot runs its selection branch on the cell's PRE-(cell-reverse)
            // colours (terminal reverse only) and applies dim afterwards
            // (foot's `render_cell`: selection branch first, then the dim
            // step), so the cell's own SGR-7 reverse is handled inside
            // `selection_colors`, not by an extra swap. Match that ordering.
            let (base_fg, base_bg) = palette.base_colors(&attrs, reverse_video);
            let (mut sel_fg, sel_bg) = selection_colors(palette, base_fg, base_bg, attrs.reverse());
            if attrs.dim() {
                sel_fg = dim_toward_black(sel_fg);
            }
            (sel_fg, sel_bg)
        } else {
            palette.cell_colors(&attrs, reverse_video)
        };

        // foot's `bold-text-in-bright`: brighten a bold cell's foreground,
        // applied after dim and before the blink-off dim (render.c order). Off
        // by default, so a bold cell keeps its own colour.
        if attrs.bold() {
            fg = palette.brighten_bold(fg);
        }

        // Blink off-phase: foot does NOT hide blinking text - it dims the
        // foreground toward black by `dim.amount` (render.c,
        // `color_blend_towards(_fg, 0, 1.5)` == x2/3, the same as SGR dim and
        // cumulative with it), and hides only colour (emoji) glyphs (render.c).
        // foot dims `fg` BEFORE deriving the cursor colour
        // (`cursor_colors_for_cell` runs after), so a blinking cell under a
        // focused block cursor (no OSC-12 colour) dims its FILL too, not just
        // its glyph. The dimmed `fg` then flows into the cursor colour, the
        // glyph, and the default underline/strikethrough colour (`paint_row`);
        // a custom underline colour is resolved fresh and left un-dimmed, and
        // an OSC-12 cursor colour overrides the (un-dimmed) cursor fill.
        if blink_off {
            fg = dim_toward_black(fg);
        }

        // The OSC-8 underline's colour, for a cell that draws one (see
        // `paint_row`): `url_color`, else palette index 3 - foot's
        // `colors.table[3]` fallback when no custom `colors.url`.
        let url = if attrs.url() && URL_STYLE != UnderlineStyle::None {
            URL_COLOR.unwrap_or(palette.table[3])
        } else {
            0
        };
        Self { fg, bg, url }
    }
}

impl PaintedCells {
    /// Size the entries to a `rows`x`cols` screen, dropping them if they were for
    /// another size: by the frame's composer, before its scan reads them and
    /// before [`render`], which requires them sized.
    pub fn fit(&mut self, rows: i32, cols: i32) {
        let (rows, cols) = (rows as usize, cols as usize);
        if self.rows.len() != rows || self.cols != cols {
            self.rows = (0..rows)
                .map(|_| PaintedRow {
                    held: false,
                    entries: vec![Painted::default(); cols].into_boxed_slice(),
                })
                .collect();
            self.cols = cols;
        }
    }

    /// Go over the fully dirty rows `full_rows` of `term` for the age-1 copy's
    /// choice of rows. A row is kept in the copy when the paint leaves alone at
    /// least one of its cells for every two the copy brings into it (`copied`,
    /// a count per screen row); the others go to `left_out`, as `[start_row,
    /// end_row)` intervals (cleared first), and the copy leaves them out for
    /// [`render`] to repaint whole. In each row, right to left as the paint
    /// goes, the dirty cells that already show what painting them would draw
    /// are spared ([`spare_cell`]) until there are enough; the paint passes
    /// over them as it does any clean cell, and tests the rest itself, as it
    /// tests every row this does not reach. Returns whether a cell spared
    /// blinks, for the caller to report as the paint reports the cells it
    /// spares.
    ///
    /// A copy that brings in more than the paint leaves alone is a waste: a
    /// full-screen rewrite whose only repeats were a trailing blank copied the
    /// whole of the last frame's damage on this thread, to paint over nearly all
    /// of it. In my tests that was ~30% slower than leaving those rows out
    /// single-threaded, and ~3x slower with 16 render threads. Asking for a
    /// cell left alone per cell copied would leave a row out for good once a
    /// frame repainted it whole, though a single cell of it changed: each
    /// frame's damage would then be the next one's reason to leave it out.
    ///
    /// Testing stops at the count, the paint testing the rest on every thread
    /// painting, and once too few cells are left to make it up. The cells are
    /// spared here for good, not counted: a test that left them as they were
    /// could not see what the paint's test would, since painting a cell drops
    /// the entries whose paint reached into it ([`forget_reaching`]), so a row
    /// whose match was a wide glyph drawn over a painted neighbour (its spacer
    /// overwritten) was kept in the copy and then painted whole.
    ///
    /// NOTE: the paint is not told how far the scan got. It tests again the
    /// dirty cells the scan rejected, few on a row it kept, and none on a row
    /// whose entries were dropped ([`PaintedRow::held`]), as a row left out
    /// has been. Telling it, a column and a blink flag a row, in my tests ran
    /// every workload ~0.2-1.4% more instructions than this, with two buffers
    /// in rotation.
    ///
    /// `strict` is for a frame whose scroll was dropped, every cell being dirty
    /// (see `compose_frame`): a row is kept only when the paint leaves alone a
    /// cell for every cell the copy brings into it. Such a frame is foot's full
    /// repaint, worth reconciling only where the screen was written again as it
    /// was. Under the rule above, `cat` output (the benchmark's `scroll-page`)
    /// matched the record left in place often enough, on the blank ends of its
    /// lines, to keep rows in the copy: in my tests ~2x slower with 16 render
    /// threads.
    ///
    /// A row every cell of which has to be spared - under the strict rule, one
    /// the last frame painted whole - is tested whole first
    /// ([`PaintedRow::spare_whole`]), left to right, where a row written anew
    /// differs first, and settled cell by cell only where that decides nothing.
    /// Settled right to left as the rest, such a row walked the blank end of
    /// each of `cat`'s lines to find it was not kept: in my tests ~1% more
    /// instructions a `scroll-page` frame than the full repaint, and giving up
    /// at the first row not kept, the rest left out untested, ~1% fewer. But a
    /// row left out is painted whole, so the copy brings every cell of it into
    /// the next frame, and the scan never reached the rows below the first not
    /// kept to find them left alone: a UI with a changing line above static
    /// ones (Claude Code's spinner over its input box, the benchmark's
    /// `ink-footer`) repainted every row below that line whole, for good.
    /// Tested whole, a `cat` row costs a cell or two: in my tests `scroll-page`
    /// and `scroll-redraw` ran the instructions giving up did, and `ink-footer`
    /// ~24-63% fewer, as much faster single-threaded and up to ~28% faster with
    /// 16 render threads.
    pub fn settle_rows(
        &mut self,
        term: &mut Terminal,
        full_rows: &[(i32, i32)],
        copied: &[u32],
        blink_on: bool,
        left_out: &mut Vec<(i32, i32)>,
        strict: bool,
    ) -> bool {
        left_out.clear();
        self.observe(&term.colors, term.reverse_video);
        let cursor = shown_cursor(term);
        let mut blink = false;
        for r in full_rows.iter().flat_map(|&(start, end)| start..end) {
            let brought = copied[r as usize] as usize;
            let need = if strict { brought } else { brought.div_ceil(2) }.max(1);
            let row = &mut self.rows[r as usize];
            let grid_row = term.grid.row_mut(r);
            let cursor_col = cursor_col_on(cursor, r);
            // Every cell to spare: tested whole, and settled only when that
            // decides nothing.
            let whole = if need >= grid_row.cells.len() {
                row.spare_whole(grid_row, cursor_col, blink_on, &mut blink)
            } else {
                WholeRow::Undecided
            };
            let kept = match whole {
                WholeRow::Spared => {
                    // Every cell is clean now, so nothing is left for the paint
                    // to find: clear the row's flag here, as `render` would
                    // after testing the row whole again, every cell of it, to
                    // find that out. A frame promoted to a full repaint sets it
                    // again (`Terminal::mark_all_dirty`).
                    grid_row.dirty = false;
                    true
                }
                WholeRow::Painted => {
                    // Left out of the copy, so painted whole: the row's entries
                    // are dropped, as `settle` drops them. No cell was spared to
                    // put back.
                    row.held = false;
                    false
                }
                WholeRow::Undecided => row.settle(grid_row, need, cursor_col, blink_on, &mut blink),
            };
            if !kept {
                push_row_interval(left_out, r);
            }
        }
        blink
    }

    /// Drop every entry: whatever the buffer shows, nothing is skipped.
    pub fn forget(&mut self) {
        for row in &mut self.rows {
            row.held = false;
        }
    }

    /// Take in the palette and terminal-wide reverse the frame resolves its
    /// colours through, dropping every entry when a colour the cells resolve
    /// through changed since ([`PaintColors`]). By whatever tests an entry
    /// ahead of the paint, and by the paint; a second look at the same palette
    /// drops nothing. The cursor's colours are passed over: they reach only
    /// the cursor cell, which is repainted whatever its entry says.
    fn observe(&mut self, palette: &Palette, reverse_video: bool) {
        // Every field, so that one added has to be placed.
        let Palette {
            table,
            fg,
            bg,
            cursor: _,
            cursor_text: _,
            selection_fg,
            selection_bg,
        } = palette;
        if self.palette.table != *table
            || self.palette.fg != *fg
            || self.palette.bg != *bg
            || self.palette.selection_fg != *selection_fg
            || self.palette.selection_bg != *selection_bg
            || self.reverse_video != reverse_video
        {
            self.palette.clone_from(palette);
            self.reverse_video = reverse_video;
            self.forget();
        }
    }

    /// Move the entries as the scroll replay moves the pixels (`scroll_pixels`,
    /// or the SHM window move, which comes to the same), dropping those of the
    /// rows it scrolls in: what shows there is whatever the buffer held, which no
    /// entry describes.
    pub fn scroll(&mut self, sd: &ScrollDamage) {
        let region = &mut self.rows[sd.region.start as usize..sd.region.end as usize];
        // A region scrolled out whole moves nothing, and every row of it is new.
        let lines = (sd.lines as usize).min(region.len());
        let fresh = if sd.reverse {
            region.rotate_right(lines);
            &mut region[..lines]
        } else {
            region.rotate_left(lines);
            let kept = region.len() - lines;
            &mut region[kept..]
        };
        for row in fresh {
            row.held = false;
        }
    }
}

/// One screen row of [`PaintedCells`]. Dropping the row's entries only marks
/// them dropped, which costs the frame composer the same however wide the row
/// is; they are cleared when the row is next painted, on the thread painting it
/// ([`PaintedRow::entries`]).
struct PaintedRow {
    /// Whether the entries hold anything since the row was last dropped. When
    /// not, there is nothing to spare a cell against, and the paint tests none.
    held: bool,
    /// Stale until the row is next painted when it was dropped: read through
    /// [`PaintedRow::entries`], which clears them first, or after a look at
    /// `held`.
    entries: Box<[Painted]>,
}

/// What [`PaintedRow::spare_whole`] found of a dirty row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WholeRow {
    /// Every dirty cell shows what painting it would draw, and is marked clean.
    Spared,
    /// A dirty cell is painted whatever the rest show: one that does not show
    /// what painting it would draw ([`Painted::shows`]), the cursor's, or any
    /// of a row whose entries were dropped ([`PaintedRow::held`]).
    Painted,
    /// A cell the test does not decide, a spacer or one under an underline
    /// range, which the cell-by-cell test ([`spare_cell`]) may still spare.
    Undecided,
}

impl PaintedRow {
    /// The row's entries, cleared first if the row was dropped since.
    fn entries(&mut self) -> &mut [Painted] {
        if !self.held {
            self.entries.fill(Painted::default());
            self.held = true;
        }
        &mut self.entries
    }

    /// Leave the cells of this screen row, `grid_row`, alone as they are if
    /// every dirty one of them already shows what painting it would draw,
    /// marking them clean and confined as [`spare_cell`] would; `blink` is set
    /// when one of them blinks. Returns whether it did, and when not, whether
    /// a cell is painted for certain or the row is left undecided
    /// ([`WholeRow`]). `cursor_col` is the column the cursor is drawn at on
    /// this row ([`cursor_col_on`]).
    ///
    /// A cheaper test than [`spare_cell`]'s for the whole row at once, on the
    /// frame's thread, so the row is handed to no worker: a yes here is a yes
    /// from `spare_cell` for every dirty cell, and anything short of that
    /// sends the row to the paint to be tested cell by cell. A cell that is
    /// not a spacer is tested as `spare_cell` tests it ([`Painted::shows`]),
    /// so one that fails is painted for certain, as the cursor's cell is,
    /// whatever its entry says; a spacer, or an underline range on the row,
    /// is not decided here, the one spared through its wide cell and the
    /// other reaching only the cells under it. The composer's scan reads the
    /// difference ([`PaintedCells::settle_rows`]). Tested from the left, where
    /// a row written anew differs first, so the rows that are painted cost the
    /// test of a cell or two each; a row that passes costs about a third of
    /// what sparing it cell by cell does (in my tests ~30 instructions a cell
    /// against ~85), having no conditions to work out and no entry to update.
    ///
    /// NOTE: kept out of line, and a clean cell passed over by a flag rather
    /// than a `continue`: inlined into `render`, the loop spilled its state
    /// around every cell, and with the `continue` the compiler split it in
    /// two, deriving both pointers from the index again at every dirty cell.
    /// Together, in my tests, a `rewrite` frame ran ~10-14% fewer
    /// instructions, and `sparse`, whose rows bail at their first dirty cell,
    /// the same. The call is paid once a dirty row.
    #[inline(never)]
    fn spare_whole(
        &self,
        grid_row: &mut Row,
        cursor_col: Option<i32>,
        blink_on: bool,
        blink: &mut bool,
    ) -> WholeRow {
        // Nothing to compare against since the row was dropped; the cursor
        // cell, dirtied for every frame (`Terminal::dirty_cursor`), is
        // repainted whatever its entry says.
        if !self.held || cursor_col.is_some() {
            return WholeRow::Painted;
        }
        if !grid_row.underline_ranges().is_empty() {
            return WholeRow::Undecided;
        }
        let mut row_blink = false;
        for (cell, entry) in grid_row.cells.iter().zip(&self.entries) {
            let attrs = cell.attrs;
            let dirty = !attrs.clean();
            let blink_off = attrs.blink() && !blink_on;
            let expected = Painted::VALID | if blink_off { Painted::BLINK_OFF } else { 0 };
            if dirty {
                if cell.wc >= CELL_SPACER {
                    return WholeRow::Undecided;
                }
                if entry.flags != expected || entry.reached != 0 || !entry.cell.same_content(*cell)
                {
                    return WholeRow::Painted;
                }
            }
            row_blink |= dirty && attrs.blink();
        }
        // The yes above held to `spare_cell`'s, cell by cell. Every entry gives
        // it nothing to update, so it sets only the bits the loop below would;
        // run on a copy of the entries, which it leaves as they are.
        #[cfg(debug_assertions)]
        {
            let mut entries = self.entries.clone();
            for c in 0..grid_row.cells.len() {
                let attrs = grid_row.cells[c].attrs;
                if attrs.clean() {
                    continue;
                }
                let (conditions, _) =
                    Painted::conditions(grid_row, attrs, c as i32, cursor_col, blink_on);
                assert!(
                    spare_cell(grid_row, &mut entries, c, conditions),
                    "a row spared whole has a cell spare_cell would paint (column {c})"
                );
            }
            assert!(
                entries
                    .iter()
                    .zip(&self.entries)
                    .all(|(a, b)| a.flags == b.flags
                        && a.reached == b.reached
                        && a.cols == b.cols
                        && a.cell.same_content(b.cell)),
                "a row spared whole has an entry spare_cell would change"
            );
        }
        for cell in &mut grid_row.cells {
            if !cell.attrs.clean() {
                cell.attrs.set_clean(true);
                cell.attrs.set_confined(true);
            }
        }
        *blink |= row_blink;
        WholeRow::Spared
    }

    /// [`PaintedCells::settle_rows`] over this row's cells, `grid_row`, every one
    /// of them dirty: right to left, as the paint takes them, since a cell is
    /// spared only if nothing is painted into its box after it, and what is
    /// painted into it comes from its left. `cursor_col` is the column the
    /// cursor is drawn at on this row ([`cursor_col_on`]). Returns whether the
    /// row is kept, `need` of its cells spared, and `blink` is then set when
    /// one of them blinks. One that is not is put back as it was, the cells it
    /// spared dirty again and its entries dropped, for the paint to repaint it
    /// whole.
    fn settle(
        &mut self,
        grid_row: &mut Row,
        need: usize,
        cursor_col: Option<i32>,
        blink_on: bool,
        blink: &mut bool,
    ) -> bool {
        debug_assert!(need >= 1);
        if !self.held {
            // Nothing to compare against since the row was dropped.
            return false;
        }
        let painted = self.entries();
        let (mut spared, mut row_blink) = (0, false);
        let mut next = grid_row.cells.len();
        while let Some(c) = prev_dirty(&grid_row.cells, next) {
            // The cells up to `c` are all that is left to test: too few to make
            // up the count.
            if spared + c + 1 < need {
                break;
            }
            next = c;
            let attrs = grid_row.cells[c].attrs;
            let (conditions, _) =
                Painted::conditions(grid_row, attrs, c as i32, cursor_col, blink_on);
            if spare_cell(grid_row, painted, c, conditions) {
                spared += 1;
                row_blink |= attrs.blink();
                if spared == need {
                    *blink |= row_blink;
                    return true;
                }
            }
        }
        // Left out of the copy, so painted whole: the cells spared go back to
        // dirty, and the row's entries are dropped. The pixels under them are no
        // longer the last frame's, and the cells left untested have not dropped
        // the entries of what drew into them, as testing does
        // (`forget_reaching`).
        for cell in &mut grid_row.cells[next..] {
            cell.attrs.set_clean(false);
        }
        self.held = false;
        false
    }
}

/// The column of the last dirty cell of `cells` left of `before`: the next the
/// paint takes, going right to left, and the scan ahead of it with it
/// ([`PaintedRow::settle`]), so that the two take the same cells in the same
/// order.
#[inline]
fn prev_dirty(cells: &[Cell], before: usize) -> Option<usize> {
    cells[..before].iter().rposition(|cell| !cell.attrs.clean())
}

/// A screen cell's entry in [`PaintedCells`]: the cell its pixels were painted
/// from, the columns that paint covered, and what else it drew from. The
/// default holds no paint and matches nothing.
#[derive(Clone, Copy, Default)]
struct Painted {
    cell: Cell,
    /// The columns the paint covered, foot's `cell_cols`: what the glyph decided,
    /// so the cell decides it too.
    cols: u8,
    flags: u8,
    /// How many columns back the furthest cell is that has drawn into this one's
    /// box since it was painted, 0 for none. It is about the pixels, not the
    /// paint, so dropping the entry alone keeps it ([`forget_reaching`]).
    ///
    /// Dropping the row clears it with the rest ([`PaintedRow::entries`]). That
    /// is safe only because every entry of the row is then invalid: nothing is
    /// skipped until a paint sets one again, and a paint marks what it reaches
    /// afresh. The cells drawing into a painted one are painted along with it -
    /// a bleeding left neighbour by the overflow pre-pass
    /// (`Terminal::dirty_overflow_neighbors`), a wide cell's spacer by the wide
    /// cell when that is dirty, and blank over it when it is not
    /// ([`spacer_covered`]) - so no mark is lost that a kept entry relies on.
    reached: u8,
}

impl Painted {
    /// The entry holds a paint.
    const VALID: u8 = 1;
    /// The paint was at the cursor, which recolours the cell or draws over it.
    const CURSOR: u8 = 1 << 1;
    /// The paint fell in the text-blink off-phase.
    const BLINK_OFF: u8 = 1 << 2;
    /// The underline's style or colour came from the row (`Row::underline_at`),
    /// not from the cell.
    const RANGED: u8 = 1 << 3;
    /// The glyph's clip reached into the next column (foot's `!confined`).
    const BLEEDS: u8 = 1 << 4;
    /// The conditions a paint is redone under, then or now: the cursor recolours
    /// the cell or draws over it, and the row's underline is not the cell's to
    /// compare.
    const REPAINTED: u8 = Self::CURSOR | Self::RANGED;

    /// The conditions cell `col` of `grid_row` is painted under that the cell
    /// itself (`attrs`) does not hold, as entry flags: under the cursor, drawn at
    /// `cursor_col` of this row ([`cursor_col_on`]), in the text-blink
    /// off-phase, with its underline taken from the row. The paint and the
    /// frame's scan both take them from here, so the two cannot differ. Returned
    /// with that underline, for the paint to draw without looking it up again.
    ///
    /// `attrs` is passed in although `grid_row` holds it, as both callers have
    /// it to hand: read again here, in my tests it was ~4% more instructions a
    /// `rewrite` frame.
    fn conditions(
        grid_row: &Row,
        attrs: Attributes,
        col: i32,
        cursor_col: Option<i32>,
        blink_on: bool,
    ) -> (u8, Option<UnderlineRangeData>) {
        // A styled or coloured SGR underline is recorded on the row, not the
        // cell; a plain one is the cell's bit alone.
        let ranged = if attrs.underline() {
            grid_row.underline_at(col).copied()
        } else {
            None
        };
        let flag = |on: bool, bit: u8| if on { bit } else { 0 };
        let conditions = flag(cursor_col == Some(col), Self::CURSOR)
            | flag(attrs.blink() && !blink_on, Self::BLINK_OFF)
            | flag(ranged.is_some(), Self::RANGED);
        (conditions, ranged)
    }

    /// The entry for `cell` painted across `cols` columns under `conditions`
    /// ([`Painted::conditions`]), `bleeds` when its glyph's clip reached into
    /// the next column.
    fn new(cell: Cell, cols: i32, bleeds: bool, conditions: u8) -> Self {
        // What `reached` relies on to count back to the cell, in a byte.
        debug_assert!((1..=MAX_CELL_COLS as i32).contains(&cols));
        Self {
            cell,
            cols: cols as u8,
            flags: Self::VALID | conditions | if bleeds { Self::BLEEDS } else { 0 },
            reached: 0,
        }
    }

    /// The entry for a spacer left as it is under the wide cell `back` columns
    /// to its left ([`spacer_covered`]): that cell's mark and nothing else. A
    /// spacer is tested through its wide cell's entry, never its own, so the
    /// mark is all that is read of it - to find that cell when the spacer is
    /// painted over ([`forget_reaching`]).
    fn spacer(back: usize) -> Self {
        // Inside the wide cell's columns, so short of `MAX_CELL_COLS`: what
        // `reached` relies on, as in `new`.
        debug_assert!((1..MAX_CELL_COLS as usize).contains(&back));
        Self {
            reached: back as u8,
            ..Self::default()
        }
    }

    /// Whether painting `cell` here under `conditions` would leave what its box
    /// shows: this entry's paint, with nothing drawn into it since, of the same
    /// cell under the same conditions. Only the palette and the font decide
    /// that paint besides, and both are the same for every entry kept (see
    /// [`PaintedCells`]).
    ///
    /// Never a paint that bled: `flags` is compared whole, and `conditions`
    /// never holds `BLEEDS`. In practice its entry is dropped before it is
    /// tested: the overflow pre-pass (`Terminal::dirty_overflow_neighbors`)
    /// dirties the column it bled into, whose mark has that column painted
    /// first. Refusing it outright saves putting back the unconfined bits its
    /// paint left on the cells.
    fn shows(self, cell: Cell, conditions: u8) -> bool {
        conditions & Self::REPAINTED == 0
            && self.flags == Self::VALID | conditions
            && self.reached == 0
            && self.cell.same_content(cell)
    }

    fn valid(self) -> bool {
        self.flags & Self::VALID != 0
    }

    fn bleeds(self) -> bool {
        self.flags & Self::BLEEDS != 0
    }

    /// The columns the paint drew into: its own, and the next one when it bled.
    fn reach(self) -> usize {
        usize::from(self.cols) + usize::from(self.bleeds())
    }

    /// Whether this entry, at column `at`, holds a paint that drew into `col`.
    fn reaches(self, at: usize, col: usize) -> bool {
        self.valid() && at + self.reach() > col
    }
}

/// Mark the columns right of `col` that the paint in its entry drew into - its
/// wide box's, and a bleed's - with how far back `col` is.
fn mark_reached(painted: &mut [Painted], col: usize) {
    let end = col + painted[col].reach();
    // `cell_cols` is cut to the columns left on the row, and a glyph only bleeds
    // with a right neighbour to bleed into (`set_cell_clip`).
    debug_assert!(end <= painted.len());
    for (back, p) in (1..).zip(&mut painted[col + 1..end]) {
        p.reached = p.reached.max(back);
    }
}

/// Drop the entries of the cells whose paint reached into `col`, which has just
/// been painted over it: their boxes no longer show what their entries say. They
/// lie as far back as its mark says.
///
/// A dropped entry keeps its own mark: something to its left still has ink in
/// its box, and when it is painted over in turn, the cell that drew that ink has
/// to be found too.
///
/// Kept out of line as few cells are marked, and its caller is inlined into the
/// paint's loop over the cells ([`spare_cell`]): inlined there too, in my tests
/// a `sparse` frame took ~4% more instructions, though a `rewrite` one ~2%
/// fewer.
#[inline(never)]
fn forget_reaching(painted: &mut [Painted], col: usize) {
    let start = col - usize::from(painted[col].reached);
    for (k, p) in (start..).zip(&mut painted[start..col]) {
        if p.reaches(k, col) {
            p.flags = 0;
        }
    }
}

/// Whether any entry is of a paint that reached into `col`: what
/// [`forget_reaching`] drops.
fn reached_into(painted: &[Painted], col: usize) -> bool {
    let start = col - usize::from(painted[col].reached);
    (start..col).any(|k| painted[k].reaches(k, col))
}

/// Leave the dirty cell at `c` of `grid_row` as it is if its last paint,
/// `painted[c]`, shows what painting it would draw now, under `conditions`
/// ([`Painted::conditions`]), the blink phase among them: it is marked clean and
/// confined as the paint would, and keeps its entry. Returns whether it was.
/// Otherwise the cell is about to be painted over whatever reached into its
/// box, so the entries of the cells that drew there are dropped here, for the
/// cells left of it to find them so ([`forget_reaching`]).
///
/// Taken by the paint's scan ([`spare_run`]) for each dirty cell, right to
/// left, and by the composer's scan ahead of it ([`PaintedRow::settle`]) for
/// the cells it settles, so that the two cannot differ. A row spared whole
/// ([`PaintedRow::spare_whole`]) is one this would spare every dirty cell of.
///
/// Inlined by hand into the loops that take it: left to the compiler, even
/// with an `#[inline]` hint, it stayed out of line, and in my tests a
/// `rewrite` frame then took ~5% more instructions, `scroll-page` and
/// `redraw` ~1-2.5% more.
#[allow(clippy::inline_always)]
#[inline(always)]
fn spare_cell(grid_row: &mut Row, painted: &mut [Painted], c: usize, conditions: u8) -> bool {
    let cell = grid_row.cells[c];
    // A dirty cell can still be showing what painting it would draw: written
    // again with what it held - a program erasing and rewriting its output, as
    // one built on Ink does for its whole UI on each spinner tick - or dirtied
    // for a neighbour by the overflow pre-pass. Then leave its pixels alone,
    // and mark it as the paint would.
    //
    // The paint draws over whatever lies under it, so it is spared only when
    // what lies under it is what it drew last time: nothing painted since in a
    // column it reached, which drops its entry (`forget_reaching`) - this
    // frame's paints are all to its right - and nothing drawn into it from the
    // left, which marks it.
    //
    // A spacer is painted blank and then over by its wide cell, so it is spared
    // when that cell paints it anyway (`spacer_covered`), and given an entry
    // holding only the wide cell's mark (`Painted::spacer`).
    let last = painted[c];
    // Not spared: about to be painted over whatever reached into its box.
    let refuse = |painted: &mut [Painted]| {
        if last.reached != 0 {
            forget_reaching(painted, c);
        }
        false
    };
    if cell.wc >= CELL_SPACER {
        let Some(lead) = spacer_covered(&grid_row.cells, painted, c) else {
            return refuse(painted);
        };
        painted[c] = Painted::spacer(c - lead);
    } else if !last.shows(cell, conditions) {
        return refuse(painted);
    }
    // A matching entry stands as it is: `shows` requires the cell to be
    // unreached, so there is no mark to update either, and writing it back as
    // it was is what every spared cell would pay for.
    grid_row.cells[c].attrs.set_clean(true);
    grid_row.cells[c].attrs.set_confined(true);
    true
}

/// Whether the spacer at `col` is painted, or left showing, by the wide cell it
/// belongs to - the nearest cell to its left that is not a spacer - so painting
/// it blank first would come to nothing. That holds when the wide cell is dirty,
/// so this frame either paints it, covering the spacer, or leaves it showing its
/// last paint; and when that paint is its entry's, which covered the spacer, and
/// the cell holds what it held then.
///
/// A clean one is not painted, so a dirty spacer under it is painted blank over
/// it, as it is without the skip.
///
/// Returns the wide cell's column.
fn spacer_covered(cells: &[Cell], painted: &[Painted], col: usize) -> Option<usize> {
    let lead = cells[..col].iter().rposition(|c| c.wc < CELL_SPACER)?;
    let cell = cells[lead];
    let last = painted[lead];
    (!cell.attrs.clean()
        && last.valid()
        && last.cell.same_content(cell)
        && lead + usize::from(last.cols) > col)
        .then_some(lead)
}

/// Where [`spare_run`] stopped: the dirty cell the paint takes next, with the
/// conditions it is painted under ([`Painted::conditions`]), which the scan
/// had to take to test it.
struct Stop {
    col: usize,
    conditions: u8,
    ranged: Option<UnderlineRangeData>,
}

/// Leave alone the dirty cells of `grid_row` left of `next`, right to left,
/// for as long as each already shows what painting it would draw
/// ([`spare_cell`]), and stop at the first that does not, for the paint to
/// take. With `held` false the row's entries were dropped
/// ([`PaintedRow::held`]) and hold nothing to spare a cell against, so no cell
/// is tested: every dirty one is to be painted. `blink` is set when a cell
/// spared blinks. `None` once the row has no dirty cell left.
///
/// NOTE: kept out of line, apart from the paint's loop, for the same reason
/// the clean cells are: that loop's body is large enough that a cell spared
/// inside it paid for the body's state spilling around every test. In my
/// tests a `rewrite` frame, which spares nearly every cell, ran ~23% fewer
/// instructions with the spares in a loop of their own. The call is paid once
/// a painted cell, which costs many times what it does.
#[inline(never)]
fn spare_run(
    grid_row: &mut Row,
    painted: &mut [Painted],
    mut next: usize,
    held: bool,
    cursor_col: Option<i32>,
    blink_on: bool,
    blink: &mut bool,
) -> Option<Stop> {
    while let Some(c) = prev_dirty(&grid_row.cells, next) {
        next = c;
        let attrs = grid_row.cells[c].attrs;
        let (conditions, ranged) =
            Painted::conditions(grid_row, attrs, c as i32, cursor_col, blink_on);
        if held && spare_cell(grid_row, painted, c, conditions) {
            *blink |= attrs.blink();
            continue;
        }
        return Some(Stop {
            col: c,
            conditions,
            ranged,
        });
    }
    None
}

/// The cell the cursor is drawn at, if it is shown: what the paint and the
/// frame's scan test each cell against. Its blink phase and the window's focus
/// decide how it is drawn there, not whether the cell is the cursor's.
fn shown_cursor(term: &Terminal) -> Option<Coord> {
    (!term.hide_cursor).then_some(term.grid.cursor.point)
}

/// The column `cursor` ([`shown_cursor`]) is drawn at on screen row `row`, if it
/// is on that row: what [`Painted::conditions`] tests the row's cells against,
/// taken once a row.
fn cursor_col_on(cursor: Option<Coord>, row: i32) -> Option<i32> {
    cursor.filter(|c| c.row == row).map(|c| c.col)
}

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
/// shows what it would paint ([`spare_cell`]); the caller keeps that record in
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
/// ([`PaintedRow::spare_whole`]).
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

/// The screen row of a row object the ring is not showing - a ring slot past the
/// view. [`render`] skips those, as foot's view-walking row loop never sees them.
const NOT_ON_SCREEN: i32 = -1;

/// What every row's paint reads and no row's paint changes: the terminal tables
/// the cells resolve against, the font, the frame geometry, and the cursor and
/// blink decisions taken once for the whole frame.
///
/// foot's `render_row`/`render_cell` are handed the `terminal` and read all of
/// this off it as they go, on the worker thread. ST/RS's row paint runs with no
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
struct FrameCtx<'a> {
    palette: &'a Palette,
    composed: &'a Composed,
    /// Shared, as foot's four `fcft_font`s are shared by its render threads: a
    /// glyph lookup takes the font's own lock (see [`Font::glyph`]). The cell
    /// box and the cursor thicknesses are read off it where they are used, as
    /// foot's `draw_beam_cursor`, `draw_underline_cursor` and
    /// `draw_hollow_block` read theirs.
    font: &'a Font,
    /// The frame's width in pixels - its stride, and the bound every row's
    /// rightmost cell is clipped to.
    width: i32,
    cols: i32,
    margin_x: i32,
    margin_y: i32,
    reverse_video: bool,
    /// The cell the cursor is drawn at, if it is shown ([`shown_cursor`]).
    cursor: Option<Coord>,
    cursor_style: CursorStyle,
    cursor_visible: bool,
    focused: bool,
    blink_on: bool,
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
fn paint_row(
    ctx: &FrameCtx<'_>,
    job: RowJob<'_>,
    view: &mut GlyphView,
    damage: &mut Vec<BoxI>,
) -> bool {
    let FrameCtx {
        palette,
        composed,
        font,
        width,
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
    // The row object, whose clean/confined bits the paint loop writes in place,
    // and the scanlines it paints into. foot resolves the row pointer once in
    // `render_row` too, not per cell.
    let RowJob {
        row_no: row,
        row: grid_row,
        band,
        // The grid origin: the band and the y it starts at are cut together, so
        // the paint takes the y rather than deriving it a second time. foot
        // offsets every cell by the window margins (render.c `render_cell` adds
        // `term->margins.left`/`top`), which are split evenly to centre the grid
        // in a maximized/fullscreen window; threading the offset through the
        // base `x`/`y` carries it into every derived damage rect, glyph blit and
        // decoration below.
        y,
        painted,
        // The frame state rode here with the row; the caller destructured it.
        ctx: _,
    } = job;
    // A row whose entries were dropped has nothing to spare a cell against:
    // every dirty cell of it is painted, untested.
    let held = painted.held;
    let entries = painted.entries();
    // Whether any cell painted here carries the blink attribute. foot arms
    // its blink timer from `render_cell` when it paints a blinking cell
    // (render.c), not by rescanning the whole grid each frame; we mirror that
    // by reporting it from the paint loop below. A frame that paints no blink cell
    // does *not* stop blinking - only a blink tick that finds none remaining does
    // (foot's `fdm_blink` self-disarm; ST/RS's `on_blink_tick`). A cell left
    // alone counts as painted, foot having painted it; the composer's scan
    // reports the ones it spared itself (`PaintedCells::settle_rows`).
    let mut painted_blink = false;
    let cursor_col = cursor_col_on(cursor, row);
    let mut surf = Surface::new(band, width, y, ch, metrics);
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
        let (cell_cols, glyphs): (i32, &[Glyph]) = if cell.wc == 0 || cell.wc >= CELL_SPACER {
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
            // config is on (foot's `url.osc8-underline=always`); ST/RS has no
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

/// The cell being painted: where it sits, how many columns it runs across, plus
/// the foreground state its glyph and decorations share. Its height is always
/// one row, so that comes from [`CellMetrics`].
///
/// This is foot's `(x, y, cell_cols)` triple, which every one of its primitives
/// takes, with the paint state that travels with it folded in - less the `y`,
/// which every cell of a row shares with the band it paints into
/// ([`Surface::origin_y`]) and so belongs to the surface.
#[derive(Debug, Clone, Copy)]
struct CellPaint {
    x: i32,
    /// How many columns the cell paints across (foot's `cell_cols`): 1, or 2 for
    /// a double-width glyph. [`CellPaint::width`] turns it into pixels.
    cols: i32,
    /// The cell foreground, already through dim / bold-in-bright / blink-off and
    /// the block-cursor swap: the glyph's own colour. Each decoration takes its
    /// colour as an argument instead - an underline can be recoloured by SGR 58
    /// or the URL style, and the outline paints in the cursor colour.
    fg: u32,
    /// The blink off-phase: foot dims a mono glyph's foreground (`fg` above is
    /// already dimmed) but *hides* a colour (emoji) glyph outright (render.c),
    /// since it has no foreground to dim.
    hide_if_color: bool,
    /// Whether a right neighbour exists for an oversized glyph to bleed into
    /// (foot's `cols_left > cell_cols` in `render_cell`). The last cell on a row
    /// has none, and foot then leaves the render width at the cell box, so the
    /// glyph is clipped at the grid's right edge instead of reaching into the
    /// margin.
    has_right_neighbor: bool,
}

impl CellPaint {
    /// The cell's painted width in pixels, foot's `cols * term->cell_width`: the
    /// whole cell, both columns of a double-width one. Not
    /// [`CellMetrics::cell_width`] - sites that step or measure a single column
    /// want that one instead, and both are `i32`, so nothing but the name keeps
    /// the two apart.
    fn width(self, metrics: CellMetrics) -> i32 {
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
fn glyph_run_width(glyphs: &[Glyph]) -> i32 {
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
struct Surface<'a> {
    /// The band, viewed as pixels rather than bytes: the view is taken once
    /// here so neither the fill nor the glyph blit re-chunks it or carries the
    /// `* 4` through its offsets.
    buf: &'a mut [[u8; 4]],
    /// The *frame's* width, which is also the band's: a band is whole
    /// scanlines, so one stride serves both.
    width: i32,
    /// The absolute y of the band's first scanline, and the count of scanlines
    /// below it. Everything else here is in frame coordinates - the cells, the
    /// clip and the damage all are - and this is what rebases a write onto
    /// `buf`.
    origin_y: i32,
    height: i32,
    /// The cell box and baseline every primitive below reads, taken off the
    /// [`Font`] once per frame. foot's primitives take `(term, pix, font, color,
    /// x, y, cols)` and read each metric they need off `term`/`font` (render.c
    /// `draw_underline`, `draw_styled_underline`, `draw_hollow_block`,
    /// `draw_beam_cursor`); this is the `term` half of that. The `font` half is
    /// per cell, so it stays an argument: see [`Decorations`].
    metrics: CellMetrics,
    /// The box every draw is confined to, foot's clip region on the pixman image
    /// (`pixman_image_set_clip_region32`). Always already intersected with the
    /// buffer, so it is the only bound a primitive has to test against. The whole
    /// buffer between cells; [`Surface::set_cell_clip`] narrows it to the cell.
    clip: BoxI,
}

impl<'a> Surface<'a> {
    /// A surface over `buf`, the `height` scanlines of the frame that start at
    /// `origin_y`, clipped to them until a cell narrows it further.
    fn new(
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
    fn surface_box(&self) -> BoxI {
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
    fn set_cell_clip(&mut self, cell: CellPaint, glyph_width: i32) -> i32 {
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
    fn clear_clip(&mut self) {
        self.clip = self.surface_box();
    }

    /// The rectangle `(x, y, w, h)` intersected with [`Surface::clip`], or `None`
    /// when nothing of it survives. Every write this type makes is bounded
    /// through here, so the clip is applied in one place instead of at each
    /// primitive.
    ///
    /// `None` also covers a degenerate rect: taking a width from an inverted
    /// range would wrap it to a huge length and panic mid-frame.
    fn clipped(&self, x: i32, y: i32, w: i32, h: i32) -> Option<BoxI> {
        let r = self.clip.intersect(BoxI::from_xywh(x, y, w, h));
        (!r.is_empty()).then_some(r)
    }

    /// Fill an axis-aligned rectangle with a solid colour, clipped to
    /// [`Surface::clip`].
    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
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
    fn draw_outline(&mut self, cell: CellPaint, t: i32, color: u32) {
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
    fn draw_strikeout(&mut self, cell: CellPaint, decor: Decorations, color: u32) {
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
    fn draw_underline(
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
    fn draw_dots(&mut self, x: i32, top: i32, cell_width: i32, t: i32, color: u32) {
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
    fn draw_curl(&mut self, x: i32, top: i32, paint_w: i32, t: i32, color: u32) {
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
    fn blit_glyphs(&mut self, glyphs: &[Glyph], cell: CellPaint) {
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
    fn blit_glyph_image(&mut self, glyph: &Glyph, cell: CellPaint, pen_x: i32) {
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
fn rgb(c: u32) -> (u32, u32, u32) {
    ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff)
}

/// Alpha-blend `src` over `dst` (both 0-255) with coverage `alpha` (0-255).
#[inline]
fn blend(dst: u32, src: u32, alpha: u32) -> u32 {
    (src * alpha + dst * (255 - alpha)) / 255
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
fn blend_row(dst: &mut [[u8; 4]], src: impl Iterator<Item = (u8, [u8; 3])>) {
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
/// it after [`render`] while the flash timer is active, so the renderer itself
/// stays flash-agnostic. foot does not draw the flash here: `term_flash`
/// (terminal.c) only arms the timer, and the tint lives in `render_overlay`
/// (render.c), which fills the overlay sub-surface with `colors_dark.flash` at
/// `flash_alpha`, composited premultiplied-OVER. `blend` is that same lerp toward
/// the tint, and both blend in non-linear sRGB (foot's `gamma_correct` defaults
/// off), so reusing foot's defaults reproduces its flash exactly.
pub fn flash_overlay(buf: &mut [u8]) {
    // foot's config.c [colors-dark] defaults (kept when `config/user.rs` leaves
    // `flash_color`/`flash_alpha` `None`): flash = 0x7f_7f_00, flash_alpha = 0x7fff.
    // foot stores the alpha as 16-bit and composites it at full precision (the
    // `render_overlay` single-pixel buffer); ST/RS blends in software with 8-bit
    // coverage, so scale 16->8 by rounding, `round(a * 255 / 0xffff)`. A plain
    // `>> 8` would floor any alpha below 0x0100 to 0, silently dropping a faint
    // configured flash that foot would still show (0x7fff still maps to 0x7f).
    const COLOR: u32 = match crate::defaults::resolve().flash_color {
        Some(c) => c,
        None => 0x7f_7f_00,
    };
    const ALPHA: u32 = match crate::defaults::resolve().flash_alpha {
        Some(a) => (a as u32 * 255 + 0x7fff) / 0xffff,
        None => 0x7f,
    };
    let (r, g, b) = ((COLOR >> 16) & 0xff, (COLOR >> 8) & 0xff, COLOR & 0xff);
    for px in buf.as_chunks_mut::<4>().0 {
        px[0] = blend(px[0] as u32, b, ALPHA) as u8;
        px[1] = blend(px[1] as u32, g, ALPHA) as u8;
        px[2] = blend(px[2] as u32, r, ALPHA) as u8;
    }
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;
