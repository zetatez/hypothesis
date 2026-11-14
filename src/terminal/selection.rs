//! Text selection: track a pointer-drag range over the grid and extract its
//! text. Ported from foot's `selection.c` (`selection_start/update`,
//! `foreach_selected_normal`) and `extract.c` (`extract_one`), trimmed to
//! Hypothesis's scope: selection on the visible screen only (no scrollback).
//!
//! Selection coordinates are *screen* rows/cols. Because Hypothesis has no
//! scrollback, the coordinates would go stale if the grid scrolled, so the
//! terminal clears the selection on scroll/reset/screen-switch. Normal-screen
//! resizes preserve finalized selections, matching foot.

use super::Terminal;
use super::cell::{CELL_SPACER, Coord, ScrollRegion, SelectionKind};
use super::grid::Grid;
use crate::region::{BoxI, subtract_two, union_rect};
use std::sync::Once;

unsafe extern "C" {
    fn iswspace(wc: libc::c_uint) -> libc::c_int;
    fn iswgraph(wc: libc::c_uint) -> libc::c_int;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SelectionDirection {
    #[default]
    Undir,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct SelectionRange {
    pub(super) start: Coord,
    pub(super) end: Coord,
}

impl Default for SelectionRange {
    fn default() -> Self {
        Self {
            start: invalid_coord(),
            end: invalid_coord(),
        }
    }
}

const fn invalid_coord() -> Coord {
    Coord { col: -1, row: -1 }
}

/// A selection range. Mirrors foot's `term->selection`: mutable
/// `coords.start`/`coords.end`, drag `direction`, and `pivot.start`/`pivot.end`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Selection {
    pub kind: SelectionKind,
    direction: SelectionDirection,
    pub(super) coords: SelectionRange,
    ongoing: bool,
    spaces_only: bool,
    pivot: SelectionRange,
}

/// The word-delimiter set (foot's `word-delimiters`). A word character is any
/// libc `iswgraph` character not in this set. In foot's default (kept when
/// `config/user.rs` leaves `word_delimiters` `None`) `/`, `.`, `-`, `~`, `=`,
/// `\`, `#`, `&`, `?` ... are word characters (paths, URLs and `foo=bar` stay
/// whole), while `:` is a delimiter (so `host:port` splits).
const WORD_DELIMITERS: &str = match crate::defaults::resolve().word_delimiters {
    Some(s) => s,
    None => ",\u{2502}`|:\"'()[]{}<>",
};

fn ensure_ctype_locale() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // FOOT calls setlocale(LC_CTYPE, "") before using iswspace/iswgraph, then
        // falls back to a UTF-8 locale when the resolved locale is missing *or not
        // UTF-8* (FOOT's `bad_locale = locale == NULL || !locale_is_utf8()`). A
        // valid-but-non-UTF-8 locale would otherwise classify non-ASCII scalars
        // with single-byte tables and break word boundaries.
        let loc = unsafe { libc::setlocale(libc::LC_CTYPE, c"".as_ptr()) };
        if loc.is_null() || !ctype_locale_is_utf8() {
            for locale in [c"C.UTF-8", c"en_US.UTF-8"] {
                if !unsafe { libc::setlocale(libc::LC_CTYPE, locale.as_ptr()) }.is_null() {
                    break;
                }
            }
        }
    });
}

/// Whether the active `LC_CTYPE` locale decodes multibyte input as UTF-8,
/// mirroring FOOT's `locale_is_utf8` (`main.c`). FOOT decodes a known non-ASCII
/// byte sequence via `mbrtoc32`; querying `nl_langinfo(CODESET)` is the
/// equivalent check for the encoding the current locale uses.
fn ctype_locale_is_utf8() -> bool {
    let codeset = unsafe { libc::nl_langinfo(libc::CODESET) };
    if codeset.is_null() {
        return false;
    }
    let codeset = unsafe { std::ffi::CStr::from_ptr(codeset) }.to_bytes();
    codeset.eq_ignore_ascii_case(b"UTF-8") || codeset.eq_ignore_ascii_case(b"UTF8")
}

fn isc32space(wc: u32) -> bool {
    ensure_ctype_locale();
    unsafe { iswspace(wc as libc::c_uint) != 0 }
}

fn isc32graph(wc: u32) -> bool {
    ensure_ctype_locale();
    unsafe { iswgraph(wc as libc::c_uint) != 0 }
}

/// Whether `c` counts as part of a word for word-wise (double-click) selection.
/// Mirrors foot's `isword`: `isc32graph` for spaces-only selections, otherwise
/// `isc32graph` and not a configured delimiter (see [`WORD_DELIMITERS`]).
fn is_word_char(wc: u32, spaces_only: bool) -> bool {
    if spaces_only {
        return isc32graph(wc);
    }
    if char::from_u32(wc).is_some_and(|c| WORD_DELIMITERS.contains(c)) {
        return false;
    }
    isc32graph(wc)
}

/// The word-wise class of a cell's base scalar, mirroring foot's
/// `initial_is_space` / `initial_is_delim` / `initial_is_word` split in
/// `selection_find_word_boundary_*`. A double-click extends over the contiguous
/// run of cells in the same class.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Space,
    Delim,
    Word,
}

fn word_class(wc: u32, spaces_only: bool) -> WordClass {
    // foot: is_space = c == 0 || isc32space(c).
    let is_space = wc == 0 || isc32space(wc);
    if is_space {
        WordClass::Space
    } else if is_word_char(wc, spaces_only) {
        WordClass::Word
    } else {
        WordClass::Delim
    }
}

/// Reusable buffers for the selection regions, the same pattern as
/// [`RenderScratch`](crate::render::RenderScratch): hoisted out of the call so a
/// drag allocates nothing per step. foot builds four fresh `pixman_region32_t`s
/// per `selection_modify` and finis them on the way out, and can afford to: a
/// pixman region holds a single rect inline (`data == NULL`, no malloc). A
/// region here is a `Vec<BoxI>`, which heaps from the first box. This buys that
/// back.
///
/// The buffers are grid-independent: a selection region is at most three boxes
/// (see [`region_for_coords`](Terminal::region_for_coords)) and a subtract of
/// two such regions a small multiple of that, so there is no resize policy.
///
/// Lives on [`Terminal`], not on [`Selection`]: that struct is `Copy` and
/// mirrors foot's `struct selection` field-for-field, and this belongs to
/// neither property.
#[derive(Debug, Default)]
pub(super) struct RegionScratch {
    /// The selection as it stood before the change; empty on the first.
    previous: Vec<BoxI>,
    /// The selection as it stands after the change. Doubles as the buffer for the
    /// per-frame render pass, which wants the whole region rather than a diff.
    current: Vec<BoxI>,
    /// `previous - current`, then `current - previous`.
    diff: Vec<BoxI>,
}

