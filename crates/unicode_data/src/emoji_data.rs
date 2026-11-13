// SPDX-License-Identifier: MIT

//! Emoji properties, transcribed from fcft.
//!
//! [`lookup`] answers whether a code point is an emoji at all and, if so, which
//! of the `emoji-data.txt` properties it has, as [`flag`] bits.
//!
//! This is fcft's generated `emoji-data.h` (`struct emoji`), transcribed: sorted,
//! non-overlapping `[cp, cp + count)` ranges of consecutive code points sharing
//! every property, compacted exactly as fcft's `generate-emoji-data.py`
//! compacts them. Pinned to fcft's `unicode/emoji-data.txt` (Unicode emoji 16.0).

/// `struct emoji`'s properties. fcft stores them as a C bitfield in declaration
/// order; the same order is kept here as explicit bits, so a row transcribes to
/// the same value.
pub mod flag {
    /// Unicode `Emoji_Presentation`: the code point renders as emoji by
    /// default, rather than needing a U+FE0F to ask for it.
    pub const EMOJI_PRESENTATION: u8 = 1 << 0;
    /// Unicode `Emoji_Modifier`: a skin-tone modifier.
    pub const MODIFIER: u8 = 1 << 1;
    /// Unicode `Emoji_Modifier_Base`: takes a skin-tone modifier.
    pub const MODIFIER_BASE: u8 = 1 << 2;
    /// Unicode `Emoji_Component`: can appear as part of an emoji sequence (skin
    /// tones, regional indicators, tag characters, keycap bases).
    pub const COMPONENT: u8 = 1 << 3;
    /// Unicode `Extended_Pictographic`.
    pub const PICTOGRAPHIC: u8 = 1 << 4;
}

/// One compacted range: `count` consecutive code points from `cp` that share
/// `flags` (fcft's `struct emoji`, whose `cp` is 24-bit and `count` a `uint8_t`
/// - the generator splits any longer run).
struct Emoji {
    cp: u32,
    count: u8,
    flags: u8,
}

