//! Cell, attribute and cursor types.
//!
//! Ported from foot's `terminal.h` (`struct attributes`, `struct cell`,
//! `struct cursor`, ...), trimmed to Hypothesis's scope. The `selected`/`clean`/
//! `confined`/`url` bookkeeping bits match foot: `selected` is foot's per-cell
//! selection-highlight bit, maintained by foot's `mark_selected_region`
//! (`Terminal::selection_modify`/`selection_dirty_cells`) and read by the
//! renderer (foot's `render.c`).

/// Where a colour value comes from. Mirrors foot's `enum color_source`. The
/// discriminants double as the 2-bit field packed into [`Attributes`] (foot's
/// `color_source:2`): packing is the plain `as u32` cast and unpacking is
/// [`ColorSource::from_bits`], so the `0..=3` order must not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSource {
    #[default]
    Default = 0,
    Base16 = 1,
    Base256 = 2,
    Rgb = 3,
}

impl ColorSource {
    /// Reconstruct from the packed 2-bit value (see [`Attributes`]). The match
    /// compiles to the same `and 0x3` as an `unsafe transmute` would (verified:
    /// LLVM emits identical code), so we keep it safe rather than relying on the
    /// discriminant layout.
    #[inline]
    fn from_bits(bits: u32) -> Self {
        match bits & 0b11 {
            0 => Self::Default,
            1 => Self::Base16,
            2 => Self::Base256,
            _ => Self::Rgb,
        }
    }
}

/// How an underline is drawn (SGR `4:n`/`21`). Mirrors foot's
/// `enum underline_style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Per-cell rendering attributes, bit-packed into two words to match foot's
/// 8-byte `struct attributes` (and so `Cell` to its 12 bytes). Cells dominate
/// the grid's footprint - this is read/copied across every render, scroll and
/// resize, so the packing is a cache-locality win, not just memory.
///
/// The field set and 8-byte size match foot's `struct attributes`; the exact
/// bit positions/order are hypothesis's own (behind the accessors below) and are the
/// inverse of foot's (foot packs flags in the low bits and `fg`/`bg` in the
/// high 24 bits, with a different word-1 flag order). Our layout:
/// - `w0`: `fg` in bits 0..24, then `bold dim italic underline strikethrough
///   blink conceal reverse` one bit each in bits 24..32.
/// - `w1`: `bg` in bits 0..24, then `clean` (24), `confined` (25), `fg_src`
///   (26..28), `bg_src` (28..30), `url` (30) and `selected` (31).
///
/// `fg`/`bg` hold either a 4-bit/8-bit palette index or a packed 0xRRGGBB value
/// (24 bits is exactly enough, which is why foot uses `:24`), per the matching
/// `*_src`. As in foot, the cell stores only a single `underline` *bit*; a
/// styled or coloured underline records its [`UnderlineStyle`]/colour sparsely
/// as a per-row `RowRange<UnderlineRangeData>` (see `grid::Row`). The fields are
/// private; use the accessors (a set bit clears via the `set_*` form). `Default`
/// is all-zero: no flags, default colour sources, `clean`/`confined` false -
/// matching foot's zeroed cell, where `confined == false` is the conservative
/// "this glyph may overflow its box" state until a render proves otherwise.
#[derive(Clone, Copy, Default)]
pub struct Attributes {
    w0: u32,
    w1: u32,
}

/// The 24-bit colour mask (low bits of each word).
const COLOR_MASK: u32 = 0x00ff_ffff;

// `w0` flag bits, above the 24-bit `fg`.
const BOLD: u32 = 1 << 24;
const DIM: u32 = 1 << 25;
const ITALIC: u32 = 1 << 26;
const UNDERLINE: u32 = 1 << 27;
const STRIKETHROUGH: u32 = 1 << 28;
const BLINK: u32 = 1 << 29;
const CONCEAL: u32 = 1 << 30;
const REVERSE: u32 = 1 << 31;

// `w1` bits, above the 24-bit `bg`.
const CLEAN: u32 = 1 << 24;
const CONFINED: u32 = 1 << 25;
const FG_SRC_SHIFT: u32 = 26; // 2 bits
const BG_SRC_SHIFT: u32 = 28; // 2 bits
const URL: u32 = 1 << 30;
const SELECTED: u32 = 1 << 31;

