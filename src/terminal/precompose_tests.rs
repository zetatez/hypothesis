// SPDX-License-Identifier: MIT

use super::*;

// foot's font-aware decision (terminal.c): keep the pre-composed form only when
// it is in the primary face, OR the base or mark is not. The truth table below
// mirrors that exactly (base='e', mark=U+0301, pre=U+00E9).

#[test]
fn coverage_default_assumes_everything_present() {
    // No font installed: every code point counts as covered, so the decision is
    // width-only (always pre-compose) - ST/RS's original behavior.
    let cov = PrecomposeCoverage::default();
    assert!(cov.use_precomposed('e', '\u{0301}', '\u{00e9}'));
}

#[test]
fn coverage_keeps_cluster_when_precomposed_glyph_absent() {
    // Base and mark present, pre-composed glyph absent -> the one decline case.
    let cov = build_coverage(|c| c == 'e' || c == '\u{0301}');
    assert!(!cov.use_precomposed('e', '\u{0301}', '\u{00e9}'));
}

#[test]
fn coverage_precomposes_when_base_or_mark_absent() {
    // Mark only (base missing) and base only (mark missing): pre-compose either
    // way, so a single code point can be resolved (possibly via a fallback).
    let mark_only = build_coverage(|c| c == '\u{0301}');
    assert!(mark_only.use_precomposed('e', '\u{0301}', '\u{00e9}'));
    let base_only = build_coverage(|c| c == 'e');
    assert!(base_only.use_precomposed('e', '\u{0301}', '\u{00e9}'));
}

#[test]
fn coverage_precomposes_when_glyph_present() {
    let cov = build_coverage(|c| matches!(c, 'e' | '\u{0301}' | '\u{00e9}'));
    assert!(cov.use_precomposed('e', '\u{0301}', '\u{00e9}'));
}
