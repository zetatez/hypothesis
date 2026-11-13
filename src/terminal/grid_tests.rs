// SPDX-License-Identifier: MIT

use super::*;
use crate::terminal::cell::{ColorSource, UnderlineStyle};

fn data(style: UnderlineStyle) -> UnderlineRangeData {
    UnderlineRangeData {
        style,
        color_src: ColorSource::Default,
        color: 0,
    }
}

/// `(start, end, style)` triples for the row's underline runs, for terse
/// assertions.
fn runs(row: &Row) -> Vec<(i32, i32, UnderlineStyle)> {
    row.underline_ranges()
        .iter()
        .map(|r| (r.start, r.end, r.data.style))
        .collect()
}

/// The same for the row's URI runs.
fn uri_runs(row: &Row) -> Vec<(i32, i32, u64)> {
    row.extra
        .iter()
        .flat_map(|extra| extra.uri_ranges.iter())
        .map(|r| (r.start, r.end, r.data.id))
        .collect()
}

#[test]
fn underline_put_extends_and_merges() {
    let mut row = Row::new(10, true);
    let curly = data(UnderlineStyle::Curly);
    // Four adjacent same-style puts coalesce into one run (foot's tail-extend).
    for c in 0..4 {
        row.underline_range_put(c, curly);
    }
    assert_eq!(runs(&row), vec![(0, 3, UnderlineStyle::Curly)]);
    // A matching put inside the run is a no-op.
    row.underline_range_put(2, curly);
    assert_eq!(runs(&row), vec![(0, 3, UnderlineStyle::Curly)]);
}

#[test]
fn underline_put_replaces_head_tail_and_splits() {
    let mut row = Row::new(10, true);
    let curly = data(UnderlineStyle::Curly);
    for c in 0..4 {
        row.underline_range_put(c, curly);
    }
    // Replace the head cell with a different style -> splits off [0,0].
    let double = data(UnderlineStyle::Double);
    row.underline_range_put(0, double);
    assert_eq!(
        runs(&row),
        vec![
            (0, 0, UnderlineStyle::Double),
            (1, 3, UnderlineStyle::Curly)
        ]
    );
    // Replace a middle cell -> three runs (curly / dotted / curly).
    let dotted = data(UnderlineStyle::Dotted);
    row.underline_range_put(2, dotted);
    assert_eq!(
        runs(&row),
        vec![
            (0, 0, UnderlineStyle::Double),
            (1, 1, UnderlineStyle::Curly),
            (2, 2, UnderlineStyle::Dotted),
            (3, 3, UnderlineStyle::Curly),
        ]
    );
}

#[test]
fn underline_erase_removes_trims_and_splits() {
    let mut row = Row::new(10, true);
    let curly = data(UnderlineStyle::Curly);
    for c in 2..8 {
        row.underline_range_put(c, curly);
    }
    assert_eq!(runs(&row), vec![(2, 7, UnderlineStyle::Curly)]);

    // Erase the middle -> splits into [2,3] and [6,7].
    row.underline_range_erase(4, 5);
    assert_eq!(
        runs(&row),
        vec![(2, 3, UnderlineStyle::Curly), (6, 7, UnderlineStyle::Curly)]
    );
    // Erase trimming a head and a tail across both runs.
    row.underline_range_erase(2, 2);
    row.underline_range_erase(7, 7);
    assert_eq!(
        runs(&row),
        vec![(3, 3, UnderlineStyle::Curly), (6, 6, UnderlineStyle::Curly)]
    );
    // Erase covering everything clears the list.
    row.underline_range_erase(0, 9);
    assert!(row.underline_ranges().is_empty());
}

#[test]
fn uri_ranges_use_the_same_machine() {
    // Exercise the shared generic range functions through the URI arm.
    // URIs coalesce by id, so two different ids at adjacent cells stay
    // separate runs.
    let mut row = Row::new(10, true);
    row.uri_range_put(0, 1, b"a");
    row.uri_range_put(1, 1, b"a");
    row.uri_range_put(2, 2, b"b");
    assert_eq!(uri_runs(&row), vec![(0, 1, 1), (2, 2, 2)]);
    // Underline runs share the row but live in a separate list.
    assert!(row.underline_ranges().is_empty());
}

#[test]
fn uri_put_over_a_single_cell_run_merges_its_neighbours() {
    // Overwriting a one-cell run leaves neighbours the merge pass must coalesce,
    // and it must coalesce them by id - the only path that compares two *stored*
    // URI payloads. A comparison on the bytes instead would leave three runs
    // here, since the ids share no URI.
    let mut row = Row::new(10, true);
    row.uri_range_put(0, 1, b"a");
    row.uri_range_put(1, 2, b"b");
    row.uri_range_put(2, 1, b"c");
    assert_eq!(uri_runs(&row), vec![(0, 0, 1), (1, 1, 2), (2, 2, 1)]);
    row.uri_range_put(1, 1, b"d");
    assert_eq!(uri_runs(&row), vec![(0, 2, 1)]);
}

#[test]
fn no_styled_underline_means_no_extra_allocation() {
    // A row that never gets a styled/coloured underline keeps extra == None
    // (foot's NULL row->extra) - no range storage at all.
    let mut row = Row::new(10, true);
    row.underline_range_erase(0, 9); // erase on an empty row must not allocate
    assert!(row.extra.is_none());
}

