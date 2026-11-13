// SPDX-License-Identifier: MIT

use super::*;

/// The ranges must be sorted and non-overlapping, and every range must carry at
/// least one property - the binary search is wrong otherwise. Guards against a
/// bad transcription.
#[test]
fn table_is_sorted_and_well_formed() {
    let mut last_end: u32 = 0;
    for e in &EMOJIS {
        assert!(e.count > 0, "range at {:#x} is empty", e.cp);
        assert!(
            e.cp >= last_end,
            "range at {:#x} overlaps the one before it (ends {last_end:#x})",
            e.cp
        );
        assert!(e.flags != 0, "range at {:#x} flags no property", e.cp);
        last_end = e.cp + e.count as u32;
    }
}

/// Spot-check lookups against known emoji and a non-member.
#[test]
fn lookup_known_code_points() {
    // GRINNING FACE: emoji presentation by default.
    let grin = lookup(0x1f600).unwrap();
    assert!(grin & flag::EMOJI_PRESENTATION != 0);
    assert!(grin & flag::PICTOGRAPHIC != 0);
    // BLACK SUN WITH RAYS: an emoji, but text presentation by default.
    let sun = lookup(0x2600).unwrap();
    assert_eq!(sun & flag::EMOJI_PRESENTATION, 0);
    // A skin-tone modifier is a component.
    let tone = lookup(0x1f3fb).unwrap();
    assert!(tone & flag::MODIFIER != 0);
    assert!(tone & flag::COMPONENT != 0);
    // '#' is a keycap base: a component and nothing else.
    assert_eq!(lookup(0x23), Some(flag::COMPONENT));
    // A plain letter is not an emoji.
    assert_eq!(lookup('A' as u32), None);
}
