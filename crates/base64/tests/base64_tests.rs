use base64::{decode, encode};

#[test]
fn roundtrip_and_known_vectors() {
    // RFC 4648 test vectors.
    assert_eq!(encode(b""), b"");
    assert_eq!(encode(b"f"), b"Zg==");
    assert_eq!(encode(b"fo"), b"Zm8=");
    assert_eq!(encode(b"foo"), b"Zm9v");
    assert_eq!(encode(b"foob"), b"Zm9vYg==");
    assert_eq!(encode(b"fooba"), b"Zm9vYmE=");
    assert_eq!(encode(b"foobar"), b"Zm9vYmFy");

    for s in [&b""[..], b"f", b"fo", b"foo", b"hello, world"] {
        assert_eq!(decode(&encode(s)).as_deref(), Some(s));
    }
    // Whitespace (line wraps) is ignored; bad chars rejected.
    assert_eq!(decode(b"Zm9v\nYmFy").as_deref(), Some(&b"foobar"[..]));
    assert_eq!(decode(b"not base64!!"), None);
}

#[test]
fn rejects_malformed_padding_and_trailing() {
    // Data after padding (`=` then a significant char).
    assert_eq!(decode(b"QA=Q"), None);
    // `=` outside the c/d slots of a quartet (slots a/b).
    assert_eq!(decode(b"=AAA"), None);
    assert_eq!(decode(b"A=AA"), None);
    // A lone dangling sextet cannot encode a byte.
    assert_eq!(decode(b"Z"), None);
    // Unpadded tails are accepted (kitty's protocol omits `=`).
    assert_eq!(decode(b"Zg").as_deref(), Some(&b"f"[..]));
    assert_eq!(decode(b"Zm8").as_deref(), Some(&b"fo"[..]));
    assert_eq!(decode(b"Zm9vYg").as_deref(), Some(&b"foob"[..]));
    // Non-zero discarded low bits in a padded tail (non-canonical).
    assert_eq!(decode(b"QR=="), None);
    // ... and the same check applies to an unpadded tail.
    assert_eq!(decode(b"QR"), None);
    // Valid padded inputs still decode (and survive whitespace wrapping).
    assert_eq!(decode(b"Zg==").as_deref(), Some(&b"f"[..]));
    assert_eq!(decode(b"Zm8=").as_deref(), Some(&b"fo"[..]));
    assert_eq!(decode(b"Zm 8=\n").as_deref(), Some(&b"fo"[..]));
}