/// foot's `enum mark_selection_variant` (`selection.c`): how
/// [`Terminal::mark_selected_region`] updates the cells of a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkVariant {
    /// Cells that joined the selection: set `selected` and dirty (foot's
    /// `MARK_SELECTION_MARK_AND_DIRTY`).
    MarkAndDirty,
    /// Cells that left the selection: clear `selected` and dirty (foot's
    /// `MARK_SELECTION_UNMARK_AND_DIRTY`).
    UnmarkAndDirty,
    /// Per-frame re-derivation over the current selection: fix the trailing-empty
    /// highlighting (a never-written cell is highlighted only when a written cell
    /// follows it within the row's span). foot's `MARK_SELECTION_MARK_FOR_RENDER`.
    MarkForRender,
}

/// Streaming state for [`Terminal::extract_one`], shared by the linear and block
/// extractors. Mirrors foot's `struct extraction_context` (extract.c): the
/// output buffer plus the deferred-newline / deferred-empty / tab-swallow
/// counters carried across cells, and the kind foot's
/// `selection_kind != SELECTION_BLOCK` branch tests.
#[derive(Default)]
struct ExtractState {
    out: String,
    /// Hard line-breaks pending until a following non-empty cell (linear only).
    newline_count: usize,
    /// Never-written cells pending as spaces until a following non-empty cell.
    empty_count: usize,
    /// Filler spaces a preceding TAB wrote, to be swallowed (foot's
    /// `tab_spaces_left`) so a copied tab survives as one `\t`.
    tab_spaces_left: i32,
    /// Row of the previously processed cell (foot's `ctx->last_row`).
    last_row: Option<i32>,
    /// The selection kind being extracted (foot's `ctx->selection_kind`): the
    /// block branch below, and the tail in
    /// [`selection_to_text`](Terminal::selection_to_text).
    kind: SelectionKind,
}

impl Terminal {
    /// Begin a selection at `(row, col)` of the given `kind`.
    pub fn selection_start(&mut self, row: i32, col: i32, kind: SelectionKind, spaces_only: bool) {
        self.selection_clear();

        self.selection.kind = kind;
        self.selection.direction = SelectionDirection::Undir;
        self.selection.ongoing = true;
        self.selection.spaces_only = spaces_only;

        if kind == SelectionKind::Quote {
            if let Some((start, end)) = self.quote_bounds(row, col) {
                self.selection.kind = SelectionKind::Word;
                self.selection.coords.start = start;
                self.selection.pivot.start = start;
                self.selection.pivot.end = end;
                self.selection_update(end.row, end.col);
            } else {
                self.selection.kind = SelectionKind::Line;
                self.selection_start_line(row);
            }
            return;
        }

        let p = self.clamp_coord(row, col);
        match kind {
            SelectionKind::Char | SelectionKind::Block => {
                self.selection.coords.start = p;
                self.selection.coords.end = invalid_coord();
                self.selection.pivot.start = p;
                self.selection.pivot.end = invalid_coord();
            }
            SelectionKind::Word => {
                let mut start = p;
                let mut end = p;
                self.find_word_boundary_left(&mut start, self.selection.spaces_only);
                self.find_word_boundary_right(&mut end, self.selection.spaces_only, true);
                self.selection.coords.start = start;
                self.selection.pivot.start = start;
                self.selection.pivot.end = end;
                self.selection_update(end.row, end.col);
            }
            SelectionKind::Line => self.selection_start_line(row),
            SelectionKind::Quote | SelectionKind::None => {}
        }
    }

    fn selection_start_line(&mut self, row: i32) {
        let mut start = self.clamp_coord(row, 0);
        let mut end = self.clamp_coord(row, self.cols - 1);
        self.find_line_boundary_left(&mut start);
        self.find_line_boundary_right(&mut end);
        self.selection.coords.start = start;
        self.selection.pivot.start = start;
        self.selection.pivot.end = end;
        self.selection_update(end.row, end.col);
    }

    /// Extend the in-progress selection to `(row, col)`.
    pub fn selection_update(&mut self, row: i32, col: i32) {
        if self.selection.coords.start.row < 0 || !self.selection.ongoing {
            return;
        }

        let mut new_start = self.selection.coords.start;
        let mut new_end = self.clamp_coord(row, col);

        if new_end != new_start {
            let new_direction;
            let pivot_start = self.selection.pivot.start;
            let pivot_end = self.selection.pivot.end;

            if self.selection.kind == SelectionKind::Block {
                new_direction = if new_end.col >= pivot_start.col {
                    SelectionDirection::Right
                } else {
                    SelectionDirection::Left
                };

                if self.selection.direction == SelectionDirection::Undir {
                    self.set_pivot_point_for_block_and_char_wise(pivot_start, new_direction);
                }

                new_start = if new_direction == SelectionDirection::Left {
                    self.selection.pivot.end
                } else {
                    self.selection.pivot.start
                };
                self.selection.direction = new_direction;
            } else {
                new_direction = if new_end.row < pivot_start.row
                    || (new_end.row == pivot_start.row && new_end.col < pivot_start.col)
                {
                    SelectionDirection::Left
                } else {
                    SelectionDirection::Right
                };

                if self.selection.direction != new_direction {
                    if self.selection.direction == SelectionDirection::Undir && pivot_end.row < 0 {
                        self.set_pivot_point_for_block_and_char_wise(pivot_start, new_direction);
                    }

                    new_start = if new_direction == SelectionDirection::Left {
                        self.selection.pivot.end
                    } else {
                        self.selection.pivot.start
                    };
                    self.selection.direction = new_direction;
                }
            }
        }

        match self.selection.kind {
            SelectionKind::Char | SelectionKind::Block => {}
            SelectionKind::Word => match self.selection.direction {
                SelectionDirection::Left => {
                    new_end = self.clamp_coord(row, col);
                    self.find_word_boundary_left(&mut new_end, self.selection.spaces_only);
                }
                SelectionDirection::Right => {
                    new_end = self.clamp_coord(row, col);
                    self.find_word_boundary_right(&mut new_end, self.selection.spaces_only, true);
                }
                SelectionDirection::Undir => {}
            },
            SelectionKind::Line => match self.selection.direction {
                SelectionDirection::Left => {
                    new_end = self.clamp_coord(row, 0);
                    self.find_line_boundary_left(&mut new_end);
                }
                SelectionDirection::Right => {
                    new_end = self.clamp_coord(row, col);
                    self.find_line_boundary_right(&mut new_end);
                }
                SelectionDirection::Undir => {}
            },
            SelectionKind::Quote | SelectionKind::None => return,
        }

        let (new_start, new_end) = self.expand_over_wide_chars(new_start, new_end);

        self.selection_modify(new_start, new_end);
    }

    /// Extend an existing selection to `(row, col)`, recomputing FOOT's pivot
    /// and direction state from the selected endpoint/corner. A no-op when
    /// there is no complete selection. After this call the selection can be
    /// dragged via [`selection_update`](Self::selection_update).
    pub fn selection_extend(&mut self, row: i32, col: i32) {
        self.selection_extend_kind(row, col, self.selection.kind);
    }

