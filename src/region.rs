// SPDX-License-Identifier: MIT

//! Rectangle regions: the damage box and the algebra over sets of them.
//!
//! foot gets this from pixman - it accumulates per-cell and scroll damage into a
//! `pixman_region32_t` and emits one `wl_surface_damage_buffer` per
//! `pixman_region32_rectangles()` box (`render.c`). ST/RS has no pixman, so this
//! is a port of the parts foot uses: `pixman_region_init_rects` -> `validate`
//! ([`coalesce_rects`]), `pixman_region32_union` ([`union_two`]),
//! `pixman_region32_union_rect` ([`union_rect`]) and
//! `pixman_region32_subtract` ([`subtract_two`]).
//!
//! The code is a pure function of its inputs - no window, terminal or renderer
//! state reaches in - which is why it is its own module rather than a stretch of
//! `window.rs`. `render` produces the boxes, `window` runs the algebra over them.
//!
//! `terminal::selection` builds its regions with the same pieces
//! (`pixman_region_for_coords` -> [`union_rect`], `selection_modify` ->
//! [`subtract_two`]), so this is the one region implementation.
//!
//! The reasoning is deliberately less free-standing. What the buffers below are
//! sized for, and how many regions a frame really scatters into, are claims about
//! the one caller's damage - row rects one cell tall, plus a tall block when the
//! frame scrolled - and some of them are measured. Stating those in the abstract
//! would lose where the numbers came from.

/// A half-open box `[x1, x2) x [y1, y2)`, pixman's `box32_t`. The one currency
/// for damage across the frame: `render` emits these, the algebra below reduces
/// them, and they become `wl_surface_damage_buffer`'s `(x, y, w, h)` only where
/// the frame is actually handed to the compositor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoxI {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

impl BoxI {
    /// A box from a position and a size, the `(x, y, w, h)` the drawing calls
    /// and the tests' expectations are written in. The one conversion from that
    /// form; everything past it carries boxes.
    pub fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            x1: x,
            y1: y,
            x2: x + w,
            y2: y + h,
        }
    }

    /// `self` narrowed to `other`. Empty where the two do not meet; the caller
    /// decides what an empty result means.
    pub fn intersect(self, other: Self) -> Self {
        Self {
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
            x2: self.x2.min(other.x2),
            y2: self.y2.min(other.y2),
        }
    }

    /// The smallest box holding both `self` and `other`, the counterpart of
    /// [`BoxI::intersect`]: a bounding box, so it also covers whatever lies
    /// between two boxes that do not meet.
    pub fn union(self, other: Self) -> Self {
        Self {
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
            x2: self.x2.max(other.x2),
            y2: self.y2.max(other.y2),
        }
    }

    /// Whether the box covers no pixel: an edge met or crossed its opposite.
    /// The one definition of empty, so a filter and a clip cannot disagree on
    /// a zero-width box.
    pub fn is_empty(self) -> bool {
        self.x1 >= self.x2 || self.y1 >= self.y2
    }
}

/// End index of the band starting at `start` (foot's `FIND_BAND`): the run of
/// boxes sharing `boxes[start].y1`, which in a canonical region is one band.
fn band_end(boxes: &[BoxI], start: usize) -> usize {
    let y1 = boxes[start].y1;
    let mut e = start + 1;
    while e < boxes.len() && boxes[e].y1 == y1 {
        e += 1;
    }
    e
}

/// Append a non-overlapping band verbatim at `[y1, y2)`, foot's
/// `pixman_region_append_non_o`. The source boxes are already x-sorted.
fn append_non_o(out: &mut Vec<BoxI>, band: &[BoxI], y1: i32, y2: i32) {
    for r in band {
        out.push(BoxI {
            x1: r.x1,
            y1,
            x2: r.x2,
            y2,
        });
    }
}

