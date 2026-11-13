// SPDX-License-Identifier: MIT

use super::*;

#[test]
fn subtract_two_matches_pixman_subtract() {
    // foot's pixman_region32_subtract via the local region algebra: src - holes,
    // reduced to canonical banded form. Inputs are canonical regions.
    //
    // `out` is reused across the calls, as `present` reuses it across frames.
    let mut out = Vec::new();

    // A horizontal hole band splits a tall box into the rows above and below it.
    subtract_two(
        &boxes(&[(0, 0, 100, 100)]),
        &boxes(&[(0, 20, 100, 20)]),
        &mut out,
    );
    assert_eq!(as_rects(&out), vec![(0, 0, 100, 20), (0, 40, 100, 60)]);

    // A hole inside a single band splits the box horizontally (general, not just
    // row bands - proving this is real region subtraction).
    subtract_two(
        &boxes(&[(0, 0, 100, 10)]),
        &boxes(&[(30, 0, 40, 10)]),
        &mut out,
    );
    assert_eq!(as_rects(&out), vec![(0, 0, 30, 10), (70, 0, 30, 10)]);

    // A hole that covers the box outright leaves nothing.
    subtract_two(
        &boxes(&[(0, 0, 100, 10)]),
        &boxes(&[(0, 0, 100, 10)]),
        &mut out,
    );
    assert!(out.is_empty());

    // A hole that misses the box in x leaves it whole.
    subtract_two(
        &boxes(&[(0, 0, 50, 10)]),
        &boxes(&[(60, 0, 40, 10)]),
        &mut out,
    );
    assert_eq!(as_rects(&out), vec![(0, 0, 50, 10)]);

    // No holes -> identity, and nothing to subtract from -> nothing (the two
    // empty-operand short-cuts).
    subtract_two(&boxes(&[(0, 0, 100, 30)]), &boxes(&[]), &mut out);
    assert_eq!(as_rects(&out), vec![(0, 0, 100, 30)]);
    subtract_two(&boxes(&[]), &boxes(&[(0, 0, 10, 10)]), &mut out);
    assert!(out.is_empty());

    // One hole band spanning two bands of the minuend, trimming both: the walk
    // has to hold the hole open across the gap rather than consume it on the
    // first band.
    subtract_two(
        &boxes(&[(0, 0, 10, 10), (0, 20, 10, 10)]),
        &boxes(&[(0, 5, 10, 20)]),
        &mut out,
    );
    assert_eq!(as_rects(&out), vec![(0, 0, 10, 5), (0, 25, 10, 5)]);

    // The age-1 case: a content-width hole band (x 0..100) subtracted from a box
    // that overruns into the margin sliver (x 100..120) keeps the sliver in the
    // hole's rows and the full width above/below - foot's canonical banded result.
    subtract_two(
        &boxes(&[(0, 0, 120, 60)]),
        &boxes(&[(0, 20, 100, 20)]),
        &mut out,
    );
    assert_eq!(
        as_rects(&out),
        vec![(0, 0, 120, 20), (100, 20, 20, 20), (0, 40, 120, 20)]
    );
}

#[test]
fn union_rect_appends_below_and_coalesces() {
    // foot's pixman_region32_union_rect on the input the selection gives it: each
    // box at or below the region's last band. Grown in place, so one buffer
    // carries the region across the calls.
    let mut region = Vec::new();

    // An empty box is pixman's GOOD_RECT no-op, on an empty region too.
    union_rect(&mut region, BoxI::from_xywh(0, 0, 0, 10));
    assert!(region.is_empty());

    // The first box is the region.
    union_rect(&mut region, BoxI::from_xywh(5, 0, 5, 1));
    assert_eq!(as_rects(&region), vec![(5, 0, 5, 1)]);

    // A box abutting below with a different span is a new band.
    union_rect(&mut region, BoxI::from_xywh(0, 1, 10, 3));
    assert_eq!(as_rects(&region), vec![(5, 0, 5, 1), (0, 1, 10, 3)]);

    // A box abutting below with the same span coalesces into the band above -
    // the selection's first row from column 0 running into its middle block.
    union_rect(&mut region, BoxI::from_xywh(0, 4, 10, 1));
    assert_eq!(as_rects(&region), vec![(5, 0, 5, 1), (0, 1, 10, 4)]);

    // A gap below the last band stops the coalesce even with the same span.
    union_rect(&mut region, BoxI::from_xywh(0, 6, 10, 1));
    assert_eq!(
        as_rects(&region),
        vec![(5, 0, 5, 1), (0, 1, 10, 4), (0, 6, 10, 1)]
    );

    // A previous band of two boxes: the coalesce compares the whole band, so a
    // single box below matching only its first box is a new band, and the band
    // start is found past the box before it.
    let mut region = boxes(&[(0, 0, 10, 1), (20, 0, 10, 1)]);
    union_rect(&mut region, BoxI::from_xywh(0, 1, 10, 1));
    assert_eq!(
        as_rects(&region),
        vec![(0, 0, 10, 1), (20, 0, 10, 1), (0, 1, 10, 1)]
    );
}

