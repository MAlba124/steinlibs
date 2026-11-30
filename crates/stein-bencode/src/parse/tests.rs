#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::ROOT;
use std::vec::Vec;

/// Parse onto a table sized by [`count`], the way every caller does, so a
/// wrong count shows up here rather than in an app.
fn read(src: &[u8]) -> Result<(Vec<Node>, usize), BencodeError> {
    let n = count(src)?;
    let mut nodes = std::vec![Node::EMPTY; n];
    let doc = parse(src, &mut nodes)?;
    assert_eq!(doc.nodes().len(), n, "count and parse disagree");
    let used = doc.used();
    Ok((nodes, used))
}

fn fails(src: &[u8]) -> BencodeError {
    read(src).unwrap_err()
}

#[test]
fn leaves() {
    let (n, _) = read(b"i42e").unwrap();
    assert_eq!(n[0].kind, Kind::Int);
    assert_eq!(n[0].span, Span { at: 1, len: 2 });
    assert_eq!(n[0].end, 1);
    let (n, _) = read(b"i-7e").unwrap();
    assert_eq!(n[0].span.of(b"i-7e"), b"-7");
    let (n, _) = read(b"4:spam").unwrap();
    assert_eq!(n[0].kind, Kind::Bytes);
    assert_eq!(n[0].span, Span { at: 2, len: 4 });
    let (n, _) = read(b"0:").unwrap();
    assert_eq!(n[0].span, Span { at: 2, len: 0 });
}

#[test]
fn containers() {
    let src = b"d3:cowl3:mooi1eee";
    let (n, _) = read(src).unwrap();
    assert_eq!(n.len(), 5);
    assert_eq!(n[0].kind, Kind::Dict);
    assert_eq!(n[0].span, Span { at: 0, len: 17 });
    assert_eq!(n[0].end, 5);
    assert_eq!(n[1].span.of(src), b"cow");
    assert_eq!(n[2].kind, Kind::List);
    assert_eq!(n[2].span.of(src), b"l3:mooi1ee");
    assert_eq!(n[2].end, 5);
    assert_eq!(n[3].span.of(src), b"moo");
    assert_eq!(n[4].span.of(src), b"1");
    let (n, _) = read(b"le").unwrap();
    assert_eq!(n.len(), 1);
    assert_eq!(n[0].end, 1);
    let (n, _) = read(b"de").unwrap();
    assert_eq!(n[0].kind, Kind::Dict);
}

#[test]
fn integers() {
    let src = b"li0ei-1ei9223372036854775807ei-9223372036854775808ee";
    let mut nodes = [Node::EMPTY; 8];
    let doc = parse(src, &mut nodes).unwrap();
    let vals: Vec<i64> = doc.children(ROOT).map(|i| doc.int(i).unwrap()).collect();
    assert_eq!(vals, [0, -1, i64::MAX, i64::MIN]);
    assert_eq!(fails(b"i9223372036854775808e").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"i-9223372036854775809e").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"i-0e").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"i03e").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"ie").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"i-e").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"i1x").kind, ErrorKind::BadInt);
    assert_eq!(fails(b"i12").kind, ErrorKind::Truncated);
}

#[test]
fn strings() {
    assert_eq!(fails(b"01:a").kind, ErrorKind::BadLength);
    assert_eq!(fails(b"3:ab").kind, ErrorKind::Truncated);
    assert_eq!(fails(b"3").kind, ErrorKind::Truncated);
    assert_eq!(fails(b"3x").kind, ErrorKind::BadLength);
    assert_eq!(fails(b"99999999999999999999:").kind, ErrorKind::BadLength);
    assert_eq!(fails(b"4294967296:").kind, ErrorKind::BadLength);
}

#[test]
fn structure_errors() {
    assert_eq!(fails(b"").kind, ErrorKind::Truncated);
    assert_eq!(fails(b"x").kind, ErrorKind::BadByte);
    assert_eq!(fails(b"e").kind, ErrorKind::StrayEnd);
    assert_eq!(fails(b"l").kind, ErrorKind::Truncated);
    assert_eq!(fails(b"li1e").kind, ErrorKind::Truncated);
    assert_eq!(fails(b"d3:key").kind, ErrorKind::Truncated);
    assert_eq!(fails(b"d3:keye").kind, ErrorKind::OddDict);
    assert_eq!(fails(b"di1ei2ee").kind, ErrorKind::BadKey);
    assert_eq!(fails(b"d1:ai1eli2eei3ee").kind, ErrorKind::BadKey);
    let e = fails(b"i1ei2e");
    assert_eq!(e.kind, ErrorKind::Trailing);
    assert_eq!(e.at, 3);
}

#[test]
fn prefix_reports_where_it_stopped() {
    let src = b"d8:msg_typei1e5:piecei0ee\x00\x01\x02";
    let mut nodes = [Node::EMPTY; 8];
    let doc = parse_prefix(src, &mut nodes).unwrap();
    assert_eq!(doc.used(), 25);
    assert_eq!(&src[doc.used()..], b"\x00\x01\x02");
    assert_eq!(doc.get_int(ROOT, b"msg_type"), Some(1));
}