/// Generate `get`/`set_*` accessors for a single packed flag bit.
macro_rules! flag {
    ($word:ident, $bit:ident, $get:ident, $set:ident) => {
        #[inline]
        pub fn $get(&self) -> bool {
            self.$word & $bit != 0
        }
        #[inline]
        pub fn $set(&mut self, on: bool) {
            if on {
                self.$word |= $bit;
            } else {
                self.$word &= !$bit;
            }
        }
    };
}

impl Attributes {
    flag!(w0, BOLD, bold, set_bold);
    flag!(w0, DIM, dim, set_dim);
    flag!(w0, ITALIC, italic, set_italic);
    flag!(w0, UNDERLINE, underline, set_underline);
    flag!(w0, STRIKETHROUGH, strikethrough, set_strikethrough);
    flag!(w0, BLINK, blink, set_blink);
    flag!(w0, CONCEAL, conceal, set_conceal);
    flag!(w0, REVERSE, reverse, set_reverse);
    // `clean`: renderer dirty bit, foot's `attrs.clean` (`terminal.h` struct attributes).
    // `false` (the default) means the cell changed since it was last painted and
    // must be re-rendered; the renderer skips `clean` cells and sets the bit
    // `true` as it paints each one (foot's `render_cell`, `render.c`). Every
    // cell mutation must leave it `false` - only the renderer ever sets it `true`.
    flag!(w1, CLEAN, clean, set_clean);
    // `confined`: whether this cell's glyph stayed within its box when last
    // painted - foot's `attrs.confined` (`terminal.h` struct attributes), same sense (NOT
    // inverted). `false` means the glyph overflowed OR the cell has been written
    // since it was last painted (a fresh `cell.attrs = vt.attrs` clears it, like
    // foot's zeroed default), so its content is unknown and conservatively
    // assumed to overflow. The renderer recomputes it each paint, exactly as
    // foot's `render_cell` does: it sets `confined = true` up front for every
    // painted cell (`render.c`), then back to `false` for every column a
    // glyph that bled past its box occupies (`render.c`). The overflow
    // pre-pass (`Terminal::dirty_overflow_neighbors`) repaints the neighbours of a
    // dirty cell whenever a glyph spills across the cell boundary (`confined ==
    // false`).
    flag!(w1, CONFINED, confined, set_confined);
    // `url`: the cell is part of an OSC-8 hyperlink (foot's `attrs.url:1`). Set by
    // the printer while a link pen is open; the renderer underlines it (foot's
    // `OSC8_UNDERLINE_ALWAYS`). The link's URI lives in the row's uri ranges.
    flag!(w1, URL, url, set_url);
    // `selected`: the cell lies inside the current text selection (foot's
    // `attrs.selected:1`). Not set by the printer - maintained by foot's
    // `mark_selected_region` (`Terminal::selection_modify` on each endpoint
    // change, `selection_dirty_cells` per frame), and read by the renderer to
    // highlight the cell. A cell write resets it to `false` like every other
    // attribute bit; the next `selection_dirty_cells` re-derives it, so it never
    // goes stale across an in-place rewrite.
    flag!(w1, SELECTED, selected, set_selected);

    /// Whether `other` was written with the same attributes: every bit but the
    /// renderer's own `clean` and `confined`, which say how the cell was last
    /// painted rather than what it holds.
    #[inline]
    pub fn same_content(self, other: Self) -> bool {
        self.w0 == other.w0 && (self.w1 ^ other.w1) & !(CLEAN | CONFINED) == 0
    }

    #[inline]
    pub fn fg(&self) -> u32 {
        self.w0 & COLOR_MASK
    }
    #[inline]
    pub fn set_fg(&mut self, value: u32) {
        self.w0 = (self.w0 & !COLOR_MASK) | (value & COLOR_MASK);
    }
    #[inline]
    pub fn bg(&self) -> u32 {
        self.w1 & COLOR_MASK
    }
    #[inline]
    pub fn set_bg(&mut self, value: u32) {
        self.w1 = (self.w1 & !COLOR_MASK) | (value & COLOR_MASK);
    }
    #[inline]
    pub fn fg_src(&self) -> ColorSource {
        ColorSource::from_bits(self.w1 >> FG_SRC_SHIFT)
    }
    #[inline]
    pub fn set_fg_src(&mut self, src: ColorSource) {
        self.w1 = (self.w1 & !(0b11 << FG_SRC_SHIFT)) | ((src as u32) << FG_SRC_SHIFT);
    }
    #[inline]
    pub fn bg_src(&self) -> ColorSource {
        ColorSource::from_bits(self.w1 >> BG_SRC_SHIFT)
    }
    #[inline]
    pub fn set_bg_src(&mut self, src: ColorSource) {
        self.w1 = (self.w1 & !(0b11 << BG_SRC_SHIFT)) | ((src as u32) << BG_SRC_SHIFT);
    }
}

