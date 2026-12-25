//! The identity and mount id every fd stat carries, on every backend. Darwin has no
//! mount id, so there every stat carries none.

use super::*;
use crate::file::{self, FileMeta};
use crate::{Mode, OFlags};
use std::os::unix::fs::MetadataExt as _;

/// The meta a direct statx of an owned `fd` with the mount id gives.
#[cfg(target_os = "linux")]
fn direct(io: &Io, fd: RawFd) -> FileMeta {
    use rustix::fs::{AtFlags, StatxFlags};
    const ASKED: StatxFlags = StatxFlags::BASIC_STATS.union(StatxFlags::MNT_ID);
    let f = io.fd(fd).expect("owned");
    file::from_statx(&rustix::fs::statx(f, "", AtFlags::EMPTY_PATH, ASKED).expect("statx"))
}

/// The meta a direct `fstat` of an owned `fd` gives, as Darwin and Android stat one.
#[cfg(any(target_vendor = "apple", target_os = "android"))]
fn direct(io: &Io, fd: RawFd) -> FileMeta {
    file::stat_now(io.fd(fd).expect("owned")).expect("fstat")
}

/// Every kernel since 5.8 gives a mount id, Darwin and Android's `fstat` never do.
fn mount_as_expected(m: &FileMeta) -> bool {
    m.mnt_id.is_some() == cfg!(target_os = "linux")
}

/// `O_PATH` on Linux and Android. Darwin has none, a plain read-only open stands in.
#[cfg(any(target_os = "linux", target_os = "android"))]
const DIR_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY);
#[cfg(target_vendor = "apple")]
const DIR_FLAGS: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY);

fn landed(io: &mut Io, id: OpId) -> FileMeta {
    let c = pump(io).expect("stat completion");
    assert_eq!((c.op, c.kind), (id, Kind::Stat));
    assert_eq!(c.result, Ok(file::META_LEN));
    let b = c.buf.expect("a stat delivers a buffer");
    let m = file::meta(io.filled(&b)).expect("meta");
    io.release(b);
    m
}

fn check_a_file_stat_carries_its_identity_and_mount(back: Backend) {
    let p = scratch_file("statmnt", back, b"mount me");
    let md = std::fs::metadata(&p).expect("metadata");
    driver!(io, back, ops = 8, bufs = 4, size = 512);
    io.open(&path_bytes(&p)).expect("open");
    let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;

    let id = io.stat_fd(fd).expect("stat");
    let m = landed(&mut io, id);
    assert!(m.is_regular(), "{back:?}");
    assert_eq!((m.ino, m.dev, m.size), (md.ino(), md.dev(), 8), "{back:?}");
    assert!(mount_as_expected(&m), "{back:?}");
    assert_eq!(m, direct(&io, fd), "{back:?}");

    assert!(io.close(fd));
    assert_eq!(io.bufs().available(), 4, "a buffer leaked");
    let _ = std::fs::remove_file(&p);
}

/// The walk's root stat, a dir opened `O_PATH`.
fn check_a_path_dir_stat_gives_its_type_and_mount(back: Backend) {
    let d = std::env::temp_dir();
    let md = std::fs::metadata(&d).expect("metadata");
    driver!(io, back, ops = 8, bufs = 4, size = 512);
    io.open_with(CWD, &path_bytes(&d), DIR_FLAGS, Mode::empty())
        .expect("open");
    let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;

    let id = io.stat_fd(fd).expect("stat");
    let m = landed(&mut io, id);
    assert!(m.is_dir(), "{back:?}");
    assert_eq!((m.ino, m.dev), (md.ino(), md.dev()), "{back:?}");
    assert!(mount_as_expected(&m), "{back:?}");
    assert_eq!(m.mnt_id, direct(&io, fd).mnt_id, "{back:?}");

    assert!(io.close(fd));
    assert_eq!(io.bufs().available(), 4, "a buffer leaked");
}

/// The sync stat after an open fills the same fields.
fn check_a_stat_after_its_open_carries_the_identity(back: Backend) {
    let p = scratch_file("statopened", back, b"opened");
    let md = std::fs::metadata(&p).expect("metadata");
    driver!(io, back, ops = 8, bufs = 4, size = 512);
    let open = io.open(&path_bytes(&p)).expect("open");
    let stat = io.stat_opened(open).expect("stat");
    let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;

    let m = landed(&mut io, stat);
    assert_eq!((m.ino, m.dev, m.size), (md.ino(), md.dev(), 6), "{back:?}");
    assert!(mount_as_expected(&m), "{back:?}");
    assert_eq!(m, direct(&io, fd), "{back:?}");

    assert!(io.close(fd));
    assert_eq!(io.bufs().available(), 4, "a buffer leaked");
    let _ = std::fs::remove_file(&p);
}

/// A buffer the meta would not fit is refused up front, not answered short.
fn check_a_stat_after_an_open_needs_room_for_the_meta(back: Backend) {
    driver!(io, back, ops = 8, bufs = 4, size = file::META_LEN - 1);
    let open = io.open(b"/").expect("open");
    let max = file::META_LEN as usize - 1;
    let refused = io.stat_opened(open);
    assert!(
        matches!(refused, Err(IoError::TooLong { len, max: m }) if len == max + 1 && m == max),
        "{back:?} {refused:?}"
    );
    let c = pump(&mut io).expect("open");
    assert_eq!(c.op, open, "{back:?}");
    assert!(io.close(c.result.expect("opens") as RawFd));
    assert_eq!(io.bufs().available(), 4, "a buffer leaked");
}

#[test]
fn a_file_stat_carries_its_identity_and_mount() {
    for b in backends() {
        check_a_file_stat_carries_its_identity_and_mount(b);
    }
}

#[test]
fn a_path_dir_stat_gives_its_type_and_mount() {
    for b in backends() {
        check_a_path_dir_stat_gives_its_type_and_mount(b);
    }
}

#[test]
fn a_stat_after_its_open_carries_the_identity() {
    for b in backends() {
        check_a_stat_after_its_open_carries_the_identity(b);
    }
}

#[test]
fn a_stat_after_an_open_needs_room_for_the_meta() {
    for b in backends() {
        check_a_stat_after_an_open_needs_room_for_the_meta(b);
    }
}

/// Any thread may post the bits of an open's id, known before the open ends. The value comes
/// first here, and is not the open's completion.
#[test]
fn a_posted_value_is_not_taken_for_a_failed_open() {
    for back in backends() {
        driver!(io, back, ops = 8, bufs = 8, size = 512);
        let mailbox = io.mailbox().expect("mailbox");
        let peer = io.peer(mailbox);
        let open = io.open(b"/no/such/file").expect("open");
        io.post(peer, open.to_bits()).expect("post");
        // One tick for all, as the next returns at once while completions wait.
        io.flush().expect("flush");
        std::thread::sleep(Duration::from_millis(5));
        io.tick(Some(Duration::from_millis(5))).expect("tick");
        let stat = io.stat_opened(open).expect("landed");
        let mut ends = Vec::new();
        while ends.len() < 2 {
            let done = pump(&mut io).expect("a completion");
            if done.op == stat || done.kind == Kind::Open {
                ends.push(done.result);
            }
        }
        assert_eq!(ends, [Err(Errno::NOENT); 2], "{back:?}");
    }
}
