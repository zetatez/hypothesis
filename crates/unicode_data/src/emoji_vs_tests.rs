// SPDX-License-Identifier: MIT

use super::*;

/// The table must be sorted and non-overlapping, and every entry must flag at
/// least one variation - foot asserts the same in its `UNITTEST`.
#[test]
fn table_is_sorted_and_well_formed() {
    let mut last_end: i64 = -1;
    for e in &EMOJI_VS {
        assert!(
            e.start <= e.end,
            "range {:#x}..{:#x} inverted",
            e.start,
            e.end
        );
        assert!(
            (e.start as i64) > last_end,
            "range starting {:#x} not strictly after {last_end:#x}",
            e.start
        );
        assert!(e.vs15 || e.vs16, "entry {:#x} flags no variation", e.start);
        last_end = e.end as i64;
    }
}

/// Spot-check lookups against known variation-sequence bases and a non-member.
#[test]
fn lookup_known_bases() {
    // '#' (0x23) has both VS-15 and VS-16 (keycap base).
    assert_eq!(lookup(0x23), Some((true, true)));
    // The digit range 0x30..=0x39 (keycap bases) is covered.
    assert_eq!(lookup(0x35), Some((true, true)));
    // SUN (U+2600) is an emoji-presentation base.
    assert!(lookup(0x2600).is_some());
    // A plain letter is not a variation-sequence base.
    assert_eq!(lookup('A' as u32), None);
}