impl std::fmt::Debug for Attributes {
    /// Show the logical fields rather than the packed words.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attributes")
            .field("bold", &self.bold())
            .field("dim", &self.dim())
            .field("italic", &self.italic())
            .field("underline", &self.underline())
            .field("strikethrough", &self.strikethrough())
            .field("blink", &self.blink())
            .field("conceal", &self.conceal())
            .field("reverse", &self.reverse())
            .field("fg", &self.fg())
            .field("fg_src", &self.fg_src())
            .field("bg", &self.bg())
            .field("bg_src", &self.bg_src())
            .field("clean", &self.clean())
            .field("confined", &self.confined())
            .field("url", &self.url())
            .field("selected", &self.selected())
            .finish()
    }
}

/// The style and colour of a non-trivial underline, recorded per row over a
/// column range. Mirrors foot's `struct underline_range_data`. A `color_src` of
/// [`ColorSource::Default`] means the underline takes the cell's foreground;
/// otherwise `color` is a palette index ([`ColorSource::Base256`]) or packed
/// 0xRRGGBB ([`ColorSource::Rgb`]) - never [`ColorSource::Base16`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnderlineRangeData {
    pub style: UnderlineStyle,
    pub color_src: ColorSource,
    pub color: u32,
}

impl UnderlineRangeData {
    /// Whether this underline needs a range at all. A plain single underline in
    /// the default colour is the cell's `underline` bit alone (foot's
    /// `style <= UNDERLINE_SINGLE && color_src == COLOR_DEFAULT` test); anything
    /// else must be recorded as a range.
    pub fn is_trivial(&self) -> bool {
        matches!(self.style, UnderlineStyle::None | UnderlineStyle::Single)
            && self.color_src == ColorSource::Default
    }
}

/// The OSC-8 hyperlink carried by a URI range. Mirrors foot's
/// `struct uri_range_data`. foot's `char *uri` is raw bytes (the unvalidated OSC
/// payload), so the URI is an owned `Vec<u8>` here, not a `String` - a non-UTF-8
/// link must stay clickable and open byte-for-byte as foot opens it.
/// Populated by the OSC-8 parser (`osc.rs::term_osc8_open`): while a link is
/// open the printer stamps its `(id, uri)` across the cells it writes via
/// `Row::uri_range_put`, and the renderer underlines the run (matching foot 1:1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UriRangeData {
    pub id: u64,
    pub uri: Vec<u8>,
}

/// A `[start, end]` (inclusive) column range of cells sharing one payload.
/// Mirrors foot's `struct row_range`, which holds a `union row_range_data`
/// selected by an external `enum row_range_type`: `T` *is* that tag, so a list
/// holds one payload kind and nothing threads a discriminant alongside it.
/// Stored sorted and non-overlapping within each per-row list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRange<T> {
    pub start: i32,
    pub end: i32,
    pub data: T,
}

/// `wc` values in `[CELL_COMB_CHARS_LO, CELL_COMB_CHARS_HI]` are not Unicode
/// scalars but keys into the terminal's combining-character registry (a base
/// char plus its combining marks); see `Terminal::composed`. Mirrors foot's
/// `CELL_COMB_CHARS_LO`/`_HI` (`terminal.h`). The range sits just below
/// [`CELL_SPACER`] and well above the Unicode maximum (`0x10_ffff`), so it never
/// collides with a real code point.
pub const CELL_COMB_CHARS_LO: u32 = 0x0020_0000;
pub const CELL_COMB_CHARS_HI: u32 = CELL_COMB_CHARS_LO + 0x3fff_ffff;

/// The Unicode placeholder character of the kitty graphics protocol: a cell
/// holding it (plus diacritics naming the image and position) is replaced by a
/// slice of an image placed with `U=1`. A Private Use code point no font maps,
/// so it must not be drawn as text.
pub const IMAGE_PLACEHOLDER_CHAR: u32 = 0x10_EEEE;

/// The most columns one cell spans: an OSC-66 forced width, capped at 7 as foot
/// caps it (`kitty_text_size`). A character on its own spans one or two.
pub const MAX_CELL_COLS: u32 = 7;

/// `wc` values at or above this mark a continuation cell of a wide character.
/// Mirrors foot's `CELL_SPACER` (the printer writes `CELL_SPACER + remaining`).
pub const CELL_SPACER: u32 = CELL_COMB_CHARS_HI + 1;