    fn selection_extend_kind(&mut self, row: i32, col: i32, new_kind: SelectionKind) {
        if self.selection.coords.start.row < 0 || self.selection.coords.end.row < 0 {
            return;
        }
        let p = self.clamp_coord(row, col);

        if self.selection.kind == SelectionKind::Block && new_kind != SelectionKind::Block {
            return;
        }

        self.selection.ongoing = true;

        if p == self.selection.coords.start || p == self.selection.coords.end {
            return;
        }

        match self.selection.kind {
            SelectionKind::Char
            | SelectionKind::Word
            | SelectionKind::Quote
            | SelectionKind::Line => self.selection_extend_normal(p, new_kind),
            SelectionKind::Block => self.selection_extend_block(p),
            SelectionKind::None => {}
        }
    }

    fn selection_extend_normal(&mut self, p: Coord, new_kind: SelectionKind) {
        let mut start = self.selection.coords.start;
        let mut end = self.selection.coords.end;

        if !Self::coord_le(start, end) {
            std::mem::swap(&mut start, &mut end);
        }

        let (new_start, new_end, direction) = if Self::coord_lt(p, start) {
            (end, p, SelectionDirection::Left)
        } else if Self::coord_lt(end, p) {
            (start, p, SelectionDirection::Right)
        } else {
            let linear = |c: Coord| c.row * self.cols + c.col;
            if (linear(p) - linear(start)).abs() < (linear(p) - linear(end)).abs() {
                (end, p, SelectionDirection::Left)
            } else {
                (start, p, SelectionDirection::Right)
            }
        };

        match self.selection.kind {
            SelectionKind::Char => {
                if new_kind != SelectionKind::Char {
                    return;
                }
                self.set_pivot_point_for_block_and_char_wise(new_start, direction);
            }
            SelectionKind::Word => {
                if !matches!(new_kind, SelectionKind::Char | SelectionKind::Word) {
                    return;
                }
                let mut pivot_start = new_start;
                let mut pivot_end = pivot_start;
                self.find_word_boundary_left(&mut pivot_start, self.selection.spaces_only);
                self.find_word_boundary_right(&mut pivot_end, self.selection.spaces_only, true);
                self.selection.pivot.start = pivot_start;
                self.selection.pivot.end = pivot_end;
            }
            SelectionKind::Line => {
                if !matches!(new_kind, SelectionKind::Char | SelectionKind::Line) {
                    return;
                }
                let mut pivot_start = new_start;
                let mut pivot_end = pivot_start;
                self.find_line_boundary_left(&mut pivot_start);
                self.find_line_boundary_right(&mut pivot_end);
                self.selection.pivot.start = pivot_start;
                self.selection.pivot.end = pivot_end;
            }
            SelectionKind::Quote | SelectionKind::Block | SelectionKind::None => return,
        }

        self.selection.kind = new_kind;
        self.selection.direction = direction;
        self.selection_modify(new_start, new_end);
    }

    fn selection_extend_block(&mut self, p: Coord) {
        let start = self.selection.coords.start;
        let end = self.selection.coords.end;

        // The block's four corners. foot builds each with its own ternary because
        // the comparison runs on scrollback-relative rows while the result is an
        // absolute one; without scrollback those are the same number, so the
        // rectangle is just its two row bounds crossed with its two column bounds.
        let (top_row, bottom_row) = (start.row.min(end.row), start.row.max(end.row));
        let (left_col, right_col) = (start.col.min(end.col), start.col.max(end.col));
        let top_left = Coord {
            row: top_row,
            col: left_col,
        };
        let top_right = Coord {
            row: top_row,
            col: right_col,
        };
        let bottom_left = Coord {
            row: bottom_row,
            col: left_col,
        };
        let bottom_right = Coord {
            row: bottom_row,
            col: right_col,
        };

        let (new_start, new_end) = if p.row <= top_left.row
            || (p.row - top_left.row).abs() < (p.row - bottom_left.row).abs()
        {
            if (p.col - top_left.col).abs() < (p.col - top_right.col).abs() {
                (bottom_right, p)
            } else {
                (bottom_left, p)
            }
        } else if (p.col - bottom_left.col).abs() < (p.col - bottom_right.col).abs() {
            (top_right, p)
        } else {
            (top_left, p)
        };

        let direction = if p.col > new_start.col {
            SelectionDirection::Right
        } else {
            SelectionDirection::Left
        };
        self.set_pivot_point_for_block_and_char_wise(new_start, direction);
        self.selection.direction = direction;
        self.selection_modify(new_start, new_end);
    }

    /// Extend an existing non-block selection as character-wise. This mirrors
    /// foot's Ctrl+right-click `select-extend-character-wise` binding: block
    /// selections ignore the char-wise request, other selection kinds switch to
    /// character-wise before the endpoint is re-anchored.
    pub fn selection_extend_char_wise(&mut self, row: i32, col: i32) {
        if matches!(
            self.selection.kind,
            SelectionKind::None | SelectionKind::Block
        ) {
            return;
        }
        self.selection_extend_kind(row, col, SelectionKind::Char);
    }

    /// Finish an in-progress selection drag.
    pub fn selection_finalize(&mut self) {
        self.selection.ongoing = false;
    }

    /// foot's `pixman_region_for_coords`: the rectangles a selection of `kind`
    /// between `start` and `end` covers, as a canonical region in `out`. Hypothesis
    /// has no scrollback, so rows are absolute; foot's `rel_*_row` mapping is the
    /// identity here.
    ///
    /// foot's `pixman_region_for_coords_normal` unions a first partial row, one
    /// tall rect for the full rows between, and a last partial row, or a single
    /// rect when the rows are equal; `_block` is one rect. So a region is at most
    /// three boxes, and no two share a row. Two things foot spells out are
    /// folded. It writes the normal case twice, once per row order; ordering the
    /// pair first, as [`foreach_selected_normal`](Self::foreach_selected_normal)
    /// does, needs it once. And it guards the first row and the middle block
    /// against a zero-width or zero-height rect, which the unsigned size of
    /// pixman's `union_rect` would wrap; [`union_rect`] takes a box and drops an
    /// empty one, so the guard is in the call.
    fn region_for_coords(
        kind: SelectionKind,
        rows: i32,
        cols: i32,
        start: Coord,
        end: Coord,
        out: &mut Vec<BoxI>,
    ) {
        out.clear();
        // The one step with no foot counterpart. foot's coords are always
        // in-grid; Hypothesis reaches `selection_modify` from `selection_clip_to_screen`
        // with the stored coords still describing the pre-resize screen. Clipping
        // *before* the union is what keeps the region canonical for
        // `subtract_two`: a clip afterwards could leave two abutting bands with
        // the same span uncoalesced.
        let bounds = BoxI {
            x1: 0,
            y1: 0,
            x2: cols,
            y2: rows,
        };
        let mut union_rect = |b: BoxI| union_rect(out, b.intersect(bounds));

        if kind == SelectionKind::Block {
            union_rect(BoxI {
                x1: start.col.min(end.col),
                y1: start.row.min(end.row),
                x2: start.col.max(end.col) + 1,
                y2: start.row.max(end.row) + 1,
            });
            return;
        }

        // Char, word and line-wise, as foot's `default` groups them.
        let (start, end) = if (start.row, start.col) > (end.row, end.col) {
            (end, start)
        } else {
            (start, end)
        };
        if start.row == end.row {
            union_rect(BoxI {
                x1: start.col,
                y1: start.row,
                x2: end.col + 1,
                y2: end.row + 1,
            });
            return;
        }
        // First partial row (start ->).
        union_rect(BoxI {
            x1: start.col,
            y1: start.row,
            x2: cols,
            y2: start.row + 1,
        });
        // Full rows between start and end.
        union_rect(BoxI {
            x1: 0,
            y1: start.row + 1,
            x2: cols,
            y2: end.row,
        });
        // Last partial row (-> end).
        union_rect(BoxI {
            x1: 0,
            y1: end.row,
            x2: end.col + 1,
            y2: end.row + 1,
        });
    }

