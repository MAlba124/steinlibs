#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::vec::Vec;

#[test]
fn hex_link() {
    let m = parse(b"magnet:?xt=urn:btih:0123456789abcdefABCDEF0123456789abcdef01&dn=A%20name&tr=udp%3A%2F%2Ft.example%3A6969&tr=http://x/a").unwrap();
    assert_eq!(m.info_hash[0], 0x01);
    assert_eq!(m.info_hash[19], 0x01);
    assert_eq!(m.info_hash[10], 0xef);
    assert_eq!(m.name(), Some(&b"A%20name"[..]));
    let tr: Vec<&[u8]> = m.trackers().collect();
    assert_eq!(tr, [&b"udp%3A%2F%2Ft.example%3A6969"[..], b"http://x/a"]);
    let mut out = [0u8; 64];
    let n = stein_url::percent_decode(tr[0], &mut out).unwrap();
    assert_eq!(&out[..n], b"udp://t.example:6969");
}

#[test]
fn base32_link() {
    // The base32 of twenty 0xff bytes.
    let m = parse(b"magnet:?xt=urn:btih:77777777777777777777777777777777").unwrap();
    assert_eq!(m.info_hash, [0xff; 20]);
    let m = parse(b"magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&x=1").unwrap();
    assert_eq!(m.info_hash, [0; 20]);
    assert!(m.name().is_none());
}

#[test]
fn refusals() {
    assert_eq!(parse(b"http://x").unwrap_err(), MagnetError::NotMagnet);
    assert_eq!(parse(b"magnet:?dn=x").unwrap_err(), MagnetError::NoHash);
    assert_eq!(
        parse(b"magnet:?xt=urn:sha1:abc").unwrap_err(),
        MagnetError::NoHash
    );
    assert_eq!(
        parse(b"magnet:?xt=urn:btih:zz").unwrap_err(),
        MagnetError::BadHash
    );
    assert_eq!(
        parse(b"magnet:?xt=urn:btih:0123456789abcdefABCDEF0123456789abcdefXX").unwrap_err(),
        MagnetError::BadHash
    );
    assert_eq!(
        parse(b"magnet:?xt=urn:btih:1111111111111111111111111111111\x00").unwrap_err(),
        MagnetError::BadHash
    );
}
