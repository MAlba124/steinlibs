#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::vec::Vec;
use stein_bencode::Encoder;

/// A single file torrent built with the encoder, so the fixture is exact.
fn single(total: u64, piece_len: u32) -> Vec<u8> {
    let count = total.div_ceil(u64::from(piece_len)) as usize;
    let pieces = std::vec![0xabu8; count * 20];
    let mut buf = std::vec![0u8; 512 + pieces.len()];
    let mut e = Encoder::new(&mut buf);
    e.begin_dict().unwrap();
    e.key(b"announce").unwrap();
    e.str("http://t.example/announce").unwrap();
    e.key(b"info").unwrap();
    e.begin_dict().unwrap();
    e.key(b"length").unwrap();
    e.int(total as i64).unwrap();
    e.key(b"name").unwrap();
    e.str("file.bin").unwrap();
    e.key(b"piece length").unwrap();
    e.int(i64::from(piece_len)).unwrap();
    e.key(b"pieces").unwrap();
    e.bytes(&pieces).unwrap();
    e.end().unwrap();
    e.end().unwrap();
    let n = e.finish().unwrap();
    buf.truncate(n);
    buf
}

fn multi() -> Vec<u8> {
    let mut buf = std::vec![0u8; 1024];
    let mut e = Encoder::new(&mut buf);
    e.begin_dict().unwrap();
    e.key(b"announce").unwrap();
    e.str("http://a/").unwrap();
    e.key(b"announce-list").unwrap();
    e.begin_list().unwrap();
    e.begin_list().unwrap();
    e.str("http://a/").unwrap();
    e.str("http://b/").unwrap();
    e.end().unwrap();
    e.begin_list().unwrap();
    e.end().unwrap();
    e.begin_list().unwrap();
    e.str("udp://c/").unwrap();
    e.end().unwrap();
    e.end().unwrap();
    e.key(b"info").unwrap();
    e.begin_dict().unwrap();
    e.key(b"files").unwrap();
    e.begin_list().unwrap();
    for (len, path) in [
        (100i64, &["a", "one.txt"][..]),
        (0, &["empty"]),
        (156, &["b", "c", "two.txt"]),
    ] {
        e.begin_dict().unwrap();
        e.key(b"length").unwrap();
        e.int(len).unwrap();
        e.key(b"path").unwrap();
        e.begin_list().unwrap();
        for p in path {
            e.str(p).unwrap();
        }
        e.end().unwrap();
        e.end().unwrap();
    }
    e.end().unwrap();
    e.key(b"name").unwrap();
    e.str("dir").unwrap();
    e.key(b"piece length").unwrap();
    e.int(128).unwrap();
    e.key(b"pieces").unwrap();
    e.bytes(&[0u8; 40]).unwrap();
    e.key(b"private").unwrap();
    e.int(1).unwrap();
    e.end().unwrap();
    e.end().unwrap();
    let n = e.finish().unwrap();
    buf.truncate(n);
    buf
}

fn nodes_for(src: &[u8]) -> Vec<Node> {
    std::vec![Node::EMPTY; count_nodes(src).unwrap_or(1)]
}

fn err(src: &[u8]) -> MetainfoError {
    let mut nodes = nodes_for(src);
    parse(src, &mut nodes).err().unwrap()
}

