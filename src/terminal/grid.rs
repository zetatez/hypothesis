//! The cell grid.
//!
//! Ported from foot's `grid.c`/`grid.h`. The ring is a power-of-two array
//! indexed with `(offset + row) & (num_rows - 1)`, so scrolling is O(1) (just
//! bump `offset`). Hypothesis has no scrollback, so its ring is sized as foot sizes
//! its *alt* grid's: the next power of two above the screen rows ([`ring_size`]),
//! with the slots past the screen rotating into view as the grid scrolls. Those
//! are the slots foot leaves NULL until it needs them; the ring here is at most
//! twice the screen, so they are allocated up front instead.

use super::cell::{
    Attributes, CELL_SPACER, Cell, ColorSource, Cursor, RowRange, UnderlineRangeData, UriRangeData,
};

/// The lazily-allocated per-row sparse range lists. Mirrors foot's
/// `struct row_data`; each list is foot's `struct row_ranges` (a growable array
/// of `{v, size, count}`), which a Rust `Vec` matches exactly.
#[derive(Debug, Clone, Default)]
pub struct RowData {
    pub uri_ranges: Vec<RowRange<UriRangeData>>,
    pub underline_ranges: Vec<RowRange<UnderlineRangeData>>,
}

/// One row of cells. Mirrors foot's `struct row`.
#[derive(Debug, Clone)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub dirty: bool,
    /// Whether the row was wrapped vs. hard line-broken (foot's `linebreak`).
    pub linebreak: bool,
    /// Sparse extra data (URI / styled-underline ranges), `None` until the row
    /// first needs it. Mirrors foot's `row->extra` (a `NULL`-by-default pointer,
    /// here a lazily-boxed [`RowData`]): a row with no OSC-8 link or styled/
    /// coloured underline carries no range storage at all.
    pub extra: Option<Box<RowData>>,
}

/// A stored range payload and the operations foot switches on
/// `enum row_range_type` to pick. Each list holds one payload type, so
/// [`RowRange`]'s type parameter carries what foot passes as a separate
/// range-type argument.
trait RangePayload: Clone {
    /// The *borrowed* form handed to [`range_put`], so the owned payload (for
    /// URIs, a heap copy of the bytes) is built only when a node is inserted or
    /// replaced, never on the common "extend the run" path. Mirrors foot passing
    /// `const union row_range_data *`.
    type Key<'a>: Copy;

    /// Whether the incoming key belongs to this run. Mirrors foot's
    /// `range_match_data` - without allocating the key's URI.
    fn matches_key(&self, key: &Self::Key<'_>) -> bool;

    /// View a stored payload as a key, the inverse of [`Self::from_key`].
    fn as_key(&self) -> Self::Key<'_>;

    /// Build the owned payload for a new node. Mirrors foot's `xstrdup` in
    /// `range_insert` and in the replace branch of `grid_row_range_put`.
    fn from_key(key: Self::Key<'_>) -> Self;

    /// Whether two stored payloads are "the same run", for the merge pass. foot
    /// keeps this as `ranges_match`, a second function beside
    /// `range_match_data`; here it is [`Self::matches_key`] with the other run
    /// viewed as a key, so the two cannot drift apart.
    fn same_run(&self, other: &Self) -> bool {
        self.matches_key(&other.as_key())
    }
}

/// A borrowed OSC-8 link, the key form of [`UriRangeData`]: an id and the
/// unvalidated OSC payload the printer already holds.
#[derive(Clone, Copy)]
struct UriKey<'a> {
    id: u64,
    uri: &'a [u8],
}

/// URI runs compare by id alone, as foot does - its `ranges_match` carries a
/// "TODO: also match URI?" note, so ignoring the bytes is deliberate parity.
impl RangePayload for UriRangeData {
    type Key<'a> = UriKey<'a>;

    fn matches_key(&self, key: &UriKey<'_>) -> bool {
        self.id == key.id
    }

    fn as_key(&self) -> UriKey<'_> {
        UriKey {
            id: self.id,
            uri: &self.uri,
        }
    }

    fn from_key(key: UriKey<'_>) -> Self {
        Self {
            id: key.id,
            uri: key.uri.to_vec(),
        }
    }
}

