//! Monospace font loading and glyph rasterization, via `swash`.
//!
//! Hypothesis replaces foot's fcft+pixman with `swash` (pure Rust). This module
//! loads a monospace family in four faces (regular/bold/italic/bold-italic,
//! like foot's `term->fonts[4]`), derives the fixed cell metrics, and
//! rasterizes glyphs to alpha-coverage bitmaps which `render.rs` blits.

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};

use crate::args::{FontEntry, FontSpec};
#[cfg(feature = "box-drawing")]
use crate::box_drawing;
use crate::utf8proc::char_width;
use int_hasher::BuildIntHasher;
use unicode_data::emoji_data;

mod emoji_orth;

use swash::StringId;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::{Direction, ShapeContext};
use swash::text::{Codepoint, Script};
use swash::zeno::{Format, Transform};
use swash::{FontDataRef, FontRef, GlyphId, Style, TableProvider, tag_from_bytes};

#[cfg(feature = "fontconfig")]
use fontconfig::{
    FC_FAMILY, FC_SLANT, FC_SLANT_ITALIC, FC_SLANT_ROMAN, FC_WEIGHT, FC_WEIGHT_BOLD,
    FC_WEIGHT_REGULAR, Fontconfig, Pattern, UnicodeCoverage,
};

/// A rasterized glyph plus its placement relative to the pen - fcft's
/// `fcft_glyph`, whose `x`/`y` are `left`/`top` here. `data` is either
/// `width*height` bytes of 8-bit alpha coverage (`color == false`) or
/// `width*height*4` bytes of straight-alpha RGBA (`color == true`, for colour
/// bitmap/outline fonts such as emoji).
pub struct Glyph {
    /// Stable identity for the GPU glyph atlas. Assigned once per raster, so a
    /// cached glyph keeps its atlas entry across frames; a re-raster (font size
    /// change, cache eviction) gets a new one and the old entry ages out with
    /// the atlas.
    pub id: u64,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// How far the pen moves past this glyph. What places the second and later
    /// glyphs of a shaped cluster; a one-glyph run reads it only to discard it,
    /// as foot's `render_cell` loop does.
    pub advance: i32,
    pub data: Vec<u8>,
    pub color: bool,
}

impl Glyph {
    /// The next atlas identity. Zero is reserved for blank glyphs, which never
    /// reach the atlas.
    pub fn next_id() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// A glyph with no bitmap, which paints nothing and only moves the pen. The
    /// caller sets the advance.
    fn blank() -> Self {
        Self {
            id: 0,
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            advance: 0,
            data: Vec::new(),
            color: false,
        }
    }
}

/// A glyph-cache entry: what a code point rasterizes to, and the columns it
/// spans. `raster` is `None` for a blank glyph (a space, most of any screen);
/// `cols` is there for both, since a blank can be wide (U+3000 IDEOGRAPHIC
/// SPACE). This is fcft's shape: it hands foot a glyph for a space too, with
/// `cols` filled in from `c32width` once, when the glyph is rasterized, and
/// `render_cell` reads `cell_cols = single->cols` off it rather than measuring
/// the code point again on every frame.
pub struct CachedGlyph {
    /// The columns the code point paints across, at least 1 (an empty cell
    /// still occupies its column).
    pub cols: i32,
    pub raster: Option<Glyph>,
}

/// A shaped combining-character cluster (a base char plus its marks) as a list
/// of positioned sub-glyphs. Each [`Glyph`] carries the bitmap origin its own
/// shaped offset asks for plus the advance to the next, exactly as fcft hands
/// foot a run: the renderer walks the pen across them (`render.rs`
/// `Surface::blit_glyphs`) with the single-glyph path drawing each. Kept as
/// separate sub-glyphs - rather than pre-composited into one bitmap - so the
/// renderer can give each the right treatment: a mono mark tinted by the cell
/// foreground, a colour glyph drawn from its own pixels, matching foot's
/// per-glyph composite (render.c). A pre-composite would have to pick a
/// single mono/colour mode for the whole cluster, dropping mono marks over a
/// colour base and losing the fg tint on a mixed cluster.
pub struct ClusterGlyph {
    pub subs: Vec<Glyph>,
}

/// One loaded face: the mmapped font file plus the `FontRef` offset within it.
/// `key` is a stable swash cache key created once per face so swash's internal
/// cache is reused across rasterizations (a fresh `CacheKey::new()` per call
/// defeats it). `data` is an [`Mmap`] behind an `Arc` so the four style faces of
/// a single-file family (bold/italic falling back to regular) share one mapping
/// instead of duplicating the bytes - and so the file stays page-cache-backed
/// and pageable rather than resident in private heap, matching foot/freetype.
#[derive(Clone)]
struct Face {
    data: Arc<Mmap>,
    offset: u32,
    key: swash::CacheKey,
}

/// Face index from style flags: 0=regular, 1=bold, 2=italic, 3=bold-italic.
#[inline]
fn face_index(bold: bool, italic: bool) -> usize {
    (bold as usize) | ((italic as usize) << 1)
}

/// Default size of a font-list entry that carries no `:size`/`:pixelsize`:
/// 24 device pixels, matching suckless st's default `font` setting
/// (`"Liberation Mono:pixelsize=24"`). Unlike a point size, this does not
/// scale with the display DPI - st's `pixelsize` is in device pixels too.
/// Applies to the primary and to every fallback entry alike; an explicit
/// `:size` / `:pixelsize` (or the runtime `font-size`) overrides it.
pub const DEFAULT_ENTRY_PX: f32 = 24.0;

/// A pattern's requested emphasis, per axis: `Some` when the pattern carries the
/// axis - an entry's explicit `:weight=`/`:slant=`, or the synthetic
/// `:weight=bold` / `:slant=italic` foot appends to a *derived* style
/// (`reload_fonts`) - `None` when unset (fontconfig's defaults, regular/roman,
/// then apply). Drives both the fontconfig match and the synthetic-emphasis
/// gate ([`synthetic_style`]), exactly the two places foot's pattern flags feed.
/// A list entry's request is read through [`StyleLoad::requested`].
type Requested = (Option<bool>, Option<bool>);

/// [`StyleLoad::requested`] for a *derived* slot resolution: the four style
/// faces built from one family name (the regular list's primary) take the slot
/// emphasis, with the entry's explicit `:weight=`/`:slant=` winning.
#[cfg(feature = "fontconfig")]
fn slot_request(idx: usize, bold: Option<bool>, italic: Option<bool>) -> Requested {
    (
        bold.or_else(|| (idx & 1 != 0).then_some(true)),
        italic.or_else(|| (idx & 2 != 0).then_some(true)),
    )
}

/// Point-valued font-metric overrides (foot's `pt_or_px`, pt path). `None` keeps
/// the font-derived metric. See [`compute_metrics`] for the cell box, and
/// [`face_decorations`] for the last three.
const LINE_HEIGHT: Option<f32> = crate::defaults::resolve().line_height;
const LETTER_SPACING: Option<f32> = crate::defaults::resolve().letter_spacing;
const H_LETTER_OFFSET: Option<f32> = crate::defaults::resolve().horizontal_letter_offset;
const V_LETTER_OFFSET: Option<f32> = crate::defaults::resolve().vertical_letter_offset;
const UNDERLINE_OFFSET: Option<f32> = crate::defaults::resolve().underline_offset;
const UNDERLINE_THICKNESS: Option<f32> = crate::defaults::resolve().underline_thickness;
const STRIKEOUT_THICKNESS: Option<f32> = crate::defaults::resolve().strikeout_thickness;

/// FreeType's font-unit to 26.6-pixel scale for a sized face, in 16.16 fixed
/// point - `ft_face->size->metrics.y_scale`. Every metric fcft reads back out of
/// a face has been through it, so a port that wants fcft's *whole pixels* has to
/// go through it too.
///
/// The exact `px / upem` ratio would seem to be the same number, but FreeType
/// quantizes twice before fcft ever sees it (see [`FtScale::at`]). The two
/// differ in the sixth digit, and [`line_metrics`] truncates rather than rounds,
/// so that is still a whole row whenever the exact centre lands on an integer.
/// Topaz NG Code is such a face: upem 1000, a 50-unit stroke, and a
/// `face->underline_position` of -100 (its `post` -75, centred by
/// [`ft_underline_position`]). At 40 px that gives a centre of -3.99999 here
/// against an exact -4.0, so the stroke's top edge (the centre plus half its 2
/// px) is -2.99999 against -3.0, which truncates to -2 rather than -3: foot
/// draws the underline a row higher than the exact ratio would. The
/// whole-pixel grid-fits below are every bit as
/// sensitive: taking them off the exact ratio moved the cell box on nearly every
/// face installed here.
#[derive(Clone, Copy)]
struct FtScale(i64);

impl FtScale {
    /// The scale FreeType settles on for a face sized as fcft sizes it:
    /// `FT_Set_Char_Size(face, pixel_size * 64., 0, 72, 72)` truncates the size
    /// to 26.6 fixed point, then `FT_Request_Metrics` (ftobjs.c) derives
    /// `y_scale = FT_DivFix(size, units_per_EM)` from it. The 72 dpi cancels out
    /// of `FT_REQUEST_HEIGHT`, so the size itself passes through unscaled.
    fn at(px: f32, upem: u16) -> Self {
        // `FT_DivFix` handles either sign; the transcription below drops that,
        // so the callers' guarantee is asserted rather than assumed. `args.rs`
        // rejects a non-finite or non-positive size and [`entry_px`] floors at a
        // pixel, so both hold by the time a face is scaled.
        debug_assert!(px > 0.0);
        debug_assert!(upem != 0);
        let size = (f64::from(px) * 64.0) as i64;
        let upem = i64::from(upem);
        // `FT_DivFix` (ftcalc.c), which rounds.
        Self(((size << 16) + upem / 2) / upem)
    }

    /// A font-unit metric in fractional pixels, as fcft's
    /// `underline_strikeout_metrics` (fcft.c) converts the underline and
    /// strikeout values it reads off a sized face: `value * (y_scale / 65536.) /
    /// 64.`, in `double`. Both divisors are powers of two, so folding them
    /// together is exact.
    fn px(self, units: f32) -> f64 {
        f64::from(units) * (self.0 as f64 / (65536.0 * 64.0))
    }

    /// `FT_MulFix` (ftcalc.c): a font-unit metric in 26.6 pixels, rounded half
    /// away from zero. The step [`FtScale::ceil_px`] and [`FtScale::round_px`]
    /// grid-fit from, and deliberately not named for that - it is what they round
    /// *before*. `units` is a table `i16` in both libraries, so the cast loses
    /// nothing.
    fn mul_fix(self, units: f32) -> i64 {
        (units as i64 * self.0 + 0x8000) >> 16
    }

    /// [`FtScale::mul_fix`] grid-fit UP to a whole pixel, `FT_PIX_CEIL`: the
    /// ascender and descender of `size->metrics`, which
    /// `ft_recompute_scaled_metrics` (ftobjs.c) pushes out to a whole pixel
    /// before fcft can see them.
    ///
    /// FreeType ceils the ascender and floors the (negative) descender. swash
    /// reports the descent positive-down, and the two roundings are the same
    /// "away from zero", so `units` comes in positive either way and one method
    /// covers both.
    fn ceil_px(self, units: f32) -> i32 {
        (((self.mul_fix(units) + 63) & !63) / 64) as i32
    }

    /// [`FtScale::mul_fix`] grid-fit to the NEAREST whole pixel, `FT_PIX_ROUND`:
    /// what `ft_recompute_scaled_metrics` applies to `height` and `max_advance`,
    /// where it ceils `ascender` and floors `descender`.
    fn round_px(self, units: f32) -> i32 {
        (((self.mul_fix(units) + 32) & !63) / 64) as i32
    }
}

/// The line advance in font units - FreeType's `face->height`, `ascender -
/// descender + line_gap` (`sfnt_load_face`, sfobjs.c), which swash splits into
/// `ascent`, `descent` and `leading`. fcft reads it back out of
/// `size->metrics.height` and foot sizes the cell from it, so the gap has to be
/// in the sum: leave it out and a face that asks for one gets a cell short by it.
///
/// Named for the advance rather than foot's `height` to keep it clear of
/// `LINE_HEIGHT`, the `line-height` override, which *replaces* the cell height
/// this helps compute.
fn ft_line_advance(ascent: f32, descent: f32, leading: f32) -> f32 {
    ascent + descent + leading
}

/// `face->underline_position`, the value fcft reads: the `post` table's
/// `underlinePosition` moved from the stroke's TOP edge to its CENTRE.
/// `sfnt_load_face` (sfobjs.c) stores `underlinePosition - underlineThickness /
/// 2`, halving in whole font units with C's integer division; swash reports the
/// raw `post` value instead, so the shift has to happen here.
///
/// [`line_metrics`] adds half the thickness back once the values are pixels. On
/// an even stroke that cancels this shift; on an odd one it does not, because
/// this halving truncates in whole font units and that one does not. Helvetica
/// (`post` -255 / 101) is such a face, so neither half can be folded away.
fn ft_underline_position(position: f32, thickness: f32) -> f32 {
    position - f32::from(thickness as i16 / 2)
}

/// fcft's per-line conversion in `underline_strikeout_metrics` (fcft.c), which
/// writes it out twice, once for the underline and once for the strikeout.
/// `position` is the line's CENTRE relative to the baseline, so adding half the
/// thickness moves it to the line's TOP. The rounding there is `trunc`, towards
/// zero, not a floor: the underline's position is negative (below the
/// baseline), where the two differ by a pixel. The thickness is floored at a
/// pixel before rounding, so it cannot round away to nothing and leave the line
/// invisible.
///
/// Both arguments come from [`FtScale::px`], and are `f64` because fcft holds
/// them as C `double`s: an `f32` would round the truncation's inputs before it
/// ran.
///
/// Returns `(position, thickness)`, both in whole pixels.
fn line_metrics(position: f64, thickness: f64) -> (i32, i32) {
    (
        (position + thickness / 2.0).trunc() as i32,
        thickness.max(1.0).round() as i32,
    )
}

/// Re-centre a resized strikeout on the font's own line, porting foot's
/// `draw_strikeout` (render.c): `position - round(font_thickness / 2.) +
/// round(thickness / 2.)`, so a thicker line straddles the font's rather than
/// growing downwards from its top edge. The halving is *float* division rounded
/// half away from zero, which an integer `/ 2` would not match.
///
/// NOTE: foot applies this only when `strikeout-thickness` is set, and takes
/// `font->strikeout.position` bare otherwise. The two terms cancel when
/// `thickness` is the font's, so the branch is not needed here.
///
/// This adjusts the integer [`line_metrics`] already truncated rather than
/// recomputing the position from the float centre, because foot cannot do
/// otherwise: `struct fcft_font` hands it an `int`. [`face_decorations`] does
/// still hold the float and could recompute, but the two disagree by a pixel for some
/// inputs (centre 5.0 with a 3px font line resized to 4px: adjusting gives 6,
/// recomputing 7), so it adjusts as foot does.
fn strikeout_recentre(position: i32, font_thickness: i32, thickness: i32) -> i32 {
    let half = |t: i32| (t as f32 / 2.0).round() as i32;
    position - half(font_thickness) + half(thickness)
}

/// Resolve a points value to device pixels at `scale`, porting foot's
/// `term_pt_or_px_as_pixels` (pt path): `round(pt * scale * 96/72)`. Shared with
/// the renderer, which resolves the cursor's beam and underline thicknesses the
/// same way.
pub fn pt_to_px(pt: f32, scale: f32) -> i32 {
    (pt * scale * 96.0 / 72.0).round() as i32
}

/// One fallback font in a style's chain: its file plus face index, with the
/// loaded face filled in on first use. foot keeps the `FcPattern` and
/// instantiates the font lazily (fcft.c); Hypothesis keeps the resolved `(path,
/// index)` and loads the `Face` on demand the same way - a sorted chain can hold
/// dozens of fonts, so loading them all up front would be wasteful.
///
/// `req` is this entry's requested emphasis (its pattern's weight/slant in foot),
/// gating synthetic bold/oblique per entry; `px_offset` its own size as an
/// offset from the regular primary's (logical px) - foot instantiates every
/// fallback at its own `req_pt_size`/`req_px_size` (fcft.c), and keeping the
/// delta makes a runtime size adjustment shift every entry together, as foot's
/// `term_font_size_adjust_by_points` adds the same delta to each entry.
///
/// `face` holds only a font that has *won* a lookup, so the resident set is the
/// fonts actually being drawn from, not every font a search walked past (see
/// [`covers`](Self::covers)); the chain-head primary entry is the exception,
/// pre-loaded because it *is* the cell font. `coverage` is what a search tests
/// instead - fcft's `struct fallback::charset` - read off the face by the first
/// search that reaches the entry and kept for the session. The cell is one per
/// font file, shared by every chain entry naming it ([`share_coverage`]), so a
/// font a search walks past is opened at most once however many style chains
/// list it. A font that fails to open covers nothing, which also settles that
/// it is never opened again.
struct FallbackEntry {
    source: FaceSource,
    req: Requested,
    px_offset: f32,
    face: Option<Face>,
    coverage: SharedCoverage,
}

impl FallbackEntry {
    fn new(source: FaceSource, req: Requested, px_offset: f32) -> Self {
        Self {
            source,
            req,
            px_offset,
            face: None,
            coverage: Arc::default(),
        }
    }

    /// This entry's face: the resident one, else the file opened afresh.
    /// Returned *owned* and not stored - mapping every font a search walked
    /// past would leave the whole chain resident for the rest of the session
    /// (on a system with a few thousand fonts installed, hundreds of MB) - so
    /// only [`covers`](Self::covers) stores one, and only for a winner. `None`
    /// for a font that fails to open.
    fn open(&self) -> Option<Face> {
        self.face
            .clone()
            .or_else(|| load_face_at(&self.source.path, self.source.index))
    }

    /// Whether this entry can supply what `wanted` asks of its [`Coverage`],
    /// with its face loaded for drawing if so - the one question both searches
    /// put to an entry ([`FallbackChain::face_for_char`] asks after a code
    /// point, [`cluster_face`] after a whole cluster). fcft answers it from the
    /// charset on the pattern and instantiates only a candidate that passed;
    /// the coverage set is Hypothesis's stand-in, read off the face on the first ask
    /// and kept, so a candidate is opened at most once per session however
    /// many distinct misses, from whichever style chains, walk past it.
    fn covers(&mut self, wanted: impl FnOnce(&Coverage) -> bool) -> bool {
        // A first ask opens the face to read its set, and keeps that face at
        // hand should it win, so a first-ask winner is not opened twice. A
        // candidate opened for this alone unmaps again at return. A past loser
        // winning now is opened here; only a file that has vanished since its
        // coverage was read fails (unlikely), and the search then moves on as
        // if the entry lacked the character.
        let opened = if self.coverage.get().is_none() {
            self.open()
        } else {
            None
        };
        let coverage = self
            .coverage
            .get_or_init(|| opened.as_ref().map_or_else(Coverage::default, Coverage::of));
        if !wanted(coverage) {
            return false;
        }
        self.face = opened.or_else(|| self.open());
        self.face.is_some()
    }
}

