// SPDX-License-Identifier: MIT

//! Bindings to libutf8proc, the C library foot uses for UAX #29 grapheme
//! cluster boundaries and for code-point widths (foot's `c32width`). It is linked
//! via `build.rs`, which also checks the dev library is present and emits an
//! actionable diagnostic if it is not.
//!
//! The declarations must match utf8proc.h exactly:
//!
//! ```c
//! utf8proc_bool utf8proc_grapheme_break_stateful(
//!     utf8proc_int32_t c1, utf8proc_int32_t c2, utf8proc_int32_t *state);
//! int utf8proc_charwidth(utf8proc_int32_t codepoint);
//! ```
//!
//! `utf8proc_int32_t` is `int32_t` (-> `i32`) and `utf8proc_bool` is C `_Bool`
//! (one byte, 0/1, FFI-compatible with Rust `bool`).

unsafe extern "C" {
    fn utf8proc_grapheme_break_stateful(codepoint1: i32, codepoint2: i32, state: *mut i32) -> bool;
    fn utf8proc_charwidth(codepoint: i32) -> i32;
}

/// Whether a grapheme cluster boundary (UAX #29) falls between `prev` and
/// `next`, with the rules' state carried across a run in `state` (zero starts a
/// fresh run). foot calls this in `term_process_and_print_non_ascii` with the
/// state it keeps in `vt.grapheme_state`.
pub fn grapheme_break(prev: u32, next: u32, state: &mut i32) -> bool {
    // SAFETY: utf8proc looks each code point up with an out-of-range check of
    // its own, so any value is accepted; `state` is a live i32 for the length of
    // the call, and the C function only reads the two code points and
    // reads/writes `*state`.
    unsafe {
        utf8proc_grapheme_break_stateful(prev as i32, next as i32, std::ptr::from_mut::<i32>(state))
    }
}

/// The display width (in cells) of the scalar `wc`, or 0 for zero-width /
/// invalid code points. Ports foot's `c32width` (`char32.h`), which calls
/// `utf8proc_charwidth` - the same table foot's grapheme path uses - so cell
/// advance matches foot for every code point. The `unicode-width` crate disagrees
/// with utf8proc on ~700 of them (e.g. it makes U+00AD SOFT HYPHEN width 0, which
/// would silently drop it). Shared by `term_print`'s callers, `csi_rep`, and the
/// glyph cache (which sizes a cell by the glyph's own width, like foot).
pub fn char_width(wc: u32) -> i32 {
    // SAFETY: utf8proc_charwidth is a pure single-code-point table lookup with no
    // preconditions; any value is accepted (it returns 0 outside its tables). The
    // raw `wc` is passed straight through, exactly as foot's c32width does (no
    // fffd substitution - foot performs none either).
    unsafe { utf8proc_charwidth(wc as i32) }
}