/// An underline payload is a single `Copy` word, so it is its own key (nothing
/// to allocate) and compares whole, as foot compares the full style+colour.
impl RangePayload for UnderlineRangeData {
    type Key<'a> = Self;

    fn matches_key(&self, key: &Self) -> bool {
        self == key
    }

    fn as_key(&self) -> Self {
        *self
    }

    fn from_key(key: Self) -> Self {
        key
    }
}

/// The invariant every operation here preserves and [`range_at`] relies on: each
/// run covers at least one real column, and the runs ascend without overlapping.
/// Adjacent runs are ordinary, two of the same payload included - [`range_put`]
/// extends a tail and returns without a merge pass, as foot's
/// `grid_row_range_put` does.
fn debug_assert_ordered<T>(ranges: &[RowRange<T>]) {
    debug_assert!(ranges.iter().all(|r| 0 <= r.start && r.start <= r.end));
    debug_assert!(ranges.windows(2).all(|w| w[0].end < w[1].start));
}

/// Record `key` at column `col` in a sorted, non-overlapping range list,
/// extending / replacing / splitting existing runs as needed. Ported from foot's
/// `grid_row_range_put` (`grid.c`). The owned payload is built (URI string
/// allocated) only for a freshly inserted node, as in foot.
fn range_put<T: RangePayload>(ranges: &mut Vec<RowRange<T>>, col: i32, key: T::Key<'_>) {
    let mut insert_idx = 0usize;
    let mut replace = false;
    let mut run_merge_pass = false;

    // Walk from the tail; the list is sorted so this finds the slot quickly.
    let mut i = ranges.len() as isize - 1;
    while i >= 0 {
        let idx = i as usize;
        let r_start = ranges[idx].start;
        let r_end = ranges[idx].end;
        let matching = ranges[idx].data.matches_key(&key);

        if matching && r_end + 1 == col {
            // Extend an existing matching run's tail.
            ranges[idx].end += 1;
            debug_assert_ordered(ranges);
            return;
        } else if r_end < col {
            insert_idx = idx + 1;
            break;
        } else if r_start > col {
            i -= 1;
        } else {
            debug_assert!(r_start <= col && col <= r_end);
            if matching {
                return;
            }
            if r_start == r_end {
                replace = true;
                run_merge_pass = true;
                insert_idx = idx;
            } else if r_start == col {
                run_merge_pass = true;
                ranges[idx].start += 1;
                insert_idx = idx;
            } else if r_end == col {
                run_merge_pass = true;
                ranges[idx].end -= 1;
                insert_idx = idx + 1;
            } else {
                // Split: keep [start, col-1], insert [col+1, end] after it,
                // and drop a fresh [col, col] between them below.
                let tail = RowRange {
                    start: col + 1,
                    end: r_end,
                    data: ranges[idx].data.clone(),
                };
                ranges.insert(idx + 1, tail);
                ranges[idx].end = col - 1;
                insert_idx = idx + 1;
            }
            break;
        }
    }

    debug_assert!(insert_idx <= ranges.len());

    let fresh = RowRange {
        start: col,
        end: col,
        data: T::from_key(key),
    };
    if replace {
        ranges[insert_idx] = fresh;
    } else {
        ranges.insert(insert_idx, fresh);
    }

    if run_merge_pass {
        let mut j = 1;
        while j < ranges.len() {
            if ranges[j - 1].data.same_run(&ranges[j].data)
                && ranges[j - 1].end + 1 == ranges[j].start
            {
                ranges[j - 1].end = ranges[j].end;
                ranges.remove(j);
            } else {
                j += 1;
            }
        }
    }

    debug_assert_ordered(ranges);
}

/// Copy a sorted range list, dropping runs that start past `new_cols` and
/// clamping `end` to the new right edge. Used by resize (foot's
/// `grid_resize_without_reflow` range-truncation loop).
fn truncate_ranges<T: Clone>(ranges: &[RowRange<T>], new_cols: i32) -> Vec<RowRange<T>> {
    // Sized up front: the filter reports a lower bound of 0, so collecting starts
    // at four slots and doubles from there. Dropping ranges that start past the
    // new width can only shrink the list, so `ranges.len()` bounds it - which
    // buys an allocation only on a row carrying more than four runs, and costs
    // nothing on the rest.
    let mut out = Vec::with_capacity(ranges.len());
    out.extend(
        ranges
            .iter()
            .filter(|r| r.start < new_cols)
            .map(|r| RowRange {
                start: r.start,
                end: r.end.min(new_cols - 1),
                data: r.data.clone(),
            }),
    );
    debug_assert_ordered(&out);
    out
}