/// Give every chain entry naming one font file - the same path and face index,
/// in whichever style chains list it - a single [`Coverage`] cell between them,
/// so the file is read for its set once rather than once per chain. The four
/// chains are sorted independently and mostly list the same fonts (fcft's
/// per-style `fcft_font` objects likewise each carry their own list).
fn share_coverage(chains: &mut [FallbackChain; 4]) {
    let mut cells: HashMap<(PathBuf, usize), SharedCoverage> = HashMap::new();
    for entry in chains.iter_mut().flat_map(|chain| chain.entries.iter_mut()) {
        let key = (entry.source.path.clone(), entry.source.index);
        entry.coverage = Arc::clone(cells.entry(key).or_default());
    }
}

/// The code points a face's `cmap` maps, as sorted disjoint inclusive ranges:
/// fcft's `struct fallback::charset`, the `FcCharSet` its searches test with
/// `FcCharSetHasChar` before ever instantiating a candidate. fontconfig hands
/// fcft that set on the sorted pattern for free; the fontconfig crate exposes no
/// charset read, and the non-fontconfig build has no pattern at all, so Hypothesis
/// reads the set off the face's own `cmap` instead, once per file, the first
/// time a search asks any entry naming it (port.rst: fallback-coverage-cmap).
///
/// Built from the very subtable `Charmap::map` answers from, walked in the
/// ascending order its tables are required to keep (the order `map`'s own
/// binary search relies on), so a search decides exactly as an open-file probe
/// of the face did. The low range and `U+FFFF` are read through `map` itself,
/// the two places the two disagree: `map` folds a symbol-encoded font's
/// `U+F0xx` remap into `U+00xx` where `enumerate` does not, and refuses
/// `U+FFFF` under a format 4 table where `enumerate` walks the sentinel segment
/// and yields it whenever that segment's delta is not one. Compact - a CJK face
/// coalesces to a couple of thousand ranges, a typical text face to a dozen -
/// where keeping the face mapped to ask its `cmap` would pin the whole file.
#[derive(Default)]
struct Coverage {
    ranges: Vec<(u32, u32)>,
}

/// One font file's [`Coverage`] cell, held by every chain entry naming that
/// file ([`share_coverage`]) and filled by whichever of them is asked first.
type SharedCoverage = Arc<OnceLock<Coverage>>;

impl Coverage {
    /// The highest code point `Charmap::map` may answer through the symbol
    /// remap (`U+0000..=U+00FF` onto `U+F000..=U+F0FF`).
    const SYMBOL_REMAP_MAX: u32 = 0xFF;
    /// The code point a format 4 table's mandatory sentinel segment ends on:
    /// `Charmap::map` refuses it under that format where `enumerate` yields it
    /// whenever the segment's delta is not one.
    const FORMAT4_SENTINEL: u32 = 0xFFFF;

    fn of(face: &Face) -> Self {
        let charmap = face_ref(face).charmap();
        let mut coverage = Self::default();
        for cp in (0..=Self::SYMBOL_REMAP_MAX).filter(|&cp| charmap.map(cp) != 0) {
            coverage.push(cp);
        }
        charmap.enumerate(|cp, _| match cp {
            // Read through `map` above.
            ..=Self::SYMBOL_REMAP_MAX => {}
            Self::FORMAT4_SENTINEL if charmap.map(cp) == 0 => {}
            _ => coverage.push(cp),
        });
        coverage
    }

    /// Add the next code point, which must lie above every one added so far:
    /// it extends the last range when adjacent to it, else opens a new one.
    fn push(&mut self, cp: u32) {
        debug_assert!(self.ranges.last().is_none_or(|&(_, end)| end < cp));
        match self.ranges.last_mut() {
            Some(last) if last.1 + 1 == cp => last.1 = cp,
            _ => self.ranges.push((cp, cp)),
        }
    }

    fn contains(&self, ch: char) -> bool {
        let cp = ch as u32;
        let i = self.ranges.partition_point(|&(_, end)| end < cp);
        self.ranges.get(i).is_some_and(|&(start, _)| start <= cp)
    }
}

/// A chain entry a search settled on: the face to draw from, plus the emphasis
/// and size that entry's own pattern asks for (foot instantiates each pattern
/// in the chain with its own). Owned, not borrowed - a [`Face`] is an `Rc`
/// handle on the mapped file, so this costs a refcount bump, not a copy.
///
/// A chain hands out one of these rather than an index into `entries`, so
/// whether an entry has its face loaded is never a question a caller can ask,
/// or get wrong.
struct Resolved {
    face: Face,
    req: Requested,
    px_offset: f32,
}

/// A style's fallback chain - foot's per-style `font->fallbacks`, with the
/// style *primary* at its head (entry 0, pre-loaded), exactly as fcft keeps the
/// primary as the first entry of the very list its searches walk. After it come
/// the style's own fallback list (the tail of its font list - `--font`'s comma
/// tail for the regular style, or the configured `font`/`font-*` tail), then
/// (with the `fontconfig` feature) the
/// fontconfig-sorted system fallbacks for the primary family; without
/// fontconfig there is no automatic tier, only the user's list. Walked in order
/// for a code point - the first entry whose [`Coverage`] has it wins - and the
/// per-`char` result is memoized (hits *and* misses, the latter as `None`) so a
/// repeat is a hash lookup. This is what lets a glyph
/// like `U+25B0 BLACK PARALLELOGRAM` (absent from a narrow primary like "Topaz
/// NG Code") still render.
#[derive(Default)]
struct FallbackChain {
    entries: Vec<FallbackEntry>,
    resolved: HashMap<(char, bool), Option<usize>>,
}

impl FallbackChain {
    /// The first chain entry that can supply `ch` - fcft's whole search: the
    /// presentation-filtered pass, then, only when a forced presentation
    /// actually filtered something, the relaxed repeat (its `goto
    /// search_fonts`), so a forced presentation is a preference, never a reason
    /// to draw nothing. `None` when nothing covers `ch`; the caller then falls
    /// back on [`head`](Self::head), as both fcft tails do.
    fn resolve(&mut self, ch: char) -> Option<Resolved> {
        let forced = forced_presentation(ch);
        if let Some(i) = self.face_for_char(ch, forced, false) {
            return Some(self.at(i));
        }
        // With no forced presentation the first pass filtered nothing, and a
        // relaxed repeat would be the same search.
        forced?;
        let i = self.face_for_char(ch, forced, true)?;
        Some(self.at(i))
    }

    /// The chain head - the style primary, which [`Font::from_faces`] inserts
    /// pre-loaded. fcft keeps the primary as the first entry of the very list
    /// its searches walk, and both its search tails fall back on it.
    fn head(&self) -> Resolved {
        self.at(0)
    }

    /// Entry `i`'s loaded face. Every entry this is asked for has one: entry 0
    /// is seeded that way ([`Font::from_faces`]) and any other is only ever
    /// named by a search it won, which [`FallbackEntry::covers`] loads it for.
    /// An entry's face is set, never cleared, so neither stops holding.
    fn face_at(&self, i: usize) -> &Face {
        self.entries[i]
            .face
            .as_ref()
            .expect("a named entry has its face")
    }

    /// Entry `i` as something to draw with.
    fn at(&self, i: usize) -> Resolved {
        let entry = &self.entries[i];
        Resolved {
            face: self.face_at(i).clone(),
            req: entry.req,
            px_offset: entry.px_offset,
        }
    }

    /// One search pass of [`resolve`](Self::resolve): the first chain entry
    /// whose face covers `ch`, loading faces lazily; `None` if none does (the
    /// primary heads the chain, so it is simply the first candidate).
    /// Memoized, misses included.
    ///
    /// A candidate whose emoji-ness disagrees with `forced` is passed over -
    /// fcft's first search pass. `relaxed` drops that filter, and is only ever
    /// set by `resolve`, immediately after the enforced pass missed: that is
    /// what entitles this pass to skip every candidate the enforced filter
    /// admitted (already tested there, with the same answer).
    /// The memo keys on whether the filter actually bites rather than on the
    /// pass: with no forced presentation the two passes are the same search,
    /// so they share one slot (and the cluster path's base-char lookup reuses
    /// the single-glyph result).
    fn face_for_char(
        &mut self,
        ch: char,
        forced: Option<Presentation>,
        relaxed: bool,
    ) -> Option<usize> {
        // Bound the memo the way the glyph caches are bounded (`Font::glyph`):
        // the keys are content-controlled, so cap the table and clear it
        // wholesale rather than letting a session that prints a lot of distinct
        // code points grow it for the process lifetime.
        //
        // Fixed where theirs follow the grid: this is reached only on a
        // glyph-cache miss, so a screen's working set never walks through it.
        const RESOLVED_CAP: usize = 4096;
        let want = if relaxed { None } else { forced };
        let key = (ch, want.is_some());
        if let Some(&cached) = self.resolved.get(&key) {
            return cached;
        }
        let mut result = None;
        for i in 0..self.entries.len() {
            // A candidate with no langset at all is never filtered out here -
            // fcft guards this test with `langset != NULL`, so a font it knows
            // nothing about stays eligible (the grapheme search below is the
            // stricter one; see [`cluster_face`]).
            let lang = self.entries[i].source.emoji_lang;
            let rejects = |want: Option<Presentation>| {
                want.is_some_and(|want| {
                    lang.is_some_and(|has_lang_emoji| presentation_rejects(want, has_lang_emoji))
                })
            };
            if rejects(want) || (relaxed && !rejects(forced)) {
                continue;
            }
            if self.entries[i].covers(|coverage| coverage.contains(ch)) {
                result = Some(i);
                break;
            }
        }
        if self.resolved.len() >= RESOLVED_CAP {
            self.resolved.clear();
        }
        self.resolved.insert(key, result);
        result
    }
}

/// The decoration metrics of one style face: fcft's `font->underline` and
/// `font->strikeout` pair, resolved to cell-top rows.
///
/// foot's `render_cell` picks `attrs_to_font(term, &cell->attrs)` and hands it to
/// `draw_underline`, `draw_styled_underline`, `draw_strikeout` and
/// `draw_underline_cursor`, each of which reads `font->underline.*` /
/// `font->strikeout.*` from it. fcft derives those per font instance
/// (`underline_strikeout_metrics`), so a family whose bold master carries
/// different `post`/OS-2 line metrics underlines a bold cell at its own row and
/// weight.
///
/// The *style primary's*, not those of whatever font a glyph came from: fcft
/// derives them once when the `fcft_font` is built, from the primary instance,
/// and the fallback instances it walks for glyph lookup never update them. So a
/// cell whose glyph resolved to a fallback is still decorated by its style
/// face.
///
/// Only these are read from the cell's face. The baseline and the cell box come
/// from the regular primary alone (foot's `term->font_baseline` / `cell_height`,
/// from `fonts[0]`), which is why the positions can be resolved to a row here
/// where foot resolves them per draw - and the beam cursor sizes itself from
/// `fonts[0]` as well, though `draw_beam_cursor` is handed the cell's font.
#[derive(Clone, Copy, Debug)]
pub struct Decorations {
    /// Y of the underline's top edge (from the cell top), in pixels, BEFORE the
    /// bottom clamp - foot's `underline_offset` (render.c), which is likewise
    /// unclamped. Each draw site clamps it with its own thickness: `cell_height -
    /// thickness` for a single/dashed/dotted line, `cell_height - thickness * 3`
    /// for double/curly, and the *cursor* thickness for the underline cursor.
    pub underline_offset: i32,
    /// Thickness of the underline line, in pixels: foot's
    /// `underline-thickness` override if it is set, else
    /// `font_underline_thickness`. Every *text* underline draws with this.
    pub underline_thickness: i32,
    /// Thickness of the underline line as the font reports it (fcft's
    /// `underline.thickness`), before that override. foot's
    /// `draw_underline_cursor` falls back to this, so the cursor keeps the
    /// font's line weight even where the text underline is resized.
    pub font_underline_thickness: i32,
    /// Y of the strikethrough's top edge (from the cell top), in pixels. It needs
    /// no adjusting at the draw site, where `underline_offset` does: foot's
    /// `draw_strikeout` has neither a clamp to shift the line back up nor an
    /// offset option to substitute, and the re-centring a `strikeout-thickness`
    /// override brings is folded in here. The cell clip still bounds an
    /// oversized line, as it does in foot.
    pub strikethrough_y: i32,
    /// Thickness of the strikethrough line, in pixels: foot's
    /// `strikeout-thickness` override if it is set, else fcft's
    /// `strikeout.thickness` (from OS/2 `yStrikeoutSize` - distinct from the
    /// underline thickness, which comes from the `post` table).
    pub strikethrough_thickness: i32,
}

/// What every cell is laid out by, whatever its emphasis: the cell box, the
/// regular primary face's baseline and glyph extents, and the configured
/// horizontal glyph offset. foot's `term->cell_width`, `term->cell_height` and
/// `term->font_baseline`, taken there from `fonts[0]` alone as they are here.
/// The per-face half is [`Decorations`].
///
/// One struct rather than loose [`Font`] fields, so a consumer takes the whole
/// set by value and a metric added here reaches it. Every field is `i32`: a
/// second declaration copied across field by field would take a mis-wired pair
/// without complaint.
#[derive(Clone, Copy, Debug)]
pub struct CellMetrics {
    /// Advance width of a cell, in pixels. Always the *single* cell width; a
    /// cell painting across two columns derives its own the way foot does
    /// (`cols * term->cell_width`).
    pub cell_width: i32,
    /// Line height of a cell, in pixels.
    pub cell_height: i32,
    /// Distance from the cell top to the baseline, in pixels.
    pub baseline: i32,
    /// Ascent above the baseline, in whole pixels (fcft/foot's
    /// `fonts[0]->ascent`). FreeType grid-fits it and fcft's `ceil` over that is
    /// a no-op, so `FtScale::ceil_px` is the whole conversion. The glyph box is
    /// `[baseline - ascent, baseline + descent]`; the line gap (if any) sits
    /// above it. Used with `descent` to size the beam cursor over the glyph.
    pub ascent: i32,
    /// Descent below the baseline, in whole pixels (fcft/foot's
    /// `fonts[0]->descent`). FreeType *floors* its own negative descender, which
    /// is the same grid-fit away from zero that `FtScale::ceil_px` applies to
    /// swash's positive one. This is a *font* metric, not `cell_height -
    /// baseline`: the two coincide only at the default line height with no
    /// vertical letter offset, and foot sizes the beam cursor from the font.
    pub descent: i32,
    /// Horizontal glyph offset within the cell (foot's `horizontal-letter-offset`
    /// -> `font_x_ofs`), in pixels; 0 unless configured. It shifts the glyph
    /// *pen* only - the cell background still fills at the cell origin, and so do
    /// the clip box and the overflow test. The vertical offset is folded into
    /// [`baseline`](Self::baseline) instead.
    pub font_x_ofs: i32,
}

/// Rasterized glyphs by code point and style face; looked up once for every
/// painted cell, hence [`BuildIntHasher`]. Both the shared table in [`Font`] and
/// the per-thread mirror in [`GlyphView`] are one of these, which is what lets a
/// view hand back the font's own entry.
///
/// NOTE: the keys here *are* untrusted - the program on the PTY picks the code
/// points it prints - and `BuildIntHasher` gives up collision resistance, so
/// colliding keys can be produced on purpose. What that wins an attacker is a
/// slower probe, and every colliding key must first be rasterized, which costs
/// orders of magnitude more than the probe it degrades. Both caches are also
/// capped and cleared wholesale. foot is exposed the same way and hashes less
/// than this does: fcft indexes its per-font cache straight off the code point.
/// In return, the hashing that took about 7% of a text frame's samples under
/// the default hasher is skipped.
type GlyphCache = HashMap<(char, u8), Arc<CachedGlyph>, BuildIntHasher>;

/// Shaped combining-clusters by `CELL_COMB_CHARS` cell value and style face: the
/// cluster half of [`GlyphCache`], shared and mirrored the same way. `None` is a
/// cluster the shaper could not build, cached so it is not attempted per frame.
type ClusterCache = HashMap<(u32, u8), Option<Arc<ClusterGlyph>>, BuildIntHasher>;

/// A loaded monospace family at a fixed pixel size.
pub struct Font {
    /// The chains and the swash contexts a rasterization walks, behind the lock
    /// a *miss* takes. See [`Rasterizer`].
    raster: Mutex<Rasterizer>,
    /// The glyphs already rasterized, behind the lock a *hit* takes: fcft's
    /// `glyph_cache` under its `glyph_cache_lock`.
    ///
    /// The entries are refcounted so a lookup can hand one back without holding
    /// the lock while the renderer blits from it. fcft hands out a bare
    /// `const struct fcft_glyph *` instead, which is sound there because its
    /// entries are freed only by `fcft_destroy`; Hypothesis's caches are bounded and
    /// clear themselves (see [`Font::glyph`]), so the same guarantee is carried
    /// by the handle rather than by never freeing.
    cache: RwLock<GlyphCache>,
    /// The clusters already shaped: fcft's `grapheme_cache` under its own
    /// `grapheme_cache_lock`, which is why this is a second lock rather than
    /// more of the one above.
    cluster_cache: RwLock<ClusterCache>,
    /// The glyphs [`box_drawing`] draws in place of the font's, a slot for
    /// each code point it covers, built on first use at the current cell size
    /// and dropped with the metrics when the size changes: foot's
    /// `term->custom_glyphs`, which it fills under the render workers' lock
    /// and frees with the fonts (`term_set_fonts`). A slot fills under its own
    /// lock here and is read without one.
    #[cfg(feature = "box-drawing")]
    custom: CustomGlyphs,
    /// Which filling of the caches above this is, so the per-thread views in
    /// front of them can tell that what they hold was rasterized at another
    /// size. See [`GlyphView`].
    generation: u64,
    /// What the glyph cache holds before clearing itself: two screens, or the
    /// floor when the grid is smaller. A screen is the largest working set there
    /// can be and a clear costs re-rasterizing it, so a cap of one screen leaves
    /// a new code point nowhere to land without evicting the screen: 8000 keys
    /// with 50 new a pass cost 105 ms a pass at a cap of 8000 and 6.6 ms at
    /// 16000 (port.rst: glyph-cache-bounded). Derived on resize rather than per
    /// lookup - this is read once per painted cell.
    glyph_cap: usize,
    /// The same for clusters, from a lower floor ([`Font::glyph_cap`]).
    cluster_cap: usize,
    px: f32,
    /// The configured size, in logical px - foot's `conf->fonts[0].arr[0]`, which
    /// `term_line_height_update` measures the current size against so a
    /// configured `line-height` zooms with the font. Never rewritten: a zoom
    /// changes `px`, a reset brings `px` back to this.
    default_px: f32,
    /// Display scale (Wayland buffer scale) the metrics were resolved at, needed
    /// to convert the point-valued metric overrides (foot's `pt_or_px`) to pixels
    /// and to size a fallback entry whose own size sits off the primary's
    /// ([`entry_px`]). Read through [`Font::scale`] outside this module.
    scale: f32,