    /// foot's `mark_selected_region`: walk a region's rectangles and update each
    /// cell's `selected` bit per `variant`. The trailing-empty rule lives here:
    /// on the `MARK_FOR_RENDER` pass for a non-block selection, a never-written
    /// cell (`wc == 0`) - or a pad cell a wrapped wide glyph left at the row's
    /// end (`CELL_SPACER` exactly), which is as empty - is unmarked unless a
    /// written cell follows it within the row's span (foot's `empty_count`
    /// deferral). The mark/unmark passes treat
    /// empties like any other cell (`highlight_empty`); the per-frame
    /// `MARK_FOR_RENDER` pass corrects them.
    ///
    /// Over `grid` rather than `self` so the caller can keep a region borrowed
    /// out of `self.region_scratch` while this mutates the cells: disjoint
    /// fields, which a `&mut self` method would fold into one borrow.
    fn mark_selected_region(
        grid: &mut Grid,
        kind: SelectionKind,
        boxes: &[BoxI],
        variant: MarkVariant,
    ) {
        let selected = matches!(
            variant,
            MarkVariant::MarkAndDirty | MarkVariant::MarkForRender
        );
        let dirty_cells = matches!(
            variant,
            MarkVariant::MarkAndDirty | MarkVariant::UnmarkAndDirty
        );
        let highlight_empty = variant != MarkVariant::MarkForRender || kind == SelectionKind::Block;

        for b in boxes {
            for r in b.y1..b.y2 {
                let row = grid.row_mut(r);
                if dirty_cells {
                    row.dirty = true;
                }
                let mut empty_count = 0;
                for c in b.x1..b.x2 {
                    let cell = &mut row.cells[c as usize];
                    if (cell.wc == 0 || cell.wc == CELL_SPACER) && !highlight_empty {
                        empty_count += 1;
                        cell.attrs.set_clean(false);
                        cell.attrs.set_selected(false);
                        row.dirty = true;
                        continue;
                    }
                    // Mark this written cell and the empty cells deferred before
                    // it (foot's `for j in 0..=empty_count`, walked forwards - the
                    // cells are independent, so the direction does not matter).
                    let run = (c - empty_count) as usize..=c as usize;
                    for cell in &mut row.cells[run] {
                        if dirty_cells {
                            cell.attrs.set_clean(false);
                            row.dirty = true;
                        }
                        cell.attrs.set_selected(selected);
                    }
                    empty_count = 0;
                }
            }
        }
    }

    /// foot's `selection_modify`: commit new endpoints `(start, end)` and update
    /// the per-cell `selected` bits incrementally. The previous region (from the
    /// stored coords) and the new region are diffed: cells in `previous - current`
    /// are unmarked, cells in `current - previous` are marked. Called
    /// synchronously by every endpoint change, so the bits always match the
    /// stored coords.
    fn selection_modify(&mut self, start: Coord, end: Coord) {
        let (kind, rows, cols) = (self.selection.kind, self.rows, self.cols);
        let coords = self.selection.coords;
        let RegionScratch {
            previous,
            current,
            diff,
        } = &mut self.region_scratch;

        // The `else` is foot's `pixman_region32_init(&previous_selection)`: with
        // no previous selection there is nothing to unmark, and a region left
        // over from an earlier drag would unmark cells that are no longer lit.
        if coords.end.row >= 0 {
            Self::region_for_coords(kind, rows, cols, coords.start, coords.end, previous);
        } else {
            previous.clear();
        }
        Self::region_for_coords(kind, rows, cols, start, end, current);

        // One buffer for both directions: the unmark pass is finished with its
        // region before the mark pass overwrites it. The two diffs are disjoint,
        // so the pass order is free; keep foot's (unmark, then mark).
        subtract_two(previous, current, diff);
        Self::mark_selected_region(&mut self.grid, kind, diff, MarkVariant::UnmarkAndDirty);
        subtract_two(current, previous, diff);
        Self::mark_selected_region(&mut self.grid, kind, diff, MarkVariant::MarkAndDirty);

        self.selection.coords.start = start;
        self.selection.coords.end = end;
    }

    /// foot's `selection_dirty_cells`: re-derive the trailing-empty highlighting
    /// over the current selection each frame (the `MARK_FOR_RENDER` pass).
    /// Content written under a static selection can change which never-written
    /// cells are trailing, so this must run every frame regardless of whether the
    /// geometry changed. foot intersects the region with the view first; Hypothesis
    /// has no scrollback, so the view is the grid and the clip in
    /// [`region_for_coords`](Self::region_for_coords) has already done that.
    pub fn selection_dirty_cells(&mut self) {
        if self.selection.coords.start.row < 0 || self.selection.coords.end.row < 0 {
            return;
        }
        let (kind, rows, cols) = (self.selection.kind, self.rows, self.cols);
        let coords = self.selection.coords;
        let RegionScratch { current, .. } = &mut self.region_scratch;
        Self::region_for_coords(kind, rows, cols, coords.start, coords.end, current);
        Self::mark_selected_region(&mut self.grid, kind, current, MarkVariant::MarkForRender);
    }

    /// Drop any selection, clearing the `selected` bit (and dirtying) every cell
    /// it covered before the geometry is reset. Ports foot's `selection_cancel`:
    /// the cells are unmarked *now*, while they are still in place, so a caller
    /// about to move them - a scroll rotating the ring, a screen switch swapping
    /// grids - cannot strand a stale highlight on a cell the selection no longer
    /// covers. Because marking is synchronous (foot's `selection_modify`), the
    /// bits always match the current coords, so the cells walked here are exactly
    /// the lit ones.
    ///
    /// Like foot this walks the cells directly rather than building a region:
    /// `selection_cancel` runs `foreach_selected` over `unmark_selected`, which
    /// is what [`foreach_selected`](Self::foreach_selected) and
    /// [`unmark_row`](Self::unmark_row) are below.
    pub fn selection_clear(&mut self) {
        if self.has_selection() {
            let sel = self.selection;
            Self::foreach_selected(
                sel.kind,
                sel.coords.start,
                sel.coords.end,
                self.cols,
                |r, x1, x2| {
                    self.unmark_row(r, x1, x2);
                },
            );
        }
        self.selection = Selection::default();
    }