/// The run covering `col`, if any. A list is sorted and non-overlapping, so the
/// scan stops at the first run starting past `col`.
fn range_at<T>(ranges: &[RowRange<T>], col: i32) -> Option<&RowRange<T>> {
    ranges
        .iter()
        .take_while(|r| r.start <= col)
        .find(|r| col <= r.end)
}

/// Clear any runs over the inclusive column range `[start, end]`, splitting runs
/// that straddle the boundary. Ported from foot's `grid_row_range_erase`.
fn range_erase<T: Clone>(ranges: &mut Vec<RowRange<T>>, start: i32, end: i32) {
    debug_assert!(start <= end);
    let mut i = ranges.len() as isize - 1;
    while i >= 0 {
        let idx = i as usize;
        let o_start = ranges[idx].start;
        let o_end = ranges[idx].end;

        if o_end < start {
            break;
        }
        if o_start > end {
            i -= 1;
            continue;
        }

        if start <= o_start && end >= o_end {
            // Erase covers the run completely.
            ranges.remove(idx);
        } else if start > o_start && end < o_end {
            // Erase splits the run in two.
            let tail = RowRange {
                start: end + 1,
                end: o_end,
                data: ranges[idx].data.clone(),
            };
            ranges.insert(idx + 1, tail);
            ranges[idx].end = start - 1;
            break;
        } else if start <= o_start && end >= o_start {
            // Erase trims the run's head.
            ranges[idx].start = end + 1;
        } else if start <= o_end && end >= o_end {
            // Erase trims the run's tail.
            ranges[idx].end = start - 1;
            break;
        }
        i -= 1;
    }

    debug_assert_ordered(ranges);
}

impl Row {
    /// Allocate a blank row. Mirrors foot's `grid_row_alloc(cols, initialize)`:
    /// a fresh row is `dirty = false` (foot dirties a row only when its content
    /// actually changes). With `initialize` (the initial grid, foot's
    /// `initialize == true`) the blank cells are marked `clean = true`; without
    /// it (resize, foot's `initialize == false`, where foot leaves the cells to
    /// a later memcpy/memset) the cells stay `clean = false`.
    pub fn new(cols: i32, initialize: bool) -> Self {
        let mut cell = Cell::default();
        if initialize {
            cell.attrs.set_clean(true);
        }
        Self {
            cells: vec![cell; cols as usize],
            dirty: false,
            // Rows are their own logical line until a print soft-wraps them
            // (foot: "rows have linebreak=true by default").
            linebreak: true,
            extra: None,
        }
    }

    /// Blank the row where it lies, foot's `erase_line`: every cell cleared,
    /// the runs over them dropped, and the row a hard line break of its own
    /// again. Its cells keep their allocation, and so does `extra` - foot frees
    /// a row only when the grid shrinks past it.
    ///
    /// `blank` is the cell to fill with, built from the pen by the caller as
    /// `Terminal::erase_cell_range` builds its own - foot reads the pen inside
    /// `erase_line`, which nothing here can do from a bare row. Both range
    /// vectors are cleared outright rather than erased through the range ops: a
    /// whole row leaves no run behind to split or trim.
    fn erase(&mut self, blank: Cell) {
        self.dirty = true;
        self.cells.fill(blank);
        self.linebreak = true;
        if let Some(extra) = &mut self.extra {
            extra.uri_ranges.clear();
            extra.underline_ranges.clear();
        }
    }

    /// Allocate the row's extra data if absent (foot's `ensure_row_has_extra_data`).
    fn ensure_extra(&mut self) -> &mut RowData {
        self.extra
            .get_or_insert_with(|| Box::new(RowData::default()))
    }

    /// The row's styled/coloured-underline runs (empty if the row has no extra
    /// data).
    pub fn underline_ranges(&self) -> &[RowRange<UnderlineRangeData>] {
        match &self.extra {
            Some(extra) => &extra.underline_ranges,
            None => &[],
        }
    }