    /// What every cell is laid out by, rewritten whenever the pixel size or the
    /// display scale changes ([`compute_metrics`]).
    pub metrics: CellMetrics,
    /// Decoration metrics per style face, indexed as the faces are
    /// ([`face_index`]). Read through [`Font::decorations`] with the cell's
    /// emphasis, as foot reads them from `attrs_to_font`'s pick.
    decor: [Decorations; 4],
}

/// A glyph slot for each code point of each range [`box_drawing`] draws
/// ([`Font::custom`]): foot's four `custom_glyphs` arrays. foot allocates each
/// on its first glyph; these are allocated up front, a few hundred slots.
#[cfg(feature = "box-drawing")]
struct CustomGlyphs {
    box_drawing: Box<[OnceLock<CachedGlyph>]>,
    braille: Box<[OnceLock<CachedGlyph>]>,
    octants: Box<[OnceLock<CachedGlyph>]>,
    legacy: Box<[OnceLock<CachedGlyph>]>,
}

#[cfg(feature = "box-drawing")]
impl CustomGlyphs {
    fn new() -> Self {
        use box_drawing::{
            BOX_DRAWING_FIRST, BOX_DRAWING_LAST, BRAILLE_FIRST, BRAILLE_LAST, LEGACY_FIRST,
            LEGACY_LAST, OCTANTS_FIRST, OCTANTS_LAST,
        };
        let slots = |first: u32, last: u32| (first..=last).map(|_| OnceLock::new()).collect();
        Self {
            box_drawing: slots(BOX_DRAWING_FIRST, BOX_DRAWING_LAST),
            braille: slots(BRAILLE_FIRST, BRAILLE_LAST),
            octants: slots(OCTANTS_FIRST, OCTANTS_LAST),
            legacy: slots(LEGACY_FIRST, LEGACY_LAST),
        }
    }

    /// The slot for `wc`, if it is a code point [`box_drawing`] draws: foot's
    /// `render_cell` picks the array by the same ranges.
    ///
    /// Asked for every painted cell, so the four ranges sit behind a test of
    /// the two spans they lie in, which Latin and CJK text both fail at once;
    /// in my tests the four alone cost a `scroll-page` frame ~0.4% more
    /// instructions, and one span over all four a `unicode` frame ~0.3%.
    #[inline]
    fn slot(&self, wc: u32) -> Option<&OnceLock<CachedGlyph>> {
        use box_drawing::{
            BOX_DRAWING_FIRST, BOX_DRAWING_LAST, BRAILLE_FIRST, BRAILLE_LAST, LEGACY_FIRST,
            LEGACY_LAST, OCTANTS_FIRST, OCTANTS_LAST,
        };
        if !matches!(wc, BOX_DRAWING_FIRST..=BRAILLE_LAST | OCTANTS_FIRST..=LEGACY_LAST) {
            return None;
        }
        let (slots, first) = match wc {
            BOX_DRAWING_FIRST..=BOX_DRAWING_LAST => (&self.box_drawing, BOX_DRAWING_FIRST),
            BRAILLE_FIRST..=BRAILLE_LAST => (&self.braille, BRAILLE_FIRST),
            OCTANTS_FIRST..=OCTANTS_LAST => (&self.octants, OCTANTS_FIRST),
            LEGACY_FIRST..=LEGACY_LAST => (&self.legacy, LEGACY_FIRST),
            _ => return None,
        };
        Some(&slots[(wc - first) as usize])
    }
}

/// The rasterizing half of a [`Font`]: what a glyph *miss* walks, behind fcft's
/// `font->lock`, so the render workers can share a single font.
///
/// fcft's shape, and the reason it is a second lock rather than the write half
/// of the cache's. `fcft_rasterize_char_utf32` probes the glyph cache under
/// `font->glyph_cache_lock` held for read and, on a miss, *drops that lock* for
/// the font's mutex, re-probes - another thread may have filled the entry while
/// it waited - then rasterizes and inserts, taking the cache's write half only
/// where it swaps the table (`glyph_cache_resize`). So a rasterization holds off
/// other rasterizations and nothing else: every other thread's probe runs
/// through it. Folding the two into one `RwLock` would instead have a miss hold
/// every hit off for as long as it takes to open a fallback font file and scan
/// its cmap - and the frame after a zoom, where every per-thread view is cold
/// (see [`GlyphView`]), is exactly a frame of simultaneous misses and hits.
///
/// The lock order is this one before the caches, and only [`Font::glyph`] and
/// [`Font::cluster_glyph`] hold both.
///
/// The metrics and decoration rows are *not* in here: they are fixed for the
/// font's size and the renderer reads them per cell, so they stay plain fields
/// of [`Font`].
struct Rasterizer {
    /// Per-style fallback chains (foot's `font->fallbacks`, one per style face),
    /// each headed by that style's pre-loaded primary. After it comes the
    /// style's own fallback list (the tail of its font list) followed by the
    /// fontconfig-sorted system fallbacks (just the style list, with no
    /// automatic tier, without the `fontconfig` feature). Indexed by the
    /// style face index (0..4). See [`Font::load`] and [`FallbackChain`].
    fallback: [FallbackChain; 4],
    context: ScaleContext,
    /// Shaper for combining-character clusters (mark positioning via the font's
    /// GPOS table); ordinary single glyphs bypass it via [`Font::glyph`].
    shape_context: ShapeContext,
}

/// The rasterizer, poison-tolerantly, as `render::workers` takes its queue: a
/// rasterization can panic (a malformed font file reaches swash), and the thread
/// it panics on is the calling thread as often as a worker, since the caller
/// paints rows too. A worker that then found the lock poisoned would panic in
/// turn - and a worker's panic aborts the process, so an orderly unwind on the
/// main thread would end in a core dump raised from a render thread instead.
/// What a panicked rasterization can leave behind is a fallback chain with a
/// face half-resolved, which the next lookup resolves again.
fn raster_lock(raster: &Mutex<Rasterizer>) -> MutexGuard<'_, Rasterizer> {
    raster.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A cache for reading, poison-tolerantly - see [`raster_lock`].
fn cache_read<T>(cache: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    cache.read().unwrap_or_else(PoisonError::into_inner)
}

/// A cache for writing, poison-tolerantly - see [`raster_lock`].
fn cache_write<T>(cache: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    cache.write().unwrap_or_else(PoisonError::into_inner)
}

/// A cache held exclusively, poison-tolerantly - see [`raster_lock`]. No lock is
/// taken: the caller owns the font.
fn cache_get_mut<T>(cache: &mut RwLock<T>) -> &mut T {
    cache.get_mut().unwrap_or_else(PoisonError::into_inner)
}

impl Font {
    /// What the grid-relative caps never go under - see [`Font::glyph_cap`],
    /// which is where the policy is.
    const GLYPH_CACHE_FLOOR: usize = 4096;
    const CLUSTER_CACHE_FLOOR: usize = 1024;

    /// Load a monospace family at `px` pixels. `spec` is the regular-style font
    /// list (foot's `fonts[0]`): its primary entry's family *name* is resolved via
    /// fontconfig (or a directory scan without it), or its path loaded directly,
    /// and its remaining entries are the regular fallbacks. An empty list - or a
    /// primary name/path that can't be resolved - falls back to the system default
    /// monospace ([`load_default_family`]). The bold / italic / bold-italic lists
    /// come from the config (see [`style_lists`]). This variant reads the
    /// compile-time config directly and is what the font tests use; the
    /// backends call [`Font::load_with`].
    #[allow(dead_code)]
    pub fn load(spec: &FontSpec, px: f32) -> Result<Self, String> {
        Self::load_impl(spec, [None; 3], px, 96.0)
    }

    /// Load the regular list plus explicit bold / italic / bold-italic lists.
    /// `styled` entries are the configured style primaries; `None` entries derive
    /// the style from `spec`, exactly as foot's `fonts[i] else fonts[0]`. The
    /// backends pass the lists resolved from `Args` (compile-time config plus the
    /// runtime config file); the bare [`Font::load`] reads the compile-time
    /// config directly, which is what the font tests want.
    pub fn load_with(
        spec: &FontSpec,
        styled: [Option<&FontSpec>; 3],
        px: f32,
    ) -> Result<Self, String> {
        Self::load_impl(spec, styled, px, 96.0)
    }

    /// Load at a display DPI, as the X11 backend does to match Xft: every point
    /// size in the lists resolves at `dpi`, while explicit pixel sizes stay put.
    /// Returns the font and the primary pixel size it loaded at, which is the
    /// window's zoom baseline.
    pub fn load_at_dpi(
        spec: &FontSpec,
        styled: [Option<&FontSpec>; 3],
        dpi: f32,
    ) -> Result<(Self, f32), String> {
        let spec = spec.at_dpi(dpi);
        let styled = styled.map(|spec| spec.map(|spec| spec.at_dpi(dpi)));
        let px = spec.size_px().unwrap_or(DEFAULT_ENTRY_PX).max(1.0);
        Ok((
            Self::load_impl(&spec, styled.each_ref().map(Option::as_ref), px, dpi)?,
            px,
        ))
    }

    /// [`Font::load`] with the styled lists and the DPI their point sizes resolve
    /// at.
    fn load_impl(
        spec: &FontSpec,
        styled: [Option<&FontSpec>; 3],
        px: f32,
        dpi: f32,
    ) -> Result<Self, String> {
        // Parse the config's styled lists before any font loads: a blank or
        // malformed `font-*` exits, and foot fails config load before it
        // touches a font, so the error must neither trail font warnings nor
        // hide behind a font that fails to load.
        let lists = style_lists(spec, styled, dpi);
        let family = match spec.primary() {
            Some(entry) if entry.family.is_some() => {
                if let Some(family) = load_family(entry) {
                    family
                } else {
                    let name = entry.family.as_deref().unwrap_or_default();
                    eprintln!("hypothesis: font '{name}' not found, falling back to default");
                    load_default_family()?
                }
            }
            // A family-less entry (`-f ':pixelsize=20'`): foot hands the pattern
            // to fontconfig's default substitution, so the system's default
            // *family* applies - not the "monospace" alias used when nothing is
            // configured at all.
            Some(entry) => family_less_family(entry)?,
            None => load_default_family()?,
        };
        // foot warns at startup when the primary font is not monospace
        // (check_if_font_is_monospaced, called from foot's main); advice only,
        // the load proceeds either way.
        let (regular_face, _) = &family[0];
        if !check_if_font_is_monospaced(regular_face) {
            let name = family_name(&face_ref(regular_face)).unwrap_or_default();
            eprintln!(
                "hypothesis: {name}: font does not appear to be monospace; check your font configuration"
            );
        }
        let mut styles = style_loads(lists, family);
        apply_face_overrides(&mut styles);
        let fallback = build_fallback_chains(&styles, px);
        Ok(Self::from_faces(styles, fallback, px))
    }

    /// Assemble a `Font` from the four style loads + fallback at pixel size
    /// `px` and compute its metrics. `fallback` holds each style's fallback
    /// *tail* (the user list + system tier); the style primary is seeded here as
    /// its chain's entry 0, pre-loaded - fcft keeps the primary at the head of
    /// `font->fallbacks`, and seeding it in the one place the struct is built
    /// keeps the tests' chains structured like the real ones
    /// ([`StyleLoad::into_head`]). The single place the struct is built, shared
    /// by [`Font::load`] and the tests so they can't drift when a field is
    /// added.
    fn from_faces(styles: [StyleLoad; 4], mut fallback: [FallbackChain; 4], px: f32) -> Self {
        for style in styles {
            fallback[style.slot].entries.insert(0, style.into_head(px));
        }
        share_coverage(&mut fallback);
        // Loaded at 1x; the window calls `set_pixel_size` with the display
        // scale once it has one.
        let scale = 1.0;
        // Derived before the struct exists, so a `Font` never exists with an
        // unfilled cell box - fcft likewise derives both as the `fcft_font` is
        // built.
        let (metrics, decor) = compute_metrics(
            &fallback,
            StyleRaster {
                base_px: px,
                scale,
                zoom: 1.0,
            },
        );
        Self {
            generation: next_cache_generation(),
            raster: Mutex::new(Rasterizer {
                fallback,
                context: ScaleContext::new(),
                shape_context: ShapeContext::new(),
            }),
            cache: RwLock::default(),
            cluster_cache: RwLock::default(),
            #[cfg(feature = "box-drawing")]
            custom: CustomGlyphs::new(),
            // No grid until the first configure; the floors carry until then.
            glyph_cap: Self::GLYPH_CACHE_FLOOR,
            cluster_cap: Self::CLUSTER_CACHE_FLOOR,
            px,
            default_px: px,
            scale,
            metrics,
            decor,
        }
    }

    /// The display scale the metrics were resolved at. `Font` keeps a copy of its
    /// own because it resolves the point-valued overrides at load, where foot has
    /// no second copy: every conversion there reads `term->scale`. Exposed so
    /// `render` can size the cursor metrics at the scale the cell box they are
    /// drawn into was built at. Read-only because it is only ever written where
    /// the metrics are - `compute_metrics` takes it as an input - so the two
    /// cannot come apart.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Re-derive the cell metrics and decoration rows at a new pixel size, and
    /// drop the glyph cache.
    /// Reuses the already-loaded face bytes (no disk I/O). Used when the output
    /// scale changes (HiDPI): the font is loaded at `FONT_PX * scale`.
    pub fn set_pixel_size(&mut self, px: f32, scale: f32) {
        if px == self.px && scale == self.scale {
            return;
        }
        self.px = px;
        self.scale = scale;
        let style = self.style_raster();
        // Sole owner here (`&mut self`), so the locks are taken without blocking
        // - and a render is never in flight, since the renderer holds the font
        // shared for the whole frame.
        cache_get_mut(&mut self.cache).clear();
        cache_get_mut(&mut self.cluster_cache).clear();
        let raster = self
            .raster
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let (metrics, decor) = compute_metrics(&raster.fallback, style);
        (self.metrics, self.decor) = (metrics, decor);
        // Drawn for the old cell, as foot frees them with the fonts.
        #[cfg(feature = "box-drawing")]
        {
            self.custom = CustomGlyphs::new();
        }
        // The views in front of the caches hold entries at the old size.
        self.generation = next_cache_generation();
    }

    /// The cell-exact glyph [`box_drawing`] draws for `wc` in place of the
    /// font's: `None` for a code point it does not draw. Built on first use at
    /// the current cell size, every worker sharing the one slot, as foot's
    /// `render_cell` reads `term->custom_glyphs` ahead of its font lookup.
    #[cfg(feature = "box-drawing")]
    #[inline]
    pub fn custom_glyph(&self, wc: u32) -> Option<&CachedGlyph> {
        let slot = self.custom.slot(wc)?;
        Some(slot.get_or_init(|| CachedGlyph {
            cols: 1,
            raster: Some(box_drawing::glyph(wc, self.metrics, self.scale)),
        }))
    }

    /// Without the `box-drawing` feature every glyph is the font's: what foot
    /// draws with `box-drawings-uses-font-glyphs=yes`. A method all the same,
    /// standing in for the one above.
    #[cfg(not(feature = "box-drawing"))]
    #[inline]
    #[allow(clippy::unused_self)]
    pub fn custom_glyph(&self, _wc: u32) -> Option<&CachedGlyph> {
        None
    }

    /// Size the caches for a grid of `cells` cells ([`Font::glyph_cap`]). A
    /// shrink takes effect at the next clear, not here.
    pub fn set_grid_cells(&mut self, cells: usize) {
        let screens = cells * 2;
        self.glyph_cap = screens.max(Self::GLYPH_CACHE_FLOOR);
        self.cluster_cap = screens.max(Self::CLUSTER_CACHE_FLOOR);
    }

    /// Whether the regular primary face has a glyph for `ch`. foot reaches this
    /// via `fcft_precompose(term->fonts[0], ..)` (terminal.c), whose `_from_primary`
    /// outputs come from `FcCharSetHasChar(primary->charset, ..)` inside fcft
    /// (fcft.c) - `primary` is the front of the regular font's fallback list,
    /// and that charset is fontconfig's `FC_CHARSET` (fcft.c), not a
    /// live FreeType cmap. Hypothesis instead probes the FreeType cmap of the regular
    /// primary *only* - not the fallback chain, not the bold/italic faces. The
    /// terminal's combining-mark pre-composition decision (the font-aware
    /// `terminal::precompose::PrecomposeCoverage::use_precomposed`) consults it to
    /// match foot's font-aware choice. Size-independent, so the window probes it
    /// once after load.
    pub fn covers_char(&self, ch: char) -> bool {
        face_ref(regular_face(&raster_lock(&self.raster).fallback))
            .charmap()
            .map(ch)
            != 0
    }

    /// The decoration metrics of the style face a cell with this emphasis is
    /// decorated by - foot's `attrs_to_font(term, &cell->attrs)`. The chain head,
    /// even where the cell's glyph resolves to a fallback (see [`Decorations`]).
    pub fn decorations(&self, bold: bool, italic: bool) -> Decorations {
        self.decor[face_index(bold, italic)]
    }