#[test]
fn single_file() {
    let src = single(100_000, 16384);
    let mut nodes = nodes_for(&src);
    let m = parse(&src, &mut nodes).unwrap();
    assert_eq!(m.name, b"file.bin");
    assert_eq!(m.piece_len, 16384);
    assert_eq!(m.total_len, 100_000);
    assert_eq!(m.piece_count(), 7);
    assert_eq!(m.piece_size(0), 16384);
    assert_eq!(m.piece_size(6), 100_000 - 6 * 16384);
    assert_eq!(m.piece_size(7), 0);
    assert_eq!(m.piece_hash(6), Some(&[0xab; 20]));
    assert_eq!(m.piece_hash(7), None);
    assert!(!m.is_multi_file());
    assert!(!m.private);
    assert_eq!(m.announce, Some(&b"http://t.example/announce"[..]));
    let files: Vec<File> = m.files().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].length, 100_000);
    assert_eq!(files[0].offset, 0);
    let path: Vec<&[u8]> = m.path(files[0]).collect();
    assert_eq!(path, [&b"file.bin"[..]]);
    let trackers: Vec<&[u8]> = m.trackers().collect();
    assert_eq!(trackers, [&b"http://t.example/announce"[..]]);
    // The hash is over the raw info bytes, which start and end as a dict.
    assert!(m.info_raw.starts_with(b"d6:length"));
    assert!(m.info_raw.ends_with(b"e"));
    assert_eq!(m.info_hash, stein_hash::sha1(m.info_raw));
}

#[test]
fn multi_file() {
    let src = multi();
    let mut nodes = nodes_for(&src);
    let m = parse(&src, &mut nodes).unwrap();
    assert!(m.is_multi_file());
    assert!(m.private);
    assert_eq!(m.total_len, 256);
    assert_eq!(m.piece_count(), 2);
    let files: Vec<File> = m.files().collect();
    assert_eq!(files.len(), 3);
    assert_eq!((files[0].length, files[0].offset), (100, 0));
    assert_eq!((files[1].length, files[1].offset), (0, 100));
    assert_eq!((files[2].length, files[2].offset), (156, 100));
    let path: Vec<&[u8]> = m.path(files[2]).collect();
    assert_eq!(path, [&b"b"[..], b"c", b"two.txt"]);
    let path: Vec<&[u8]> = m.path(files[1]).collect();
    assert_eq!(path, [&b"empty"[..]]);
    let trackers: Vec<&[u8]> = m.trackers().collect();
    assert_eq!(trackers, [&b"http://a/"[..], b"http://b/", b"udp://c/"]);
}

fn edit(src: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = src.windows(from.len()).position(|w| w == from).unwrap();
    let mut out = src[..at].to_vec();
    out.extend_from_slice(to);
    out.extend_from_slice(&src[at + from.len()..]);
    out
}

#[test]
fn refusals() {
    let ok = single(1000, 256);
    assert_eq!(err(b"i1e"), MetainfoError::NotADict);
    assert_eq!(err(b"de"), MetainfoError::NoInfo);
    assert_eq!(err(b"d4:infodee"), MetainfoError::NoName);
    assert_eq!(err(&edit(&ok, b"4:name", b"4:nom_")), MetainfoError::NoName);
    assert_eq!(
        err(&edit(&ok, b"12:piece lengthi256e", b"12:piece lengthi0e")),
        MetainfoError::BadPieceLength
    );
    assert_eq!(
        err(&edit(&ok, b"6:pieces80:", b"6:piecez80:")),
        MetainfoError::NoPieces
    );
    assert_eq!(
        err(&edit(&ok, b"6:lengthi1000e", b"6:lengthi-1e")),
        MetainfoError::BadLength
    );
    assert_eq!(
        err(&edit(&ok, b"6:lengthi1000e", b"6:lengthi1025e")),
        MetainfoError::PieceCountMismatch
    );
    assert_eq!(
        err(&edit(&ok, b"6:lengthi1000e", b"6:lengtxi1000e")),
        MetainfoError::BadFiles
    );
    assert!(matches!(err(b"d4:info"), MetainfoError::Bencode(_)));
    let empty = single(0, 256);
    assert_eq!(err(&empty), MetainfoError::Empty);
    let m = multi();
    assert_eq!(
        err(&edit(&m, b"4:pathl1:a", b"4:patxl1:a")),
        MetainfoError::BadFiles
    );
}

#[test]
fn piece_size_math() {
    assert_eq!(piece_size(10, 4, 0), 4);
    assert_eq!(piece_size(10, 4, 2), 2);
    assert_eq!(piece_size(8, 4, 1), 4);
    assert_eq!(piece_size(8, 4, 2), 0);
}
