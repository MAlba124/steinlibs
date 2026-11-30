#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::{Node, ROOT, parse};

fn encode(
    f: impl FnOnce(&mut Encoder) -> Result<(), EncodeError>,
) -> Result<std::vec::Vec<u8>, EncodeError> {
    let mut buf = [0u8; 256];
    let mut e = Encoder::new(&mut buf);
    f(&mut e)?;
    let n = e.finish()?;
    Ok(buf[..n].to_vec())
}

#[test]
fn leaves() {
    assert_eq!(encode(|e| e.int(0)).unwrap(), b"i0e");
    assert_eq!(encode(|e| e.int(-42)).unwrap(), b"i-42e");
    assert_eq!(
        encode(|e| e.int(i64::MIN)).unwrap(),
        b"i-9223372036854775808e"
    );
    assert_eq!(
        encode(|e| e.int(i64::MAX)).unwrap(),
        b"i9223372036854775807e"
    );
    assert_eq!(encode(|e| e.str("spam")).unwrap(), b"4:spam");
    assert_eq!(encode(|e| e.bytes(b"")).unwrap(), b"0:");
}

#[test]
fn dht_ping() {
    let out = encode(|e| {
        e.begin_dict()?;
        e.key(b"a")?;
        e.begin_dict()?;
        e.key(b"id")?;
        e.bytes(b"abcdefghij0123456789")?;
        e.end()?;
        e.key(b"q")?;
        e.str("ping")?;
        e.key(b"t")?;
        e.bytes(b"aa")?;
        e.key(b"y")?;
        e.str("q")?;
        e.end()
    })
    .unwrap();
    assert_eq!(
        out,
        b"d1:ad2:id20:abcdefghij0123456789e1:q4:ping1:t2:aa1:y1:qe"
    );
    let mut nodes = [Node::EMPTY; 16];
    let doc = parse(&out, &mut nodes).unwrap();
    assert_eq!(doc.get_str(ROOT, b"q"), Some("ping"));
}

#[test]
fn key_order_is_enforced() {
    let e = encode(|e| {
        e.begin_dict()?;
        e.key(b"b")?;
        e.int(1)?;
        e.key(b"a")?;
        e.int(2)?;
        e.end()
    });
    assert_eq!(e, Err(EncodeError::KeyOrder));
    let e = encode(|e| {
        e.begin_dict()?;
        e.key(b"a")?;
        e.int(1)?;
        e.key(b"a")?;
        e.int(2)?;
        e.end()
    });
    assert_eq!(e, Err(EncodeError::KeyOrder));
    // Prefix sorts first, as bytes compare.
    let ok = encode(|e| {
        e.begin_dict()?;
        e.key(b"a")?;
        e.int(1)?;
        e.key(b"ab")?;
        e.int(2)?;
        e.end()
    });
    assert!(ok.is_ok());
}

#[test]
fn shape_errors() {
    assert_eq!(
        encode(|e| {
            e.begin_dict()?;
            e.int(1)
        }),
        Err(EncodeError::ExpectedKey)
    );
    assert_eq!(
        encode(|e| {
            e.begin_dict()?;
            e.key(b"a")?;
            e.key(b"b")
        }),
        Err(EncodeError::ExpectedValue)
    );
    assert_eq!(
        encode(|e| {
            e.begin_dict()?;
            e.key(b"a")?;
            e.end()
        }),
        Err(EncodeError::ExpectedValue)
    );
    assert_eq!(encode(|e| e.key(b"a")), Err(EncodeError::ExpectedValue));
    assert_eq!(
        encode(|e| {
            e.begin_list()?;
            e.key(b"a")
        }),
        Err(EncodeError::ExpectedValue)
    );
    assert_eq!(encode(|e| e.end()), Err(EncodeError::Unbalanced));
    assert_eq!(encode(|e| e.begin_list()), Err(EncodeError::Unclosed));
    assert_eq!(
        encode(|e| {
            for _ in 0..=MAX_DEPTH {
                e.begin_list()?;
            }
            Ok(())
        }),
        Err(EncodeError::TooDeep)
    );
}

#[test]
fn full_buffer() {
    let mut buf = [0u8; 5];
    let mut e = Encoder::new(&mut buf);
    assert_eq!(e.str("abc"), Ok(()));
    assert_eq!(e.len(), 5);
    assert_eq!(e.int(1), Err(EncodeError::Full));
    let mut buf = [0u8; 3];
    let mut e = Encoder::new(&mut buf);
    assert_eq!(e.str("abc"), Err(EncodeError::Full));
}

#[test]
fn round_trip() {
    let src: &[u8] = b"d8:announce17:http://t.example/4:infod6:lengthi12345e4:name4:file12:piece lengthi16384ee5:nodesli1eli2ei3eeee";
    let mut nodes = [Node::EMPTY; 32];
    let doc = parse(src, &mut nodes).unwrap();
    let mut buf = [0u8; 256];
    let mut e = Encoder::new(&mut buf);
    re_encode(&doc, ROOT, &mut e).unwrap();
    let n = e.finish().unwrap();
    assert_eq!(&buf[..n], src);
}

fn re_encode(doc: &crate::Doc, i: u32, e: &mut Encoder) -> Result<(), EncodeError> {
    match doc.kind(i).unwrap() {
        crate::Kind::Int => e.int(doc.int(i).unwrap()),
        crate::Kind::Bytes => e.bytes(doc.bytes(i).unwrap()),
        crate::Kind::List => {
            e.begin_list()?;
            for c in doc.children(i) {
                re_encode(doc, c, e)?;
            }
            e.end()
        }
        crate::Kind::Dict => {
            e.begin_dict()?;
            for (k, v) in doc.entries(i) {
                e.key(doc.bytes(k).unwrap())?;
                re_encode(doc, v, e)?;
            }
            e.end()
        }
    }
}