/// Union two x-sorted bands into `[y1, y2)`, foot's `pixman_region_union_o` /
/// `MERGERECT`: walk both left to right, always taking the leftmost box and
/// merging it into the running run when it overlaps or *abuts* (`x1 <= x2`).
fn union_o(out: &mut Vec<BoxI>, a: &[BoxI], b: &[BoxI], y1: i32, y2: i32) {
    let (mut i, mut j) = (0usize, 0usize);
    let (mut x1, mut x2);
    if a[0].x1 < b[0].x1 {
        (x1, x2, i) = (a[0].x1, a[0].x2, 1);
    } else {
        (x1, x2, j) = (b[0].x1, b[0].x2, 1);
    }
    loop {
        // Pick the leftmost remaining box (ties go to `b`, like pixman's `<`).
        let r = if i < a.len() && (j >= b.len() || a[i].x1 < b[j].x1) {
            i += 1;
            a[i - 1]
        } else if j < b.len() {
            j += 1;
            b[j - 1]
        } else {
            break;
        };
        if r.x1 <= x2 {
            x2 = x2.max(r.x2);
        } else {
            out.push(BoxI { x1, y1, x2, y2 });
            (x1, x2) = (r.x1, r.x2);
        }
    }
    out.push(BoxI { x1, y1, x2, y2 });
}

/// Try to merge the just-appended band `[cur_band..]` into the previous band
/// `[prev_band..cur_band)`, foot's `COALESCE` + `pixman_coalesce`: only when the
/// two bands have the same box count, abut (`prev.y2 == cur.y1`), and every box
/// matches in x. On success the previous band grows down and the current band is
/// dropped; returns the new previous-band index either way.
fn coalesce_band(boxes: &mut Vec<BoxI>, prev_band: usize, cur_band: usize) -> usize {
    let prev_n = cur_band - prev_band;
    let cur_n = boxes.len() - cur_band;
    if prev_n == 0 || prev_n != cur_n || boxes[prev_band].y2 != boxes[cur_band].y1 {
        return cur_band;
    }
    for k in 0..prev_n {
        if boxes[prev_band + k].x1 != boxes[cur_band + k].x1
            || boxes[prev_band + k].x2 != boxes[cur_band + k].x2
        {
            return cur_band;
        }
    }
    let y2 = boxes[cur_band].y2;
    for k in 0..prev_n {
        boxes[prev_band + k].y2 = y2;
    }
    boxes.truncate(cur_band);
    prev_band
}

/// Union two canonical banded regions into `out`, foot's `pixman_op` driven by
/// `pixman_region_union_o`: a band-synchronised merge-join in O(|a| + |b|).
/// Bands covered by only one region are appended; bands they share are unioned;
/// each emitted band is coalesced with the one above it.
///
/// `out` is cleared first and holds only this union, so a chain of them reuses the
/// one buffer instead of allocating a region per step (see `coalesce_rects`). The
/// `_o` band helpers take their destination first and *append* to a region
/// under construction; these two own the buffer instead.
fn union_two(a: &[BoxI], b: &[BoxI], out: &mut Vec<BoxI>) {
    out.clear();
    if a.is_empty() {
        out.extend_from_slice(b);
        return;
    }
    if b.is_empty() {
        out.extend_from_slice(a);
        return;
    }
    out.reserve(a.len() + b.len());
    let mut prev_band = 0usize;
    let (mut i, mut j) = (0usize, 0usize);
    let mut ybot = a[0].y1.min(b[0].y1);

    while i < a.len() && j < b.len() {
        let ia = band_end(a, i);
        let ja = band_end(b, j);
        let (r1y1, r2y1) = (a[i].y1, b[j].y1);
        // The non-overlapping leading slice of whichever band starts higher.
        let ytop = match r1y1.cmp(&r2y1) {
            std::cmp::Ordering::Less => {
                let (top, bot) = (r1y1.max(ybot), a[i].y2.min(r2y1));
                if top != bot {
                    let cur_band = out.len();
                    append_non_o(out, &a[i..ia], top, bot);
                    prev_band = coalesce_band(out, prev_band, cur_band);
                }
                r2y1
            }
            std::cmp::Ordering::Greater => {
                let (top, bot) = (r2y1.max(ybot), b[j].y2.min(r1y1));
                if top != bot {
                    let cur_band = out.len();
                    append_non_o(out, &b[j..ja], top, bot);
                    prev_band = coalesce_band(out, prev_band, cur_band);
                }
                r1y1
            }
            std::cmp::Ordering::Equal => r1y1,
        };
        // The overlapping band, if the two now intersect.
        ybot = a[i].y2.min(b[j].y2);
        if ybot > ytop {
            let cur_band = out.len();
            union_o(out, &a[i..ia], &b[j..ja], ytop, ybot);
            prev_band = coalesce_band(out, prev_band, cur_band);
        }
        if a[i].y2 == ybot {
            i = ia;
        }
        if b[j].y2 == ybot {
            j = ja;
        }
    }
    // Whichever region has bands left: coalesce its first leftover band, then
    // append the rest verbatim (foot's `APPEND_REGIONS`).
    if i < a.len() {
        let ia = band_end(a, i);
        let cur_band = out.len();
        append_non_o(out, &a[i..ia], a[i].y1.max(ybot), a[i].y2);
        coalesce_band(out, prev_band, cur_band);
        out.extend_from_slice(&a[ia..]);
    } else if j < b.len() {
        let ja = band_end(b, j);
        let cur_band = out.len();
        append_non_o(out, &b[j..ja], b[j].y1.max(ybot), b[j].y2);
        coalesce_band(out, prev_band, cur_band);
        out.extend_from_slice(&b[ja..]);
    }
}

