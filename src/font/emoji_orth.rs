// SPDX-License-Identifier: MIT

//! fontconfig's emoji orthography, vendored from `fc-lang/und_zsye.orth`.
//!
//! fontconfig grants a font the `und-zsye` language - the "this is an emoji
//! font" tag fcft's presentation steering filters on - iff the font's charset
//! covers EVERY code point of this orthography (`FcLangSetFromCharSet`:
//! `missing == 0`, no threshold, and no other mechanism - a colour table
//! alone does *not* earn the tag). [`super::FaceSource`]s located without
//! fontconfig (a font-file path, the directory scan) derive their emoji-font
//! flag by the same rule, so a font classifies the same by path as by name.
//!
//! This is `und_zsye.orth`'s active set, transcribed: 69 sorted,
//! non-overlapping `[start, end]` ranges (641 code points). The orth pins
//! itself to the `Emoji_Presentation` set of Unicode's `emoji-data.txt` 5.0
//! "with anything after Unicode 6.0 commented out"; that pinning is
//! fontconfig's, kept verbatim.

/// One inclusive `[start, end]` range of the orthography.
pub(super) struct OrthRange {
    pub(super) start: u32,
    pub(super) end: u32,
}

/// fontconfig's `und_zsye.orth` active ranges, transcribed: `(start, end)`.
#[rustfmt::skip]
pub(super) static EMOJI_ORTH: [OrthRange; 69] = build();

#[rustfmt::skip]
const fn build() -> [OrthRange; 69] {
    const fn e(start: u32, end: u32) -> OrthRange {
        OrthRange { start, end }
    }
    [
        e(0x0231a, 0x0231b),
        e(0x023e9, 0x023ec),
        e(0x023f0, 0x023f0),
        e(0x023f3, 0x023f3),
        e(0x025fd, 0x025fe),
        e(0x02614, 0x02615),
        e(0x02648, 0x02653),
        e(0x0267f, 0x0267f),
        e(0x02693, 0x02693),
        e(0x026a1, 0x026a1),
        e(0x026aa, 0x026ab),
        e(0x026bd, 0x026be),
        e(0x026c4, 0x026c5),
        e(0x026ce, 0x026ce),
        e(0x026d4, 0x026d4),
        e(0x026ea, 0x026ea),
        e(0x026f2, 0x026f3),
        e(0x026f5, 0x026f5),
        e(0x026fa, 0x026fa),
        e(0x026fd, 0x026fd),
        e(0x02705, 0x02705),
        e(0x0270a, 0x0270b),
        e(0x02728, 0x02728),
        e(0x0274c, 0x0274c),
        e(0x0274e, 0x0274e),
        e(0x02753, 0x02755),
        e(0x02757, 0x02757),
        e(0x02795, 0x02797),
        e(0x027b0, 0x027b0),
        e(0x027bf, 0x027bf),
        e(0x02b1b, 0x02b1c),
        e(0x02b50, 0x02b50),
        e(0x02b55, 0x02b55),
        e(0x1f004, 0x1f004),
        e(0x1f0cf, 0x1f0cf),
        e(0x1f18e, 0x1f18e),
        e(0x1f191, 0x1f19a),
        e(0x1f1e6, 0x1f1ff),
        e(0x1f201, 0x1f201),
        e(0x1f21a, 0x1f21a),
        e(0x1f22f, 0x1f22f),
        e(0x1f232, 0x1f236),
        e(0x1f238, 0x1f23a),
        e(0x1f250, 0x1f251),
        e(0x1f300, 0x1f320),
        e(0x1f330, 0x1f335),
        e(0x1f337, 0x1f37c),
        e(0x1f380, 0x1f393),
        e(0x1f3a0, 0x1f3c4),
        e(0x1f3c6, 0x1f3ca),
        e(0x1f3e0, 0x1f3f0),
        e(0x1f440, 0x1f440),
        e(0x1f442, 0x1f4f7),
        e(0x1f4f9, 0x1f4fc),
        e(0x1f500, 0x1f53d),
        e(0x1f550, 0x1f567),
        e(0x1f5fb, 0x1f5ff),
        e(0x1f601, 0x1f610),
        e(0x1f612, 0x1f614),
        e(0x1f616, 0x1f616),
        e(0x1f618, 0x1f618),
        e(0x1f61a, 0x1f61a),
        e(0x1f61c, 0x1f61e),
        e(0x1f620, 0x1f625),
        e(0x1f628, 0x1f62b),
        e(0x1f62d, 0x1f62d),
        e(0x1f630, 0x1f633),
        e(0x1f635, 0x1f640),
        e(0x1f645, 0x1f64f),
    ]
}
