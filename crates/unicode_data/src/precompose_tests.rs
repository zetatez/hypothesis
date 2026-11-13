// SPDX-License-Identifier: MIT

use super::*;

/// The table must be sorted by `(base, comb)` - the binary search is wrong
/// otherwise. Guards against a bad regeneration. (That every entry is a Unicode
/// scalar is checked at compile time, by building [`PRECOMPOSE`].)
#[test]
fn table_is_sorted() {
    for w in PRECOMPOSE.windows(2) {
        assert!(
            (w[0].0, w[0].1) < (w[1].0, w[1].1),
            "PRECOMPOSE not strictly sorted at {:#x},{:#x}",
            w[1].0 as u32,
            w[1].1 as u32
        );
    }
}

#[test]
fn known_precompositions() {
    assert_eq!(precompose('e', '\u{0301}'), Some('\u{00e9}')); // e + acute -> e-acute
    assert_eq!(precompose('a', '\u{0300}'), Some('\u{00e0}')); // a + grave -> a-grave
    assert_eq!(precompose('o', '\u{0302}'), Some('\u{00f4}')); // o + circumflex
    // No precomposed form: a triple-dot mark, or a plain letter pair.
    assert_eq!(precompose('x', '\u{20db}'), None);
    assert_eq!(precompose('a', 'b'), None);
}

#[test]
fn entries_match_lookup() {
    assert_eq!(entries().len(), PRECOMPOSE.len());
    for (base, comb, pre) in entries() {
        assert_eq!(precompose(base, comb), Some(pre));
    }
}
