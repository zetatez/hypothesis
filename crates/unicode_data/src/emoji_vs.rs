// SPDX-License-Identifier: MIT

//! Emoji variation-sequence bases, transcribed from foot.
//!
//! Some code points can be followed by U+FE0E (VS-15, text presentation) or
//! U+FE0F (VS-16, emoji presentation). [`lookup`] reports which of the two
//! sequences a base has, if any. A terminal uses this to size a `base + VS`
//! cluster: text presentation is one cell wide, emoji presentation two.
//!
//! This is foot's generated `emoji-variation-sequences.h` (`struct emoji_vs`),
//! transcribed verbatim: sorted, non-overlapping `[start, end]` ranges, each
//! flagging whether the base has a VS-15 and/or VS-16 variation sequence. Pinned
//! to foot's `unicode/emoji-variation-sequences.txt`.

/// A `[start, end]` range of base code points and whether each has a VS-15 /
/// VS-16 variation sequence (foot's `struct emoji_vs`).
struct EmojiVs {
    start: u32,
    end: u32,
    vs15: bool,
    vs16: bool,
}

/// Look up `cp` in the variation-sequence table, returning `(has_vs15,
/// has_vs16)` if it is a variation-sequence base.
///
/// Binary search over the sorted ranges, mirroring foot's `bsearch(&emoji_vs_compare)` - std's
/// `binary_search_by` carries the loop, as libc's `bsearch` carries foot's.
#[must_use]
pub fn lookup(cp: u32) -> Option<(bool, bool)> {
    EMOJI_VS
        .binary_search_by(|e| {
            if e.start > cp {
                std::cmp::Ordering::Greater
            } else if e.end < cp {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()
        .map(|i| (EMOJI_VS[i].vs15, EMOJI_VS[i].vs16))
}

/// foot's `emoji_vs[183]`, transcribed: `(start, end, vs15, vs16)`.
#[rustfmt::skip]
static EMOJI_VS: [EmojiVs; 183] = build();

#[rustfmt::skip]
const fn build() -> [EmojiVs; 183] {
    const fn e(start: u32, end: u32, vs15: bool, vs16: bool) -> EmojiVs {
        EmojiVs { start, end, vs15, vs16 }
    }
    [
        e(0x0023, 0x0023, true, true),
        e(0x002a, 0x002a, true, true),
        e(0x0030, 0x0039, true, true),
        e(0x00a9, 0x00a9, true, true),
        e(0x00ae, 0x00ae, true, true),
        e(0x203c, 0x203c, true, true),
        e(0x2049, 0x2049, true, true),
        e(0x2122, 0x2122, true, true),
        e(0x2139, 0x2139, true, true),
        e(0x2194, 0x2199, true, true),
        e(0x21a9, 0x21aa, true, true),
        e(0x231a, 0x231b, true, true),
        e(0x2328, 0x2328, true, true),
        e(0x23cf, 0x23cf, true, true),
        e(0x23e9, 0x23f3, true, true),
        e(0x23f8, 0x23fa, true, true),
        e(0x24c2, 0x24c2, true, true),
        e(0x25aa, 0x25ab, true, true),
        e(0x25b6, 0x25b6, true, true),
        e(0x25c0, 0x25c0, true, true),
        e(0x25fb, 0x25fe, true, true),
        e(0x2600, 0x2604, true, true),
        e(0x260e, 0x260e, true, true),
        e(0x2611, 0x2611, true, true),
        e(0x2614, 0x2615, true, true),
        e(0x2618, 0x2618, true, true),
        e(0x261d, 0x261d, true, true),
        e(0x2620, 0x2620, true, true),
        e(0x2622, 0x2623, true, true),
        e(0x2626, 0x2626, true, true),
        e(0x262a, 0x262a, true, true),
        e(0x262e, 0x262f, true, true),
        e(0x2638, 0x263a, true, true),
        e(0x2640, 0x2640, true, true),
        e(0x2642, 0x2642, true, true),
        e(0x2648, 0x2653, true, true),
        e(0x265f, 0x2660, true, true),
        e(0x2663, 0x2663, true, true),
        e(0x2665, 0x2666, true, true),
        e(0x2668, 0x2668, true, true),
        e(0x267b, 0x267b, true, true),
        e(0x267e, 0x267f, true, true),
        e(0x2692, 0x2697, true, true),
        e(0x2699, 0x2699, true, true),
        e(0x269b, 0x269c, true, true),
        e(0x26a0, 0x26a1, true, true),
        e(0x26a7, 0x26a7, true, true),
        e(0x26aa, 0x26ab, true, true),
        e(0x26b0, 0x26b1, true, true),
        e(0x26bd, 0x26be, true, true),
        e(0x26c4, 0x26c5, true, true),
        e(0x26c8, 0x26c8, true, true),
        e(0x26ce, 0x26cf, true, true),
        e(0x26d1, 0x26d1, true, true),
        e(0x26d3, 0x26d4, true, true),
        e(0x26e9, 0x26ea, true, true),
        e(0x26f0, 0x26f5, true, true),
        e(0x26f7, 0x26fa, true, true),
        e(0x26fd, 0x26fd, true, true),
        e(0x2702, 0x2702, true, true),
        e(0x2705, 0x2705, true, true),
        e(0x2708, 0x270d, true, true),
        e(0x270f, 0x270f, true, true),
        e(0x2712, 0x2712, true, true),
        e(0x2714, 0x2714, true, true),
        e(0x2716, 0x2716, true, true),
        e(0x271d, 0x271d, true, true),
        e(0x2721, 0x2721, true, true),
        e(0x2728, 0x2728, true, true),
        e(0x2733, 0x2734, true, true),
        e(0x2744, 0x2744, true, true),
        e(0x2747, 0x2747, true, true),
        e(0x274c, 0x274c, true, true),
        e(0x274e, 0x274e, true, true),
        e(0x2753, 0x2755, true, true),
        e(0x2757, 0x2757, true, true),
        e(0x2763, 0x2764, true, true),
        e(0x2795, 0x2797, true, true),
        e(0x27a1, 0x27a1, true, true),
        e(0x27b0, 0x27b0, true, true),
        e(0x27bf, 0x27bf, true, true),
        e(0x2934, 0x2935, true, true),
        e(0x2b05, 0x2b07, true, true),
        e(0x2b1b, 0x2b1c, true, true),
        e(0x2b50, 0x2b50, true, true),
        e(0x2b55, 0x2b55, true, true),
        e(0x3030, 0x3030, true, true),
        e(0x303d, 0x303d, true, true),
        e(0x3297, 0x3297, true, true),
        e(0x3299, 0x3299, true, true),
        e(0x1f004, 0x1f004, true, true),
        e(0x1f170, 0x1f171, true, true),
        e(0x1f17e, 0x1f17f, true, true),
        e(0x1f202, 0x1f202, true, true),
        e(0x1f21a, 0x1f21a, true, true),
        e(0x1f22f, 0x1f22f, true, true),
        e(0x1f237, 0x1f237, true, true),
        e(0x1f30d, 0x1f30f, true, true),
        e(0x1f315, 0x1f315, true, true),
        e(0x1f31c, 0x1f31c, true, true),
        e(0x1f321, 0x1f321, true, true),
        e(0x1f324, 0x1f32c, true, true),
        e(0x1f336, 0x1f336, true, true),
        e(0x1f378, 0x1f378, true, true),
        e(0x1f37d, 0x1f37d, true, true),
        e(0x1f393, 0x1f393, true, true),
        e(0x1f396, 0x1f397, true, true),
        e(0x1f399, 0x1f39b, true, true),
        e(0x1f39e, 0x1f39f, true, true),
        e(0x1f3a7, 0x1f3a7, true, true),
        e(0x1f3ac, 0x1f3ae, true, true),
        e(0x1f3c2, 0x1f3c2, true, true),
        e(0x1f3c4, 0x1f3c4, true, true),
        e(0x1f3c6, 0x1f3c6, true, true),
        e(0x1f3ca, 0x1f3ce, true, true),
        e(0x1f3d4, 0x1f3e0, true, true),
        e(0x1f3ed, 0x1f3ed, true, true),
        e(0x1f3f3, 0x1f3f3, true, true),
        e(0x1f3f5, 0x1f3f5, true, true),
        e(0x1f3f7, 0x1f3f7, true, true),
        e(0x1f408, 0x1f408, true, true),
        e(0x1f415, 0x1f415, true, true),
        e(0x1f41f, 0x1f41f, true, true),
        e(0x1f426, 0x1f426, true, true),
        e(0x1f43f, 0x1f43f, true, true),
        e(0x1f441, 0x1f442, true, true),
        e(0x1f446, 0x1f449, true, true),
        e(0x1f44d, 0x1f44e, true, true),
        e(0x1f453, 0x1f453, true, true),
        e(0x1f46a, 0x1f46a, true, true),
        e(0x1f47d, 0x1f47d, true, true),
        e(0x1f4a3, 0x1f4a3, true, true),
        e(0x1f4b0, 0x1f4b0, true, true),
        e(0x1f4b3, 0x1f4b3, true, true),
        e(0x1f4bb, 0x1f4bb, true, true),
        e(0x1f4bf, 0x1f4bf, true, true),
        e(0x1f4cb, 0x1f4cb, true, true),
        e(0x1f4da, 0x1f4da, true, true),
        e(0x1f4df, 0x1f4df, true, true),
        e(0x1f4e4, 0x1f4e6, true, true),
        e(0x1f4ea, 0x1f4ed, true, true),
        e(0x1f4f7, 0x1f4f7, true, true),
        e(0x1f4f9, 0x1f4fb, true, true),
        e(0x1f4fd, 0x1f4fd, true, true),
        e(0x1f508, 0x1f508, true, true),
        e(0x1f50d, 0x1f50d, true, true),
        e(0x1f512, 0x1f513, true, true),
        e(0x1f549, 0x1f54a, true, true),
        e(0x1f550, 0x1f567, true, true),
        e(0x1f56f, 0x1f570, true, true),
        e(0x1f573, 0x1f579, true, true),
        e(0x1f587, 0x1f587, true, true),
        e(0x1f58a, 0x1f58d, true, true),
        e(0x1f590, 0x1f590, true, true),
        e(0x1f5a5, 0x1f5a5, true, true),
        e(0x1f5a8, 0x1f5a8, true, true),
        e(0x1f5b1, 0x1f5b2, true, true),
        e(0x1f5bc, 0x1f5bc, true, true),
        e(0x1f5c2, 0x1f5c4, true, true),
        e(0x1f5d1, 0x1f5d3, true, true),
        e(0x1f5dc, 0x1f5de, true, true),
        e(0x1f5e1, 0x1f5e1, true, true),
        e(0x1f5e3, 0x1f5e3, true, true),
        e(0x1f5e8, 0x1f5e8, true, true),
        e(0x1f5ef, 0x1f5ef, true, true),
        e(0x1f5f3, 0x1f5f3, true, true),
        e(0x1f5fa, 0x1f5fa, true, true),
        e(0x1f610, 0x1f610, true, true),
        e(0x1f687, 0x1f687, true, true),
        e(0x1f68d, 0x1f68d, true, true),
        e(0x1f691, 0x1f691, true, true),
        e(0x1f694, 0x1f694, true, true),
        e(0x1f698, 0x1f698, true, true),
        e(0x1f6ad, 0x1f6ad, true, true),
        e(0x1f6b2, 0x1f6b2, true, true),
        e(0x1f6b9, 0x1f6ba, true, true),
        e(0x1f6bc, 0x1f6bc, true, true),
        e(0x1f6cb, 0x1f6cb, true, true),
        e(0x1f6cd, 0x1f6cf, true, true),
        e(0x1f6e0, 0x1f6e5, true, true),
        e(0x1f6e9, 0x1f6e9, true, true),
        e(0x1f6f0, 0x1f6f0, true, true),
        e(0x1f6f3, 0x1f6f3, true, true),
    ]
}

#[cfg(test)]
#[path = "emoji_vs_tests.rs"]
mod tests;
