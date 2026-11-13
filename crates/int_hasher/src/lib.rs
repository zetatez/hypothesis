// SPDX-License-Identifier: MIT

//! A cheap hasher for maps whose keys are made of integers.
//!
//! `HashMap`'s default `RandomState` is `SipHash`-1-3, which resists keys
//! chosen to collide. [`IntHasher`] gives that up for speed: it is a fixed-seed
//! multiplicative hash, invertible, so colliding keys can be produced on purpose
//! and each one costs a slower probe. Use it where the keys are trusted, or
//! where producing a key costs far more than the probe it slows down.
//!
//! Every integer width is accepted, as is anything that hashes as integers:
//! `char`, `bool`, and tuples and enums (such as `Option`) made of these. A key
//! that std hashes as bytes is not: a `&str`, and a slice or array of any
//! integer type (std hashes those as their raw bytes), reach [`Hasher::write`]
//! and panic.

use std::hash::{BuildHasherDefault, Hasher};

/// [`BuildHasher`](std::hash::BuildHasher) for a map keyed by integers. See
/// [`IntHasher`].
pub type BuildIntHasher = BuildHasherDefault<IntHasher>;

/// Fibonacci hashing over a key made of integers.
///
/// Each part is folded in with one xor and one multiply by the odd constant nearest `2^64 / phi`, spreading
/// a dense range - a code point, a small enum - across the whole word. A key
/// that is already a hash goes through the same fold: one multiply is nothing
/// beside the probe that follows it.
///
/// A multiply leaves its entropy in the *high* bits - the low bits of a product
/// depend only on the low bits of its operands - and `HashMap` takes the bucket
/// index off the low end, so [`finish`](Hasher::finish) rotates the word to put
/// the mixed half there. Dense keys spread either way; what the rotation saves
/// is keys that *share* their low bits, where a stride of 256 would otherwise
/// send every one of them to the same bucket.
///
/// Signed widths reach the unsigned ones through `Hasher`'s default forwarders.
/// A `u128` is folded as its two halves.
///
/// [`write`](Hasher::write) panics: folding bytes one at a time would be slower
/// than the default hasher, and a key that silently took that path would give
/// up the reason to use this one. A key that needs bytes hashed belongs in a
/// map with a byte-oriented hasher.
#[derive(Default)]
pub struct IntHasher(u64);

impl IntHasher {
    /// The odd integer nearest `2^64 / phi`, Knuth's multiplicative-hashing
    /// constant.
    const PHI: u64 = 0x9e37_79b9_7f4a_7c15;

    fn fold(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(Self::PHI);
    }
}

impl Hasher for IntHasher {
    fn finish(&self) -> u64 {
        self.0.rotate_left(32)
    }

    fn write_u8(&mut self, n: u8) {
        self.fold(n.into());
    }

    fn write_u16(&mut self, n: u16) {
        self.fold(n.into());
    }

    fn write_u32(&mut self, n: u32) {
        self.fold(n.into());
    }

    fn write_u64(&mut self, n: u64) {
        self.fold(n);
    }

    fn write_u128(&mut self, n: u128) {
        self.fold(n as u64);
        self.fold((n >> 64) as u64);
    }

    fn write_usize(&mut self, n: usize) {
        self.fold(n as u64);
    }

    fn write(&mut self, _bytes: &[u8]) {
        unreachable!("IntHasher takes a key of integers, not bytes");
    }
}