#[test]
fn coalesce_rects_merges_vertical_runs() {
    // Coalesce into a reused `out` buffer (cleared each call), through a reused
    // scratch, as `present` does across frames.
    let mut scratch = CoalesceScratch::default();
    let mut merged = Vec::new();
    // Three stacked single-row rects in the same column span merge into one.
    coalesce_rects(
        &boxes(&[(0, 0, 80, 16), (0, 16, 80, 16), (0, 32, 80, 16)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 80, 16 * 3)]);

    // Banded like pixman: row 0 has two abutting spans [0,40)+[40,80) -> merged
    // into one full-width run, so it differs from row 1's [0,40) span and the two
    // bands stay separate (a per-column merge would instead emit (0,0,40,32) +
    // (40,0,40,16); pixman bands horizontally first).
    coalesce_rects(
        &boxes(&[(0, 0, 40, 16), (0, 16, 40, 16), (40, 0, 40, 16)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 80, 16), (0, 16, 40, 16)]);

    // Overlapping spans in one band merge (foot's union), and a contained band is
    // absorbed by the taller one around it.
    coalesce_rects(
        &boxes(&[(0, 0, 30, 16), (20, 0, 30, 16)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 50, 16)]);

    // A non-adjacent gap is preserved (rows 0 and 2, not 1).
    coalesce_rects(
        &boxes(&[(0, 0, 8, 16), (0, 32, 8, 16)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 8, 16), (0, 32, 8, 16)]);

    // A contained rect is absorbed (no growth).
    coalesce_rects(
        &boxes(&[(0, 0, 8, 48), (0, 16, 8, 16)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 8, 48)]);

    // Two bands coalesce vertically only when their *entire* span-set matches.
    // Both rows here hold {[0,8),[20,28)}, so they fuse into two taller rects.
    coalesce_rects(
        &boxes(&[
            (0, 0, 8, 16),
            (20, 0, 8, 16),
            (0, 16, 8, 16),
            (20, 16, 8, 16),
        ]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 8, 32), (20, 0, 8, 32)]);

    // Same first column but a differing second span -> the bands must NOT fuse
    // (a per-column merge would wrongly join the shared [0,8) column).
    coalesce_rects(
        &boxes(&[
            (0, 0, 8, 16),
            (20, 0, 8, 16),
            (0, 16, 8, 16),
            (40, 16, 8, 16),
        ]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(
        as_rects(&merged),
        vec![
            (0, 0, 8, 16),
            (20, 0, 8, 16),
            (0, 16, 8, 16),
            (40, 16, 8, 16)
        ]
    );

    // The scroll-like split that forces the multi-region scatter + band-union path
    // (pixman's Step 3): a tall narrow rect spanning 3 rows, overlapped in its
    // middle row by a wider one. The middle band must widen, the rows above/below
    // must not. Verified bit-identical to real pixman.
    coalesce_rects(
        &boxes(&[(0, 0, 8, 48), (0, 16, 24, 16)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(
        as_rects(&merged),
        vec![(0, 0, 8, 16), (0, 16, 24, 16), (0, 32, 8, 16)]
    );

    // Three staggered spans of the same column, each starting inside the one
    // before, so none can share or follow another's band: the scatter yields three
    // regions and the tournament needs two rounds. Round two unions into the
    // buffer round one displaced, which still holds that round's spent operand -
    // so a `union_two` that skipped clearing its destination would leave
    // (0, 16, 8, 48) sitting in front of the result. Verified bit-identical to
    // real pixman.
    coalesce_rects(
        &boxes(&[(0, 0, 8, 48), (0, 16, 8, 48), (0, 32, 8, 48)]),
        &mut scratch,
        &mut merged,
    );
    assert_eq!(as_rects(&merged), vec![(0, 0, 8, 80)]);
}

#[test]
fn coalesce_scratch_reuse_matches_a_fresh_scratch() {
    // The coalescer's buffers are cleared and refilled per frame, so a scratch
    // carrying the last frame's contents has to produce exactly what a fresh one
    // does - and so does a reused `out` against a fresh `Vec`. The sequence below
    // puts a big frame before a small one and a multi-region frame before a
    // single-region one, where a leftover would show: `coalesce_rects` keeping
    // its scatter regions past the count the current call uses in particular.
    let frames: Vec<Vec<(i32, i32, i32, i32)>> = vec![
        // 40 rows, two runs each: one region, many bands.
        (0..40)
            .flat_map(|r| [(0, r * 16, 80, 16), (160, r * 16, 80, 16)])
            .collect(),
        // The scroll case: a tall moved block splits the bands the row rects
        // built, giving a second region and a union tournament.
        vec![(0, 0, 8, 48), (0, 16, 24, 16)],
        // Two of them, so the tournament runs with more regions still.
        vec![
            (0, 0, 8, 48),
            (0, 16, 24, 16),
            (40, 0, 8, 48),
            (40, 16, 24, 16),
        ],
        // Back to one box, well under everything above.
        vec![(0, 0, 80, 16)],
        // Nothing at all, and nothing but empty rects (both early-outs).
        vec![],
        vec![(0, 0, 0, 16), (0, 0, 80, 0)],
    ];
    let mut shared = CoalesceScratch::default();
    let mut reused = Vec::new();
    for f in &frames {
        coalesce_rects(&boxes(f), &mut shared, &mut reused);
        // Everything on the reference side is untouched, so it cannot share a
        // stale-buffer bug with the side under test.
        let mut fresh = Vec::new();
        coalesce_rects(&boxes(f), &mut CoalesceScratch::default(), &mut fresh);
        assert_eq!(reused, fresh, "coalesce differs on a reused scratch: {f:?}");
    }
}

#[test]
fn coalesce_rects_preserves_coverage_and_stays_disjoint() {
    // What a coalescer must guarantee, stated without reference to how it bands:
    // the result covers exactly the pixels the input did, once each. Checked
    // instead of a hand-written expected list because the interesting inputs are
    // the ones whose right answer is tedious to write out -
    // above all the unsorted ones, which is what the internal sort is for. The
    // renderer emits its rects row by row, but a scrolling frame appends the moved
    // block afterwards, so an unsorted list is the normal case, not a contrived
    // one.
    fn check(rects: &[(i32, i32, i32, i32)]) {
        let mut scratch = CoalesceScratch::default();
        let mut out = Vec::new();
        coalesce_rects(&boxes(rects), &mut scratch, &mut out);

        let cells = |bs: &[BoxI]| {
            let mut v: Vec<(i32, i32)> = Vec::new();
            for b in bs {
                for yy in b.y1..b.y2 {
                    for xx in b.x1..b.x2 {
                        v.push((xx, yy));
                    }
                }
            }
            v.sort_unstable();
            v
        };
        // The input's rects may overlap each other, so its pixels are deduplicated;
        // the output's must not, so its pixels are left as they fall. One
        // comparison then states both properties: an output rect covering a pixel
        // twice leaves a duplicate that the input side does not have.
        let mut want = cells(&boxes(rects));
        want.dedup();
        assert_eq!(
            cells(&out),
            want,
            "coverage or disjointness lost for {rects:?}"
        );

        // An empty rect carries no pixels, so neither side above would notice one
        // reaching the output - but it would be handed to the compositor as damage,
        // and it perturbs the banding on the way through.
        for b in &out {
            assert!(
                b.x1 < b.x2 && b.y1 < b.y2,
                "degenerate {b:?} in output for {rects:?}"
            );
        }
    }

    // Row-major, as the renderer emits within a frame.
    check(&[(0, 0, 8, 4), (8, 0, 8, 4), (0, 4, 16, 4)]);
    // A scroll's moved block appended after the row rects: out of y order, and
    // spanning the rows the others sit in.
    check(&[(0, 8, 4, 4), (0, 16, 4, 4), (0, 0, 16, 24)]);
    // Out of x order within one band.
    check(&[(12, 0, 4, 4), (0, 0, 4, 4), (8, 0, 4, 4)]);
    // Reverse row-major throughout.
    check(&[(8, 8, 8, 8), (0, 8, 8, 8), (8, 0, 8, 8), (0, 0, 8, 8)]);
    // Overlapping, unsorted, differing spans per band.
    check(&[(4, 4, 12, 4), (0, 0, 8, 12), (2, 8, 20, 8), (0, 4, 6, 4)]);
    // Degenerate rects carry no pixels and must not reach the region logic.
    check(&[(0, 0, 8, 4), (4, 0, 0, 4), (4, 4, 8, 0), (0, 4, 8, 4)]);
    // Degenerate only.
    check(&[(0, 0, 0, 0), (4, 4, 4, 0)]);
    // Single rect, and empty input.
    check(&[(3, 5, 7, 9)]);
    check(&[]);
}