    /// Visit the selected cells' row spans in row-major order, as
    /// `(row, first_col, last_col)` inclusive. foot's `foreach_selected` and the
    /// switch it makes on `selection.kind`; the caller must have checked that a
    /// selection exists ([`has_selection`](Self::has_selection)), which stands in
    /// for foot's `SELECTION_NONE` `BUG()`.
    ///
    /// Takes the geometry by value rather than `&self` so `f` can mutate the grid,
    /// which the cancel path does.
    fn foreach_selected(
        kind: SelectionKind,
        start: Coord,
        end: Coord,
        cols: i32,
        f: impl FnMut(i32, i32, i32),
    ) {
        match kind {
            SelectionKind::Block => Self::foreach_selected_block(start, end, f),
            // Char, word and line-wise, as foot's switch groups them.
            // `SelectionKind::Quote` never reaches here: `selection_start`
            // resolves it to word or line-wise before storing it.
            _ => Self::foreach_selected_normal(start, end, cols, f),
        }
    }

    /// The linear walk: a first partial row, full middle rows, then a last
    /// partial row. foot's `foreach_selected_normal`, and the same decomposition
    /// [`region_for_coords`](Self::region_for_coords) builds rects for. Orders
    /// `start` and `end` itself, as foot does.
    fn foreach_selected_normal(
        start: Coord,
        end: Coord,
        cols: i32,
        mut f: impl FnMut(i32, i32, i32),
    ) {
        // Row-major order. foot writes the equal-row case as a separate min/max of
        // the two columns, but that is what swapping the whole pair does once the
        // rows match, so one comparison covers all three of its branches.
        let (start, end) = if (start.row, start.col) > (end.row, end.col) {
            (end, start)
        } else {
            (start, end)
        };
        let mut first_col = start.col;
        for r in start.row..=end.row {
            let last_col = if r == end.row { end.col } else { cols - 1 };
            f(r, first_col, last_col);
            first_col = 0;
        }
    }

    /// The rectangular walk: every row of the span over the same column range.
    /// foot's `foreach_selected_block`, including its min/max of the two
    /// endpoints' columns.
    fn foreach_selected_block(start: Coord, end: Coord, mut f: impl FnMut(i32, i32, i32)) {
        let first_col = start.col.min(end.col);
        let last_col = start.col.max(end.col);
        for r in start.row.min(end.row)..=start.row.max(end.row) {
            f(r, first_col, last_col);
        }
    }

    /// Clear the `selected` bit over columns `[x1, x2]` of row `r`, dirtying what
    /// it touches: foot's `unmark_selected` callback, plus the grid clamp that
    /// [`region_for_coords`](Self::region_for_coords) applies to a region rect.
    /// foot has no need of that clamp, its coords always being in-grid; Hypothesis reaches
    /// [`selection_clear`](Self::selection_clear) from `selection_clip_to_screen`
    /// while they still describe the pre-resize screen.
    fn unmark_row(&mut self, r: i32, x1: i32, x2: i32) {
        if r < 0 || r >= self.rows {
            return;
        }
        let row = self.grid.row_mut(r);
        for c in x1.max(0)..=x2.min(self.cols - 1) {
            let cell = &mut row.cells[c as usize];
            if cell.attrs.selected() {
                cell.attrs.set_selected(false);
                cell.attrs.set_clean(false);
                row.dirty = true;
            }
        }
    }

    /// The current selection's inclusive row span, low to high. The stored
    /// endpoints are in drag order, so either may be the topmost - foot orders
    /// them at each use (`selection_on_rows`'s swap, `selection_scroll_up`'s
    /// `min`), where its scrollback mapping makes the two expressions differ.
    /// Without scrollback they are the same one, so name it once.
    fn selection_rows(&self) -> (i32, i32) {
        let (a, b) = (
            self.selection.coords.start.row,
            self.selection.coords.end.row,
        );
        (a.min(b), a.max(b))
    }

    /// Update the selection across a scroll of `region` by `rows` lines (`reverse`
    /// = scroll down). Mirrors foot's `term_scroll_partial` /
    /// `term_scroll_reverse_partial` selection handling plus `selection_scroll_up` /
    /// `selection_scroll_down` (terminal.c, selection.c): cancel the selection if it
    /// touches a non-scrolling region (above `region.start` or below `region.end`),
    /// or if the
    /// scroll would carry part of it out of the scrolling region; otherwise shift
    /// it with the content.
    ///
    /// MUST run BEFORE the grid content is moved: a cancellation clears the
    /// `selected` bits at their current positions, while a shift only adjusts the
    /// coords - the bits travel with the content (they ride the ring rotation in
    /// `scroll_partial`), so the shifted coords land exactly where the moved bits
    /// end up. Hypothesis has no scrollback, so a part scrolled out of the region is
    /// gone (foot keeps it in scrollback); hence the out-of-region cancel.
    pub(crate) fn selection_scroll(&mut self, region: ScrollRegion, rows: i32, reverse: bool) {
        if !self.selection_coords_valid() {
            return;
        }
        // A selection overlapping either non-scrolling region cannot be shifted
        // coherently with the moving region (foot selection_on_top/bottom_region).
        let on_top = region.start > 0 && self.selection_on_rows(0, region.start - 1);
        let on_bottom = region.end < self.rows && self.selection_on_rows(region.end, self.rows - 1);
        if on_top || on_bottom {
            self.selection_clear();
            return;
        }
        // The selection lies entirely within the scrolling region; shift it with
        // the content, cancelling if an endpoint scrolls out of the region.
        let (lo, hi) = self.selection_rows();
        if reverse {
            // Scroll down: content moves down by `rows` (foot selection_scroll_down).
            if hi + rows >= region.end {
                self.selection_clear();
            } else {
                self.shift_selection_rows(rows);
            }
        } else {
            // Scroll up: content moves up by `rows` (foot selection_scroll_up).
            if lo - rows < region.start {
                self.selection_clear();
            } else {
                self.shift_selection_rows(-rows);
            }
        }
    }

    /// Whether the current selection's rows overlap the inclusive screen-row range
    /// `[row_start, row_end]`. foot's `selection_on_rows` (selection.c), simplified
    /// to a plain interval overlap since Hypothesis coords are screen-relative with no
    /// scrollback wrapping.
    fn selection_on_rows(&self, row_start: i32, row_end: i32) -> bool {
        let (lo, hi) = self.selection_rows();
        row_start <= hi && row_end >= lo
    }

    /// Shift the selection (and its drag pivot) by `delta` rows, leaving the
    /// `selected` bits to the caller's content move. Invalid (unset) pivot
    /// endpoints are left untouched.
    fn shift_selection_rows(&mut self, delta: i32) {
        self.selection.coords.start.row += delta;
        self.selection.coords.end.row += delta;
        if self.selection.pivot.start.row >= 0 {
            self.selection.pivot.start.row += delta;
        }
        if self.selection.pivot.end.row >= 0 {
            self.selection.pivot.end.row += delta;
        }
    }