/// Subtract two x-sorted bands (`a` minus `b`) into `[y1, y2)`, foot/pixman's
/// `pixman_region_subtract_o`: walk both left to right, emitting the parts of `a`
/// (the minuend) no box of `b` (the subtrahend) covers. `x1` is the running left
/// fence - the leftmost not-yet-emitted pixel of the current `a` box. Unlike the
/// union band-op this can emit *zero* boxes (when `b` covers `a` outright).
fn subtract_o(out: &mut Vec<BoxI>, a: &[BoxI], b: &[BoxI], y1: i32, y2: i32) {
    let (mut i, mut j) = (0usize, 0usize);
    let mut x1 = a[0].x1;
    while i < a.len() && j < b.len() {
        if b[j].x2 <= x1 {
            // Subtrahend entirely left of the fence: done with it.
            j += 1;
        } else if b[j].x1 <= x1 {
            // Subtrahend covers the left edge of the minuend: push the fence right.
            x1 = b[j].x2;
            if x1 >= a[i].x2 {
                // Minuend fully consumed: advance to the next, resetting the fence.
                i += 1;
                if i < a.len() {
                    x1 = a[i].x1;
                }
            } else {
                // Subtrahend ends inside the minuend: done with it.
                j += 1;
            }
        } else if b[j].x1 < a[i].x2 {
            // Gap `[x1, b.x1)` is uncovered: emit it, then skip past `b`.
            out.push(BoxI {
                x1,
                y1,
                x2: b[j].x1,
                y2,
            });
            x1 = b[j].x2;
            if x1 >= a[i].x2 {
                i += 1;
                if i < a.len() {
                    x1 = a[i].x1;
                }
            } else {
                j += 1;
            }
        } else {
            // Subtrahend entirely right of the minuend: emit the rest of this box.
            if a[i].x2 > x1 {
                out.push(BoxI {
                    x1,
                    y1,
                    x2: a[i].x2,
                    y2,
                });
            }
            i += 1;
            if i < a.len() {
                x1 = a[i].x1;
            }
        }
    }
    // Subtrahend exhausted: the remaining minuend boxes survive whole.
    while i < a.len() {
        if a[i].x2 > x1 {
            out.push(BoxI {
                x1,
                y1,
                x2: a[i].x2,
                y2,
            });
        }
        i += 1;
        if i < a.len() {
            x1 = a[i].x1;
        }
    }
}

/// Add one box, at or below the region's last band, to the canonical region in
/// `region`: pixman's `pixman_region32_union_rect` for the one input the
/// selection gives it. A box that starts below everything so far is a new band,
/// so the union's band walk reduces to appending it and trying `coalesce_band`
/// with the band above, in place. An empty box leaves the region as it is, as
/// pixman's `GOOD_RECT` check does.
pub fn union_rect(region: &mut Vec<BoxI>, b: BoxI) {
    if b.is_empty() {
        return;
    }
    debug_assert!(region.last().is_none_or(|last| last.y2 <= b.y1));
    let cur_band = region.len();
    let prev_band = region.last().map_or(0, |last| {
        region
            .iter()
            .rposition(|r| r.y1 != last.y1)
            .map_or(0, |i| i + 1)
    });
    region.push(b);
    coalesce_band(region, prev_band, cur_band);
}