    /// Rasterize `ch` in the given style, walking this style's fallback chain
    /// (the primary at its head, then the style's own fallback list, then the
    /// fontconfig-sorted system fallbacks) and caching the result with the
    /// code point's column count. The raster is `None` for a blank glyph
    /// (space); a code point *no* font maps renders the primary's `.notdef`
    /// tofu box, as foot does.
    ///
    /// Shared (`&self`) because every render worker calls it on the one font, as
    /// foot's do on the one `fcft_font`; the handle it returns keeps the entry
    /// alive after the lock is dropped (see [`Font::cache`]).
    pub fn glyph(&self, ch: char, bold: bool, italic: bool) -> Arc<CachedGlyph> {
        // Bound the cache: keys are content-controlled (every distinct CJK/emoji
        // code point a long session renders), so cap the table and clear it
        // wholesale on overflow rather than letting it grow for the process
        // lifetime. fcft never frees an entry before `fcft_destroy`, which it
        // can afford because it hands out bare pointers into the table
        // (port.rst: glyph-cache-bounded); the cap itself is `Font::glyph_cap`.
        //
        // Tested on the length alone, and on a miss - the only call that can
        // grow the table - rather than on every call: the table reaches the cap
        // plus one and the next miss clears it. A clear can happen with a frame in
        // flight, since the entries the renderer is holding are refcounted and
        // outlive their removal from the table. What a clear costs is
        // re-rasterization, and one code point can be rasterized once per
        // [`GlyphView`] that held it across the clear - see there.
        let idx = face_index(bold, italic);
        let key = (ch, idx as u8);
        // A hit - every painted cell but the first that shows its glyph - takes
        // the cache shared, so the workers probe in parallel: fcft's
        // `pthread_rwlock_rdlock` and its one probe.
        if let Some(entry) = cache_read(&self.cache).get(&key) {
            return Arc::clone(entry);
        }
        let style = self.style_raster();
        // The miss: fcft drops the read lock for the font's mutex, so what a
        // rasterization holds off is other rasterizations, not the probes above
        // (see [`Rasterizer`]).
        let raster = &mut *raster_lock(&self.raster);
        // fcft's re-probe after taking the mutex: another thread that missed on
        // this key while this one waited has rasterized it since, and its glyph
        // is handed back rather than the code point rasterized twice. Only this
        // path inserts, and it holds the mutex, so the answer cannot go stale
        // between here and the insert below.
        if let Some(entry) = cache_read(&self.cache).get(&key) {
            return Arc::clone(entry);
        }
        let glyph = Arc::new(CachedGlyph {
            cols: char_width(ch as u32).max(1),
            raster: rasterize_with_fallback(
                &mut raster.fallback[idx],
                &mut raster.context,
                ch,
                style,
            ),
        });
        // The exclusive half taken for the insert alone, as fcft takes its write
        // lock only to swap the resized table in.
        let cache = &mut *cache_write(&self.cache);
        if cache.len() > self.glyph_cap {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&glyph));
        glyph
    }

    /// The rasterizing half, for the tests that walk the fallback chains. Handed
    /// to a closure rather than returned: the lock it is behind is the one a
    /// lookup takes on a miss, so a guard that outlived the call would let a
    /// `glyph` call deadlock the calling thread on its own guard.
    #[cfg(test)]
    fn with_raster<R>(&self, f: impl FnOnce(&Rasterizer) -> R) -> R {
        f(&raster_lock(&self.raster))
    }

    /// Which filling of the caches this is (see [`next_cache_generation`]): a
    /// [`GlyphView`] holding entries from an earlier one must drop them, because
    /// they were rasterized at another size.
    ///
    /// Only `set_pixel_size` moves it, and that takes `&mut self` - so this is a
    /// plain field, read on the render threads exactly as `metrics` and `decor`
    /// are, and for the same reason: the exclusive borrow that writes it is the
    /// synchronization, since no frame can be in flight for it. A cap clear does
    /// *not* move it. Those entries are still the right size, and a view holding
    /// one keeps painting the same glyph; what a clear frees is the shared
    /// table, and what a view holds past it is bounded by its own cap.
    const fn cache_generation(&self) -> u64 {
        self.generation
    }

    /// The sizing bundle for the free-function rasterizers (see [`StyleRaster`]).
    fn style_raster(&self) -> StyleRaster {
        StyleRaster {
            base_px: self.px,
            scale: self.scale,
            // Current over configured size, both logical: foot's `change`
            // (`term_line_height_update`) is the same ratio in points, and the
            // dpi cancels out of it as the scale does here.
            zoom: (self.px / self.scale) / self.default_px,
        }
    }

    /// Shape a combining-character cluster (base char + >=1 combining marks) into
    /// its positioned sub-glyphs, caching the result. The run is shaped so marks
    /// land in their GPOS-defined positions; each sub-glyph is returned separately
    /// (mono or colour) so the renderer can composite it with the right treatment
    /// (see [`ClusterGlyph`]). `chars` must be non-empty, and `wc` is the cell's
    /// `CELL_COMB_CHARS` key (the cache key; see `terminal::Composed`). Used by
    /// `render.rs`.
    pub fn cluster_glyph(
        &self,
        wc: u32,
        chars: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<Arc<ClusterGlyph>> {
        // Bound the cache exactly as `glyph` bounds its single-char cache,
        // including testing the length alone so a hit is one probe.
        let idx = face_index(bold, italic);
        let key = (wc, idx as u8);
        // The shared-lock probe, the mutex, the re-probe and the insert of
        // `glyph`, over the cluster table and its own lock: see there.
        if let Some(entry) = cache_read(&self.cluster_cache).get(&key) {
            return entry.clone();
        }
        let style = self.style_raster();
        let raster = &mut *raster_lock(&self.raster);
        if let Some(entry) = cache_read(&self.cluster_cache).get(&key) {
            return entry.clone();
        }
        let cluster = rasterize_cluster(
            &mut raster.fallback[idx],
            &mut raster.context,
            &mut raster.shape_context,
            chars,
            style,
        )
        .map(Arc::new);
        let cache = &mut *cache_write(&self.cluster_cache);
        if cache.len() > self.cluster_cap {
            cache.clear();
        }
        cache.insert(key, cluster.clone());
        cluster
    }
}

/// A generation no font's caches have been at before: every filling of every
/// font's caches gets one of these, so a [`GlyphView`] cannot answer from what
/// it held before a resize - or, were a second font ever loaded at run-time,
/// from the wrong font's entries. `GlyphView::new` starts below the first, so a
/// fresh view adopts the font's on its first lookup.
fn next_cache_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One render thread's view of a [`Font`]'s glyph caches: what it has already
/// looked up, kept so that painting a cell reaches no shared state at all.
///
/// The caches themselves are behind the font's lock, and fcft has every cell
/// take it - `fcft_rasterize_char_utf32` read-locks around the probe, and
/// `render_cell` calls it once per painted cell. A read lock is still a write to
/// the lock word, so that is one contended atomic per painted cell on one cache
/// line, which is what a text frame comes to spend its time on once there is a
/// thread per CPU - and it is why a blank frame, which resolves no glyphs, went
/// on scaling where a text frame stopped. So each thread keeps what it has
/// resolved and takes the lock only for a key it has not seen. foot has no
/// equivalent; the entries handed out are the shared cache's own, so nothing
/// about the glyphs differs (port.rst: glyph-cache-per-thread, which carries the
/// measurements).
///
/// A view holds refcounted handles, not copies, so what it costs is a pointer
/// per key per thread and not a second bitmap - with one exception. The shared
/// caches clear themselves wholesale when they overflow their cap
/// ([`Font::glyph`]), and a view that held an entry across such a clear is then
/// its last owner: another thread that was *not* holding it misses in the
/// emptied table and rasterizes the same code point again. In my tests that cost
/// two to six times what one thread alone did, not the per-thread bound's 64 -
/// the threads move through the same keys. And at two screens of cap
/// ([`Font::glyph_cap`]), no screen overflows on its own.
pub struct GlyphView {
    /// The filling of the font's caches these entries came from. Anything held
    /// from an earlier one is dropped - see [`Font::cache_generation`].
    generation: u64,
    /// Mirrors of the font's two caches, keyed and hashed the same way and
    /// capped at the font's own ([`Font::glyph_cap`]), so a working set the font
    /// holds is one a view holds too. A tighter view would clear on every new key
    /// and send every cell back to the shared lock. What they cost is a pointer
    /// table per thread: tens of MB at a 4K grid, if every view fills.
    cache: GlyphCache,
    cluster_cache: ClusterCache,
}

impl Default for GlyphView {
    fn default() -> Self {
        Self::new()
    }
}

impl GlyphView {
    pub fn new() -> Self {
        Self {
            generation: 0,
            cache: HashMap::default(),
            cluster_cache: HashMap::default(),
        }
    }

    /// The glyph for `ch` in this style, from the view when it holds it and from
    /// the font's cache when it does not. Identical to [`Font::glyph`] in what it
    /// answers.
    pub fn glyph(&mut self, font: &Font, ch: char, bold: bool, italic: bool) -> &CachedGlyph {
        self.sync(font);
        if self.cache.len() > font.glyph_cap {
            self.cache.clear();
        }
        self.cache
            .entry((ch, face_index(bold, italic) as u8))
            .or_insert_with(|| font.glyph(ch, bold, italic))
    }

    /// The shaped cluster for `wc`, as [`Font::cluster_glyph`] answers it.
    pub fn cluster_glyph(
        &mut self,
        font: &Font,
        wc: u32,
        chars: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<&ClusterGlyph> {
        self.sync(font);
        if self.cluster_cache.len() > font.cluster_cap {
            self.cluster_cache.clear();
        }
        self.cluster_cache
            .entry((wc, face_index(bold, italic) as u8))
            .or_insert_with(|| font.cluster_glyph(wc, chars, bold, italic))
            .as_deref()
    }

    /// Let go of every entry held. The renderer calls this where it reclaims
    /// its other per-thread buffers (`Workers::reclaim`): the entries are
    /// correct until then, but a window or font that is no longer current is not
    /// worth holding bitmaps for.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.cluster_cache.clear();
    }

    /// Drop everything held if the font has re-filled its caches at another size
    /// since. One field read and a predicted compare per lookup, of a word
    /// written only under `&mut Font`.
    fn sync(&mut self, font: &Font) {
        let generation = font.cache_generation();
        if self.generation != generation {
            self.generation = generation;
            self.clear();
        }
    }
}

/// The regular primary face: the pre-loaded head of the regular style's chain,
/// its single owner - exactly fcft's `tll_front(font->fallbacks).font`.
fn regular_face(fallback: &[FallbackChain; 4]) -> &Face {
    fallback[0].face_at(0)
}

/// A glyph's advance as fcft hands it to foot, `glyph->advance.x`: FreeType's
/// hinted `horiAdvance`, a whole pixel before fcft's `int` field ever sees it.
/// Under the autohinter (`hintslight`, fontconfig's default) that is
/// `FT_PIX_ROUND(FT_MulFix(units, x_scale))`, the round `af_loader_load_glyph`
/// (afloader.c) ends with whatever the hint style. swash exposes only the
/// linear advance, but the grid-fit is arithmetic on font units, so
/// [`FtScale::round_px`] reproduces it - exactly, in my tests, for every
/// installed monospace font at every size tried. Full hinting runs a TrueType
/// font's own bytecode, which can move the advance before the same round, and
/// no arithmetic follows that (port.rst: cell-width-unhinted).
fn hinted_advance(font: &FontRef, ft_scale: FtScale, gid: GlyphId) -> i32 {
    ft_scale.round_px(font.glyph_metrics(&[]).advance_width(gid))
}

/// The cell box and every style face's decoration rows, at the size and display
/// scale `style` names. fcft derives both when the `fcft_font` is built, so
/// [`Font::from_faces`] can hand back a font that already has them and
/// [`Font::set_pixel_size`] can re-derive both together.
///
/// The chain heads are the whole input: the cell box comes from the regular
/// primary alone (foot's `fonts[0]`), each face's decorations from its own head.
fn compute_metrics(
    fallback: &[FallbackChain; 4],
    style: StyleRaster,
) -> (CellMetrics, [Decorations; 4]) {
    let face = regular_face(fallback);
    let font = FontRef {
        data: face.data.as_slice(),
        offset: face.offset,
        key: face.key,
    };
    let face_metrics = font.metrics(&[]);
    // The primary is its style's entry 0, so it renders at `entry_px` with no
    // offset - the same size its glyphs are rasterized at, and the same one
    // the decorations below scale by. Taking `style.base_px` bare here
    // instead would skip the floor and size the cell box below what it draws.
    let primary_px = entry_px(style, 0.0);
    let ft_scale = FtScale::at(primary_px, face_metrics.units_per_em);

    // Cell width from the 'M' advance, falling back to the font's max advance
    // (hhea max_advance) when 'M' is absent - foot's term_set_fonts uses
    // `M->advance.x` else `fonts[0]->max_advance.x` (terminal.c). Both are
    // whole pixels by the time foot reads them: the glyph advance is grid-fit
    // by hinting (see [`hinted_advance`]), and `max_advance` is grid-fit when
    // the face is sized, which fcft then `ceil`s as a no-op. `round_px` is
    // each of them exactly (port.rst: cell-width-unhinted).
    let gid = font.charmap().map('M');
    let mut cell_width = if gid != 0 {
        hinted_advance(&font, ft_scale, gid)
    } else {
        ft_scale.round_px(face_metrics.max_width)
    }
    .max(1);
    // foot's `letter-spacing` widens (or narrows) the cell (term_set_fonts:
    // `cell_width = advance + letter_spacing`). Default `None` is no change.
    if let Some(pt) = LETTER_SPACING {
        cell_width = (cell_width + pt_to_px(pt, style.scale)).max(1);
    }
    // fcft/foot's `fonts[0]->ascent` / `->descent`: `ceil(ascent * fixup)` and
    // `ceil(-descent * fixup)` over values FreeType has already grid-fit, so
    // the `ceil` is a no-op and [`FtScale::ceil_px`] is the whole of it. fcft
    // negates because FreeType's descender is negative; swash reports it
    // positive-down, so there is no minus here. `term_set_fonts`,
    // `term_font_baseline` and `draw_beam_cursor` all take them as they come,
    // and Hypothesis keeps them for the beam cursor and the `line-height` baseline.
    let CellBox {
        ascent,
        descent,
        mut cell_height,
        mut baseline,
    } = face_cell_box(
        ft_scale,
        face_metrics.ascent,
        face_metrics.descent,
        face_metrics.leading,
    );
    // foot's letter offsets (term_set_fonts `font_x_ofs`/`font_y_ofs`): the
    // horizontal offset shifts the glyph at blit time, the vertical offset is
    // folded into the baseline (term_font_baseline). Default 0.
    let font_x_ofs = H_LETTER_OFFSET.map_or(0, |pt| pt_to_px(pt, style.scale));
    let y_ofs = V_LETTER_OFFSET.map_or(0, |pt| pt_to_px(pt, style.scale));
    if let Some(pt) = LINE_HEIGHT {
        // foot's `line-height`: a custom cell height with the glyph box centred
        // in it (term_line_height_update + term_font_baseline). The default
        // path keeps `cell_box`'s height/baseline byte-for-byte.
        //
        // Zoomed with the font first, as `term_line_height_update` scales the
        // configured points by `change` before `term_pt_or_px_as_pixels` sees
        // them; without it a zoom would grow the glyph box inside a fixed cell
        // and crop the glyph tops.
        cell_height = pt_to_px(pt * style.zoom, style.scale).max(1);
        let font_height = ascent + descent;
        let glyph_top_y = ((cell_height - font_height) as f32 / 2.0).round() as i32;
        baseline = y_ofs + cell_height - glyph_top_y - descent;
    } else {
        baseline += y_ofs;
    }
    let metrics = CellMetrics {
        cell_width,
        cell_height,
        baseline,
        ascent,
        descent,
        font_x_ofs,
    };

    // Decorations come from the cell's own face, so derive them for all four
    // (foot: fcft runs `underline_strikeout_metrics` per font instance, and
    // `render_cell` reads the pick of `attrs_to_font`). Each face renders at
    // its own entry's size, as its glyphs do. They hang off the settled
    // baseline, so a `line-height` cell carries its decorations with the glyph
    // box it centred.
    let decor = std::array::from_fn(|idx| {
        let head = fallback[idx].at(0);
        face_decorations(&face_ref(&head.face), style, head.px_offset, baseline)
    });
    (metrics, decor)
}

/// Sizing context for the free functions that size a face - the rasterizers,
/// which [`Font::glyph`] / [`Font::cluster_glyph`] precompute it for so they can
/// split-borrow the `Font` fields they mutate, and [`face_decorations`].
/// Per-entry emphasis and size offsets ride on the chain entries themselves
/// ([`FallbackEntry`]) - the style primary's on its chain-head entry.
#[derive(Clone, Copy)]
struct StyleRaster {
    /// Regular-primary device px (the cell-defining size); entry size offsets
    /// apply on top (see [`entry_px`]).
    base_px: f32,
    /// Display scale - entry size offsets are logical px and scale with it, as
    /// do the point-valued metric overrides.
    scale: f32,
    /// The font size relative to the configured one (1.0 until zoomed), foot's
    /// `change` in `term_line_height_update`. Only the `line-height` override
    /// reads it: the glyph box grows with the font on its own, a configured cell
    /// height has to be told to.
    zoom: f32,
}

/// The device pixel size for an entry whose own size sits `px_offset` logical
/// px from the regular primary's: foot instantiates every list entry at its own
/// size (fcft `req_pt_size`/`req_px_size`), inside the primary-sized cell.
/// One face's underline and strikeout rows and weights, ported from fcft's
/// `underline_strikeout_metrics` (subprojects/fcft/fcft.c) and foot's
/// render-time offsets (render.c `draw_underline` / `draw_strikeout`).
/// `line_metrics` does fcft's per-line conversion; the row (from the cell top)
/// is then `baseline - position`, with `baseline` the regular face's, as foot's
/// `term->font_baseline` is.
///
/// swash's `underline_offset` is the raw post-table underline position (see
/// [`ft_underline_position`]) and `stroke_size` the post-table underline
/// thickness (swash overwrites OS/2 `yStrikeoutSize` with it); the strikeout
/// size and position come straight from OS/2 (via `os2_strikeout`). The face
/// renders at its own entry's size, as its glyphs do ([`entry_px`]).
fn face_decorations(
    font: &FontRef,
    style: StyleRaster,
    px_offset: f32,
    baseline: i32,
) -> Decorations {
    let metrics = font.metrics(&[]);
    let ft_scale = FtScale::at(entry_px(style, px_offset), metrics.units_per_em);
    // fcft reads these from `size->metrics`, where FreeType has already
    // grid-fitted them. Only the two estimates below read them.
    let ascent = f64::from(ft_scale.ceil_px(metrics.ascent));
    let descent = f64::from(ft_scale.ceil_px(metrics.descent));

    let u_units = ft_underline_position(metrics.underline_offset, metrics.stroke_size);
    let mut u_pos = ft_scale.px(u_units);
    let mut u_thick = ft_scale.px(metrics.stroke_size);
    if u_pos == 0.0 {
        // No post-table info: foot's estimate (fcft.c).
        u_thick = (descent / 5.0).abs();
        u_pos = -2.0 * u_thick;
    }
    let (underline_pos, font_underline_thickness) = line_metrics(u_pos, u_thick);
    // foot's `underline-thickness` resizes the *text* underline only; the
    // underline cursor reads the font metric (render.c `draw_underline_cursor`),
    // so both are kept. The floor is fcft's own (`round(max(1., thickness))`)
    // applied to the override too: foot leaves the override unfloored and then
    // divides by it (port.rst: dotted-underline-zero-thickness-divide).
    let underline_thickness = UNDERLINE_THICKNESS.map_or(font_underline_thickness, |pt| {
        pt_to_px(pt, style.scale).max(1)
    });
    // foot's `underline_offset` (render.c) is unclamped; the bottom clamp belongs
    // to each draw site, which applies it with its own thickness.
    //
    // foot's `underline-offset` (use_custom_underline_offset) instead positions
    // the underline that many points below the baseline absolutely, ignoring the
    // font metric - so every face lands on the same row. Default `None` keeps the
    // font metric.
    let underline_offset = UNDERLINE_OFFSET.map_or_else(
        || baseline - underline_pos,
        |pt| baseline + pt_to_px(pt, style.scale),
    );

    let (mut s_pos, mut s_thick) = os2_strikeout(font).map_or((0.0, 0.0), |(pos, size)| {
        (ft_scale.px(pos), ft_scale.px(size))
    });
    if s_pos == 0.0 {
        // No OS/2 strikeout: foot's xterm-derived estimate (fcft.c), reusing the
        // underline thickness.
        s_thick = u_thick;
        s_pos = 3.0 * ascent / 8.0 - u_thick / 2.0;
    }
    let (strikeout_pos, font_strikeout_thickness) = line_metrics(s_pos, s_thick);
    // foot's `strikeout-thickness` (render.c `draw_strikeout`) resizes the
    // strikeout, as `underline-thickness` does the underline. There is no
    // strikeout cursor, so the font's own thickness has no second reader and
    // stays local to the re-centre below rather than becoming a field.
    //
    // No one-pixel floor here, unlike the underline above: nothing divides by this
    // thickness, so zero can match foot, which draws nothing for it. A negative is
    // dropped at the fill where foot wraps it (port.rst:
    // negative-thickness-uint16-wrap).
    let strikethrough_thickness =
        STRIKEOUT_THICKNESS.map_or(font_strikeout_thickness, |pt| pt_to_px(pt, style.scale));
    let strikeout_pos = strikeout_recentre(
        strikeout_pos,
        font_strikeout_thickness,
        strikethrough_thickness,
    );
    Decorations {
        underline_offset,
        underline_thickness,
        font_underline_thickness,
        // foot's draw_strikeout applies no clamp - the OS/2 position is trusted.
        strikethrough_y: baseline - strikeout_pos,
        strikethrough_thickness,
    }
}

