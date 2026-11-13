// SPDX-License-Identifier: MIT

use int_hasher::BuildIntHasher;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};

/// How many of a 256-bucket table `keys` reach, indexed the way `HashMap`
/// indexes: off the low bits of the hash.
fn buckets_used<K: Hash>(keys: impl Iterator<Item = K>) -> usize {
    let build = BuildIntHasher::default();
    let mut buckets = [false; 256];
    for key in keys {
        buckets[(build.hash_one(key) & 0xff) as usize] = true;
    }
    buckets.iter().filter(|&&used| used).count()
}

/// The two tests below want "not degenerate", not "better than a good hash".
/// A random-quality hash reaches `256 * (1 - (255/256)^n)` of the buckets - 162
/// for 256 keys, 251 for 1024 - so the thresholds sit well under that: what has
/// to fail is the collapse to a single bucket, and a hasher that merely spreads
/// differently from this one is not what they are looking for.
#[test]
fn spreads_dense_keys() {
    // A run of code points, each paired with a small tag.
    // 1024 keys; this hasher reaches all 256 buckets, a random one about 251.
    let used = buckets_used((0x4e00u32..0x4f00).flat_map(|cp| {
        let ch = char::from_u32(cp).unwrap();
        (0..4u8).map(move |tag| (ch, tag))
    }));
    assert!(used > 190, "only {used} of 256 buckets used");
}

#[test]
fn spreads_keys_that_share_their_low_bits() {
    // The case the rotation in `finish` exists for, and the one dense keys do
    // not exercise: a multiply cannot move entropy downward, so keys agreeing in
    // their low 8 bits - a stride of 256 - all produce the same low byte and
    // would land in one bucket without it.
    // 256 keys; this hasher reaches 230 buckets, a random one about 162.
    let used = buckets_used((0..256u32).map(|i| (0x0020_0000 + i * 256, 0u8)));
    assert!(used > 120, "only {used} of 256 buckets used");
}

#[test]
fn separates_the_key_parts() {
    // Neither part of a tuple may be swallowed by the other, nor the two be
    // interchangeable: `('a', 1)` and `('b', 0)` are different keys.
    let build = BuildIntHasher::default();
    assert_ne!(build.hash_one(('a', 0u8)), build.hash_one(('a', 1u8)));
    assert_ne!(build.hash_one(('a', 1u8)), build.hash_one(('b', 0u8)));
    assert_ne!(build.hash_one(('a', 0u8)), build.hash_one(('b', 0u8)));
}

#[test]
fn accepts_every_integer_width() {
    // Each width must fold rather than fall through to `write` and panic, and
    // a nonzero value must not hash like zero.
    let build = BuildIntHasher::default();
    let zero = build.hash_one(0u64);
    assert_ne!(build.hash_one(1u8), zero);
    assert_ne!(build.hash_one(1u16), zero);
    assert_ne!(build.hash_one(1u32), zero);
    assert_ne!(build.hash_one(1u64), zero);
    assert_ne!(build.hash_one(1usize), zero);
    assert_ne!(build.hash_one(1i8), zero);
    assert_ne!(build.hash_one(1i16), zero);
    assert_ne!(build.hash_one(1i32), zero);
    assert_ne!(build.hash_one(1i64), zero);
    assert_ne!(build.hash_one(1isize), zero);
    assert_ne!(build.hash_one(true), build.hash_one(false));
    assert_ne!(build.hash_one('a'), build.hash_one('b'));
    // An enum's discriminant goes through `write_isize`.
    assert_ne!(build.hash_one(Some(0u32)), build.hash_one(None::<u32>));
}

#[test]
fn u128_folds_both_halves() {
    let build = BuildIntHasher::default();
    assert_ne!(build.hash_one(1u128), build.hash_one(1u128 << 64));
    assert_ne!(build.hash_one(1u128 << 64), build.hash_one(0u128));
    assert_ne!(build.hash_one(1i128), build.hash_one(1i128 << 64));
}

#[test]
#[should_panic(expected = "not bytes")]
fn rejects_str_keys() {
    BuildIntHasher::default().hash_one("text");
}

#[test]
#[should_panic(expected = "not bytes")]
fn rejects_integer_slice_keys() {
    // std hashes a slice of integers as its raw bytes, not element by element.
    BuildIntHasher::default().hash_one(&[1u32, 2][..]);
}

#[test]
fn maps_round_trip() {
    // A lookup must find what was put, which is all a map asks of a hasher.
    // Three key shapes: a code point with a tag, an integer with a tag, and a
    // key that is already a hash.
    let mut chars: HashMap<(char, u8), u32, BuildIntHasher> = HashMap::default();
    let mut ints: HashMap<(u32, u8), u32, BuildIntHasher> = HashMap::default();
    let mut hashes: HashMap<u64, u32, BuildIntHasher> = HashMap::default();
    let ch = |i: u32| char::from_u32(0x3000 + i).unwrap();
    // Multiply by the FNV-1a prime for the shape of a pre-hashed key.
    let fnv = |i: u32| u64::from(i).wrapping_mul(0x0000_0100_0000_01b3);
    for i in 0..1000u32 {
        chars.insert((ch(i), (i % 4) as u8), i);
        ints.insert((0x0020_0000 + i, (i % 4) as u8), i);
        hashes.insert(fnv(i), i);
    }
    for i in 0..1000u32 {
        assert_eq!(chars.get(&(ch(i), (i % 4) as u8)), Some(&i));
        assert_eq!(ints.get(&(0x0020_0000 + i, (i % 4) as u8)), Some(&i));
        assert_eq!(hashes.get(&fnv(i)), Some(&i));
    }
    assert_eq!((chars.len(), ints.len(), hashes.len()), (1000, 1000, 1000));
}