#[test]
fn depth_is_bounded() {
    let mut src = Vec::new();
    src.resize(MAX_DEPTH, b'l');
    src.resize(2 * MAX_DEPTH, b'e');
    assert!(read(&src).is_ok());
    let mut src = Vec::new();
    src.resize(MAX_DEPTH + 1, b'l');
    src.resize(2 * MAX_DEPTH + 2, b'e');
    let e = fails(&src);
    assert_eq!(e.kind, ErrorKind::TooDeep);
    assert_eq!(e.at as usize, MAX_DEPTH);
}

#[test]
fn table_too_small() {
    let mut nodes = [Node::EMPTY; 2];
    let e = parse(b"li1ei2ei3ee", &mut nodes).unwrap_err();
    assert_eq!(e.kind, ErrorKind::TooManyNodes);
    let mut nodes = [];
    assert_eq!(
        parse(b"i1e", &mut nodes).unwrap_err().kind,
        ErrorKind::TooManyNodes
    );
}

#[test]
fn never_panics_on_noise() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let alphabet = b"ilde0123456789:-abc";
    let mut buf = Vec::new();
    let mut nodes = std::vec![Node::EMPTY; 64];
    for _ in 0..20_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let len = (x % 24) as usize;
        buf.clear();
        let mut y = x;
        for _ in 0..len {
            y = y.wrapping_mul(6364136223846793005).wrapping_add(1);
            buf.push(alphabet[(y >> 33) as usize % alphabet.len()]);
        }
        let _ = parse(&buf, &mut nodes);
        let _ = count(&buf);
    }
}

/// A metainfo shaped document, navigated the way steintorrent will.
#[test]
fn torrent_shape() {
    let src: &[u8] = b"d8:announce17:http://t.example/4:infod6:lengthi12345e4:name4:file12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
    let (mut nodes, _) = read(src).unwrap();
    let doc = parse(src, &mut nodes).unwrap();
    assert_eq!(doc.get_str(ROOT, b"announce"), Some("http://t.example/"));
    let info = doc.get_kind(ROOT, b"info", Kind::Dict).unwrap();
    assert_eq!(doc.get_int(info, b"length"), Some(12345));
    assert_eq!(doc.get_str(info, b"name"), Some("file"));
    assert_eq!(doc.get_int(info, b"piece length"), Some(16384));
    assert_eq!(doc.get_bytes(info, b"pieces").unwrap().len(), 20);
    assert!(doc.get(info, b"missing").is_none());
    assert!(doc.get_kind(info, b"name", Kind::Int).is_none());
    let raw = doc.raw(info);
    assert!(raw.starts_with(b"d6:length"));
    assert!(raw.ends_with(b"aaaaaaaaaaaaaaaaaaaae"));
    assert_eq!(raw.len(), 82);
    assert_eq!(doc.entries(info).count(), 4);
    assert_eq!(doc.children(info).count(), 8);
    let keys: Vec<&[u8]> = doc
        .entries(ROOT)
        .map(|(k, _)| doc.bytes(k).unwrap())
        .collect();
    assert_eq!(keys, [&b"announce"[..], b"info"]);
}

#[test]
fn raw_of_leaves() {
    let src = b"li-12e0:10:0123456789e";
    let mut nodes = [Node::EMPTY; 4];
    let doc = parse(src, &mut nodes).unwrap();
    let raws: Vec<&[u8]> = doc.children(ROOT).map(|i| doc.raw(i)).collect();
    assert_eq!(raws, [&b"i-12e"[..], b"0:", b"10:0123456789"]);
    assert_eq!(doc.raw(ROOT), src);
    assert_eq!(doc.raw(99), b"");
}

#[test]
fn lookups_on_wrong_kinds() {
    let src = b"li1e2:abe";
    let mut nodes = [Node::EMPTY; 3];
    let doc = parse(src, &mut nodes).unwrap();
    assert_eq!(doc.int(1), Some(1));
    assert_eq!(doc.bytes(1), None);
    assert_eq!(doc.int(2), None);
    assert_eq!(doc.str(2), Some("ab"));
    assert_eq!(doc.entries(ROOT).count(), 0);
    assert_eq!(doc.children(1).count(), 0);
    assert_eq!(doc.get(ROOT, b"x"), None);
    assert_eq!(doc.node(3), None);
    assert_eq!(doc.children(3).count(), 0);
}

#[test]
fn repeated_key_last_wins() {
    let src = b"d1:ai1e1:ai2ee";
    let mut nodes = [Node::EMPTY; 5];
    let doc = parse(src, &mut nodes).unwrap();
    assert_eq!(doc.get_int(ROOT, b"a"), Some(2));
}

#[test]
fn error_display() {
    let e = fails(b"i03e");
    assert_eq!(std::format!("{e}"), "malformed integer at byte 1");
}