fn entry_px(style: StyleRaster, px_offset: f32) -> f32 {
    px_offset.mul_add(style.scale, style.base_px).max(1.0)
}

/// Rasterize `ch` by walking this style's fallback `chain` (foot's
/// `font->fallbacks`, the primary at its head): the first entry covering `ch`
/// wins, loaded lazily. Each face renders at its own entry's size and with its
/// own entry's requested emphasis, as foot instantiates each pattern in the
/// chain. A free function (not a method) so [`Font::glyph`] can split-borrow
/// `cache` from these fields.
fn rasterize_with_fallback(
    chain: &mut FallbackChain,
    ctx: &mut ScaleContext,
    ch: char,
    style: StyleRaster,
) -> Option<Glyph> {
    if let Some(resolved) = chain.resolve(ch) {
        let font = &face_ref(&resolved.face);
        let px = entry_px(style, resolved.px_offset);
        return rasterize(font, ctx, px, ch, synthetic_style(font, resolved.req));
    }
    // No font claimed `ch` in either pass; fcft then rasterizes it from the
    // primary anyway (the "use the primary font anyway" tail of its search),
    // which yields the primary's glyph 0 - the `.notdef` tofu box - since the
    // charmap misses. Go through `rasterize_gid` directly: `rasterize` treats
    // a charmap miss as "no glyph", which is exactly the state here.
    let resolved = chain.head();
    let font = &face_ref(&resolved.face);
    let px = entry_px(style, resolved.px_offset);
    rasterize_gid(font, ctx, px, 0, synthetic_style(font, resolved.req))
}

/// Read OS/2 `yStrikeoutPosition` and `yStrikeoutSize` (font design units, as
/// `(position, size)`) straight from the raw table. swash's `Metrics` exposes
/// only one shared `stroke_size`, which it overwrites with the post-table
/// underline thickness, so the strikeout size would otherwise be lost. foot reads
/// these via FreeType's OS/2 table (fcft.c). Byte offsets per the OpenType OS/2
/// spec: `yStrikeoutSize` at 26, `yStrikeoutPosition` at 28 (both big-endian
/// i16). Returns `None` when the font has no OS/2 table (foot then falls back to
/// the underline-derived strikeout).
fn os2_strikeout(font: &FontRef) -> Option<(f32, f32)> {
    let os2 = font.table_by_tag(tag_from_bytes(b"OS/2"))?;
    let rd = |o: usize| -> Option<f32> {
        let b = os2.get(o..o + 2)?;
        Some(i16::from_be_bytes([b[0], b[1]]) as f32)
    };
    Some((rd(28)?, rd(26)?))
}

/// Build a `FontRef` borrowing a loaded face's bytes.
fn face_ref(face: &Face) -> FontRef<'_> {
    FontRef {
        data: face.data.as_slice(),
        offset: face.offset,
        key: face.key,
    }
}

/// One style's load: foot's `struct font_load_data` (`reload_fonts`,
/// `terminal.c`), one per style slot. The style's font list and whether it is
/// *derived* from the regular list, plus the primary face the family resolved
/// for the slot and where it was loaded from.
///
/// One record per style rather than one array per field, so an override, or a
/// failed one, writes one record. The requested emphasis, size offset and sort
/// seed are read off the record after the overrides settle, since each depends
/// on what they left.
struct StyleLoad {
    /// The style slot the record fills ([`face_index`]). Baked into the record
    /// as foot's `font_load_data` carries the slot's synthetic attribute, so
    /// the emphasis a derived style requests comes off the record itself
    /// rather than an index the caller must keep in step with the array.
    slot: usize,
    /// The style's font list (foot's `fonts[slot]`): its primary supplies the
    /// face, its tail the style's own fallbacks.
    list: FontSpec,
    /// Derived from the regular list (no custom `font-*`): foot appends a
    /// synthetic `:weight=bold` / `:slant=italic` only then, so only a derived
    /// style may be synthetically emboldened/sheared. Irrelevant for the
    /// regular slot, which is never synthesized.
    derived: bool,
    /// The style's primary face, pre-loaded: it *is* the cell font.
    face: Face,
    /// Where `face` was loaded from, carrying the emoji-font flag the
    /// presentation steering filters on. The primary needs its source as much
    /// as any fallback does, since fcft keeps the primary at the head of the
    /// very list its searches walk.
    source: FaceSource,
}

impl StyleLoad {
    /// The requested emphasis for `entry`, one of this style's list entries: an
    /// explicit `:weight=`/`:slant=` wins (it precedes the appended attribute
    /// in foot's pattern, and fontconfig takes a pattern's first value per
    /// element); otherwise a derived style requests its slot's emphasis, and a
    /// custom `font-*` list requests nothing (foot appends no attribute then).
    fn requested(&self, entry: &FontEntry) -> Requested {
        let slot = |on: bool| (self.derived && on).then_some(true);
        (
            entry.bold.or_else(|| slot(self.slot & 1 != 0)),
            entry.italic.or_else(|| slot(self.slot & 2 != 0)),
        )
    }

    /// The style primary's requested emphasis ([`StyleLoad::requested`] for
    /// the list's primary entry, foot's default entry when the list is empty).
    fn req(&self) -> Requested {
        let default_entry = FontEntry::default();
        self.requested(self.list.primary().unwrap_or(&default_entry))
    }

    /// The style primary's size offset from `primary_px`, the regular primary's
    /// logical size (the caller passes the logical size at load, scale 1). The
    /// regular slot and every derived style (which shares the regular list) sit
    /// at 0; a custom `font-*` primary carries its own size - the default 24px
    /// when unsized ([`DEFAULT_ENTRY_PX`]).
    fn px_offset(&self, primary_px: f32) -> f32 {
        if self.slot == 0 || self.derived {
            0.0
        } else {
            self.list.size_px().unwrap_or(DEFAULT_ENTRY_PX) - primary_px
        }
    }

    /// The chain-head entry this style seeds in its slot: its pre-loaded
    /// primary, carrying the requested emphasis and size offset like any other
    /// entry ([`FallbackEntry`]).
    fn into_head(self, primary_px: f32) -> FallbackEntry {
        let (req, px_offset) = (self.req(), self.px_offset(primary_px));
        FallbackEntry {
            face: Some(self.face),
            ..FallbackEntry::new(self.source, req, px_offset)
        }
    }

    /// The name to sort this style's system fallbacks around: the style's
    /// *configured* primary name, exactly the string foot sorts (`names_bold[0]`
    /// etc. - fcft `FcFontSort`s the raw name, not the resolved family). A
    /// family-less entry sorts a family-less pattern (`None`), an unset list
    /// sorts foot's default "monospace", and only a font-file path (an Hypothesis
    /// extension foot has no equivalent of) falls back to the family of the
    /// face that path loaded. A derived style shares the regular list and is
    /// seeded through the regular record ([`sort_seeds`]). Only the fontconfig
    /// build has a system tier to sort.
    #[cfg(feature = "fontconfig")]
    fn sort_seed(&self) -> Option<String> {
        self.list.primary().map_or_else(
            || Some("monospace".to_string()),
            |entry| match entry.family.as_deref() {
                None => None,
                Some(name) if Path::new(name).is_file() => family_name(&face_ref(&self.face)),
                Some(name) => Some(name.to_string()),
            },
        )
    }
}

/// The four style font lists (foot's `fonts[4]`), each with whether it is
/// *derived*: the regular list (foot's `fonts[0]`: the `--font` value, or the
/// configured `font`) and the config's `font-bold` / `font-italic` /
/// `font-bold-italic` lists, or the regular list again where a key is absent
/// (foot's `fonts[i].count > 0 ? fonts[i] : fonts[0]`). Pure config parsing,
/// no font is touched: a blank custom value exits, as foot fails config load
/// on one (`config_font_list`).
fn style_lists(
    regular: &FontSpec,
    styled: [Option<&FontSpec>; 3],
    dpi: f32,
) -> [(FontSpec, bool); 4] {
    let cfg = crate::defaults::resolve();
    // A configured-but-unpassed style (the `Font::load` path, which sees only
    // the compile-time config) still comes from `config/user.rs`; a passed one
    // wins, since it already folds that override in (see `Args::default` and the
    // runtime config file).
    let configured = [cfg.font_bold, cfg.font_italic, cfg.font_bold_italic];
    let pick = |slot: usize| {
        styled[slot - 1].map_or_else(
            || {
                configured[slot - 1].map_or_else(
                    // Key absent: derived from the regular list.
                    || (regular.clone(), true),
                    |specs| (crate::args::config_font_list(specs).at_dpi(dpi), false),
                )
            },
            // A custom font-<style>, used verbatim - with its point sizes
            // resolved at the same DPI as the regular list, so a custom
            // `font-bold:size=14` is not left smaller than `font:size=14`.
            |spec| (spec.clone().at_dpi(dpi), false),
        )
    };
    [(regular.clone(), false), pick(1), pick(2), pick(3)]
}

/// The four style loads for a font: each style's list ([`style_lists`])
/// paired with the face the family resolved for its slot. The styled slots are
/// then overridden by [`apply_face_overrides`] where a custom list is
/// configured.
fn style_loads(lists: [(FontSpec, bool); 4], family: LoadedFamily) -> [StyleLoad; 4] {
    let mut styles = lists.into_iter().zip(family);
    std::array::from_fn(|slot| {
        let ((list, derived), (face, source)) = styles.next().expect("four styles");
        StyleLoad {
            slot,
            list,
            derived,
            face,
            source,
        }
    })
}

/// The name each style's system fallbacks sort around
/// ([`StyleLoad::sort_seed`]), a derived style taking the regular's.
///
/// A derived style shares the regular list, and foot seeds every derived slot
/// with the one `names_regular[0]` string, varying only the appended
/// weight/slant. Asking the derived record itself would read a file-path seed
/// off its own face, whose family name can carry the style (a non-RIBBI
/// style's name id 1), sorting each style's tail around a different name.
#[cfg(feature = "fontconfig")]
fn sort_seeds(styles: &[StyleLoad; 4]) -> [Option<String>; 4] {
    let regular = styles[0].sort_seed();
    styles.each_ref().map(|style| {
        if style.slot == 0 || style.derived {
            regular.clone()
        } else {
            style.sort_seed()
        }
    })
}

/// Build the four per-style fallback chain *tails* (foot's `font->fallbacks`
/// minus the primary head, which [`Font::from_faces`] seeds as entry 0). Each
/// tail is that style's fallback list - the entries after the primary in its
/// [`StyleLoad`] list, resolved to this style's face (or the regular face when
/// the style is absent) - followed (with the `fontconfig` feature) by the
/// fontconfig-sorted system fallbacks. Without fontconfig there is no automatic
/// tier: only the style's own list (a glyph absent from the primary and the
/// list renders as the primary's `.notdef`).
///
/// The system tail is sorted around the style's `StyleLoad::sort_seed`
/// and inherits the style primary's requested emphasis and size offset (the
/// values seeded onto the chain-head entry in [`Font::from_faces`]), since
/// foot's `FcFontSort` tail comes from the primary's own pattern (fcft reads
/// the tail's `req_*_size` from `names[0]`'s pattern). `primary_px` is the
/// regular primary's logical size, the reference the user entries' size
/// offsets are taken against. Faces are not loaded here; the entries carry
/// `(path, index)` and load lazily on first use (see [`FallbackChain`]).
fn build_fallback_chains(styles: &[StyleLoad; 4], primary_px: f32) -> [FallbackChain; 4] {
    // Key for the resolution memo below: the family and its explicit
    // weight/slant override.
    type ResolveKey = (String, Option<bool>, Option<bool>);

    #[cfg(feature = "fontconfig")]
    let seeds = sort_seeds(styles);
    // Read each style primary's request once: it both seeds the sort and
    // stamps the sorted tail below, so those agree by construction.
    #[cfg(feature = "fontconfig")]
    let reqs: [Requested; 4] = styles.each_ref().map(StyleLoad::req);

    // foot's FcFontSort tail, one ranked list per style. Each sort is an
    // independent full-font-set pass, so run the four concurrently rather than
    // serialising them on the startup thread - mirroring foot, which threads the
    // equivalent styled-font loads (reload_fonts). fontconfig is not `Sync`, so
    // each thread makes its own handle (cheap once libfontconfig is initialised).
    #[cfg(feature = "fontconfig")]
    let sorted: [Vec<FaceSource>; 4] = std::thread::scope(|scope| {
        let handles = [0usize, 1, 2, 3].map(|idx| {
            let (family, req) = (seeds[idx].as_deref(), reqs[idx]);
            scope.spawn(move || {
                Fontconfig::new()
                    .map(|fc| sorted_fallbacks(&fc, family, req))
                    .unwrap_or_default()
            })
        });
        handles.map(|h| h.join().unwrap_or_default())
    });

    // Memoize the per-family resolution: a fallback shared across the four style
    // lists (e.g. all derived styles inherit the regular list) resolves once, not
    // four times.
    let mut memo: HashMap<ResolveKey, [Option<FaceSource>; 4]> = HashMap::new();
    std::array::from_fn(|idx| {
        let style = &styles[idx];
        let mut entries: Vec<FallbackEntry> = Vec::new();
        // This style's user fallbacks first: the list tail (everything after the
        // primary). A *derived* list's entries resolve to this style's slot (or
        // the regular slot when the style is absent, so a single-weight fallback
        // still applies to a bold/italic cell) - foot appends the synthetic
        // weight/slant to every name in a derived list; a *custom* list's
        // entries resolve verbatim (slot 0, plus any explicit `:weight=` /
        // `:slant=`), as foot appends nothing then. A family-less entry (a
        // size-only token like `:pixelsize=20`) is not dropped: foot keeps it
        // and lets fontconfig fill the default family, so resolve it to
        // fontconfig's default here (see [`default_family_source`]). Each entry
        // keeps its own requested emphasis and size (foot instantiates each
        // pattern in the chain with them).
        for entry in style.list.fallbacks() {
            let req = style.requested(entry);
            let src = entry.family.as_deref().map_or_else(
                || default_family_source(req),
                |fam| {
                    let slots = memo
                        .entry((fam.to_string(), entry.bold, entry.italic))
                        .or_insert_with(|| resolve_sources(fam, entry.bold, entry.italic));
                    let slot = if style.derived { style.slot } else { 0 };
                    slots[slot].clone().or_else(|| slots[0].clone())
                },
            );
            if let Some(src) = src {
                let offset = entry.size_px_96().unwrap_or(DEFAULT_ENTRY_PX) - primary_px;
                entries.push(FallbackEntry::new(src, req, offset));
            }
        }
        // Then foot's FcFontSort tail (computed above, in parallel): its entries
        // carry the style primary's own pattern flags and size, since they come
        // from that pattern's sort.
        #[cfg(feature = "fontconfig")]
        {
            let offset = style.px_offset(primary_px);
            entries.extend(
                sorted[idx]
                    .iter()
                    .cloned()
                    .map(|src| FallbackEntry::new(src, reqs[idx], offset)),
            );
        }
        FallbackChain {
            entries,
            ..Default::default()
        }
    })
}

/// Add a pattern's requested weight/slant to a fontconfig pattern: `Some` is an
/// explicit or synthetic-derived request (foot's `:weight=bold` /
/// `:slant=italic`); an unset axis gets fontconfig's own default (`regular` /
/// `roman`), exactly as a foot pattern that carries no attribute. foot leaves
/// the axis absent and lets `FcDefaultSubstitute` fill it, which adds
/// `FC_WEIGHT_NORMAL` (80, i.e. `regular`) and `FC_SLANT_ROMAN` - NOT medium
/// (100): a family with both a Regular and a Medium face must match the Regular,
/// as foot does. We plant the value up front (the crate's `font_match`/
/// `sort_fonts` run their own default substitution afterwards, which then skips
/// the already-set axis), so it must be the same value the default would fill.
/// Shared by the match/sort helpers below.
#[cfg(feature = "fontconfig")]
fn add_style(pattern: &mut Pattern, req: Requested) {
    let _ = pattern.add_integer(
        FC_WEIGHT,
        match req.0 {
            Some(true) => FC_WEIGHT_BOLD,
            // Both an explicit `:weight=regular`/light and an unset weight
            // resolve to 80 in foot (explicit regular, or the default fill).
            Some(false) | None => FC_WEIGHT_REGULAR,
        },
    );
    let _ = pattern.add_integer(
        FC_SLANT,
        if req.1 == Some(true) {
            FC_SLANT_ITALIC
        } else {
            FC_SLANT_ROMAN
        },
    );
}