    /// The OSC-8 hyperlink URI covering `col`, if any. Only the window layer
    /// needs it (click-to-open); the renderer's link underline is drawn from the
    /// cell's `url` bit alone, without the URI.
    pub fn uri_at(&self, col: i32) -> Option<&[u8]> {
        let extra = self.extra.as_ref()?;
        Some(&range_at(&extra.uri_ranges, col)?.data.uri)
    }

    /// The styled/coloured underline covering `col`, if any. A cell carrying the
    /// underline bit with no run over it is a plain single underline in the
    /// cell's foreground.
    pub fn underline_at(&self, col: i32) -> Option<&UnderlineRangeData> {
        range_at(self.underline_ranges(), col).map(|r| &r.data)
    }

    /// Record a non-trivial underline at `col` (foot's `grid_row_underline_range_put`).
    pub fn underline_range_put(&mut self, col: i32, data: UnderlineRangeData) {
        // A trivial underline is the cell's bit alone, which is the test foot's
        // callers gate on; and an underline colour is never base-16, which foot's
        // `render_cell` BUGs on. This put is where every stored payload passes.
        debug_assert!(!data.is_trivial());
        debug_assert_ne!(data.color_src, ColorSource::Base16);
        let extra = self.ensure_extra();
        range_put(&mut extra.underline_ranges, col, data);
    }

    /// Clear underline runs over `[start, end]` (foot's `grid_row_underline_range_erase`).
    /// hypothesis silently no-ops when the row has no extra data; foot instead
    /// `xassert`s `row->extra != NULL` and relies on a caller-side
    /// `row->extra != NULL` check (`grid_row_uri_range_erase` does the same).
    pub fn underline_range_erase(&mut self, start: i32, end: i32) {
        if let Some(extra) = &mut self.extra {
            range_erase(&mut extra.underline_ranges, start, end);
        }
    }

    /// Record an OSC-8 URI at `col` (foot's `grid_row_uri_range_put`). Driven by
    /// the printer while a hyperlink pen is open (`terminal/mod.rs`). Takes the
    /// URI by reference; the bytes are only allocated when a node is inserted
    /// or replaced (foot dups in `range_insert` and in the replace branch),
    /// never on the extend path.
    pub fn uri_range_put(&mut self, col: i32, id: u64, uri: &[u8]) {
        let extra = self.ensure_extra();
        range_put(&mut extra.uri_ranges, col, UriKey { id, uri });
    }

    /// Clear URI runs over `[start, end]` (foot's `grid_row_uri_range_erase`).
    pub fn uri_range_erase(&mut self, start: i32, end: i32) {
        if let Some(extra) = &mut self.extra {
            range_erase(&mut extra.uri_ranges, start, end);
        }
    }
}

/// The ring size for a screen of `rows` rows: foot's
/// `1 << (32 - __builtin_clz(rows))` (`render.c`, sizing the alt grid). This is
/// the next power of two *above* `rows`, so an exact power of two doubles - the
/// ring must be a power of two for [`Grid::absolute`] to index it with a mask,
/// as `grid_row_absolute` does.
fn ring_size(rows: i32) -> i32 {
    // foot takes a `min` with its scrollback ceiling here; Hypothesis's row count comes
    // from the window, so the bound is an invariant rather than something to clamp.
    debug_assert!((1..1 << 30).contains(&rows));
    1 << (32 - (rows as u32).leading_zeros())
}