    /// The selection's endpoints, for something that is about to rebuild the grid
    /// under them to put back afterwards: the interactive-resize stash, foot's
    /// `interactive_resizing.selection_coords`. Endpoints only - the drag state
    /// around them (`ongoing`, `pivot`) belongs to the pointer, not to the grid.
    pub(super) fn selection_coords(&self) -> SelectionRange {
        self.selection.coords
    }

    /// Put back endpoints taken by [`Terminal::selection_coords`].
    ///
    /// Caller must reconcile the cells' `selected` bits with them before anything
    /// reads the selection - [`Terminal::selection_clip_to_screen`] is what does
    /// that, and a resize ends with it. Setting these alone leaves the two
    /// disagreeing, which is why the field is not simply reachable.
    pub(super) fn set_selection_coords(&mut self, coords: SelectionRange) {
        self.selection.coords = coords;
    }

    /// Keep only the visible part of a preserved screen-relative selection after
    /// a normal-screen resize.
    pub(crate) fn selection_clip_to_screen(&mut self) {
        let start = self.selection.coords.start;
        let end = self.selection.coords.end;
        if matches!(self.selection.kind, SelectionKind::None) || start.row < 0 || end.row < 0 {
            self.selection_clear();
            return;
        }

        if self.selection.kind == SelectionKind::Block {
            let r0 = start.row.min(end.row);
            let c0 = start.col.min(end.col);
            if r0 >= self.rows || c0 >= self.cols {
                self.selection_clear();
                return;
            }
            // Reconcile the `selected` bits copied across the resize to the
            // clipped geometry (`selection_modify` unmarks the cropped-off part);
            // the resize still holds the pre-clip coords as the "previous" region.
            let s = self.clamp_coord(start.row, start.col);
            let e = self.clamp_coord(end.row, end.col);
            self.selection_modify(s, e);
            self.selection.pivot.start = self.selection.coords.start;
            self.selection.pivot.end = self.selection.coords.end;
            return;
        }

        let forward = Self::coord_le(start, end);
        let (low, high) = if forward { (start, end) } else { (end, start) };
        if low.row >= self.rows {
            self.selection_clear();
            return;
        }

        let mut first = low;
        if first.col >= self.cols {
            first.row += 1;
            first.col = 0;
        } else {
            first.col = first.col.max(0);
        }

        let mut last = high;
        if last.row >= self.rows {
            last.row = self.rows - 1;
            last.col = self.cols - 1;
        } else {
            last.col = last.col.min(self.cols - 1);
        }

        if !Self::coord_le(first, last) {
            self.selection_clear();
            return;
        }

        let (new_start, new_end) = if forward {
            (first, last)
        } else {
            (last, first)
        };
        let (new_start, new_end) = self.expand_over_wide_chars(new_start, new_end);
        self.selection_modify(new_start, new_end);
        self.selection.pivot.start = new_start;
        self.selection.pivot.end = new_end;
    }

    /// Whether both stored selection endpoints are valid - i.e. a drag has
    /// produced a complete range. The `coords` default to `invalid_coord()`
    /// (row -1) after `selection_start` until the first `selection_update`.
    fn selection_coords_valid(&self) -> bool {
        self.selection.coords.start.row >= 0 && self.selection.coords.end.row >= 0
    }

    /// Whether a selection currently exists.
    pub fn has_selection(&self) -> bool {
        self.selection.kind != SelectionKind::None && self.selection_coords_valid()
    }

    /// Whether the current selection is block-wise.
    pub fn has_block_selection(&self) -> bool {
        self.selection.kind == SelectionKind::Block && self.selection_coords_valid()
    }

    /// Whether an in-progress selection has not yet had its end point set -
    /// foot's `coords.end.row < 0` test in the pointer-motion handler
    /// (`input.c`). The handler forwards the first drag update even before the
    /// pointer leaves the press cell, so a press+release inside one cell still
    /// forms a single-cell selection.
    pub fn selection_end_unset(&self) -> bool {
        self.selection.coords.end.row < 0
    }

    fn clamp_coord(&self, row: i32, col: i32) -> Coord {
        Coord {
            row: row.clamp(0, self.rows - 1),
            col: col.clamp(0, self.cols - 1),
        }
    }

    fn coord_lt(a: Coord, b: Coord) -> bool {
        a.row < b.row || (a.row == b.row && a.col < b.col)
    }

    fn coord_le(a: Coord, b: Coord) -> bool {
        a.row < b.row || (a.row == b.row && a.col <= b.col)
    }

    fn set_pivot_point_for_block_and_char_wise(
        &mut self,
        start: Coord,
        new_direction: SelectionDirection,
    ) {
        let mut pivot_start = start;

        while self.grid.row(pivot_start.row).cells[pivot_start.col as usize].wc >= CELL_SPACER {
            if pivot_start.col == 0 {
                break;
            }
            pivot_start.col -= 1;
        }

        let mut pivot_end = pivot_start;
        let mut keep_going = true;

        if new_direction == SelectionDirection::Right {
            while keep_going {
                let wc = self.grid.row(pivot_end.row).cells[pivot_end.col as usize].wc;
                keep_going = wc >= CELL_SPACER;

                if pivot_end.col == 0 {
                    if pivot_end.row <= 0 {
                        break;
                    }
                    pivot_end.col = self.cols - 1;
                    pivot_end.row -= 1;
                } else {
                    pivot_end.col -= 1;
                }
            }
        } else {
            while keep_going {
                let wc = if pivot_start.col < self.cols - 1 {
                    self.grid.row(pivot_start.row).cells[(pivot_start.col + 1) as usize].wc
                } else {
                    0
                };
                keep_going = wc >= CELL_SPACER;

                if pivot_start.col >= self.cols - 1 {
                    if pivot_start.row >= self.rows - 1 {
                        break;
                    }
                    pivot_start.col = 0;
                    pivot_start.row += 1;
                } else {
                    pivot_start.col += 1;
                }
            }
        }

        self.selection.pivot.start = pivot_start;
        self.selection.pivot.end = pivot_end;
    }

    fn quote_bounds(&self, row: i32, col: i32) -> Option<(Coord, Coord)> {
        let start = self.clamp_coord(row, col);
        let mut quote = 0;
        let mut left = self.find_quote_left(start, &mut quote)?;
        let mut right = self.find_quote_right(start, quote);

        if right.is_none() {
            quote = match quote {
                q if q == b'\'' as u32 => b'"' as u32,
                q if q == b'"' as u32 => b'\'' as u32,
                _ => quote,
            };
            left = self.find_quote_left(left, &mut quote)?;
            right = self.find_quote_right(start, quote);
        }

        right.map(|right| (left, right))
    }