/// The default-family face source for a requested emphasis. Used for a
/// font-list entry that carries a size but no family: foot keeps such a token
/// and hands its family-less pattern to fcft, which runs fontconfig's default
/// substitution and matches it. Mirror that here - match a pattern with *no*
/// family (only weight/slant), so fontconfig picks the system default, exactly
/// as foot does, rather than forcing "monospace". `None` if none matches.
#[cfg(feature = "fontconfig")]
fn default_family_source(req: Requested) -> Option<FaceSource> {
    let fc = Fontconfig::new()?;
    let mut pattern = Pattern::new(&fc).ok()?;
    add_style(&mut pattern, req);
    let matched = pattern.font_match().ok()?;
    matched_source(&matched)
}

// Without fontconfig there is no default-family substitution to mirror; fall
// back to the first monospace family found (the same default the primary uses),
// at the requested emphasis (or the regular face).
#[cfg(not(feature = "fontconfig"))]
fn default_family_source(req: Requested) -> Option<FaceSource> {
    let slots = resolve_family(&first_monospace_family()?, req.0, req.1);
    let idx = face_index(req.0 == Some(true), req.1 == Some(true));
    slots[idx].clone().or_else(|| slots[0].clone())
}

/// WARNING: `UnicodeCoverage`'s variant names are inverted with respect to what
/// they do. The `fontconfig` crate casts the variant to `FcBool` and passes it
/// as `FcFontSort`'s `trim` argument, where `FcTrue` (1) means "elide fonts that
/// add no new coverage" - but the variants are declared `Trim = 0, NoTrim = 1`,
/// so `NoTrim` is the one that trims. Passing the read-alike `Trim` returned
/// every font on the system here (2510 entries vs 193), i.e. a fallback chain
/// 13x longer than fcft's, which sorts with `FcFontSort(.., FcTrue, ..)`. This
/// assert fails the build if the crate ever renumbers, since that would silently
/// flip the meaning back.
#[cfg(feature = "fontconfig")]
const _: () = assert!(UnicodeCoverage::NoTrim as i32 == 1);

/// fontconfig-ranked system fallbacks for one style's primary pattern (foot's
/// `FcFontSort` tail of `font->fallbacks`), each as its `(path, face-index)`,
/// best fallback first. `family` is the *configured* primary name (foot sorts
/// the raw `names[i][0]` string); `None` sorts a family-less pattern, whose
/// default substitution picks the system default family. The sort trims the set
/// to fonts that add new coverage (see the warning above), so it is a bounded,
/// ranked list - not the whole font set. We don't bias toward monospace: a
/// fallback glyph is drawn into the fixed cell grid regardless of the source
/// font's spacing, and a mono bias would mis-rank colour glyphs - so take
/// fontconfig's own ranking (colour emoji for emoji, locale-appropriate CJK).
/// Empty if fontconfig is unavailable.
#[cfg(feature = "fontconfig")]
fn sorted_fallbacks(fc: &Fontconfig, family: Option<&str>, req: Requested) -> Vec<FaceSource> {
    let Ok(mut pattern) = Pattern::new(fc) else {
        return Vec::new();
    };
    if let Some(family) = family
        && let Ok(name) = std::ffi::CString::new(family)
    {
        let _ = pattern.add_string(FC_FAMILY, &name);
    }
    add_style(&mut pattern, req);
    // `sort_fonts` applies config + default substitution itself. Skip element 0:
    // since the sort is around the primary's own pattern, the best match is the
    // primary itself (already loaded as the cell font), exactly as fcft omits
    // index 0 of its FcFontSort when building the fallback tail.
    // `NoTrim` is the variant that trims (see the warning above this fn).
    let Ok(fonts) = pattern.sort_fonts(UnicodeCoverage::NoTrim) else {
        return Vec::new();
    };
    fonts
        .iter()
        .skip(1)
        .filter_map(|pat| matched_source(&pat))
        .collect()
}

/// The default monospace family when none is configured. No font is hardcoded:
/// with fontconfig, resolve its "monospace" alias (the system's configured
/// default) per style; without it, scan the font directories for the first
/// monospace family (see the two implementations). Missing bold/italic styles
/// reuse the regular face.
#[cfg(feature = "fontconfig")]
fn load_default_family() -> Result<LoadedFamily, String> {
    // Resolve fontconfig's "monospace" alias per style, then load the four faces
    // via `build_faces` (absent styles reuse the regular face) - the same
    // structure as the non-fontconfig path, and as a named `--font` family.
    build_faces(&resolve_family("monospace", None, None))
        .ok_or_else(|| "no monospace font found".to_string())
}

/// Match a family *name* to a concrete font file at a requested emphasis via
/// fontconfig (`FcFontMatch`), applying config/default substitution and
/// best-match - the same resolution foot gets from `FcFontSort` (fcft
/// `base_pattern_from_name`). The name may be a real family, a generic
/// (`monospace`/`sans-serif`) or any fontconfig alias; a missing family still
/// yields fontconfig's default. `None` only if fontconfig returns no filename.
#[cfg(feature = "fontconfig")]
fn query_family(fc: &Fontconfig, family: &str, req: Requested) -> Option<FaceSource> {
    let mut pattern = Pattern::new(fc).ok()?;
    if let Ok(name) = std::ffi::CString::new(family) {
        let _ = pattern.add_string(FC_FAMILY, &name);
    }
    add_style(&mut pattern, req);
    let matched = pattern.font_match().ok()?;
    matched_source(&matched)
}

/// fontconfig's language tag for a font that carries emoji, as fcft's two
/// `lang_emoji` searches spell it.
#[cfg(feature = "fontconfig")]
const EMOJI_LANG: &str = "und-zsye";

/// A matched/sorted pattern as a [`FaceSource`]: its file, face index and
/// langset. `None` if the pattern has no filename (nothing to load).
#[cfg(feature = "fontconfig")]
fn matched_source(pattern: &Pattern) -> Option<FaceSource> {
    Some(FaceSource {
        path: PathBuf::from(pattern.filename().ok()?),
        index: pattern.face_index().unwrap_or(0).max(0) as usize,
        emoji_lang: pattern_emoji_lang(pattern),
    })
}

/// Whether `pattern`'s langset claims [`EMOJI_LANG`]; `None` if it has no
/// `FC_LANG` at all (fcft's null `langset`, which its two searches then treat
/// differently). fcft asks `FcLangSetHasLang(.., "und-zsye") == FcLangEqual`;
/// the crate exposes the langset only as its list of tags, so compare against
/// that instead. The two agree here: `FcLangEqual` is the "tag is present"
/// result, and the weaker `FcLangDifferentTerritory` cannot arise for a tag
/// carrying no territory.
#[cfg(feature = "fontconfig")]
fn pattern_emoji_lang(pattern: &Pattern) -> Option<bool> {
    let mut langs = pattern.lang_set().ok()?;
    Some(langs.any(|lang| lang == EMOJI_LANG))
}

/// Load the four style faces for a family-less primary entry (`-f
/// ':pixelsize=20'`): foot hands the pattern to fontconfig's default
/// substitution, so the system's default family applies - a derived styled slot
/// still requests its weight/slant (foot appends them to the same family-less
/// name), and the entry's own explicit `:weight=`/`:slant=` wins.
#[cfg(feature = "fontconfig")]
fn family_less_family(entry: &FontEntry) -> Result<LoadedFamily, String> {
    let sources: [Option<FaceSource>; 4] = std::array::from_fn(|idx| {
        default_family_source(slot_request(idx, entry.bold, entry.italic))
    });
    build_faces(&sources).ok_or_else(|| "no default font found".to_string())
}

// Without fontconfig there is no default substitution to mirror; a family-less
// entry resolves like an unconfigured font (the first monospace family found).
#[cfg(not(feature = "fontconfig"))]
fn family_less_family(_entry: &FontEntry) -> Result<LoadedFamily, String> {
    load_default_family()
}

/// Without fontconfig: scan the system font directories for the first family
/// whose faces are monospace, then load its four style slots. No font hardcoded.
#[cfg(not(feature = "fontconfig"))]
fn load_default_family() -> Result<LoadedFamily, String> {
    let name = first_monospace_family().ok_or_else(|| "no monospace font found".to_string())?;
    build_faces(&resolve_family(&name, None, None))
        .ok_or_else(|| "no monospace font found".to_string())
}

/// Family name of the first monospace face found while walking the font dirs.
/// (A second pass via [`resolve_family`] then gathers that family's styles - two
/// scans, but only on the rare no-font-configured, no-fontconfig path.)
#[cfg(not(feature = "fontconfig"))]
fn first_monospace_family() -> Option<String> {
    let mut files = Vec::new();
    for dir in font_dirs() {
        collect_font_files(&dir, &mut files);
    }
    for path in &files {
        let Some(mm) = Mmap::open(path) else {
            continue;
        };
        let Some(coll) = FontDataRef::new(mm.as_slice()) else {
            continue;
        };
        for idx in 0..coll.len() {
            let Some(font) = coll.get(idx) else { continue };
            if is_monospace(&font)
                && let Some(name) = family_name(&font)
            {
                return Some(name);
            }
        }
    }
    None
}

/// One face's cell box at the default line height, in whole pixels. Named
/// fields rather than a tuple of four `i32`s: this is precisely the code that
/// pairs each metric with its own rounding, so a positional swap here is the
/// mistake it exists to prevent.
#[derive(Debug, PartialEq, Eq)]
struct CellBox {
    /// fcft/foot's `fonts[0]->ascent`.
    ascent: i32,
    /// fcft/foot's `fonts[0]->descent`.
    descent: i32,
    /// foot's `term->cell_height`.
    cell_height: i32,
    /// foot's `term->font_baseline`, before the letter offset.
    baseline: i32,
}

/// foot's default-line-height cell box for one face, from its raw font-unit
/// metrics. FreeType grid-fits the glyph box UP ([`FtScale::ceil_px`]) and the
/// line advance to the NEAREST pixel ([`FtScale::round_px`]); [`cell_box`] then
/// reconciles the two as `term_set_fonts` does.
///
/// Kept as one unit because pairing each metric with the wrong grid-fit is
/// invisible on a face with no line gap: `ceil(x + y) <= ceil(x) + ceil(y)`, so
/// the separately-ceiled glyph box always covers a wrongly-ceiled advance and
/// wins the reconciliation regardless.
fn face_cell_box(ft: FtScale, ascent: f32, descent: f32, leading: f32) -> CellBox {
    let advance = ft.round_px(ft_line_advance(ascent, descent, leading));
    let (ascent, descent) = (ft.ceil_px(ascent), ft.ceil_px(descent));
    let (cell_height, baseline) = cell_box(ascent, descent, advance);
    CellBox {
        ascent,
        descent,
        cell_height,
        baseline,
    }
}

/// The reconciliation half of [`face_cell_box`], on metrics already in whole
/// pixels: `(cell_height, baseline)`.
///
/// foot's `term_set_fonts` takes `cell_height = max(height, ascent + descent)`
/// -- its `height` is the line advance -- and `term_font_baseline` sets
/// `baseline = cell_height - descent` (default line height: the descent hugs the
/// cell bottom and any line gap sits above the ascent).
///
/// All three arrive already grid-fit - FreeType rounds them to whole pixels
/// itself, and fcft's `ceil` over that is a no-op ([`FtScale::ceil_px`],
/// [`FtScale::round_px`]). They must stay three separate integers rather than
/// one rounding of a float sum: that is what keeps the cell from coming out a
/// pixel short when the ascent and descent both round up.
fn cell_box(ascent: i32, descent: i32, line_advance: i32) -> (i32, i32) {
    // Saturate as a second line of defence. `args.rs` rejects a non-finite or
    // non-positive font size but sets no ceiling, so an absurd one can carry the
    // scaled metrics past `i32`; and a positive descender - spec-invalid, and
    // unrejected - makes `descent` negative, overflowing the subtraction.
    // Unlikely outside a crafted font or a crafted size.
    let cell_height = line_advance.max(ascent.saturating_add(descent)).max(1);
    (cell_height, cell_height.saturating_sub(descent))
}

/// Whether `font` is monospace, by comparing the advance of a narrow glyph (`i`)
/// to a wide one (`M`): equal advances (in font units) means fixed pitch.
#[cfg(not(feature = "fontconfig"))]
fn is_monospace(font: &FontRef) -> bool {
    let cmap = font.charmap();
    let (i, m) = (cmap.map('i'), cmap.map('M'));
    if i == 0 || m == 0 {
        return false;
    }
    let gm = font.glyph_metrics(&[]);
    let (ai, am) = (gm.advance_width(i), gm.advance_width(m));
    ai > 0.0 && (ai - am).abs() < 1.0
}

/// Whether the loaded primary face looks monospace, porting foot's
/// `check_if_font_is_monospaced` (config.c, run once at startup from foot's
/// main): the advances of `a i l M W` must all be one width, glyphs the face
/// lacks are skipped, and a mismatch only warns - the load proceeds. foot
/// probes a throwaway 8pt fcft instance and compares its integer (hinted)
/// advances; Hypothesis probes the already-loaded face at the default size,
/// rounding the unhinted advances to whole px as the cell width does.
fn check_if_font_is_monospaced(face: &Face) -> bool {
    let font = face_ref(face);
    let charmap = font.charmap();
    let ft_scale = FtScale::at(DEFAULT_ENTRY_PX, font.metrics(&[]).units_per_em);
    let mut last_width: Option<i32> = None;
    for ch in ['a', 'i', 'l', 'M', 'W'] {
        let gid = charmap.map(ch);
        if gid == 0 {
            continue;
        }
        let width = hinted_advance(&font, ft_scale, gid);
        if last_width.is_some_and(|w| w != width) {
            return false;
        }
        last_width = Some(width);
    }
    true
}

/// `font`'s typographic family (name id 16) or family (id 1), if present.
fn family_name(font: &FontRef) -> Option<String> {
    let strings = font.localized_strings();
    [StringId::TypographicFamily, StringId::Family]
        .into_iter()
        .find_map(|id| strings.find_by_id(id, None))
        .map(|s| s.chars().collect())
}

/// Resolve a primary [`FontEntry`] to four style faces: its family is a path to a
/// font file, or a name resolved via fontconfig (a directory scan without it),
/// honouring any explicit `:weight=`/`:slant=` on the entry. `None` when nothing
/// usable is found (the caller then defaults); with fontconfig a name always
/// resolves to at least the default font.
fn load_family(entry: &FontEntry) -> Option<LoadedFamily> {
    let family = entry.family.as_deref()?;
    build_faces(&resolve_sources(family, entry.bold, entry.italic))
}

/// Effective `(bold, italic)` for style slot `idx` (0=regular..3=bold-italic), an
/// explicit entry override (`:weight=`/`:slant=`) winning over the slot default.
fn style_flags(idx: usize, bold: Option<bool>, italic: Option<bool>) -> (bool, bool) {
    (bold.unwrap_or(idx & 1 != 0), italic.unwrap_or(idx & 2 != 0))
}

/// Remap already-classified per-style sources for an explicit weight/slant
/// override: each output slot takes the source for its overridden style (falling
/// back to the regular slot). A no-op when neither is overridden. Used for the
/// path and directory-scan paths (the fontconfig match applies the override at
/// query time instead).
fn remap_style(
    sources: [Option<FaceSource>; 4],
    bold: Option<bool>,
    italic: Option<bool>,
) -> [Option<FaceSource>; 4] {
    if bold.is_none() && italic.is_none() {
        return sources;
    }
    std::array::from_fn(|idx| {
        let (b, i) = style_flags(idx, bold, italic);
        sources[face_index(b, i)]
            .clone()
            .or_else(|| sources[0].clone())
    })
}

/// Locate a font family's four style-slot sources (`regular/bold/italic/
/// bold-italic`): a font-file path is classified by face style
/// ([`classify_collection`]); a family *name* is resolved by fontconfig - or the
/// directory scan without it - ([`resolve_family`]). `bold`/`italic` force an
/// explicit weight/slant (foot's `:weight=`/`:slant=`). A slot is `None` when no
/// face fills it.
fn resolve_sources(
    family: &str,
    bold: Option<bool>,
    italic: Option<bool>,
) -> [Option<FaceSource>; 4] {
    if Path::new(family).is_file() {
        remap_style(classify_collection(Path::new(family)), bold, italic)
    } else {
        resolve_family(family, bold, italic)
    }
}

/// Replace the bold / italic / bold-italic slots with foot's explicit per-style
/// faces (`font-bold` / `font-italic` / `font-bold-italic`) when configured.
///
/// foot loads a custom per-style font *by name* with no synthetic `:weight=bold`
/// / `:slant=italic` attribute - it appends those only when the style is left at
/// the default (`reload_fonts`, `terminal.c`). Mirror that: resolve the override
/// name and take its first slot (`flatten().next()` = the regular match, or the
/// single styled face fontconfig returns for a style-encoding name like
/// `"Topaz NG Code Bold"`), with no synthetic weight/slant of our own - exactly
/// as foot uses the `font-*` name as-is.
///
/// Taking the resolved family's *own* bold/italic slot instead would be a
/// bold-of-a-bold that usually does not exist; and since [`build_faces`] requires
/// a regular slot, a styled-name override with no slot 0 would be dropped
/// entirely. Taking the first resolved slot avoids both.
///
/// A family-less override (only a `:size`/`:weight`) resolves to the default
/// family at its weight/slant, as foot does. The styled list's *primary*
/// (element 0) supplies the face; its fallbacks feed the style's fallback
/// chain ([`build_fallback_chains`]), and its `:size` sizes the style's glyphs
/// inside the regular-sized cell (the size offset on the style's chain-head
/// entry, [`StyleLoad::px_offset`]).
///
/// A custom primary whose face cannot be loaded makes the whole style fall
/// back to deriving from the regular font (list and all, with a warning), so
/// the custom list's size and attributes never apply to a face it did not
/// supply. foot cannot reach this state - fontconfig always matches a name -
/// it is the error path of Hypothesis's font-file and directory-scan extensions.
fn apply_face_overrides(styles: &mut [StyleLoad; 4]) {
    // Prefer the regular slot, falling back to the first styled slot the name
    // matched: `flatten().next()` walks slots 0,1,2,3 in order, so a bare family
    // yields its regular face and a styled name yields its single matched face.
    let load_override = |entry: &FontEntry| -> Option<(Face, FaceSource)> {
        let src = match entry.family.as_deref() {
            Some(family) => resolve_sources(family, entry.bold, entry.italic)
                .into_iter()
                .flatten()
                .next()?,
            // A family-less override (e.g. `font-bold = ":pixelsize=20"`) resolves
            // to the default family at its requested weight/slant - foot hands the
            // family-less pattern to fontconfig's default substitution, as the
            // fallback path does ([`default_family_source`]) - rather than being
            // dropped.
            None => default_family_source((entry.bold, entry.italic))?,
        };
        Some((load_face_at(&src.path, src.index)?, src))
    };
    let [regular, styled @ ..] = styles;
    for style in styled {
        if style.derived {
            continue;
        }
        if let Some((face, source)) = style.list.primary().and_then(load_override) {
            style.face = face;
            style.source = source;
        } else {
            let name = style
                .list
                .primary()
                .and_then(|e| e.family.as_deref())
                .unwrap_or_default();
            eprintln!("hypothesis: font '{name}' not found, deriving from the regular font");
            style.list = regular.list.clone();
            style.derived = true;
        }
    }
}

