use super::*;
// The per-code-point routines and their matrix constants live in the sibling
// `glyphs` module; the tests drive them through `glyph` and inspect them by name.
use super::glyphs::*;
use crate::font::{CellMetrics, Glyph};

/// A cell box for the tests: `width` by `height`, the baseline a quarter of
/// the way up from the bottom, no letter offset.
fn metrics(width: i32, height: i32) -> CellMetrics {
    CellMetrics {
        cell_width: width,
        cell_height: height,
        baseline: height - height / 4,
        ascent: height - height / 4,
        descent: height / 4,
        font_x_ofs: 0,
    }
}

/// Every code point drawn here.
fn every_code_point() -> impl Iterator<Item = u32> {
    (BOX_DRAWING_FIRST..=BOX_DRAWING_LAST)
        .chain(BRAILLE_FIRST..=BRAILLE_LAST)
        .chain(OCTANTS_FIRST..=OCTANTS_LAST)
        .chain(LEGACY_FIRST..=LEGACY_LAST)
}

/// The coverage at `(x, y)` of `glyph`.
fn at(glyph: &Glyph, x: i32, y: i32) -> u8 {
    glyph.data[(y * glyph.width as i32 + x) as usize]
}

/// The pixels of `glyph` with any coverage.
fn ink(glyph: &Glyph) -> Vec<(i32, i32)> {
    let (w, h) = (glyph.width as i32, glyph.height as i32);
    (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .filter(|&(x, y)| at(glyph, x, y) != 0)
        .collect()
}

/// The greatest coverage on each edge of `glyph`: left column, right column,
/// top row, bottom row.
fn edges(glyph: &Glyph) -> [u8; 4] {
    let (w, h) = (glyph.width as i32, glyph.height as i32);
    let column = |x: i32| (0..h).map(|y| at(glyph, x, y)).max().unwrap();
    let row = |y: i32| (0..w).map(|x| at(glyph, x, y)).max().unwrap();
    [column(0), column(w - 1), row(0), row(h - 1)]
}

/// Every glyph is the cell's size exactly, at the cell's origin, one column
/// wide: what keeps it confined to its cell (the paint widens the clip for a
/// glyph reaching past it) whatever the font's own glyph would have done.
#[test]
fn every_glyph_is_the_cell_exactly() {
    for (w, h) in [
        (1, 1),
        (2, 3),
        (3, 7),
        (7, 15),
        (8, 17),
        (10, 23),
        (19, 45),
        (20, 46),
    ] {
        let m = metrics(w, h);
        for wc in every_code_point() {
            let g = glyph(wc, m, 1.0);
            assert_eq!(
                (g.width, g.height),
                (w as u32, h as u32),
                "U+{wc:04X} at {w}x{h}"
            );
            assert_eq!(g.data.len(), (w * h) as usize, "U+{wc:04X} at {w}x{h}");
            assert_eq!((g.left, g.top, g.advance), (0, m.baseline, w), "U+{wc:04X}");
            assert!(!g.color);
        }
    }
}

/// The letter offset shifts the pen; the glyph's bearing undoes it, so the
/// glyph stays at the cell's origin (foot's `.x = -term->font_x_ofs`).
#[test]
fn the_bearing_undoes_the_letter_offset() {
    let m = CellMetrics {
        font_x_ofs: 2,
        ..metrics(10, 23)
    };
    assert_eq!(glyph(0x2500, m, 1.0).left, -2);
}

/// A light horizontal line spans the width at the middle, a base thickness
/// high; a heavy one is three times that; a vertical line is the same across.
#[test]
fn light_and_heavy_lines() {
    let m = metrics(10, 23);
    let full_rows = |g: &Glyph| -> Vec<i32> {
        (0..23)
            .filter(|&y| (0..10).all(|x| at(g, x, y) == 0xff))
            .collect()
    };
    // 0.04 pt at 96 dpi, times the cell's diagonal: 1.33, so one pixel.
    let light = glyph(0x2500, m, 1.0);
    assert_eq!(full_rows(&light), [11]);
    assert_eq!(ink(&light).len(), 10, "ink off the line");
    let heavy = glyph(0x2501, m, 1.0);
    assert_eq!(full_rows(&heavy), [10, 11, 12]);
    let vertical = glyph(0x2502, m, 1.0);
    let full_cols: Vec<i32> = (0..10)
        .filter(|&x| (0..23).all(|y| at(&vertical, x, y) == 0xff))
        .collect();
    assert_eq!(full_cols, [4]);
}

/// The base thickness grows with the cell's diagonal and the display scale:
/// a 20x46 cell at 2x draws a light line four times as thick as 10x23 at 1x.
#[test]
fn thickness_follows_the_cell_and_the_scale() {
    let rows = |g: &Glyph| ink(g).len() as u32 / g.width;
    assert_eq!(rows(&glyph(0x2500, metrics(10, 23), 1.0)), 1);
    assert_eq!(rows(&glyph(0x2500, metrics(20, 46), 1.0)), 2);
    assert_eq!(rows(&glyph(0x2500, metrics(20, 46), 2.0)), 5);
}

/// An arc joins the two lines leaving the cell: U+256D reaches the right and
/// bottom edges and not the left or top, U+256F the other way about.
#[test]
fn arcs_reach_their_edges() {
    let m = metrics(10, 23);
    let [left, right, top, bottom] = edges(&glyph(0x256d, m, 1.0));
    assert_eq!((left, top), (0, 0));
    assert!(right > 0 && bottom > 0);
    let [left, right, top, bottom] = edges(&glyph(0x256f, m, 1.0));
    assert_eq!((right, bottom), (0, 0));
    assert!(left > 0 && top > 0);
    // The curve is antialiased: coverage between none and full somewhere.
    let arc = glyph(0x256d, m, 1.0);
    assert!(arc.data.iter().any(|&v| v != 0 && v != 0xff));
}

/// A diagonal runs corner to corner, antialiased; the cross is both.
#[test]
fn diagonals_run_corner_to_corner() {
    let m = metrics(10, 23);
    let g = glyph(0x2571, m, 1.0);
    assert!(at(&g, 9, 0) > 0 && at(&g, 0, 22) > 0);
    assert_eq!((at(&g, 0, 0), at(&g, 9, 22)), (0, 0));
    let g = glyph(0x2572, m, 1.0);
    assert!(at(&g, 0, 0) > 0 && at(&g, 9, 22) > 0);
    assert_eq!((at(&g, 9, 0), at(&g, 0, 22)), (0, 0));
    let cross = glyph(0x2573, m, 1.0);
    assert!(
        [(0, 0), (9, 0), (0, 22), (9, 22)]
            .iter()
            .all(|&(x, y)| at(&cross, x, y) > 0)
    );
}

/// The shades: solid blocks at a quarter, half and three quarters, or
/// checker patterns of full pixels covering those fractions.
#[test]
fn shades_solid_or_patterned() {
    for (draw, level, pattern_pixels) in [
        (draw_light_shade as fn(&mut Buf), 0x40, 16),
        (draw_medium_shade, 0x80, 32),
        (draw_dark_shade, 0xc0, 48),
    ] {
        let mut solid = Buf::new(8, 8, 1, true);
        draw(&mut solid);
        assert!(solid.data.iter().all(|&v| v == level));
        let mut patterned = Buf::new(8, 8, 1, false);
        draw(&mut patterned);
        assert!(patterned.data.iter().all(|&v| v == 0 || v == 0xff));
        let full: usize = patterned.data.iter().map(|&v| usize::from(v == 0xff)).sum();
        assert_eq!(full, pattern_pixels);
    }
}

/// Braille: dot 1 sits in the upper left, dot 8 in the lower right, and the
/// full pattern is eight of them.
#[test]
fn braille_dots_sit_in_their_corners() {
    let m = metrics(10, 23);
    assert!(ink(&glyph(0x2800, m, 1.0)).is_empty());
    let dot1 = ink(&glyph(0x2801, m, 1.0));
    assert!(!dot1.is_empty() && dot1.iter().all(|&(x, y)| x < 5 && y < 23 / 4));
    let dot8 = ink(&glyph(0x2880, m, 1.0));
    assert!(!dot8.is_empty() && dot8.iter().all(|&(x, y)| x >= 5 && y >= 23 * 3 / 4));
    assert_eq!(ink(&glyph(0x28ff, m, 1.0)).len(), 8 * dot1.len());
}

/// The part tables: a quadrant, sextant and octant each at both ends of its
/// range, and foot's debug-build check that no two octants are alike.
#[test]
fn block_part_tables() {
    assert_eq!(QUADRANT_MATRIX[0x2598 - 0x2596], QUADRANT_UPPER_LEFT);
    assert_eq!(
        QUADRANT_MATRIX[0x259f - 0x2596],
        QUADRANT_UPPER_RIGHT | QUADRANT_LOWER_LEFT | QUADRANT_LOWER_RIGHT
    );
    assert_eq!(SEXTANT_MATRIX[0], SEXTANT_UPPER_LEFT);
    assert_eq!(
        SEXTANT_MATRIX[0x1fb3b - 0x1fb00],
        SEXTANT_UPPER_RIGHT
            | SEXTANT_MIDDLE_LEFT
            | SEXTANT_MIDDLE_RIGHT
            | SEXTANT_LOWER_LEFT
            | SEXTANT_LOWER_RIGHT
    );
    assert_eq!(OCTANT_MATRIX[0], OCTANT_MIDDLE_UP_LEFT);
    assert_eq!(
        OCTANT_MATRIX[0x1cde5 - 0x1cd00],
        OCTANT_UPPER_RIGHT
            | OCTANT_MIDDLE_UP_LEFT
            | OCTANT_MIDDLE_UP_RIGHT
            | OCTANT_MIDDLE_DOWN_LEFT
            | OCTANT_MIDDLE_DOWN_RIGHT
            | OCTANT_LOWER_LEFT
            | OCTANT_LOWER_RIGHT
    );
    for (i, a) in OCTANT_MATRIX.iter().enumerate() {
        for (j, b) in OCTANT_MATRIX.iter().enumerate().skip(i + 1) {
            assert_ne!(a, b, "octants {i} and {j} are the same");
        }
    }
    // The upper-left quadrant alone: ink in that quarter and nowhere else.
    let quadrant = ink(&glyph(0x2598, metrics(10, 23), 1.0));
    assert_eq!(quadrant.len(), 5 * 12);
    assert!(quadrant.iter().all(|&(x, y)| x < 5 && y < 12));
}

/// A wedge and its inverse cover the cell between them, pixel for pixel.
#[test]
fn a_wedge_and_its_inverse_make_the_cell() {
    let m = metrics(10, 23);
    let wedge = glyph(0x1fb3c, m, 1.0);
    let inverse = glyph(0x1fb52, m, 1.0);
    assert!(
        wedge.data.iter().any(|&v| v != 0 && v != 0xff),
        "not antialiased"
    );
    assert!(
        wedge
            .data
            .iter()
            .zip(&inverse.data)
            .all(|(&a, &b)| u32::from(a) + u32::from(b) == 0xff)
    );
    // The lower-left wedge: ink at the bottom-left corner, none at the top.
    assert!(at(&wedge, 0, 22) > 0);
    assert_eq!(edges(&wedge)[2], 0);
}
