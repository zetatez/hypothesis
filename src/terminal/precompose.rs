// SPDX-License-Identifier: MIT

//! foot's font-aware half of combining-mark pre-composition.
//!
//! foot pre-composes a base character and a combining mark via fcft's
//! `fcft_precompose`, which both looks the pair up in a table and consults the
//! primary font. The table lookup is `unicode_data::precompose`; this module
//! holds the font half, [`PrecomposeCoverage`], so the caller can pre-compose
//! font-awarely while the print path stays font-free.

use std::collections::HashSet;

/// Per-process record of which code points the *regular primary face* covers,
/// restricted to those that appear in the pre-composition table (the only code
/// points the pre-composition decision ever queries). Built once from the loaded
/// font (see [`build_coverage`]) and owned by the `Terminal`, so the deliberately
/// font-free print path can still make foot's font-aware pre-composition choice
/// without holding a font handle.
///
/// `None` means "assume the primary face covers every code point": the font-free
/// default used by the headless/test paths, under which the decision reduces to
/// ST/RS's original behavior (always pre-compose on a width match). Production
/// installs a real set right after the font loads.
#[derive(Default, Debug)]
pub struct PrecomposeCoverage {
    covered: Option<HashSet<char>>,
}

impl PrecomposeCoverage {
    /// Whether the regular primary face covers `ch`. With no font (`None`),
    /// everything counts as covered. Only ever queried for `base`/`comb`/`pre`,
    /// all of which are pre-composition table members, so the restricted set
    /// suffices.
    fn has(&self, ch: char) -> bool {
        self.covered.as_ref().is_none_or(|set| set.contains(&ch))
    }

    /// foot's font test for keeping a pre-composition (terminal.c
    /// `term_process_and_print_non_ascii`): use the pre-composed `pre` of
    /// `base` + `comb` only when it is in the primary face, OR one of `base`/
    /// `comb` is *not*. A font that has the base and the mark but lacks the
    /// pre-composed glyph thus keeps the decomposed cluster (the shaper draws
    /// the mark over the base via GPOS) instead of pulling `pre` from a
    /// fallback font; a font missing the base or mark pre-composes so a single
    /// code point can be resolved.
    pub(crate) fn use_precomposed(&self, base: char, comb: char, pre: char) -> bool {
        self.has(pre) || !self.has(base) || !self.has(comb)
    }
}

/// Build a [`PrecomposeCoverage`] from `probe`, the regular primary face's glyph
/// coverage (foot's `FcCharSetHasChar(primary, .)`). Probes each distinct code
/// point in the pre-composition table once - a one-time pass of ~1.5k cmap
/// lookups at font load - and records the covered ones.
pub fn build_coverage(probe: impl Fn(char) -> bool) -> PrecomposeCoverage {
    let entries = unicode_data::precompose::entries();
    let mut cps: Vec<char> = Vec::with_capacity(entries.len() * 3);
    for (base, comb, result) in entries {
        cps.push(base);
        cps.push(comb);
        cps.push(result);
    }
    cps.sort_unstable();
    cps.dedup();
    let covered = cps.into_iter().filter(|&ch| probe(ch)).collect();
    PrecomposeCoverage {
        covered: Some(covered),
    }
}

#[cfg(test)]
#[path = "precompose_tests.rs"]
mod tests;