/// A located face: its file path, the face index within it (for `.ttc`), and
/// whether fontconfig tags it as an emoji font.
///
/// `emoji_lang` is fcft's `struct fallback::langset` reduced to the one question
/// fcft ever asks it - `FcLangSetHasLang(langset, "und-zsye") == FcLangEqual`,
/// its two `lang_emoji` tests - so the whole `FcLangSet` need not be kept alive.
/// `None` is fcft's null langset: a pattern that carried no `FC_LANG` at all,
/// which the two searches treat differently (see
/// [`FallbackChain::face_for_char`] and [`cluster_face`]). A source resolved
/// outside fontconfig - a font-file path, or the directory scan - has no
/// pattern to read a langset from, so the flag is derived from the font itself
/// by fontconfig's own rule ([`covers_emoji_orthography`]); an emoji font
/// named by path is still an emoji font to the presentation steering.
#[derive(Clone)]
struct FaceSource {
    path: PathBuf,
    index: usize,
    emoji_lang: Option<bool>,
}

/// A loaded family: the four style faces, each with the [`FaceSource`] it was
/// loaded from, in slot order. The face and source halves of a [`StyleLoad`];
/// [`style_loads`] pairs them with the lists.
type LoadedFamily = [(Face, FaceSource); 4];

/// Turn the four located [`FaceSource`] slots (regular/bold/italic/bold-italic)
/// into loaded [`Face`]s, each paired with the source it was loaded from. The
/// regular slot is required; absent bold/italic
/// slots reuse the regular face (synthesised styling is not attempted), and
/// take its source with it - the source describes the face actually loaded.
fn build_faces(sources: &[Option<FaceSource>; 4]) -> Option<LoadedFamily> {
    let load = |src: &Option<FaceSource>| -> Option<(Face, FaceSource)> {
        let src = src.as_ref()?;
        Some((load_face_at(&src.path, src.index)?, src.clone()))
    };
    let regular = load(&sources[0])?;
    // Resolve the styled slots first (each borrows `regular` for its fallback),
    // then move `regular` into slot 0 rather than clone it there, since the
    // binding is dropped at return.
    let styled = |src: &Option<FaceSource>| load(src).unwrap_or_else(|| regular.clone());
    let bold = styled(&sources[1]);
    let italic = styled(&sources[2]);
    let bold_italic = styled(&sources[3]);
    Some([regular, bold, italic, bold_italic])
}

/// Load a single face `idx` from a font file.
fn load_face_at(path: &Path, idx: usize) -> Option<Face> {
    let mm = Mmap::open(path)?;
    let offset = FontDataRef::new(mm.as_slice())?.get(idx)?.offset;
    Some(Face {
        data: Arc::new(mm),
        offset,
        key: swash::CacheKey::new(),
    })
}

/// Style slot for a face's attributes: 0=regular, 1=bold, 2=italic, 3=both.
/// Weight >= 600 counts as bold; any non-upright style counts as italic.
fn slot_for(font: &FontRef) -> usize {
    let attrs = font.attributes();
    let bold = attrs.weight().0 >= 600;
    let italic = attrs.style() != Style::Normal;
    face_index(bold, italic)
}

/// How far a face's weight is from the target for its slot (400 upright,
/// 700 bold) - used to prefer e.g. Regular over Thin for the regular slot.
fn weight_distance(font: &FontRef, slot: usize) -> u32 {
    let target = if slot & 1 == 1 { 700 } else { 400 };
    (font.attributes().weight().0 as i32 - target).unsigned_abs()
}

/// Normalize a family name for matching: whitespace removed (case preserved).
/// This lets `"Topaz NG Code"` match the font's actual `"TopazNG Code"` family,
/// so a `--font` name need not reproduce the exact spacing - but the match
/// stays case-sensitive. Non-fontconfig only (the fontconfig build matches names
/// through fontconfig, which is itself case-insensitive and alias-aware).
#[cfg(not(feature = "fontconfig"))]
fn family_key(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether `font`'s family (name id 1) or typographic family (id 16) matches
/// the normalized `want_key` (see [`family_key`]). Non-fontconfig only.
#[cfg(not(feature = "fontconfig"))]
fn matches_family(font: &FontRef, want_key: &str) -> bool {
    let strings = font.localized_strings();
    [StringId::Family, StringId::TypographicFamily]
        .into_iter()
        .filter_map(|id| strings.find_by_id(id, None))
        .any(|s| family_key(&s.chars().collect::<String>()) == want_key)
}

/// A read-only memory map of a font file. Used both transiently (inspecting the
/// `name` table during the family-name scan) and persistently (a loaded [`Face`]
/// holds one behind an `Arc`). foot/freetype mmap font files for the same reason:
/// the OS page cache is shared and pageable, only touched pages are resident, and
/// the mapping is released on drop. `std::fs::read` instead pulls each whole file
/// (e.g. an 11 MB colour-emoji font) into private heap - and scanning every system
/// font that way left a multi-megabyte allocation burst glibc never returned to
/// the OS (`malloc_trim` reclaimed none of it).
struct Mmap {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mmap {
    fn open(path: &Path) -> Option<Self> {
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `cpath` is a valid NUL-terminated path; the fd and length are
        // checked before use, and the fd is closed once mapped (the mapping keeps
        // the file alive).
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let len = if unsafe { libc::fstat(fd, &raw mut st) } == 0 && st.st_size > 0 {
            st.st_size as usize
        } else {
            unsafe { libc::close(fd) };
            return None;
        };
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        unsafe { libc::close(fd) };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr`/`len` are a successful-mmap result, valid until `Drop`.
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` are the successful-mmap result; `munmap` releases it.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

// SAFETY: the raw `ptr` is the only reason the compiler withholds these. The
// mapping is `PROT_READ` and never written after `open` returns, its address is
// fixed until `munmap` in `Drop`, and the bytes it hands out are a plain `&[u8]`.
// So moving one between threads, and reading one from several at once, are both
// sound - which the render workers need, since they rasterize from faces holding
// these mappings. freetype maps font files and reads them from foot's render
// threads on the same footing.
unsafe impl Send for Mmap {}
// SAFETY: see `Send`.
unsafe impl Sync for Mmap {}

/// Resolve a named `--font` family to four style-slot sources via fontconfig.
///
/// foot resolves a named family *through fontconfig*: `reload_fonts` builds each
/// style's name (the family plus a synthetic `:weight=bold` / `:slant=italic` when
/// that style is derived from the regular font) and fcft's `base_pattern_from_name`
/// runs `FcNameParse` -> `FcConfigSubstitute` -> `FcDefaultSubstitute` ->
/// `FcFontSort`, taking the best match. Mirror that per style with `FcFontMatch`,
/// so fontconfig aliases (`monospace`, `emoji`), generic families, user config
/// substitutions, case-insensitive and best/fuzzy matching all apply exactly as
/// foot - not the literal directory scan of the non-fontconfig build below. A
/// name fontconfig cannot place still yields its default font (foot behaves the
/// same), so every slot is normally `Some`. Slot 0 matches with no requested
/// emphasis (fontconfig's regular/roman defaults, as a foot pattern with no
/// attributes); a derived styled slot requests its weight/slant, an explicit
/// `bold`/`italic` override winning ([`slot_request`]).
#[cfg(feature = "fontconfig")]
fn resolve_family(name: &str, bold: Option<bool>, italic: Option<bool>) -> [Option<FaceSource>; 4] {
    Fontconfig::new().map_or_else(Default::default, |fc| {
        std::array::from_fn(|idx| query_family(&fc, name, slot_request(idx, bold, italic)))
    })
}

/// Without fontconfig: match a family *name* across the system font directories,
/// returning the best face per style slot (closest weight to the slot target).
/// Unlike the fontconfig path there is no alias/substitution/best-match - a name
/// that no installed font's `name` table carries resolves to nothing.
#[cfg(not(feature = "fontconfig"))]
fn resolve_family(name: &str, bold: Option<bool>, italic: Option<bool>) -> [Option<FaceSource>; 4] {
    let want = family_key(name);
    let mut best: [Option<(FaceSource, u32)>; 4] = Default::default();
    let mut files = Vec::new();
    for dir in font_dirs() {
        collect_font_files(&dir, &mut files);
    }
    for path in &files {
        let Some(mm) = Mmap::open(path) else {
            continue;
        };
        let Some(coll) = FontDataRef::new(mm.as_slice()) else {
            continue;
        };
        for idx in 0..coll.len() {
            let Some(font) = coll.get(idx) else { continue };
            if !matches_family(&font, &want) {
                continue;
            }
            let slot = slot_for(&font);
            let dist = weight_distance(&font, slot);
            if best[slot].as_ref().is_none_or(|(_, d)| dist < *d) {
                let src = FaceSource {
                    path: path.clone(),
                    index: idx,
                    emoji_lang: Some(covers_emoji_orthography(&font)),
                };
                best[slot] = Some((src, dist));
            }
        }
    }
    remap_style(best.map(|o| o.map(|(src, _)| src)), bold, italic)
}

/// Whether `font`'s charmap covers fontconfig's emoji orthography - the rule
/// by which fontconfig grants the `und-zsye` "this is an emoji font" language
/// tag (`FcLangSetFromCharSet`: every code point of `und_zsye.orth`, no
/// threshold; see [`emoji_orth`]). Used to classify a source located without
/// fontconfig, so a font names the same emoji-ness by path as by name. A
/// colour-table check would seem simpler, however fontconfig has no such
/// shortcut: a colour non-emoji font (COLR display faces exist) must stay a
/// text font, and a monochrome emoji font covering the orthography is one. In
/// my tests this rule reproduces `fc-list :lang=und-zsye` exactly across all
/// 2418 installed font files.
///
/// Walked newest-range-first: an ordinary text font then fails on a plane-1
/// emoji it lacks rather than after the hundreds of plane-0 symbols it does
/// carry - the directory scan classifies every face it walks.
fn covers_emoji_orthography(font: &FontRef) -> bool {
    let charmap = font.charmap();
    emoji_orth::EMOJI_ORTH.iter().rev().all(|range| {
        (range.start..=range.end)
            .all(|cp| char::from_u32(cp).is_some_and(|ch| charmap.map(ch) != 0))
    })
}

/// Classify the faces inside one font file into style slots (for a `--font`
/// argument that is a file path). If no face looks "regular", face 0 fills the
/// regular slot so a single-style file still loads. Each face's emoji-font
/// flag is derived from its coverage ([`covers_emoji_orthography`]), there
/// being no fontconfig pattern to supply it.
fn classify_collection(path: &Path) -> [Option<FaceSource>; 4] {
    // Store an absolute path: fallback faces load lazily (on the first missing
    // glyph), after `Pty::spawn` has chdir'd to "/", where a relative `-f` file
    // path no longer resolves (fontconfig sources are already absolute). On
    // failure keep the original - the mmap below then fails as before.
    //
    // NOTE: `absolute` not `canonicalize` - following symlinks here would pin
    // the entry to the link's *current* target, so a font manager retargeting
    // the link mid-session breaks the lazy load (a failed open is permanent
    // for the session). The kernel resolves any remaining `..` at open time.
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let path = abs.as_path();
    let mut best: [Option<(FaceSource, u32)>; 4] = Default::default();
    let mut face0_emoji = None;
    if let Some(mm) = Mmap::open(path)
        && let Some(coll) = FontDataRef::new(mm.as_slice())
    {
        for idx in 0..coll.len() {
            let Some(font) = coll.get(idx) else { continue };
            let emoji_lang = Some(covers_emoji_orthography(&font));
            if idx == 0 {
                face0_emoji = emoji_lang;
            }
            let slot = slot_for(&font);
            let dist = weight_distance(&font, slot);
            if best[slot].as_ref().is_none_or(|(_, d)| dist < *d) {
                let src = FaceSource {
                    path: path.to_path_buf(),
                    index: idx,
                    emoji_lang,
                };
                best[slot] = Some((src, dist));
            }
        }
    }
    let mut sources = best.map(|o| o.map(|(src, _)| src));
    if sources[0].is_none() {
        // No face classified as regular (or the file failed to parse, in which
        // case `face0_emoji` stays `None` and the load below fails the same way).
        sources[0] = Some(FaceSource {
            path: path.to_path_buf(),
            index: 0,
            emoji_lang: face0_emoji,
        });
    }
    sources
}

/// Standard system + user font directories (no fontconfig).
#[cfg(not(feature = "fontconfig"))]
fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(Path::new(&xdg).join("fonts"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join(".local/share/fonts"));
        dirs.push(Path::new(&home).join(".fonts"));
    }
    dirs
}

/// Recursively collect `.ttf/.otf/.ttc/.otc` files under `dir`.
#[cfg(not(feature = "fontconfig"))]
fn collect_font_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut visited = std::collections::HashSet::new();
    collect_font_files_walk(dir, out, &mut visited);
}

#[cfg(not(feature = "fontconfig"))]
fn collect_font_files_walk(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    visited: &mut std::collections::HashSet<PathBuf>,
) {
    // NOTE: directory symlinks are followed (fontconfig does the same, and
    // symlinked font directories are common with stow/nix setups). A cycle
    // under `~/.fonts` is caught by tracking visited canonical paths rather
    // than by refusing every directory symlink, which silently dropped the
    // linked fonts.
    let Ok(canon) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canon) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_font_files_walk(&path, out, visited);
        } else if is_font_file(&path) {
            out.push(path);
        }
    }
}

#[cfg(not(feature = "fontconfig"))]
fn is_font_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("ttf" | "otf" | "ttc" | "otc")
    )
}

/// Synthetic emphasis for a styled slot whose face is not really that style -
/// foot's fcft path when fontconfig's match lacks a real bold/italic face
/// (`FC_EMBOLDEN` -> `FT_GlyphSlot_Embolden`, `FC_MATRIX` -> `FT_Set_Transform`).
#[derive(Clone, Copy, Default)]
struct Synthetic {
    /// Algorithmic bold (dilate the outline), for a bold slot with no bold face.
    embolden: bool,
    /// Algorithmic oblique (shear the outline), for an italic slot with no italic
    /// face.
    oblique: bool,
}

/// fontconfig's default synthetic-oblique matrix (`FcMatrix{1, 0.2; 0, 1}`), the
/// shear foot gets from `FC_MATRIX` and applies via `FT_Set_Transform`: a
/// horizontal skew `x' = x + 0.2*y` that leans the (y-up) glyph right. zeno's
/// `transform_point` is transposed (`x' = x*xx + y*yx`), so the horizontal shear
/// lives in `yx`, not `xy`.
const OBLIQUE_SHEAR: Transform = Transform {
    xx: 1.0,
    xy: 0.0,
    yx: 0.2,
    yy: 1.0,
    x: 0.0,
    y: 0.0,
};

/// Synthetic-bold strength as a fraction of the pixel size, matching FreeType's
/// `FT_GlyphSlot_Embolden` default (`FT_MulFix(units_per_em, y_scale) / 24`,
/// i.e. about `em/24` px). swash's `Render::embolden` dilates the pixel-space
/// outline by this amount in x and y, like `FT_Outline_Embolden`.
const EMBOLDEN_EM_DIVISOR: f32 = 24.0;

/// Whether a face needs synthetic emphasis for its pattern's requested style,
/// porting fontconfig's 90-synthetic.conf rules (the source of the
/// `FC_EMBOLDEN`/`FC_MATRIX` flags fcft applies): embolden when the pattern
/// requests bold and the face's weight is at most medium (OS/2 500), shear when
/// it requests non-roman and the face is upright. An axis the pattern does not
/// carry (`None` - a custom `font-*` with no explicit attribute) never
/// synthesizes, exactly as the conf rules test the pattern's own value.
fn synthetic_style(font: &FontRef, req: Requested) -> Synthetic {
    let attrs = font.attributes();
    Synthetic {
        embolden: req.0 == Some(true) && attrs.weight().0 <= 500,
        oblique: req.1 == Some(true) && attrs.style() == Style::Normal,
    }
}

fn rasterize(
    font: &FontRef,
    context: &mut ScaleContext,
    px: f32,
    ch: char,
    syn: Synthetic,
) -> Option<Glyph> {
    let gid = font.charmap().map(ch);
    if gid == 0 {
        return None;
    }
    rasterize_gid(font, context, px, gid, syn)
}

/// Rasterize a glyph by its identifier (the shaped-cluster path needs this; the
/// char path resolves the id via the charmap first). Returns `None` for blank
/// glyphs (zero-sized raster).
fn rasterize_gid(
    font: &FontRef,
    context: &mut ScaleContext,
    px: f32,
    gid: GlyphId,
    syn: Synthetic,
) -> Option<Glyph> {
    let mut scaler = context.builder(*font).size(px).hint(true).build();
    let mut render = Render::new(&[
        Source::ColorOutline(0),
        Source::ColorBitmap(StrikeWith::BestFit),
        Source::Outline,
    ]);
    // Rasterize to an 8-bit alpha (grayscale) coverage mask. foot can instead
    // produce per-channel LCD subpixel coverage (`get_font_subpixel`, render.c)
    // when the background is opaque and the output advertises a subpixel layout;
    // Hypothesis's CPU blitter has a single alpha channel, so it is grayscale-only.
    // port.rst: subpixel-rendering.
    render.format(Format::Alpha);
    // Synthetic bold/oblique. fcft applies these to outline glyphs alone
    // (`format == FT_GLYPH_FORMAT_OUTLINE`), never to colour emoji. swash's
    // `embolden` is inherently mono-only (it touches only the `Source::Outline`
    // path), so it is safe on any font and correctly skips a font's colour glyphs
    // per glyph. The `transform`, however, also shears a `ColorOutline` (COLR)
    // glyph, so gate the shear off colour faces (the finest swash allows without
    // rendering twice - a mixed mono+colour face's mono glyphs then miss the
    // shear, but not the embolden).
    if syn.embolden {
        render.embolden(px / EMBOLDEN_EM_DIVISOR);
    }
    if syn.oblique && !scaler.has_color_outlines() && !scaler.has_color_bitmaps() {
        render.transform(Some(OBLIQUE_SHEAR));
    }
    let image = render.render(&mut scaler, gid)?;

    if image.placement.width == 0 || image.placement.height == 0 {
        return None;
    }

    // Colour bitmap/outline fonts (emoji) yield RGBA; everything else is an
    // 8-bit alpha mask. `render.rs` blits the two differently.
    let color = image.content == swash::scale::image::Content::Color;

    // `render.rs` indexes the buffer as width*height*(4 if color else 1); a
    // mismatch would be an out-of-range slice panic mid-frame. Catch a bad
    // raster at the source instead (debug builds only).
    let expected_len = image.placement.width as usize
        * image.placement.height as usize
        * if color { 4 } else { 1 };
    debug_assert_eq!(
        image.data.len(),
        expected_len,
        "glyph raster length must match width*height*bytes-per-pixel"
    );

    Some(Glyph {
        id: Glyph::next_id(),
        left: image.placement.left,
        top: image.placement.top,
        width: image.placement.width,
        height: image.placement.height,
        // Zero: a lone glyph's advance is never read - the run is measured and
        // the pen stepped *after* each glyph, so with one there is nothing after
        // it - and the shaped path assigns the advance shaping asked for. Reading
        // the font's here would cost a scaled-metrics proxy per cache miss for a
        // value that cannot reach a pixel.
        advance: 0,
        data: image.data,
        color,
    })
}