/// The properties of `cp`, or `None` if it is not an emoji code point at all.
///
/// Binary search over the sorted ranges, mirroring fcft's `emoji_lookup`
/// (`bsearch` with `emoji_compare`) - std's `binary_search_by` carries the
/// loop, as libc's `bsearch` carries fcft's.
#[must_use]
pub fn lookup(cp: u32) -> Option<u8> {
    EMOJIS
        .binary_search_by(|e| {
            if e.cp > cp {
                std::cmp::Ordering::Greater
            } else if e.cp + e.count as u32 <= cp {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()
        .map(|i| EMOJIS[i].flags)
}

/// fcft's `emojis[264]`, transcribed: `(cp, count, flags)`.
#[rustfmt::skip]
static EMOJIS: [Emoji; 264] = build();

#[rustfmt::skip]
const fn build() -> [Emoji; 264] {
    const fn e(cp: u32, count: u8, flags: u8) -> Emoji {
        Emoji { cp, count, flags }
    }
    [
        e(0x00023, 1, 0b01000),
        e(0x0002a, 1, 0b01000),
        e(0x00030, 10, 0b01000),
        e(0x000a9, 1, 0b10000),
        e(0x000ae, 1, 0b10000),
        e(0x0203c, 1, 0b10000),
        e(0x02049, 1, 0b10000),
        e(0x02122, 1, 0b10000),
        e(0x02139, 1, 0b10000),
        e(0x02194, 6, 0b10000),
        e(0x021a9, 2, 0b10000),
        e(0x0231a, 2, 0b10001),
        e(0x02328, 1, 0b10000),
        e(0x023cf, 1, 0b10000),
        e(0x023e9, 4, 0b10001),
        e(0x023ed, 3, 0b10000),
        e(0x023f0, 1, 0b10001),
        e(0x023f1, 2, 0b10000),
        e(0x023f3, 1, 0b10001),
        e(0x023f8, 3, 0b10000),
        e(0x024c2, 1, 0b10000),
        e(0x025aa, 2, 0b10000),
        e(0x025b6, 1, 0b10000),
        e(0x025c0, 1, 0b10000),
        e(0x025fb, 2, 0b10000),
        e(0x025fd, 2, 0b10001),
        e(0x02600, 5, 0b10000),
        e(0x0260e, 1, 0b10000),
        e(0x02611, 1, 0b10000),
        e(0x02614, 2, 0b10001),
        e(0x02618, 1, 0b10000),
        e(0x0261d, 1, 0b10100),
        e(0x02620, 1, 0b10000),
        e(0x02622, 2, 0b10000),
        e(0x02626, 1, 0b10000),
        e(0x0262a, 1, 0b10000),
        e(0x0262e, 2, 0b10000),
        e(0x02638, 3, 0b10000),
        e(0x02640, 1, 0b10000),
        e(0x02642, 1, 0b10000),
        e(0x02648, 12, 0b10001),
        e(0x0265f, 2, 0b10000),
        e(0x02663, 1, 0b10000),
        e(0x02665, 2, 0b10000),
        e(0x02668, 1, 0b10000),
        e(0x0267b, 1, 0b10000),
        e(0x0267e, 1, 0b10000),
        e(0x0267f, 1, 0b10001),
        e(0x02692, 1, 0b10000),
        e(0x02693, 1, 0b10001),
        e(0x02694, 4, 0b10000),
        e(0x02699, 1, 0b10000),
        e(0x0269b, 2, 0b10000),
        e(0x026a0, 1, 0b10000),
        e(0x026a1, 1, 0b10001),
        e(0x026a7, 1, 0b10000),
        e(0x026aa, 2, 0b10001),
        e(0x026b0, 2, 0b10000),
        e(0x026bd, 2, 0b10001),
        e(0x026c4, 2, 0b10001),
        e(0x026c8, 1, 0b10000),
        e(0x026ce, 1, 0b10001),
        e(0x026cf, 1, 0b10000),
        e(0x026d1, 1, 0b10000),
        e(0x026d3, 1, 0b10000),
        e(0x026d4, 1, 0b10001),
        e(0x026e9, 1, 0b10000),
        e(0x026ea, 1, 0b10001),
        e(0x026f0, 2, 0b10000),
        e(0x026f2, 2, 0b10001),
        e(0x026f4, 1, 0b10000),
        e(0x026f5, 1, 0b10001),
        e(0x026f7, 2, 0b10000),
        e(0x026f9, 1, 0b10100),
        e(0x026fa, 1, 0b10001),
        e(0x026fd, 1, 0b10001),
        e(0x02702, 1, 0b10000),
        e(0x02705, 1, 0b10001),
        e(0x02708, 2, 0b10000),
        e(0x0270a, 2, 0b10101),
        e(0x0270c, 2, 0b10100),
        e(0x0270f, 1, 0b10000),
        e(0x02712, 1, 0b10000),
        e(0x02714, 1, 0b10000),
        e(0x02716, 1, 0b10000),
        e(0x0271d, 1, 0b10000),
        e(0x02721, 1, 0b10000),
        e(0x02728, 1, 0b10001),
        e(0x02733, 2, 0b10000),
        e(0x02744, 1, 0b10000),
        e(0x02747, 1, 0b10000),
        e(0x0274c, 1, 0b10001),
        e(0x0274e, 1, 0b10001),
        e(0x02753, 3, 0b10001),
        e(0x02757, 1, 0b10001),
        e(0x02763, 2, 0b10000),
        e(0x02795, 3, 0b10001),
        e(0x027a1, 1, 0b10000),
        e(0x027b0, 1, 0b10001),
        e(0x027bf, 1, 0b10001),
        e(0x02934, 2, 0b10000),
        e(0x02b05, 3, 0b10000),
        e(0x02b1b, 2, 0b10001),
        e(0x02b50, 1, 0b10001),
        e(0x02b55, 1, 0b10001),
        e(0x03030, 1, 0b10000),
        e(0x0303d, 1, 0b10000),
        e(0x03297, 1, 0b10000),
        e(0x03299, 1, 0b10000),
        e(0x1f004, 1, 0b10001),
        e(0x1f0cf, 1, 0b10001),
        e(0x1f170, 2, 0b10000),
        e(0x1f17e, 2, 0b10000),
        e(0x1f18e, 1, 0b10001),
        e(0x1f191, 10, 0b10001),
        e(0x1f1e6, 26, 0b01001),
        e(0x1f201, 1, 0b10001),
        e(0x1f202, 1, 0b10000),
        e(0x1f21a, 1, 0b10001),
        e(0x1f22f, 1, 0b10001),
        e(0x1f232, 5, 0b10001),
        e(0x1f237, 1, 0b10000),
        e(0x1f238, 3, 0b10001),
        e(0x1f250, 2, 0b10001),
        e(0x1f300, 33, 0b10001),
        e(0x1f321, 1, 0b10000),
        e(0x1f324, 9, 0b10000),
        e(0x1f32d, 9, 0b10001),
        e(0x1f336, 1, 0b10000),
        e(0x1f337, 70, 0b10001),
        e(0x1f37d, 1, 0b10000),
        e(0x1f37e, 7, 0b10001),
        e(0x1f385, 1, 0b10101),
        e(0x1f386, 14, 0b10001),
        e(0x1f396, 2, 0b10000),
        e(0x1f399, 3, 0b10000),
        e(0x1f39e, 2, 0b10000),
        e(0x1f3a0, 34, 0b10001),
        e(0x1f3c2, 3, 0b10101),
        e(0x1f3c5, 2, 0b10001),
        e(0x1f3c7, 1, 0b10101),
        e(0x1f3c8, 2, 0b10001),
        e(0x1f3ca, 1, 0b10101),
        e(0x1f3cb, 2, 0b10100),
        e(0x1f3cd, 2, 0b10000),
        e(0x1f3cf, 5, 0b10001),
        e(0x1f3d4, 12, 0b10000),
        e(0x1f3e0, 17, 0b10001),
        e(0x1f3f3, 1, 0b10000),
        e(0x1f3f4, 1, 0b10001),
        e(0x1f3f5, 1, 0b10000),
        e(0x1f3f7, 1, 0b10000),
        e(0x1f3f8, 3, 0b10001),
        e(0x1f3fb, 5, 0b01011),
        e(0x1f400, 63, 0b10001),
        e(0x1f43f, 1, 0b10000),
        e(0x1f440, 1, 0b10001),
        e(0x1f441, 1, 0b10000),
        e(0x1f442, 2, 0b10101),
        e(0x1f444, 2, 0b10001),
        e(0x1f446, 11, 0b10101),
        e(0x1f451, 21, 0b10001),
        e(0x1f466, 19, 0b10101),
        e(0x1f479, 3, 0b10001),
        e(0x1f47c, 1, 0b10101),
        e(0x1f47d, 4, 0b10001),
        e(0x1f481, 3, 0b10101),
        e(0x1f484, 1, 0b10001),
        e(0x1f485, 3, 0b10101),
        e(0x1f488, 7, 0b10001),
        e(0x1f48f, 1, 0b10101),
        e(0x1f490, 1, 0b10001),
        e(0x1f491, 1, 0b10101),
        e(0x1f492, 24, 0b10001),
        e(0x1f4aa, 1, 0b10101),
        e(0x1f4ab, 82, 0b10001),
        e(0x1f4fd, 1, 0b10000),
        e(0x1f4ff, 63, 0b10001),
        e(0x1f549, 2, 0b10000),
        e(0x1f54b, 4, 0b10001),
        e(0x1f550, 24, 0b10001),
        e(0x1f56f, 2, 0b10000),
        e(0x1f573, 1, 0b10000),
        e(0x1f574, 2, 0b10100),
        e(0x1f576, 4, 0b10000),
        e(0x1f57a, 1, 0b10101),
        e(0x1f587, 1, 0b10000),
        e(0x1f58a, 4, 0b10000),
        e(0x1f590, 1, 0b10100),
        e(0x1f595, 2, 0b10101),
        e(0x1f5a4, 1, 0b10001),
        e(0x1f5a5, 1, 0b10000),
        e(0x1f5a8, 1, 0b10000),
        e(0x1f5b1, 2, 0b10000),
        e(0x1f5bc, 1, 0b10000),
        e(0x1f5c2, 3, 0b10000),
        e(0x1f5d1, 3, 0b10000),
        e(0x1f5dc, 3, 0b10000),
        e(0x1f5e1, 1, 0b10000),
        e(0x1f5e3, 1, 0b10000),
        e(0x1f5e8, 1, 0b10000),
        e(0x1f5ef, 1, 0b10000),
        e(0x1f5f3, 1, 0b10000),
        e(0x1f5fa, 1, 0b10000),
        e(0x1f5fb, 74, 0b10001),
        e(0x1f645, 3, 0b10101),
        e(0x1f648, 3, 0b10001),
        e(0x1f64b, 5, 0b10101),
        e(0x1f680, 35, 0b10001),
        e(0x1f6a3, 1, 0b10101),
        e(0x1f6a4, 16, 0b10001),
        e(0x1f6b4, 3, 0b10101),
        e(0x1f6b7, 9, 0b10001),
        e(0x1f6c0, 1, 0b10101),
        e(0x1f6c1, 5, 0b10001),
        e(0x1f6cb, 1, 0b10000),
        e(0x1f6cc, 1, 0b10101),
        e(0x1f6cd, 3, 0b10000),
        e(0x1f6d0, 3, 0b10001),
        e(0x1f6d5, 3, 0b10001),
        e(0x1f6dc, 4, 0b10001),
        e(0x1f6e0, 6, 0b10000),
        e(0x1f6e9, 1, 0b10000),
        e(0x1f6eb, 2, 0b10001),
        e(0x1f6f0, 1, 0b10000),
        e(0x1f6f3, 1, 0b10000),
        e(0x1f6f4, 9, 0b10001),
        e(0x1f7e0, 12, 0b10001),
        e(0x1f7f0, 1, 0b10001),
        e(0x1f90c, 1, 0b10101),
        e(0x1f90d, 2, 0b10001),
        e(0x1f90f, 1, 0b10101),
        e(0x1f910, 8, 0b10001),
        e(0x1f918, 8, 0b10101),
        e(0x1f920, 6, 0b10001),
        e(0x1f926, 1, 0b10101),
        e(0x1f927, 9, 0b10001),
        e(0x1f930, 10, 0b10101),
        e(0x1f93a, 1, 0b10001),
        e(0x1f93c, 3, 0b10101),
        e(0x1f93f, 7, 0b10001),
        e(0x1f947, 48, 0b10001),
        e(0x1f977, 1, 0b10101),
        e(0x1f978, 56, 0b10001),
        e(0x1f9b0, 4, 0b11001),
        e(0x1f9b4, 1, 0b10001),
        e(0x1f9b5, 2, 0b10101),
        e(0x1f9b7, 1, 0b10001),
        e(0x1f9b8, 2, 0b10101),
        e(0x1f9ba, 1, 0b10001),
        e(0x1f9bb, 1, 0b10101),
        e(0x1f9bc, 17, 0b10001),
        e(0x1f9cd, 3, 0b10101),
        e(0x1f9d0, 1, 0b10001),
        e(0x1f9d1, 13, 0b10101),
        e(0x1f9de, 34, 0b10001),
        e(0x1fa70, 13, 0b10001),
        e(0x1fa80, 10, 0b10001),
        e(0x1fa8f, 52, 0b10001),
        e(0x1fac3, 3, 0b10101),
        e(0x1fac6, 1, 0b10001),
        e(0x1face, 15, 0b10001),
        e(0x1fadf, 11, 0b10001),
        e(0x1faf0, 9, 0b10101),
    ]
}

#[cfg(test)]
#[path = "emoji_data_tests.rs"]
mod tests;