/// The grid: a ring of rows plus the (saved) cursor. Mirrors foot's `struct grid`.
///
/// foot separates two things Hypothesis used to conflate: the **row objects** (its
/// heap-allocated `struct row`s, at fixed addresses) and the **ring of pointers**
/// to them (`struct row **rows`), which `grid_swap_row` permutes while the objects
/// stay put. Hypothesis mirrors that split: `rows` holds the objects at fixed indices
/// (a row's index is its stable *identity*) and `ring` is the index permutation
/// foot's pointer array is. Scrolling moves only `offset`/`ring`, never an object,
/// so a remembered identity (e.g. the renderer's `last_cursor`, foot's
/// `struct row *`) keeps naming the same cell across a scroll.
#[derive(Debug, Clone)]
pub struct Grid {
    /// The ring's length: [`ring_size`] of the screen rows, *not* the screen
    /// rows themselves - foot's `grid->num_rows`, which likewise counts ring
    /// slots and exceeds `term->rows`.
    pub num_rows: i32,
    pub num_cols: i32,
    pub offset: i32,
    pub cursor: Cursor,
    pub saved_cursor: Cursor,
    /// The SGR attributes saved alongside `saved_cursor` (foot's
    /// `grid.saved_attrs`). Per-grid, *not* per-terminal: DECSC/DECRC, CSI s/u
    /// and DECSET/DECRST 1048/1049 all share this one slot, so an application
    /// wrapping its output in ESC7/ESC8 on the alt screen would otherwise clobber
    /// the attributes DECSET 1049 saved on the normal screen, and DECRST 1049
    /// would hand the shell prompt the application's pen instead of its own.
    pub saved_attrs: Attributes,
    /// The row objects, each at a fixed index (its identity) for the grid's
    /// lifetime - foot's heap `struct row`s, whose addresses never move.
    pub rows: Vec<Row>,
    /// The ring: `ring[(offset + screen_row) % num_rows]` is the `rows` index
    /// shown at `screen_row`. This is foot's `struct row **rows` (a permutable
    /// array of row references); [`Grid::swap_row`] permutes it, leaving the
    /// objects in `rows` untouched - like `grid_swap_row` swapping pointers.
    ring: Vec<u32>,
    /// Cached identity (index into `rows`) of the row under the cursor - foot's
    /// `grid->cur_row` (`struct row *`), so the print hot path skips the ring
    /// lookup. Kept in sync wherever the cursor row or the ring changes
    /// (`cursor_to`, `print_linewrap`, the scroll fns); [`Grid::cur_row_mut`]
    /// debug-asserts it matches `row_identity(cursor.point.row)`.
    cur_row: usize,
}

impl Grid {
    pub fn new(screen_rows: i32, cols: i32) -> Self {
        let num_rows = ring_size(screen_rows);
        Self {
            num_rows,
            num_cols: cols,
            offset: 0,
            cursor: Cursor::default(),
            saved_cursor: Cursor::default(),
            saved_attrs: Attributes::default(),
            // The screen's rows are foot's `grid_row_alloc(.., initialize=true)`;
            // the slots past them get what `_grid_row_maybe_alloc` gives a NULL
            // slot when it rotates in, `initialize=false`.
            rows: (0..num_rows)
                .map(|r| Row::new(cols, r < screen_rows))
                .collect(),
            // The ring starts as the identity permutation: screen row r -> object r.
            ring: (0..num_rows as u32).collect(),
            // The cursor starts at (0, 0); object 0 is its row.
            cur_row: 0,
        }
    }

    /// Put the grid back to the state `term_reset`'s hard tail leaves it in:
    /// both cursors zeroed, their `lcf` clear, the `screen_rows` rows the screen
    /// shows erased, and the ring slots past them freed - here, replaced with the
    /// fresh row foot would allocate for the NULL slot it left.
    ///
    /// The screen's rows are erased where they lie, as the tail does, rather than
    /// the grid being rebuilt around fresh ones. That lets a field survive the
    /// reset by not being written. [`saved_attrs`](Self::saved_attrs) is such a
    /// field: it sits on `struct grid` beside the two cursors and
    /// `term_save_cursor` / `term_restore_cursor` are its only writers, so the
    /// pen DECSC saved outlives RIS.
    ///
    /// `ring` keeps whatever permutation the scrolling left it in, as foot
    /// leaves its own row pointers alone: with every row blank there is nothing
    /// to tell one arrangement from another, and `cur_row` is re-derived from
    /// it.
    ///
    /// Named rather than written out at the call site because RIS resets two
    /// grids and they must not drift apart, and because what a reset keeps is a
    /// property of the grid rather than of the caller.
    ///
    /// `blank` is the erased cell, which the caller builds from the pen exactly
    /// as `Terminal::erase_cell_range` does. Taking it rather than assuming
    /// `Cell::default()` is what keeps the method honest for any caller: the pen
    /// happens to be back to its default by the time RIS gets here, but that is
    /// the reset's doing and not a property of the grid.
    pub fn reset(&mut self, blank: Cell, screen_rows: i32) {
        // The caller's count must be the one this grid's ring was sized for, or the
        // split below erases and frees the wrong slots. `ring_size` is not
        // injective, so this catches the wrong grid, not an off-by-one.
        debug_assert_eq!(ring_size(screen_rows), self.num_rows);
        self.offset = 0;
        self.cursor = Cursor::default();
        self.saved_cursor = Cursor::default();
        // `offset` is back at 0, so ring slot i is screen row i - the indices
        // foot's tail splits on (`erase_line` below `term->rows`, `grid_row_free`
        // above it).
        for slot in 0..self.num_rows {
            let id = self.ring[slot as usize] as usize;
            if slot < screen_rows {
                self.rows[id].erase(blank);
            } else {
                self.rows[id] = Row::new(self.num_cols, false);
            }
        }
        self.sync_cur_row();
    }

