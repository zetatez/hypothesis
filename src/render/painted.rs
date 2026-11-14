//! What each cell currently shows, and the spare-cell search that leaves an
//! unchanged dirty cell alone.

use super::{Palette, URL_COLOR, URL_STYLE, dim_toward_black, selection_colors};
use crate::terminal::{
    Attributes, CELL_SPACER, Cell, Coord, MAX_CELL_COLS, Row, ScrollDamage, Terminal,
    UnderlineRangeData, UnderlineStyle, push_row_interval,
};

/// What the frame shows at each cell: the cell it was last painted from, and
/// what else that paint did that the cell alone does not decide. [`super::render`]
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
/// [`super::RenderScratch`] and passed to [`super::render`] apart from it, as it carries from
/// one frame to the next where the scratch does not: a render into a buffer it
/// does not describe takes a fresh one.
#[derive(Default)]
pub struct PaintedCells {
    /// A row of entries per screen row, each boxed so a scroll moves pointers
    /// rather than entries - the same reason the grid keeps its rows in a ring.
    pub rows: Vec<PaintedRow>,
    pub cols: usize,
    /// The palette the entries were painted through, and with `reverse_video`
    /// the terminal-wide reverse ([`PaintedCells::observe`]): every entry is
    /// dropped when either changes.
    ///
    /// NOTE: the palette is compared whole once a frame rather than the record
    /// dropped where it is written: the writes are spread over the OSC, CSI and
    /// reset paths, and one missed would leave cells in stale colours with
    /// nothing to catch it. The comparison is ~1 KB, in my tests about 190
    /// instructions a frame.
    pub palette: Palette,
    pub reverse_video: bool,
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
pub struct PaintColors {
    pub fg: u32,
    pub bg: u32,
    pub url: u32,
}

impl PaintColors {
    /// Resolve the colours `attrs` is painted in, `blink_off` being whether the
    /// paint falls in the text-blink off-phase: foot's `render_cell` up to its
    /// cursor colours, in its order.
    pub fn of(palette: &Palette, attrs: Attributes, reverse_video: bool, blink_off: bool) -> Self {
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
    /// before [`super::render`], which requires them sized.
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
    /// [`super::render`] to repaint whole. In each row, right to left as the paint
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
    pub fn observe(&mut self, palette: &Palette, reverse_video: bool) {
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
pub struct PaintedRow {
    /// Whether the entries hold anything since the row was last dropped. When
    /// not, there is nothing to spare a cell against, and the paint tests none.
    pub held: bool,
    /// Stale until the row is next painted when it was dropped: read through
    /// [`PaintedRow::entries`], which clears them first, or after a look at
    /// `held`.
    pub entries: Box<[Painted]>,
}

/// What [`PaintedRow::spare_whole`] found of a dirty row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WholeRow {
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
    pub fn entries(&mut self) -> &mut [Painted] {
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
    pub fn spare_whole(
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
    pub fn settle(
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
pub fn prev_dirty(cells: &[Cell], before: usize) -> Option<usize> {
    cells[..before].iter().rposition(|cell| !cell.attrs.clean())
}

/// A screen cell's entry in [`PaintedCells`]: the cell its pixels were painted
/// from, the columns that paint covered, and what else it drew from. The
/// default holds no paint and matches nothing.
#[derive(Clone, Copy, Default)]
pub struct Painted {
    pub cell: Cell,
    /// The columns the paint covered, foot's `cell_cols`: what the glyph decided,
    /// so the cell decides it too.
    pub cols: u8,
    pub flags: u8,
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
    pub reached: u8,
}

impl Painted {
    /// The entry holds a paint.
    const VALID: u8 = 1;
    /// The paint was at the cursor, which recolours the cell or draws over it.
    pub const CURSOR: u8 = 1 << 1;
    /// The paint fell in the text-blink off-phase.
    pub const BLINK_OFF: u8 = 1 << 2;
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
    pub fn conditions(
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
    pub fn new(cell: Cell, cols: i32, bleeds: bool, conditions: u8) -> Self {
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
    pub fn spacer(back: usize) -> Self {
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
    pub fn shows(self, cell: Cell, conditions: u8) -> bool {
        conditions & Self::REPAINTED == 0
            && self.flags == Self::VALID | conditions
            && self.reached == 0
            && self.cell.same_content(cell)
    }

    pub fn valid(self) -> bool {
        self.flags & Self::VALID != 0
    }

    pub fn bleeds(self) -> bool {
        self.flags & Self::BLEEDS != 0
    }

    /// The columns the paint drew into: its own, and the next one when it bled.
    pub fn reach(self) -> usize {
        usize::from(self.cols) + usize::from(self.bleeds())
    }

    /// Whether this entry, at column `at`, holds a paint that drew into `col`.
    pub fn reaches(self, at: usize, col: usize) -> bool {
        self.valid() && at + self.reach() > col
    }
}

/// Mark the columns right of `col` that the paint in its entry drew into - its
/// wide box's, and a bleed's - with how far back `col` is.
pub fn mark_reached(painted: &mut [Painted], col: usize) {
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
pub fn forget_reaching(painted: &mut [Painted], col: usize) {
    let start = col - usize::from(painted[col].reached);
    for (k, p) in (start..).zip(&mut painted[start..col]) {
        if p.reaches(k, col) {
            p.flags = 0;
        }
    }
}

/// Whether any entry is of a paint that reached into `col`: what
/// [`forget_reaching`] drops.
pub fn reached_into(painted: &[Painted], col: usize) -> bool {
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
pub fn spare_cell(grid_row: &mut Row, painted: &mut [Painted], c: usize, conditions: u8) -> bool {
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
pub fn spacer_covered(cells: &[Cell], painted: &[Painted], col: usize) -> Option<usize> {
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
pub struct Stop {
    pub col: usize,
    pub conditions: u8,
    pub ranged: Option<UnderlineRangeData>,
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
pub fn spare_run(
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
pub fn shown_cursor(term: &Terminal) -> Option<Coord> {
    (!term.hide_cursor).then_some(term.grid.cursor.point)
}

/// The column `cursor` ([`shown_cursor`]) is drawn at on screen row `row`, if it
/// is on that row: what [`Painted::conditions`] tests the row's cells against,
/// taken once a row.
pub fn cursor_col_on(cursor: Option<Coord>, row: i32) -> Option<i32> {
    cursor.filter(|c| c.row == row).map(|c| c.col)
}