/// Subtract one canonical banded region from another (`a` minus `b`), foot's
/// `pixman_region_subtract` driven by `pixman_region_subtract_o`. The same
/// band-synchronised walk as `union_two`, with pixman's subtract flags:
/// bands present only in `a` (the minuend) are kept, bands present only in `b` (the
/// subtrahend) are holes and dropped, and shared bands are subtracted. A shared
/// band can subtract to nothing, so - like pixman's `pixman_op` - the emitted band
/// is coalesced only when it actually produced boxes. Both inputs must already be
/// canonical regions (as `coalesce_rects` produces, or a single box). `out` is
/// cleared first, as in `union_two`.
pub fn subtract_two(a: &[BoxI], b: &[BoxI], out: &mut Vec<BoxI>) {
    out.clear();
    // a - empty = a; empty - b = empty.
    if a.is_empty() || b.is_empty() {
        out.extend_from_slice(a);
        return;
    }
    out.reserve(a.len());
    let mut prev_band = 0usize;
    let (mut i, mut j) = (0usize, 0usize);
    let mut ybot = a[0].y1.min(b[0].y1);

    while i < a.len() && j < b.len() {
        let ia = band_end(a, i);
        let ja = band_end(b, j);
        let (r1y1, r2y1) = (a[i].y1, b[j].y1);
        let ytop = match r1y1.cmp(&r2y1) {
            std::cmp::Ordering::Less => {
                // Band only in the minuend: keep it verbatim (pixman's
                // `append_non1`).
                let (top, bot) = (r1y1.max(ybot), a[i].y2.min(r2y1));
                if top != bot {
                    let cur_band = out.len();
                    append_non_o(out, &a[i..ia], top, bot);
                    prev_band = coalesce_band(out, prev_band, cur_band);
                }
                r2y1
            }
            // Greater: band only in the subtrahend - a hole, dropped (no
            // `append_non2`). Equal: the bands start together, no leading slice.
            std::cmp::Ordering::Greater | std::cmp::Ordering::Equal => r1y1,
        };
        // The overlapping band, subtracted.
        ybot = a[i].y2.min(b[j].y2);
        if ybot > ytop {
            let cur_band = out.len();
            subtract_o(out, &a[i..ia], &b[j..ja], ytop, ybot);
            // The band may have subtracted to nothing; pixman leaves the previous
            // band untouched in that case, so only coalesce when boxes were added.
            if out.len() > cur_band {
                prev_band = coalesce_band(out, prev_band, cur_band);
            }
        }
        if a[i].y2 == ybot {
            i = ia;
        }
        if b[j].y2 == ybot {
            j = ja;
        }
    }
    // Minuend leftovers survive whole; subtrahend leftovers are holes -> ignored.
    if i < a.len() {
        let ia = band_end(a, i);
        let cur_band = out.len();
        append_non_o(out, &a[i..ia], a[i].y1.max(ybot), a[i].y2);
        coalesce_band(out, prev_band, cur_band);
        out.extend_from_slice(&a[ia..]);
    }
}

