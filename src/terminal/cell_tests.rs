// SPDX-License-Identifier: MIT

use super::*;

impl Attributes {
    /// Compare the *visible* SGR attributes, ignoring the renderer bookkeeping
    /// bits (`clean`, `confined`). `Attributes` deliberately has no `PartialEq`
    /// so equality can't accidentally fold in those bits; tests that mean "same
    /// appearance" use this. foot keeps `clean`/`confined` in the struct too but
    /// never compares attributes by value. (Test-only: nothing in the render
    /// path compares attributes.)
    pub fn sgr_eq(&self, other: &Self) -> bool {
        // `w0` is all visible state (fg + SGR flags); `w1` carries bookkeeping
        // bits (clean/confined) and the printer-derived `url` link bit, none of
        // which are SGR, so mask them out before comparing.
        let mask1 = !(CLEAN | CONFINED | URL);
        self.w0 == other.w0 && (self.w1 & mask1) == (other.w1 & mask1)
    }
}