#[test]
fn resize_without_reflow_keeps_cur_row_invariant() {
    // A grid resized smaller while its cursor sits below the new height must still
    // satisfy cur_row == row_identity(cursor.point.row) - the resize_without_reflow
    // result is self-consistent before the caller re-clamps the cursor. cur_row_mut
    // debug-asserts the invariant, so calling it here is the check.
    let mut grid = Grid::new(10, 8);
    grid.cursor.point.row = 9; // bottom of the old grid
    grid.sync_cur_row();
    let mut small = grid.resize_without_reflow(10, 3, 8); // cursor row 9 now out of range
    let _ = small.cur_row_mut(); // must not panic (invariant holds despite the carry)
}

#[test]
fn resize_truncates_underline_ranges() {
    let mut grid = Grid::new(3, 10);
    let curly = data(UnderlineStyle::Curly);
    for c in 4..9 {
        grid.rows[0].underline_range_put(c, curly);
    }
    // Shrink to 6 columns: the [4,8] run is clamped to [4,5]; a run that
    // started past the edge would be dropped entirely.
    let small = grid.resize_without_reflow(3, 3, 6);
    assert_eq!(runs(&small.rows[0]), vec![(4, 5, UnderlineStyle::Curly)]);
}

#[test]
fn fresh_grid_and_resize_match_foot_dirty_clean() {
    // foot's grid_row_alloc(initialize=true): a fresh row is dirty=false with
    // cells clean=true. ST/RS used to make it dirty=true / clean=false.
    let grid = Grid::new(3, 10);
    for r in 0..3 {
        assert!(!grid.rows[r].dirty, "fresh row not dirty");
        assert!(
            grid.rows[r].cells.iter().all(|c| c.attrs.clean()),
            "fresh cells clean"
        );
    }

    // Resize carries each copied row's dirty flag (foot: new_row->dirty =
    // old_row->dirty), rather than force-dirtying every copied row.
    let mut grid = Grid::new(3, 10);
    grid.rows[1].dirty = true; // one dirty old row among clean ones
    let same = grid.resize_without_reflow(3, 3, 10);
    assert!(!same.rows[0].dirty, "clean row stays clean across resize");
    assert!(same.rows[1].dirty, "dirty row stays dirty across resize");
    assert!(!same.rows[2].dirty);

    // Growing wider force-dirties the copied row, and the new columns are
    // blank with clean=false (foot memsets them, leaving clean=0); the
    // carried columns keep their clean bit.
    let grid = Grid::new(2, 5); // cells clean=true
    let wider = grid.resize_without_reflow(2, 2, 8);
    assert!(wider.rows[0].dirty, "grow-wider dirties the row");
    assert!(
        wider.rows[0].cells[..5].iter().all(|c| c.attrs.clean()),
        "carried columns keep clean=true"
    );
    assert!(
        wider.rows[0].cells[5..].iter().all(|c| !c.attrs.clean()),
        "new columns are clean=false"
    );

    // Growing taller marks the new lines dirty (foot clears + dirties them), and
    // re-sizes the ring around the new screen.
    let taller = Grid::new(2, 5).resize_without_reflow(2, 4, 5);
    assert_eq!(taller.num_rows, 8);
    assert!(
        taller.rows[2].dirty && taller.rows[3].dirty,
        "new lines are dirty"
    );
    // Only the new lines the screen shows: the slots past it are the ones foot
    // leaves NULL, never rendered, so a resize has nothing to dirty them for.
    assert!(
        taller.rows[4..].iter().all(|row| !row.dirty),
        "slots past the screen are not dirtied"
    );
}

#[test]
fn ring_is_a_power_of_two_above_the_screen() {
    // foot sizes the alt grid `1 << (32 - __builtin_clz(rows))` so the ring can be
    // indexed with a mask; an exact power of two doubles rather than staying put.
    for (rows, ring) in [(1, 2), (3, 4), (4, 8), (24, 32), (32, 64)] {
        assert_eq!(Grid::new(rows, 4).num_rows, ring, "rows={rows}");
    }
    // Indexing wraps at the ring, not the screen: three screen rows give four
    // slots, so row 3 is the slot past the screen and row 4 is slot 0 again.
    let grid = Grid::new(3, 4);
    assert_eq!(grid.row_identity(0), 0);
    assert_eq!(grid.row_identity(3), 3);
    assert_eq!(grid.row_identity(4), 0);
}

#[test]
fn slots_past_the_screen_start_uninitialized() {
    // foot leaves them NULL and allocates `initialize=false` when they rotate in,
    // so their cells carry clean=false - unlike the screen's, allocated
    // `initialize=true`. ST/RS allocates both up front, with the same split.
    let grid = Grid::new(3, 4);
    for (id, row) in grid.rows.iter().enumerate() {
        let clean = row.cells.iter().all(|c| c.attrs.clean());
        assert_eq!(clean, id < 3, "row {id}");
    }
}

#[test]
fn reset_frees_the_slots_past_the_screen() {
    // foot's `term_reset` tail erases the rows the screen shows and *frees* the
    // rest. Erasing those in place instead would leave them carrying the pen's
    // background, their URI runs and a cleared linebreak into the row that
    // rotates in later; a freed slot comes back as a plain fresh row.
    let mut grid = Grid::new(3, 4);
    let id = grid.num_rows as usize - 1; // a slot past the screen
    grid.rows[id].uri_range_put(0, 1, b"a");
    grid.rows[id].linebreak = false;

    let mut blank = Cell::default();
    blank.attrs.set_bg(7);
    grid.reset(blank, 3);

    let freed = &grid.rows[id];
    assert!(freed.extra.is_none(), "a freed slot keeps no ranges");
    assert!(freed.linebreak, "a freed slot is its own line again");
    assert_eq!(freed.cells[0].attrs.bg(), 0, "a freed slot takes no pen bg");
    // The screen's own rows are erased in place, so they do take the pen's.
    assert_eq!(grid.rows[0].cells[0].attrs.bg(), 7);
}