/// Reduce a set of damage rectangles to the canonical, minimal banded rectangle
/// list foot emits. foot accumulates per-cell (and scroll) damage into a
/// `pixman_region32_t` and emits one `wl_surface_damage_buffer` per
/// `pixman_region32_rectangles()` box (`render.c`); that accessor is O(1) because
/// the region is *kept* canonical as it is built. This is a faithful port of how
/// pixman builds it from a raw rect list - `pixman_region_init_rects` ->
/// `validate` - which is near-linear, O(n log n) for the sort then linear banding:
///
///   1. sort the boxes by `(y1, x1)`;
///   2. scatter them into the minimum number of already-banded regions - each box
///      either extends the current band (merging on `x1 <= x2`), opens a new band
///      below it (coalescing the finished band into the one above), or, when it
///      would split a band, starts a fresh region;
///   3. binary-merge the regions into one with `union_two` (foot's
///      `pixman_op` union), a band-synchronised merge-join.
///
/// The result is the unique canonical region, so the emitted rectangles match
/// foot's box-for-box, not just in covered pixels. The renderer feeds one rect
/// per dirty cell-run per row, all of them one cell tall, so they land in one
/// region and step 3 has nothing to do - until the frame scrolled. The moved
/// block is a single rect spanning many rows, which by definition splits the
/// bands the row rects built, so a scrolling frame always scatters into two and
/// unions them back. The algorithm is general beyond that, so a future
/// non-row-aligned source stays correct.
///
/// `out` is cleared first, so the caller hands back the same buffer every frame
/// (`present` passes the target's own `dirty` list) and keeps its capacity;
/// `scratch` carries the working buffers for the same reason (`window`'s
/// `PresentScratch` holds one across frames).
pub fn coalesce_rects(rects: &[BoxI], scratch: &mut CoalesceScratch, out: &mut Vec<BoxI>) {
    let CoalesceScratch { boxes, regions } = scratch;
    out.clear();
    // Drop empty rects (foot's `pixman_region_init_rects` discards
    // `x1>=x2`/`y1>=y2`), sized up front: a filtered iterator reports a lower
    // bound of 0, so extending from one reserves nothing and grows a box at a
    // time on any frame that outruns the capacity the last one left.
    boxes.clear();
    boxes.reserve(rects.len());
    boxes.extend(rects.iter().filter(|b| !b.is_empty()).copied());
    if boxes.len() < 2 {
        out.extend_from_slice(boxes);
        return;
    }

    // Step 1: sort by (y1, x1).
    boxes.sort_unstable_by_key(|b| (b.y1, b.x1));

    // Step 2: scatter into the minimum set of canonical banded regions.
    //
    // Size the first for every box, as pixman does by handing it the sorted array
    // outright (`ri[0].reg = *badreg`): most boxes land there, and on a frame
    // whose rows hold different runs - so the bands never coalesce away - growing
    // from one reallocs its way up a row at a time.
    let mut live = open_region(regions, 0, boxes[0], boxes.len());
    for &b in &boxes[1..] {
        let mut placed = false;
        for reg in &mut regions[..live] {
            let last = *reg.boxes.last().unwrap();
            if b.y1 == last.y1 && b.y2 == last.y2 {
                // Same band: extend the rightmost run, or start a new run in it.
                if b.x1 <= last.x2 {
                    reg.boxes.last_mut().unwrap().x2 = last.x2.max(b.x2);
                } else {
                    reg.boxes.push(b);
                }
                placed = true;
                break;
            } else if b.y1 >= last.y2 {
                // New band strictly below: coalesce the finished band, then open it.
                reg.prev_band = coalesce_band(&mut reg.boxes, reg.prev_band, reg.cur_band);
                reg.cur_band = reg.boxes.len();
                reg.boxes.push(b);
                placed = true;
                break;
            }
            // Otherwise this box would split a band here; try the next region.
        }
        if !placed {
            live = open_region(regions, live, b, 1);
        }
    }
    for reg in &mut regions[..live] {
        reg.prev_band = coalesce_band(&mut reg.boxes, reg.prev_band, reg.cur_band);
    }

    // Step 3: binary-merge the regions into one (foot's tournament union).
    //
    // pixman's step 3 reads `pixman_op(reg, reg, hreg, ..)`, seemingly a union in
    // place. It isn't: `pixman_op` writes into a freshly allocated rect array,
    // parking the destination's own when it aliases an operand of more than one
    // box, since the walk still has to read what it would be overwriting. Same
    // constraint here - the union lands in the spare and is swapped into place, so
    // what comes back is the buffer just consumed, for the next round to write
    // over. One extra buffer for the whole tournament, where pixman allocates a
    // rect array per step.
    //
    // The sorted list is spent - the scatter copied out of it - so its buffer
    // serves as that spare, rather than the scratch carrying a fourth. What it
    // comes back holding is some region's old buffer, which the next call clears
    // and re-reserves anyway.
    //
    // Losing regions drop out by shrinking `live` rather than truncating: their
    // box buffers stay in the scratch for a later frame to reopen.
    while live > 1 {
        let half = live / 2;
        let odd = live & 1;
        for j in odd..(half + odd) {
            union_two(&regions[j].boxes, &regions[j + half].boxes, boxes);
            std::mem::swap(&mut regions[j].boxes, boxes);
        }
        live = half + odd;
    }
    out.extend_from_slice(&regions[0].boxes);
}