    fn find_quote_left(&self, pos: Coord, quote: &mut u32) -> Option<Coord> {
        let wc = self.grid.row(pos.row).cells[pos.col as usize].wc;
        if (*quote == 0 && (wc == b'"' as u32 || wc == b'\'' as u32))
            || (*quote != 0 && wc == *quote)
        {
            return None;
        }

        let mut row = pos.row;
        let mut col = pos.col;
        loop {
            col -= 1;
            if col < 0 {
                col = self.cols - 1;
                row -= 1;
                if row < 0 || self.grid.row(row).linebreak {
                    return None;
                }
            }
            let wc = self.grid.row(row).cells[col as usize].wc;
            if (*quote == 0 && (wc == b'"' as u32 || wc == b'\'' as u32))
                || (*quote != 0 && wc == *quote)
            {
                *quote = wc;
                if col + 1 == self.cols {
                    return Some(Coord {
                        row: row + 1,
                        col: 0,
                    });
                }
                return Some(Coord { row, col: col + 1 });
            }
        }
    }

    fn find_quote_right(&self, pos: Coord, quote: u32) -> Option<Coord> {
        if quote == 0 {
            return None;
        }
        if self.grid.row(pos.row).cells[pos.col as usize].wc == quote {
            return None;
        }

        let mut row = pos.row;
        let mut col = pos.col;
        loop {
            col += 1;
            if col >= self.cols {
                if self.grid.row(row).linebreak {
                    return None;
                }
                col = 0;
                row += 1;
                if row >= self.rows {
                    return None;
                }
            }
            if self.grid.row(row).cells[col as usize].wc == quote {
                // The match ends the selection at the cell *before* the closing
                // quote. A quote at column 0 (the start of a soft-wrapped row)
                // has no such cell on its own row, so wrap back to the last
                // column of the row above.
                col -= 1;
                if col < 0 {
                    // The scan only ever moves forward from `pos`, so reaching
                    // column 0 means at least one row was stepped over.
                    debug_assert!(row > 0);
                    row -= 1;
                    col = self.cols - 1;
                }
                return Some(Coord { col, row });
            }
        }
    }

    fn find_line_boundary_left(&self, pos: &mut Coord) {
        let mut next_row = pos.row;
        pos.col = 0;

        loop {
            next_row -= 1;
            if next_row < 0 {
                return;
            }

            if self.grid.row(next_row).linebreak {
                return;
            }

            pos.col = 0;
            pos.row = next_row;
        }
    }

    fn find_line_boundary_right(&self, pos: &mut Coord) {
        let mut next_row = pos.row;
        pos.col = self.cols - 1;

        loop {
            if self.grid.row(next_row).linebreak {
                return;
            }

            next_row += 1;
            if next_row >= self.rows {
                return;
            }

            pos.col = self.cols - 1;
            pos.row = next_row;
        }
    }

    /// The base scalar of a cell `wc`: the first character of a combining
    /// cluster (so word boundaries and extraction see the base, not the opaque
    /// `CELL_COMB_CHARS` key), or `wc` unchanged for an ordinary scalar.
    fn cell_base_scalar(&self, wc: u32) -> u32 {
        self.composed.lookup(wc).map_or(wc, |chars| chars[0] as u32)
    }

    /// Push a pair of endpoints off wide-char continuation spacers and onto whole
    /// glyphs: the earlier one back to its lead cell, the later one out past its
    /// last. foot's "expand the selection to cover the entire character" tail in
    /// `selection_update`, which Hypothesis needs a second time in
    /// [`selection_clip_to_screen`](Self::selection_clip_to_screen) - foot never
    /// clips, having scrollback to keep the off-screen part in.
    fn expand_over_wide_chars(&self, start: Coord, end: Coord) -> (Coord, Coord) {
        let (mut start, mut end) = (start, end);
        // Neither endpoint may rest in the pad a wrapped wide glyph left at a
        // row's end: those spacers belong to no character. Pull one that does
        // back onto the glyph before the pad, and let the fixup below settle
        // it (foot's `selection_update`; there the pad cells would otherwise
        // be tracking points a reflow keeps).
        start.col = self.off_pad(start.row, start.col);
        end.col = self.off_pad(end.row, end.col);
        if Self::coord_le(start, end) {
            start.col = self.lead_of_wide(start.row, start.col);
            end.col = self.end_of_wide(end.row, end.col);
        } else {
            end.col = self.lead_of_wide(end.row, end.col);
            start.col = self.end_of_wide(start.row, start.col);
        }
        (start, end)
    }

    /// Back `col` left off the line-end pad (cells of exactly `CELL_SPACER`)
    /// onto the cell before it. foot has no bound on the walk: a pad can't
    /// start at column 0 there, a wide glyph fitting anywhere it has two
    /// columns. A one-column grid pads its only cell, so stop at the row start.
    fn off_pad(&self, row: i32, mut col: i32) -> i32 {
        let cells = &self.grid.row(row).cells;
        while col > 0 && cells[col as usize].wc == CELL_SPACER {
            col -= 1;
        }
        col
    }

    /// Back `col` left off a wide-char continuation spacer to the character's
    /// lead cell. Part of foot's wide-char endpoint fixup in `selection_update`:
    /// `while (col >= 1 && cells[col].wc >= CELL_SPACER) col--`.
    fn lead_of_wide(&self, row: i32, mut col: i32) -> i32 {
        let cells = &self.grid.row(row).cells;
        while col >= 1 && cells[col as usize].wc >= CELL_SPACER {
            col -= 1;
        }
        col
    }

    /// Extend `col` right over a wide character's trailing continuation
    /// spacer(s). foot: `while (col < cols-1 && cells[col+1].wc > CELL_SPACER)
    /// col++`. Strictly above `CELL_SPACER`: the pad a wrapped wide glyph
    /// leaves at a row's end is `CELL_SPACER` exactly, and is no character's
    /// tail, so an endpoint on the cell before it stays there. Backing off in
    /// [`lead_of_wide`](Self::lead_of_wide) is inclusive, for the same reason:
    /// an endpoint must not come to rest inside the pad.
    fn end_of_wide(&self, row: i32, mut col: i32) -> i32 {
        let cells = &self.grid.row(row).cells;
        while col < self.cols - 1 && cells[(col + 1) as usize].wc > CELL_SPACER {
            col += 1;
        }
        col
    }

    fn find_word_boundary_left(&self, pos: &mut Coord, spaces_only: bool) {
        let cells = &self.grid.row(pos.row).cells;
        let mut c = cells[pos.col as usize].wc;

        while c >= CELL_SPACER {
            if pos.col == 0 {
                return;
            }
            pos.col -= 1;
            c = cells[pos.col as usize].wc;
        }

        let initial = word_class(self.cell_base_scalar(c), spaces_only);

        loop {
            let mut next_col = pos.col - 1;
            let mut next_row = pos.row;

            if next_col < 0 {
                if next_row == 0 {
                    break;
                }
                next_col = self.cols - 1;
                next_row -= 1;

                if self.grid.row(next_row).linebreak {
                    break;
                }
            }

            let row = self.grid.row(next_row);
            c = row.cells[next_col as usize].wc;
            while c >= CELL_SPACER {
                next_col -= 1;
                if next_col < 0 {
                    return;
                }
                c = row.cells[next_col as usize].wc;
            }

            if word_class(self.cell_base_scalar(c), spaces_only) != initial {
                break;
            }

            pos.col = next_col;
            pos.row = next_row;
        }
    }