    /// Map a screen-relative row to its slot in the `ring`, as
    /// `grid_row_absolute` does. [`Grid::swap_row`] passes a negative `row` when
    /// a scroll region starts below the top; the mask handles that exactly, being
    /// `rem_euclid` for a power-of-two ring.
    #[inline]
    fn absolute(&self, row: i32) -> usize {
        ((self.offset + row) & (self.num_rows - 1)) as usize
    }

    /// The identity (index into `rows`) of the object shown at screen `row`.
    /// Dereferences the ring, like foot's `grid_row(grid, row_no)` returning a
    /// `struct row *`. Stable across scrolls for a given object.
    #[inline]
    pub fn row_identity(&self, row: i32) -> usize {
        self.ring[self.absolute(row)] as usize
    }

    /// Mark the cell at row identity `id` (from [`Grid::row_identity`]), column
    /// `col`, for repaint - foot's `cell->attrs.clean = 0; row->dirty = true`.
    /// Because `id` names a fixed object, this re-cleans the same cell wherever
    /// the ring now shows it, which is how the renderer erases a cursor that a
    /// scroll moved. A `col` past the row is ignored.
    #[inline]
    pub fn dirty_cell_by_id(&mut self, id: usize, col: i32) {
        let row = &mut self.rows[id];
        if let Some(cell) = row.cells.get_mut(col as usize) {
            cell.attrs.set_clean(false);
            row.dirty = true;
        }
    }

    #[inline]
    pub fn row(&self, row: i32) -> &Row {
        &self.rows[self.row_identity(row)]
    }

    #[inline]
    pub fn row_mut(&mut self, row: i32) -> &mut Row {
        let idx = self.row_identity(row);
        &mut self.rows[idx]
    }

    /// The row under the cursor, via the `cur_row` cache - foot's
    /// `grid->cur_row`, an O(1) deref with no ring lookup. The debug-assert is the
    /// cache's guard rail: it fires if any cursor-row or ring change forgot to call
    /// [`Grid::sync_cur_row`].
    #[inline]
    pub fn cur_row_mut(&mut self) -> &mut Row {
        debug_assert_eq!(
            self.cur_row,
            self.row_identity(self.cursor.point.row),
            "cur_row cache is stale"
        );
        &mut self.rows[self.cur_row]
    }

    /// Refresh `cur_row` from the current cursor row and ring. foot does this
    /// inline (`cur_row = grid_row(grid, cursor.point.row)`) at every site that
    /// moves the cursor between rows or permutes the ring; Hypothesis funnels them here.
    #[inline]
    pub fn sync_cur_row(&mut self) {
        self.cur_row = self.row_identity(self.cursor.point.row);
    }

    /// Swap two screen-relative rows. Mirrors `grid_swap_row`: it permutes the
    /// ring (the pointer array), not the objects, so row identities are preserved.
    #[inline]
    pub fn swap_row(&mut self, a: i32, b: i32) {
        let ia = self.absolute(a);
        let ib = self.absolute(b);
        self.ring.swap(ia, ib);
    }