/// [`coalesce_rects`]'s working buffers, held across frames by `window`'s
/// `PresentScratch`.
#[derive(Default)]
pub struct CoalesceScratch {
    /// Every non-empty input rect as a box, sorted by `(y1, x1)`: what the
    /// scatter step reads, and afterwards the union tournament's spare - which
    /// every scrolling frame puts to use.
    boxes: Vec<BoxI>,
    /// The regions the scatter step builds - two on a scrolling frame, one
    /// otherwise. Only `regions[..live]` belong to the call in progress; past
    /// that are buffers earlier calls left behind, which [`open_region`] reuses
    /// in preference to allocating. Dropping them instead (truncating to the
    /// live count) costs one allocation on every scrolling frame, measured -
    /// pixman avoids that one for free by keeping a single-box region inline
    /// (`data == NULL`), which a `Vec` cannot.
    regions: Vec<Region>,
}

impl CoalesceScratch {
    /// Reclaim to a `boxes`-box baseline (see `window`'s
    /// `PresentScratch::resize`).
    pub fn resize(&mut self, boxes: usize) {
        self.boxes = Vec::with_capacity(boxes);
        // The scatter's regions go outright. Not because they are rarely used -
        // every scrolling frame needs a second one - but because nothing about
        // the grid says how many, the same reason the scroll spans get no
        // baseline either (see `window`'s `PresentScratch::resize`).
        self.regions = Vec::new();
    }
}

#[cfg(test)]
impl CoalesceScratch {
    /// What [`resize`](Self::resize) left the two buffers holding: the sorted
    /// box list, then the scatter's regions. For `PresentScratch`'s reclaim
    /// test, which lives in another module and has no business with the fields.
    pub fn capacities(&self) -> (usize, usize) {
        (self.boxes.capacity(), self.regions.capacity())
    }
}

/// One canonical banded region under construction by [`coalesce_rects`].
/// `prev_band` / `cur_band` are the scatter step's cursors into `boxes`; they
/// are spent once that step ends, and the union tournament touches only `boxes`.
#[derive(Default)]
struct Region {
    boxes: Vec<BoxI>,
    prev_band: usize,
    cur_band: usize,
}

/// Open the region at index `live` on `first`, with room reserved for `cap`
/// boxes, and return the new live count. Reuses the box buffer of a region an
/// earlier call left at that index, appending only when the scatter needs more
/// regions than any call before it has.
fn open_region(regions: &mut Vec<Region>, live: usize, first: BoxI, cap: usize) -> usize {
    if live == regions.len() {
        regions.push(Region::default());
    }
    let reg = &mut regions[live];
    reg.boxes.clear();
    reg.boxes.reserve(cap);
    reg.boxes.push(first);
    reg.prev_band = 0;
    reg.cur_band = 0;
    live + 1
}

/// Build boxes from `(x, y, w, h)` rectangles. A damage rectangle reads better
/// as an origin plus a size than as a pair of corners, so the expectations in
/// this crate's tests are written that way and converted here, through
/// [`BoxI::from_xywh`] like the drawing calls' boxes.
///
/// The projection is `as_rects`, not `rects`: `rects` is the natural name for a
/// list of them, and a parameter called that would shadow the helper for a whole
/// test body (`boxes` takes exactly such a parameter).
#[cfg(test)]
pub fn boxes(rects: &[(i32, i32, i32, i32)]) -> Vec<BoxI> {
    rects
        .iter()
        .map(|&(x, y, w, h)| BoxI::from_xywh(x, y, w, h))
        .collect()
}

#[cfg(test)]
pub fn as_rects(boxes: &[BoxI]) -> Vec<(i32, i32, i32, i32)> {
    boxes
        .iter()
        .map(|b| (b.x1, b.y1, b.x2 - b.x1, b.y2 - b.y1))
        .collect()
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;