/// A code point that rides along inside a cluster but is not required to be in
/// the font when picking the cluster's face. fcft's `font_for_grapheme` skips
/// ZWJ outright (a bare `continue`), so a ZWJ emoji sequence is not disqualified
/// just because the emoji font lacks a glyph for ZWJ. The presentation selectors
/// are not coverage-checked either, but unlike ZWJ they steer the choice rather
/// than being ignored - see [`ClusterDemand`].
fn is_cluster_ignorable(ch: char) -> bool {
    matches!(ch, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}')
}

/// The presentation a code point must be rendered in (fcft's
/// `force_text_presentation` / `force_emoji_presentation` pair, which are
/// mutually exclusive).
#[derive(Clone, Copy)]
enum Presentation {
    /// From a text font: an emoji code point that defaults to text presentation,
    /// or one the text selector U+FE0E asks for.
    Text,
    /// From an emoji font: an emoji code point that defaults to emoji
    /// presentation, or one the emoji selector U+FE0F asks for.
    Emoji,
}

/// The presentation `ch` must be rendered in, or `None` if any font may supply
/// it. `None` covers both a code point Unicode knows nothing about as emoji and
/// an emoji *component* (a skin-tone modifier, a regional indicator, a tag
/// character), which fcft exempts because the sequence it belongs to decides.
///
/// This is fcft's `FCFT_EMOJI_PRESENTATION_DEFAULT` arm: the code point's own
/// `Emoji_Presentation` property picks the presentation. fcft's other two modes
/// force every emoji one way, and are reachable only through
/// `fcft_set_emoji_presentation`, which foot never calls - so, as with the other
/// fcft options foot leaves alone, Hypothesis carries only the default.
fn forced_presentation(ch: char) -> Option<Presentation> {
    let flags = emoji_data::lookup(ch as u32)?;
    if flags & emoji_data::flag::COMPONENT != 0 {
        return None;
    }
    Some(if flags & emoji_data::flag::EMOJI_PRESENTATION != 0 {
        Presentation::Emoji
    } else {
        Presentation::Text
    })
}

/// Whether a candidate font must be passed over for a code point forced into
/// `want`: fcft's two `continue`s, an emoji font rejected for text presentation
/// and a non-emoji font rejected for emoji presentation. `has_lang_emoji` is the
/// candidate's [`FaceSource::emoji_lang`] - fontconfig's `und-zsye` tag, i.e.
/// "this font is an emoji font", not "this glyph is coloured".
fn presentation_rejects(want: Presentation, has_lang_emoji: bool) -> bool {
    match want {
        Presentation::Text => has_lang_emoji,
        Presentation::Emoji => !has_lang_emoji,
    }
}

/// The presentations some code point in a cluster asks a candidate font for.
/// Both can be set at once - a cluster carrying an emoji-presentation code point
/// beside a text-presentation one asks for two incompatible fonts, and nothing
/// satisfies it, which is fcft's outcome too (it tests each code point in turn
/// and gives up on the first conflict).
#[derive(Default, Clone, Copy)]
struct PresentationDemand {
    emoji: bool,
    text: bool,
}

impl PresentationDemand {
    fn add(&mut self, want: Presentation) {
        match want {
            Presentation::Emoji => self.emoji = true,
            Presentation::Text => self.text = true,
        }
    }

    /// Whether anything is demanded at all.
    fn any(self) -> bool {
        self.emoji || self.text
    }

    /// Whether a font this emoji-ish fails to answer what is demanded.
    fn rejects(self, has_lang_emoji: bool) -> bool {
        (self.emoji && presentation_rejects(Presentation::Emoji, has_lang_emoji))
            || (self.text && presentation_rejects(Presentation::Text, has_lang_emoji))
    }
}

/// What a cluster demands of a candidate font's emoji-ness - the presentation
/// half of fcft's per-candidate loop in `font_for_grapheme`, read off the
/// cluster once instead of re-derived for every candidate. Splitting it from the
/// coverage test is what lets a candidate be rejected before its file is opened,
/// as fcft rejects one from its pattern without instantiating the font.
#[derive(Default)]
struct ClusterDemand {
    /// From an explicit selector: U+FE0F demands an emoji font, U+FE0E one that
    /// is not. fcft applies these in both passes - asking for a presentation
    /// outright is a request, not a default to be relaxed.
    selector: PresentationDemand,
    /// From the code points' own Unicode presentation, which fcft applies only
    /// in its enforced pass.
    default: PresentationDemand,
}

impl ClusterDemand {
    fn of(chars: &[char]) -> Self {
        let mut demand = Self::default();
        for (i, &ch) in chars.iter().enumerate() {
            match ch {
                '\u{fe0f}' => demand.selector.add(Presentation::Emoji),
                '\u{fe0e}' => demand.selector.add(Presentation::Text),
                _ => (),
            }
            // A code point carrying its own selector imposes no default of its
            // own: the selector right after it has already spoken for it.
            if matches!(chars.get(i + 1), Some('\u{fe0e}' | '\u{fe0f}')) {
                continue;
            }
            if let Some(want) = forced_presentation(ch) {
                demand.default.add(want);
            }
        }
        demand
    }

    /// Whether a candidate is passed over. `emoji_lang` is its
    /// [`FaceSource::emoji_lang`]; a candidate with no langset counts as *not* an
    /// emoji font, fcft folding the null case into its `has_lang_emoji` where its
    /// single-code-point search instead leaves such a font eligible (see
    /// [`FallbackChain::face_for_char`]). In Hypothesis the null case is rare: a
    /// fontconfig pattern that carried no `FC_LANG` (fcft's own null langset),
    /// or a file that failed classification outright - a source located by path
    /// or directory scan derives the flag by fontconfig's own rule instead
    /// ([`covers_emoji_orthography`]), so the fold does not turn away an emoji
    /// font named by path.
    fn rejects(&self, emoji_lang: Option<bool>, enforce: bool) -> bool {
        let has_lang_emoji = emoji_lang.unwrap_or(false);
        self.selector.rejects(has_lang_emoji) || (enforce && self.default.rejects(has_lang_emoji))
    }
}

/// Pick the face to shape/rasterize a cluster with. Preference order:
///
/// 1. The first chain entry (the style primary heads the chain) that covers
///    EVERY code point in the cluster - one font for the whole grapheme gives
///    proper shaping and all marks (mirrors foot's `font_for_grapheme`).
/// 2. Otherwise the cluster's BASE character's font, resolved exactly as the
///    single-glyph path resolves it ([`FallbackChain::resolve`]), so a lone
///    char and the same char as a
///    cluster base agree. fcft has no such tier - its miss falls straight to
///    the primary - but Hypothesis shapes the whole cluster with the one face picked
///    here, so the base (the spacing glyph the marks attach to) must come from
///    the font that would draw it standalone (e.g. CJK from a fallback).
/// 3. The style primary, coverage regardless - fcft's `font_for_grapheme` tail
///    ("no font found, use primary font anyway"); the cluster then renders as
///    the primary's `.notdef`.
///
/// Tier 2 is a deliberately simple, predictable *fallback*: it does NOT
/// hunt for a font covering every code point, so a mark the base font lacks
/// renders `.notdef` (foot can pull each mark from a different fallback font;
/// port.rst: cluster-single-face). For full combining/emoji coverage, install
/// fonts that carry the whole cluster. The winning entry comes back as a
/// [`Resolved`], so the cluster renders with that entry's own synthesis and
/// size, as the single-glyph path does.
///
/// `chars` must be non-empty (tier 2 resolves on the base character); the sole
/// caller [`rasterize_cluster`] returns early on an empty cluster.
fn cluster_face(chain: &mut FallbackChain, chars: &[char]) -> Resolved {
    debug_assert!(!chars.is_empty());
    let covers_all = |coverage: &Coverage| {
        chars
            .iter()
            .all(|&c| is_cluster_ignorable(c) || coverage.contains(c))
    };
    // 1. A single font covering the whole cluster. fcft searches with
    // the presentation filter on, then repeats without it (`font_for_grapheme`
    // recursing on `enforce_presentation_style`), so a cluster no emoji font can
    // supply still renders. Only a default-presentation demand is dropped on the
    // second pass, so without one the two passes are the same search.
    let demand = ClusterDemand::of(chars);
    // Every candidate must cover the base, so the base's own resolution bounds
    // the walk. With no forced presentation on it that resolution walked the
    // chain unfiltered (the memo slot tier 2 reads), so every entry before its
    // winner was tested and lacks the base; and with no winner nothing covers
    // the cluster either - tier 2 would resolve to nothing as well - so fcft's
    // tail applies at once. A forced presentation filtered that walk, and a
    // joiner or selector base is exempt from the coverage test, so neither
    // bounds anything.
    let start = if forced_presentation(chars[0]).is_none() && !is_cluster_ignorable(chars[0]) {
        match chain.face_for_char(chars[0], None, false) {
            Some(i) => i,
            None => return chain.head(),
        }
    } else {
        0
    };
    for enforce in [true, false] {
        for i in start..chain.entries.len() {
            // Reject on the langset before asking the coverage: the chain runs
            // to hundreds of fonts, and fcft likewise decides this from the
            // pattern, instantiating only a candidate that got that far.
            //
            // The relaxed pass re-tests only a candidate the enforced filter
            // rejected: everything else was already tested there and failed the
            // coverage test, so asking again cannot change the answer.
            let lang = chain.entries[i].source.emoji_lang;
            if demand.rejects(lang, enforce) || (!enforce && !demand.rejects(lang, true)) {
                continue;
            }
            if chain.entries[i].covers(covers_all) {
                return chain.at(i);
            }
        }
        if !demand.default.any() {
            break;
        }
    }
    // 2. Fall back on the base character's font - the same resolution as the
    // single-glyph path, so the cluster's base shapes in the font that draws
    // it standalone.
    if let Some(resolved) = chain.resolve(chars[0]) {
        return resolved;
    }
    // 3. Nothing covers even the base: fcft's tail - use the primary anyway.
    chain.head()
}

/// Guess the script for a cluster the way HarfBuzz's
/// `hb_buffer_guess_segment_properties` does: the first code point with a strong
/// script (not Common/Inherited/Unknown) sets the run's script. Combining marks
/// (Inherited) and joiners/selectors (Common) are skipped, so a base character
/// drives the script. With no strong code point, fall back to Latin (swash's own
/// default). foot leaves this to HarfBuzz; Hypothesis used to hardcode Latin, which
/// mis-shapes Arabic/Indic/etc. clusters.
fn guess_script(chars: &[char]) -> Script {
    chars
        .iter()
        .map(|&c| c.script())
        .find(|s| !matches!(s, Script::Common | Script::Inherited | Script::Unknown))
        .unwrap_or(Script::Latin)
}

/// Whether a script's natural horizontal direction is right-to-left, ported from
/// HarfBuzz's `hb_script_get_horizontal_direction` table (the same call
/// `hb_buffer_guess_segment_properties` uses to derive direction from the guessed
/// script). Listed are the RTL scripts that exist in swash's `Script` enum.
fn script_is_rtl(script: Script) -> bool {
    matches!(
        script,
        Script::Arabic
            | Script::Hebrew
            | Script::Syriac
            | Script::Thaana
            | Script::Cypriot
            | Script::Kharoshthi
            | Script::Phoenician
            | Script::Nko
            | Script::Lydian
            | Script::Avestan
            | Script::ImperialAramaic
            | Script::InscriptionalPahlavi
            | Script::InscriptionalParthian
            | Script::OldSouthArabian
            | Script::OldTurkic
            | Script::Samaritan
            | Script::Mandaic
            | Script::MeroiticCursive
            | Script::MeroiticHieroglyphs
            | Script::Manichaean
            | Script::MendeKikakui
            | Script::Nabataean
            | Script::OldNorthArabian
            | Script::Palmyrene
            | Script::PsalterPahlavi
            | Script::Hatran
            | Script::Adlam
            | Script::HanifiRohingya
            | Script::OldSogdian
            | Script::Sogdian
            | Script::Elymaic
            | Script::Chorasmian
            | Script::Yezidi
    )
}

/// Shape `chars` (a base character plus its combining marks) into a list of
/// positioned sub-glyphs ([`ClusterGlyph`]). The whole run is shaped with a
/// single font so the marks pick up the base font's GPOS mark positioning. Each
/// sub-glyph's `left`/`top`/`advance` are rewritten to what shaping asked for,
/// in the same coordinate frame as [`rasterize`], so the renderer can run the
/// pen across them and blit each via the single-glyph path - mono marks tinted
/// by the cell fg, colour glyphs by their own pixels (foot's per-glyph
/// composite, render.c). Returns `None` if the run shapes to nothing.
// A rasterizer free function (not a method) so the caller can split-borrow the
// disjoint `Font` fields it needs; that spreads the state across parameters.
fn rasterize_cluster(
    chain: &mut FallbackChain,
    scale: &mut ScaleContext,
    shape: &mut ShapeContext,
    chars: &[char],
    style: StyleRaster,
) -> Option<ClusterGlyph> {
    if chars.is_empty() {
        return None;
    }
    // The chosen face renders at its own entry's size and with its own entry's
    // requested emphasis (as in the single-glyph path); an axis the pattern does
    // not request - a custom `font-*` - is never synthesized.
    let resolved = cluster_face(chain, chars);
    let px = entry_px(style, resolved.px_offset);
    let font = face_ref(&resolved.face);
    let syn = synthetic_style(&font, resolved.req);

    // Guess the script and direction from the cluster instead of forcing Latin
    // LTR, matching foot's `hb_buffer_guess_segment_properties` so non-Latin and
    // RTL bases shape with their own OpenType rules.
    let script = guess_script(chars);
    let direction = if script_is_rtl(script) {
        Direction::RightToLeft
    } else {
        Direction::LeftToRight
    };

    // Shape the run into positioned glyphs. `x`/`y` are offsets from the pen
    // (pixels at this size); `advance` moves it. A mark carries a zero advance
    // and an `x`/`y` offset that places it over the base.
    //
    // Sized at the widest a char encodes to, rather than collected: `collect`
    // takes its reserve from the iterator's `size_hint`, which counts chars, so it
    // asks for one byte each - enough only for an all-ASCII run. A cluster is a
    // base plus combining marks, and a combining mark is never ASCII, so that
    // reserve always falls short here.
    let mut text = String::with_capacity(chars.len() * 4);
    text.extend(chars);
    let mut shaper = shape
        .builder(font)
        .script(script)
        .direction(direction)
        .size(px)
        .build();
    shaper.add_str(&text);

    // One sub per char is the shape of a base-plus-marks run. Shaping can emit
    // fewer (a ligature) or more (a decomposition), so this is a seed rather than
    // a bound - it just starts the vec at the size the common case wants.
    let mut subs: Vec<Glyph> = Vec::with_capacity(chars.len());
    // Rasterize each glyph as it is shaped, folding the shaped offset into its
    // bearing and taking the shaped advance, so each sub is placed exactly as
    // fcft places a run glyph (`glyph->x += x_offset`, `glyph->advance.x =
    // x_advance`; see [`fold_offset`] for the rounding).
    //
    // The pen itself stays with the renderer, which runs it as foot's
    // `render_cell` does - a mark's offset has to be readable on its own there,
    // to tell a font that offsets back from the base apart from one that offsets
    // from zero.
    //
    // No compositing here either: the renderer draws each sub on its own,
    // matching foot's per-glyph composite (mono tinted by fg, colour by its own
    // pixels).
    shaper.shape_with(|cluster| {
        for g in cluster.glyphs {
            // An inkless glyph is kept, empty, rather than dropped: fcft hands foot
            // a zero-sized glyph with its advance intact (`glyph_for_index`), and
            // the pen has to move past it for the marks after it to land on the
            // base. A space carrying a combining accent is the case that shows it.
            //
            // A glyph that fails to rasterize takes the same path, which is a
            // divergence: fcft abandons the whole grapheme (the `goto err` in
            // `fcft_rasterize_grapheme_utf32`), and foot then draws the base alone
            // through the single-glyph path with each mark composited on by its
            // legacy per-mark loop (`render_cell`, `composed != NULL`). A blank in
            // the run keeps every other glyph where shaping put it, and the gid
            // came from this font's own shaping, so a failure here means a broken
            // glyph; a second drawing path for that is not worth carrying
            // (port.rst: cluster-failed-glyph-blank).
            let mut glyph = rasterize_gid(&font, scale, px, g.id, syn).unwrap_or_else(Glyph::blank);
            glyph.left = fold_offset(glyph.left, g.x);
            glyph.top = fold_offset(glyph.top, g.y);
            glyph.advance = g.advance as i32;
            subs.push(glyph);
        }
    });
    if subs.is_empty() {
        return None;
    }

    Some(ClusterGlyph { subs })
}

/// A shaped offset folded into a glyph's bearing as fcft folds it: `glyph->x +=
/// x_offset`, an `int` field taking a `double`, so it is the *sum* C converts,
/// truncating toward zero - a bearing of 3 and an offset of -9.63 give
/// `(int)-6.63 = -6`. Rounding the offset first gives -7, a pixel off for about
/// half of all fractional offsets, and the sign of the result is what the
/// renderer's combining pull-back tests. `as` truncates the same way, so the
/// sum is formed in `f64` and cast.
fn fold_offset(bearing: i32, offset: f32) -> i32 {
    (f64::from(bearing) + f64::from(offset)) as i32
}

#[cfg(test)]
#[path = "font_tests.rs"]
mod tests;