/// A single grid cell. Mirrors foot's `struct cell` - the renderer `clean` and
/// `confined` bookkeeping bits live in [`Attributes`], as in foot.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cell {
    /// Unicode scalar value, `0` for empty, or a `CELL_SPACER`-based marker.
    pub wc: u32,
    pub attrs: Attributes,
}

impl Cell {
    /// Whether `other` holds what this cell holds: the same character and
    /// attributes ([`Attributes::same_content`]).
    #[inline]
    pub fn same_content(self, other: Self) -> bool {
        self.wc == other.wc && self.attrs.same_content(other.attrs)
    }
}

/// A grid coordinate. Mirrors foot's `struct coord` (note: column then row).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Coord {
    pub col: i32,
    pub row: i32,
}

/// Keyboard modifier state accompanying a mouse event (the shift/alt/ctrl bits
/// foot folds into its mouse-report button code).
#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// A pointer event's position and modifiers. Bundles the cell coordinate
/// (`pos`), the pixel coordinate (`pos_px`, used by the SGR-pixels report) and
/// the held modifiers, replacing the 8-positional-arg mouse-handler signatures.
/// `pos_px` reuses [`Coord`] with `col` = pixel x, `row` = pixel y.
#[derive(Debug, Clone, Copy)]
pub struct MouseEvent {
    pub pos: Coord,
    pub pos_px: Coord,
    pub mods: Modifiers,
}

/// Cursor position plus the "last column flag". Mirrors foot's `struct cursor`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cursor {
    pub point: Coord,
    /// Last Column Flag - set after printing into the final column; the next
    /// printable defers the wrap. See wraptest's basic VT line-wrapping rules.
    pub lcf: bool,
}

/// A scrolling region `[start, end)` in screen rows. Mirrors `struct scroll_region`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollRegion {
    pub start: i32,
    pub end: i32,
}

/// Cursor origin mode (DECOM). Mirrors foot's `enum cursor_origin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorOrigin {
    Absolute,
    Relative,
}

/// The shape the cursor is drawn with (DECSCUSR `CSI Ps SP q`), mirroring foot's
/// `enum cursor_style`. `Hollow` is a config-only shape (`config/user.rs`
/// `cursor_style`): no DECSCUSR code selects it directly - a block request keeps
/// it only when it is the configured shape, and DECRQSS reports it as block (both
/// matching foot). It draws as an outline (1px, thicker on HiDPI - foot's
/// `draw_hollow_block`), the same primitive as the unfocused cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorStyle {
    #[default]
    Block,
    Underline,
    Beam,
    Hollow,
}

/// The mouse-pointer shape requested via OSC 22. A small, abstract set the
/// windowing layer maps onto the `wp_cursor_shape` protocol; foot resolves the
/// xcursor name directly. Unknown names fall back to [`PointerShape::Default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerShape {
    #[default]
    Default,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
    DndAsk,
    AllResize,
}