    fn find_word_boundary_right(
        &self,
        pos: &mut Coord,
        spaces_only: bool,
        stop_on_space_to_word_boundary: bool,
    ) {
        let cells = &self.grid.row(pos.row).cells;
        let mut c = cells[pos.col as usize].wc;

        while c >= CELL_SPACER {
            if pos.col == 0 {
                return;
            }
            pos.col -= 1;
            c = cells[pos.col as usize].wc;
        }

        let initial = word_class(self.cell_base_scalar(c), spaces_only);
        let mut have_seen_word = initial == WordClass::Word;

        loop {
            let mut next_col = pos.col;
            let mut next_row = pos.row;

            // Advance one cell, skipping over the spacers of a wide character.
            // The wrap test lives inside this loop so a line whose tail is padded
            // with spacers (a wide glyph that did not fit at the right margin) is
            // carried over to the next row correctly.
            loop {
                // Linewrap.
                next_col += 1;
                if next_col >= self.cols {
                    if self.grid.row(next_row).linebreak {
                        // Hard linebreak, treat as space. I.e. break selection.
                        return;
                    }

                    next_col = 0;
                    next_row += 1;
                    if next_row >= self.rows {
                        return;
                    }
                }

                c = self.grid.row(next_row).cells[next_col as usize].wc;
                if c < CELL_SPACER {
                    break;
                }
            }

            let class = word_class(self.cell_base_scalar(c), spaces_only);
            if stop_on_space_to_word_boundary {
                if initial == WordClass::Space && class != WordClass::Space {
                    break;
                }
                if initial == WordClass::Delim && class != WordClass::Delim {
                    break;
                }
            } else {
                if initial == WordClass::Space
                    && ((have_seen_word && class == WordClass::Space) || class == WordClass::Delim)
                {
                    break;
                }
                if initial == WordClass::Delim
                    && ((have_seen_word && class == WordClass::Delim) || class == WordClass::Space)
                {
                    break;
                }
            }
            if initial == WordClass::Word && class != WordClass::Word {
                break;
            }

            have_seen_word = class == WordClass::Word;
            pos.col = next_col;
            pos.row = next_row;
        }
    }

    /// Process one selected cell into `st`, mirroring foot's `extract_one`
    /// (extract.c): skip wide-char spacers; on a row change emit a newline
    /// (always for a block, else a deferred one only on a hard break or a blank
    /// either side); swallow a TAB's filler spaces; defer never-written cells as
    /// spaces; and expand a combining cluster to its base + marks run.
    fn extract_one(&self, st: &mut ExtractState, r: i32, c: i32) {
        let wc = self.grid.row(r).cells[c as usize].wc;
        if wc >= CELL_SPACER {
            return; // wide-char continuation cell
        }

        // Crossing into a new row.
        if let Some(lr) = st.last_row
            && lr != r
        {
            if st.kind == SelectionKind::Block {
                st.out.push('\n'); // a block always breaks the row
            } else if self.grid.row(lr).linebreak || st.empty_count > 0 || wc == 0 {
                // Hard line-break, or either side blank: defer the newline until
                // a non-empty cell follows.
                st.newline_count += 1;
            }
            // On the linear path `empty_count` is already 0 whenever no newline
            // is deferred (the condition includes `empty_count > 0`), so the
            // unconditional reset matches both the linear and block branches.
            st.empty_count = 0;
            st.tab_spaces_left = 0;
        }

        // Swallow the filler spaces a TAB wrote (see below).
        if wc == b' ' as u32 && st.tab_spaces_left > 0 {
            st.tab_spaces_left -= 1;
            return;
        }
        st.tab_spaces_left = 0;

        if wc == 0 {
            st.empty_count += 1;
            st.last_row = Some(r);
            return;
        }

        // A non-blank cell flushes any deferred newlines/blanks.
        for _ in 0..st.newline_count {
            st.out.push('\n');
        }
        st.newline_count = 0;
        for _ in 0..st.empty_count {
            st.out.push(' ');
        }
        st.empty_count = 0;

        // A combining cluster extracts as its full base + marks run; an ordinary
        // scalar as itself.
        if let Some(chars) = self.composed.lookup(wc) {
            st.out.extend(chars.iter());
        } else {
            // Neither a cluster key nor a spacer (both filtered above) leaves
            // only what the printer wrote, which came from a `char`.
            let ch = char::from_u32(wc).expect("a plain cell holds a scalar");
            st.out.push(ch);
        }
        // A TAB cell is followed by filler spaces up to the next tab stop; mark
        // them to be skipped so the tab survives as one `\t`.
        if wc == b'\t' as u32 {
            let next = self.next_tab_stop(c);
            if next > c {
                st.tab_spaces_left = next - c - 1;
            }
        }
        st.last_row = Some(r);
    }

    /// Extract the selected text, or `None` when the selection holds no text.
    /// foot's `selection_to_text`: an [`ExtractState`] seeded by kind
    /// (`extract_begin`), one [`foreach_selected`](Self::foreach_selected) walk
    /// feeding [`extract_one`](Self::extract_one), then the kind-specific tail
    /// (`extract_finish`).
    pub fn selection_to_text(&self) -> Option<String> {
        if !self.has_selection() {
            return None;
        }
        let kind = self.selection.kind;
        // foot's `extract_begin(kind, true)`; `strip_trailing_empty` is always set
        // here, so only the kind is carried in.
        let mut st = ExtractState {
            kind,
            ..ExtractState::default()
        };
        Self::foreach_selected(
            kind,
            self.selection.coords.start,
            self.selection.coords.end,
            self.cols,
            |r, x1, x2| {
                for c in x1..=x2 {
                    self.extract_one(&mut st, r, c);
                }
            },
        );

        // foot's `extract_finish_wide` tail, with `strip_trailing_empty` set: the
        // deferred newlines and blanks [`extract_one`](Self::extract_one) is
        // holding are simply dropped, and nothing extracted skips the switch
        // entirely (foot's `idx == 0`).
        if !st.out.is_empty() {
            match st.kind {
                // A line-wise selection always ends in a newline, so pasting a
                // triple-clicked line behaves like a full line + Enter.
                SelectionKind::Line => {
                    if !st.out.ends_with('\n') {
                        st.out.push('\n');
                    }
                }
                // Every other kind drops one trailing newline. Only the block walk
                // can leave one: it breaks unconditionally on a row change, so a
                // blank last row contributes a bare newline and nothing after it.
                // The linear walk defers its newlines and only ever flushes them
                // ahead of a non-blank cell, so this is a no-op there.
                _ => {
                    if st.out.ends_with('\n') {
                        st.out.pop();
                    }
                }
            }
        }
        // foot returns the empty string here rather than NULL, but its clipboard
        // and primary paths reject `text[0] == '\0'` right after, so nothing is
        // copied either way. Folding that into the `Option` keeps the two cases
        // one thing for the callers. (foot's remaining caller, the pipe action,
        // does pipe the empty string; Hypothesis has no pipe action.)
        (!st.out.is_empty()).then_some(st.out)
    }
}

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