    /// Build a resized copy of this grid, preserving on-screen content
    /// (truncated to the new size). Mirrors foot's `grid_resize_without_reflow`
    /// (grid.c): the old width is read from the grid itself (`num_cols`) - a grid
    /// function needs no access to the owning terminal - but the screen rows are
    /// not a grid dimension, so both counts are passed in as foot passes
    /// `old_screen_rows`/`new_screen_rows`. Hypothesis has
    /// no scrollback, so there is no reflow. The cursors are carried across
    /// unclamped; the caller clamps them to the new dimensions.
    pub fn resize_without_reflow(
        &self,
        old_screen_rows: i32,
        new_screen_rows: i32,
        new_cols: i32,
    ) -> Self {
        // As in [`Grid::reset`]: the old count must be the one this grid's ring was
        // sized for, or the copy below reads the wrong number of rows.
        debug_assert_eq!(ring_size(old_screen_rows), self.num_rows);
        let old_cols = self.num_cols;
        let new_rows = ring_size(new_screen_rows);
        let copy_rows = old_screen_rows.min(new_screen_rows);
        let copy_cols = old_cols.min(new_cols) as usize;

        // foot allocates each row the screen will show with `grid_row_alloc(..,
        // initialize=false)`: blank cells left `clean=false`, to be overwritten by
        // the copy below (new columns / lines stay blank). The slots past the screen
        // are foot's NULLs, rows like any other here.
        let mut rows: Vec<Row> = (0..new_rows).map(|_| Row::new(new_cols, false)).collect();

        for r in 0..copy_rows {
            let old_row = self.row(r);
            let new_row = &mut rows[r as usize];

            new_row.cells[..copy_cols].copy_from_slice(&old_row.cells[..copy_cols]);
            // foot carries the old row's dirty flag across (not a blanket
            // force-dirty): `new_row->dirty = old_row->dirty`.
            new_row.dirty = old_row.dirty;
            // foot does NOT carry `linebreak` across a non-reflow resize: every
            // new row is allocated by grid_row_alloc with linebreak=true (grid.c)
            // and resize copies only cells/dirty, so the flag resets to true. Keep
            // `Row::new`'s default (true) rather than copying the old value.

            if new_cols > old_cols {
                // Growing wider: the new columns stay blank (`clean=false` from
                // `Row::new(.., false)` above); foot dirties the whole row.
                new_row.dirty = true;
            } else if old_cols > new_cols {
                // Don't leave a multi-column character cut in two at the new
                // right edge: blank the lead cell of any wide char whose spacers
                // fell off.
                let mut i = new_cols;
                while i > 0 && old_row.cells[i as usize].wc > CELL_SPACER {
                    new_row.cells[(i - 1) as usize].wc = 0;
                    i -= 1;
                }
            }

            // Carry the extra data (URI + underline runs) across, truncating to
            // the new width (foot's `grid_resize_without_reflow`: drop runs
            // starting past the new edge, clamp `end`). The lists stay sorted, so
            // the copy preserves order.
            if let Some(old_extra) = &old_row.extra {
                let extra = RowData {
                    uri_ranges: truncate_ranges(&old_extra.uri_ranges, new_cols),
                    underline_ranges: truncate_ranges(&old_extra.underline_ranges, new_cols),
                };
                if extra.uri_ranges.is_empty() && extra.underline_ranges.is_empty() {
                    new_row.extra = None;
                } else {
                    new_row.extra = Some(Box::new(extra));
                }
            }
        }

        // foot clears the "new" lines (when growing taller) and marks them dirty;
        // their cells are already blank/`clean=false` from `Row::new(.., false)`.
        // Only the lines the screen shows: the ring slots past them are the ones
        // foot leaves NULL, never rendered until a scroll rotates them in.
        for row in &mut rows[copy_rows as usize..new_screen_rows as usize] {
            row.dirty = true;
        }

        let mut grid = Self {
            num_rows: new_rows,
            num_cols: new_cols,
            offset: 0,
            cursor: self.cursor,
            saved_cursor: self.saved_cursor,
            saved_attrs: self.saved_attrs,
            rows,
            // Fresh grid: the objects are laid out in screen order, so the ring is
            // the identity permutation (offset 0).
            ring: (0..new_rows as u32).collect(),
            cur_row: 0,
        };
        // Establish the cur_row invariant for the carried cursor (the caller
        // re-clamps the cursor and re-syncs, but the grid must be self-consistent
        // on its own - the carried cursor may still sit below the new height).
        grid.sync_cur_row();
        grid
    }
}

#[cfg(test)]
#[path = "grid_tests.rs"]
mod tests;