impl PointerShape {
    /// Map an OSC 22 cursor name (an xcursor/CSS name) to a user-cursor shape, or
    /// `None` for an empty or unresolvable name. This mirrors foot's
    /// `term_set_user_mouse_cursor` (an empty OSC-22 string clears `mouse_user_cursor`
    /// to NULL) and `term_xcursor_update_for_seat` (a non-empty string that resolves
    /// to a server shape or a valid xcursor name becomes `CURSOR_SHAPE_CUSTOM`). So
    /// `Some(_)` is a resolvable user cursor (honoured even while the pointer is
    /// grabbed, including `Some(Default)` for `default`/`left_ptr`/`arrow`), and
    /// `None` means "no user cursor" - the grid I-beam/arrow logic applies.
    ///
    /// hypothesis only renders the `wp_cursor_shape` set, so a non-empty name it does
    /// not recognise resolves to `None` (grid logic) rather than an arbitrary
    /// xcursor theme cursor: it cannot honour names outside that enum. The names
    /// below mirror foot's `cursor_string_to_server_shape` table (CSS name +
    /// xcursor alias), plus a few extra legacy aliases foot would resolve via the
    /// xcursor theme.
    ///
    /// The name is resolved without regard to the bound protocol version; a shape
    /// the compositor is too old to express is dropped where that version is
    /// known, in the window layer (`window.rs` `shape_since_version`).
    pub fn from_name(name: &str) -> Option<Self> {
        let shape = match name {
            "default" | "left_ptr" | "arrow" | "top_left_arrow" => Self::Default,
            "context-menu" => Self::ContextMenu,
            "help" | "question_arrow" | "whats_this" => Self::Help,
            "pointer" | "hand" | "hand2" | "pointing_hand" => Self::Pointer,
            "progress" | "left_ptr_watch" | "half-busy" => Self::Progress,
            "wait" | "watch" => Self::Wait,
            "cell" | "plus" => Self::Cell,
            "crosshair" | "cross" | "tcross" => Self::Crosshair,
            "text" | "xterm" | "ibeam" => Self::Text,
            "vertical-text" => Self::VerticalText,
            "alias" | "dnd-link" => Self::Alias,
            "copy" | "dnd-copy" => Self::Copy,
            "move" | "dnd-move" => Self::Move,
            "no-drop" | "dnd-no-drop" => Self::NoDrop,
            "not-allowed" | "crossed_circle" | "forbidden" => Self::NotAllowed,
            "grab" | "hand1" | "openhand" => Self::Grab,
            "grabbing" | "closedhand" | "dnd-none" => Self::Grabbing,
            "e-resize" | "right_side" => Self::EResize,
            "n-resize" | "top_side" => Self::NResize,
            "ne-resize" | "top_right_corner" => Self::NeResize,
            "nw-resize" | "top_left_corner" => Self::NwResize,
            "s-resize" | "bottom_side" => Self::SResize,
            "se-resize" | "bottom_right_corner" => Self::SeResize,
            "sw-resize" | "bottom_left_corner" => Self::SwResize,
            "w-resize" | "left_side" => Self::WResize,
            "ew-resize" | "sb_h_double_arrow" | "h_double_arrow" => Self::EwResize,
            "ns-resize" | "sb_v_double_arrow" | "v_double_arrow" => Self::NsResize,
            "nesw-resize" | "fd_double_arrow" => Self::NeswResize,
            "nwse-resize" | "bd_double_arrow" => Self::NwseResize,
            "col-resize" => Self::ColResize,
            "row-resize" => Self::RowResize,
            "all-scroll" | "fleur" => Self::AllScroll,
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,
            "dnd-ask" => Self::DndAsk,
            "all-resize" => Self::AllResize,
            // Empty clears the user cursor; an unrecognised name (or a theme-only
            // xcursor name Hypothesis can't load) falls back to grid logic.
            _ => return None,
        };
        Some(shape)
    }
}

/// G0-G3 charset designators. Mirrors foot's `enum charset_designator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharsetDesignator {
    G0 = 0,
    G1 = 1,
    G2 = 2,
    G3 = 3,
}

/// A designated charset. Mirrors foot's `enum charset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    Ascii,
    Graphic,
}

/// What mouse activity to report. Mirrors foot's `enum mouse_tracking`
/// (X10 is omitted - foot never enables it either).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseTracking {
    None,
    Click,  // ?1000h - report button press/release
    Drag,   // ?1002h - also report motion while a button is held
    Motion, // ?1003h - report all motion
}

/// How to encode mouse reports. Mirrors foot's `enum mouse_reporting`
/// (UTF-8 mode is omitted - unimplemented in foot too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseReporting {
    Normal,    // default X11 encoding
    Sgr,       // ?1006h
    SgrPixels, // ?1016h
    Urxvt,     // ?1015h
}

/// What kind of selection is in progress. Mirrors a (reduced) subset of foot's
/// `enum selection_kind` - Hypothesis has no scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionKind {
    #[default]
    None,
    /// Character-wise: left-button drag.
    Char,
    /// Word-wise: double-click then drag. With the `spaces_only` flag
    /// (Ctrl+double-click) only whitespace delimits a word; see `selection_start`.
    Word,
    /// Quote-wise: triple-click.
    Quote,
    /// Line-wise: quadruple-click then drag.
    Line,
    /// Block (rectangular): Ctrl + left-button drag. Selects the rectangle
    /// between the anchor and head; each row is extracted as its own line.
    Block,
}

/// G0-G3 charset state. Mirrors foot's `struct charsets`.
#[derive(Debug, Clone, Copy)]
pub struct Charsets {
    pub selected: CharsetDesignator,
    pub saved: CharsetDesignator,
    pub set: [Charset; 4],
}

impl Default for Charsets {
    fn default() -> Self {
        Self {
            selected: CharsetDesignator::G0,
            saved: CharsetDesignator::G0,
            set: [Charset::Ascii; 4],
        }
    }
}

#[cfg(test)]
#[path = "cell_tests.rs"]
mod tests;
