//! RFC 4648 Base64, standard alphabet (section 4), with `=` padding.
//!
//! [`encode_into`] appends to a caller's buffer, so a stream can be encoded a
//! chunk at a time, [`encode`] returns a buffer of its own, and [`decode`]
//! reverses either.
//!
//! The URL and filename safe alphabet (section 5) is a different encoding and is
//! not provided.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `data` to standard Base64 with `=` padding, appending to `out`.
///
/// A stream is encoded by passing whole 3-byte groups only (the caller carries the
/// remainder across chunks), since a short tail pads and padding may appear only
/// at the very end.
pub fn encode_into(data: &[u8], out: &mut Vec<u8>) {
    out.reserve(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18 & 0x3f) as usize]);
        out.push(ALPHABET[(n >> 12 & 0x3f) as usize]);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6 & 0x3f) as usize]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 0x3f) as usize]
        } else {
            b'='
        });
    }
}

/// Encode `data` to standard Base64 with `=` padding, in a buffer of its own.
#[must_use]
pub fn encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(data, &mut out);
    out
}

/// Decode a standard Base64 string, or `None` if it is malformed.
///
/// - ASCII whitespace is skipped anywhere, so a payload hard-wrapped across lines
///   decodes. Every other rule counts only the *significant* (non-whitespace)
///   characters.
/// - The significant characters are normally quartet-aligned, but a final
///   two- or three-character *unpadded* tail is accepted: the kitty graphics
///   protocol (and its clients, such as `kitten icat`) omit `=` padding. A
///   one-character tail cannot encode a byte and is rejected.
/// - `=` may appear only in the c/d slots of the final quartet, and no
///   significant character may follow it.
/// - A tail whose discarded low bits are nonzero (`AB==`, `AB`) is rejected
///   rather than masked away. RFC 4648 section 3.5 allows a decoder to reject
///   such non-canonical padding, and a conforming encoder never emits it.
#[must_use]
pub fn decode(data: &[u8]) -> Option<Vec<u8>> {
    // 3 output bytes per 4 input chars; `* 3 / 4` (vs `/ 4 * 3`) also covers the
    // unpadded case without rounding down and forcing a realloc.
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut pos = 0u32; // slot within the current quartet (0..=3), non-ws chars
    let mut padded = false;
    for &b in data {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            // `=` is valid only in the c/d slots (positions 2, 3) of the final
            // quartet. The sub-byte bits it discards must be zero.
            if pos < 2 || acc & ((1 << bits) - 1) != 0 {
                return None;
            }
            padded = true;
            pos += 1;
            continue;
        }
        // A significant char after padding has begun is malformed.
        if padded {
            return None;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        pos += 1;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
        if pos == 4 {
            pos = 0;
            acc = 0;
            bits = 0;
        }
    }
    // End on a quartet boundary (pos == 0, after the last complete quartet) or a
    // final unpadded tail of two or three characters (pos == 2 or 3); a padded
    // tail filled its quartet (pos == 4). One character cannot carry a whole
    // byte.
    if pos == 1 || pos > 4 {
        return None;
    }
    // The sub-byte bits the tail discards must be zero, as for a padded tail.
    if acc & ((1 << bits) - 1) != 0 {
        return None;
    }
    Some(out)
}
