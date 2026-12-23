#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use rustix::fs::{Mode, OFlags};
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("stein-io-dir-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

fn names_of(dir: &PathBuf) -> Vec<(Vec<u8>, FileType)> {
    let fd =
        rustix::fs::open(dir, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).expect("open dir");
    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut got = Vec::new();
    list(fd.as_fd(), &mut buf, |e| {
        got.push((e.name.to_vec(), e.kind));
    })
    .expect("list");
    got.sort_by(|a, b| a.0.cmp(&b.0));
    got
}

use std::os::fd::AsFd;

#[test]
fn entries_come_back_with_their_kinds_and_no_dots() {
    let d = scratch("kinds");
    std::fs::write(d.join("a"), b"").expect("write");
    std::fs::write(d.join("b"), b"").expect("write");
    std::fs::create_dir(d.join("sub")).expect("mkdir");
    let got = names_of(&d);
    assert_eq!(got.len(), 3, "dot entries leaked: {got:?}");
    assert_eq!(got[0].0, b"a");
    assert_eq!(got[1].0, b"b");
    assert_eq!(got[2].0, b"sub");
    assert_eq!(got[2].1, FileType::Directory);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_empty_directory_lists_nothing() {
    let d = scratch("empty");
    assert!(names_of(&d).is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

/// More entries than one getdents batch holds, so the refill path runs.
#[test]
fn a_large_directory_is_listed_completely() {
    let d = scratch("large");
    for i in 0..500 {
        std::fs::write(d.join(format!("file-{i:03}")), b"").expect("write");
    }
    let got = names_of(&d);
    assert_eq!(got.len(), 500);
    let _ = std::fs::remove_dir_all(&d);
}

fn bulk_record(
    returned: u32,
    offset: i32,
    name_len: u32,
    vtype: Option<u32>,
    tail: &[u8],
) -> Vec<u8> {
    let body_start = if vtype.is_some() {
        bulk::TYPE_AT + 4
    } else {
        bulk::TYPE_AT
    };
    let total = body_start + tail.len();
    let mut rec = vec![0u8; total];
    rec[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    rec[bulk::LEN..bulk::LEN + 4].copy_from_slice(&returned.to_ne_bytes());
    rec[bulk::NAME_AT..bulk::NAME_AT + 4].copy_from_slice(&offset.to_ne_bytes());
    rec[bulk::NAME_AT + 4..bulk::NAME_AT + 8].copy_from_slice(&name_len.to_ne_bytes());
    if let Some(kind) = vtype {
        rec[bulk::TYPE_AT..bulk::TYPE_AT + 4].copy_from_slice(&kind.to_ne_bytes());
    }
    rec[body_start..].copy_from_slice(tail);
    rec
}

#[test]
fn pure_bulk_records_valid_and_dots_filtered() {
    let name_off = (bulk::TYPE_AT + 4 - bulk::NAME_AT) as i32;
    let both = bulk::ATTR_CMN_NAME | bulk::ATTR_CMN_OBJTYPE;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&bulk_record(both, name_off, 2, Some(2), b".\0"));
    bytes.extend_from_slice(&bulk_record(both, name_off, 3, Some(2), b"..\0"));
    bytes.extend_from_slice(&bulk_record(both, name_off, 6, Some(1), b"alpha\0"));
    bytes.extend_from_slice(&bulk_record(
        bulk::ATTR_CMN_NAME,
        (bulk::TYPE_AT - bulk::NAME_AT) as i32,
        5,
        None,
        b"beta\0",
    ));
    let parsed: Vec<(Vec<u8>, FileType)> = bulk::records(&bytes, 4)
        .map(|entry| (entry.name.to_vec(), entry.kind))
        .collect();
    assert_eq!(
        parsed,
        vec![
            (b"alpha".to_vec(), FileType::RegularFile),
            (b"beta".to_vec(), FileType::Unknown),
        ]
    );
}

#[test]
fn pure_bulk_records_reject_malformed_offsets_and_lengths() {
    let both = bulk::ATTR_CMN_NAME | bulk::ATTR_CMN_OBJTYPE;
    let cases = [
        bulk_record(both, -100, 4, Some(1), b"abc\0"),
        bulk_record(both, -24, 4, Some(1), b"abc\0"),
        bulk_record(both, 0, 4, Some(1), b"abc\0"),
        bulk_record(both, i32::MIN, 4, Some(1), b"abc\0"),
        bulk_record(both, i32::MAX, u32::MAX, Some(1), b"abc\0"),
        bulk_record(both, 12, 0, Some(1), b"abc\0"),
        bulk_record(both, 12, 1, Some(1), b"\0"),
        bulk_record(both, 12, 4, Some(1), b"abcd"),
        bulk_record(both, 12, 99, Some(1), b"abc\0"),
        bulk_record(both, 16, 1, Some(1), b"abc\0"),
        bulk_record(both, 8, 4, None, b""),
        bulk_record(bulk::ATTR_CMN_OBJTYPE, 12, 4, Some(1), b"abc\0"),
    ];
    for malformed in cases {
        let parsed: Vec<_> = bulk::records(&malformed, 1).collect();
        assert!(parsed.is_empty(), "accepted malformed record: {parsed:?}");
    }
}

#[test]
fn pure_bulk_written_and_walk_bounds() {
    let mut backing = [0u8; 96];
    let unaligned = &mut backing[1..81];
    unaligned[0..4].copy_from_slice(&36u32.to_ne_bytes());
    unaligned[36..40].copy_from_slice(&40u32.to_ne_bytes());
    let used = bulk::written(unaligned.as_ptr(), unaligned.len(), 2);
    assert_eq!(used, 76);
    let walked: Vec<_> = bulk::walk(unaligned, 2).collect();
    assert_eq!(walked, vec![(0, 36), (36, 40)]);

    // Oversized or tiny record sizes stop cleanly without overflow.
    let mut bad = [0u8; 40];
    bad[0..4].copy_from_slice(&u32::MAX.to_ne_bytes());
    assert_eq!(bulk::written(bad.as_ptr(), bad.len(), 1), 0);
    assert!(bulk::walk(&bad, 1).next().is_none());

    bad[0..4].copy_from_slice(&2u32.to_ne_bytes());
    assert_eq!(bulk::written(bad.as_ptr(), bad.len(), 1), 0);
    assert!(bulk::walk(&bad, 1).next().is_none());

    // Size below TYPE_AT stops walk but counts in written.
    bad[0..4].copy_from_slice(&16u32.to_ne_bytes());
    assert_eq!(bulk::written(bad.as_ptr(), bad.len(), 1), 16);
    assert!(bulk::walk(&bad, 1).next().is_none());

    assert_eq!(bulk::written(bad.as_ptr(), 3, 1), 0);
}

#[test]
fn pure_type_and_vtype_round_trip() {
    let kinds = [
        FileType::Fifo,
        FileType::CharacterDevice,
        FileType::Directory,
        FileType::BlockDevice,
        FileType::RegularFile,
        FileType::Symlink,
        FileType::Socket,
        FileType::Unknown,
    ];
    for kind in kinds {
        assert_eq!(type_of(type_code(kind)), kind);
    }
    assert_eq!(type_of(99), FileType::Unknown);
    assert_eq!(bulk::kind_of(1), FileType::RegularFile);
    assert_eq!(bulk::kind_of(2), FileType::Directory);
    assert_eq!(bulk::kind_of(3), FileType::BlockDevice);
    assert_eq!(bulk::kind_of(4), FileType::CharacterDevice);
    assert_eq!(bulk::kind_of(5), FileType::Symlink);
    assert_eq!(bulk::kind_of(6), FileType::Socket);
    assert_eq!(bulk::kind_of(7), FileType::Fifo);
    assert_eq!(bulk::kind_of(0), FileType::Unknown);
    assert_eq!(bulk::kind_of(99), FileType::Unknown);
}
