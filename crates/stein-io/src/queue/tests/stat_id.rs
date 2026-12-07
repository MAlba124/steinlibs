//! [`Op::Statx`] of a descriptor on every backend, with the mount id it asks where the
//! target has one.

use super::*;
use rustix::fs::FileType;
use std::os::unix::fs::MetadataExt as _;

/// The device number std reports, from statx's halves.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn dev_of(sx: &Statx) -> u64 {
    rustix::fs::makedev(sx.stx_dev_major, sx.stx_dev_minor)
}

/// The device number std reports, Darwin's `i32` sign-extended as std does.
#[cfg(target_vendor = "apple")]
fn dev_of(sx: &Statx) -> u64 {
    rustix::fs::makedev(sx.stx_dev_major, sx.stx_dev_minor) as u64
}

fn stat_fd(q: &mut Queue, fd: RawFd, user: u64) -> Statx {
    let mut out = [0u8; STATX_LEN];
    let op = Op::Statx {
        dir: fd,
        path: Mem::EMPTY,
        out: mem(&mut out),
        follow: true,
    };
    assert_eq!(one(q, op, user).result(), Ok(0));
    statx_of(&out).expect("statx")
}

fn a_descriptor_stat_carries_its_identity_and_mount(want: Want) {
    let mut q = queue(want);
    let p = tmp("statmnt", want);
    std::fs::write(&p, b"mount").expect("write");
    let f = std::fs::File::open(&p).expect("open");
    let md = f.metadata().expect("metadata");

    let sx = stat_fd(&mut q, f.as_raw_fd(), 1);
    assert_eq!((sx.stx_ino, sx.stx_size), (md.ino(), 5), "{want:?}");
    assert_eq!(dev_of(&sx), md.dev(), "{want:?}");
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, StatxFlags};
        let asked = StatxFlags::BASIC_STATS | StatxFlags::MNT_ID;
        let direct = rustix::fs::statx(&f, "", AtFlags::EMPTY_PATH, asked).expect("statx");
        assert_ne!(sx.stx_mask & StatxFlags::MNT_ID.bits(), 0, "{want:?}");
        assert_eq!(sx.stx_mnt_id, direct.stx_mnt_id, "{want:?}");
    }
    // No mount id on Darwin or from Android's `fstat`, so none is claimed.
    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    assert_eq!(sx.stx_mask & STATX_MNT_ID, 0, "{want:?}");
    assert_eq!(sx.stx_mtime.tv_sec, md.mtime(), "{want:?}");

    let dir = std::fs::File::open(std::env::temp_dir()).expect("dir");
    let sx = stat_fd(&mut q, dir.as_raw_fd(), 2);
    let kind = FileType::from_raw_mode(sx.stx_mode as rustix::fs::RawMode);
    assert_eq!(kind, FileType::Directory, "{want:?}");
    assert_eq!(q.in_flight(), 0);
    let _ = std::fs::remove_file(&p);
}

both!(a_descriptor_stat_carries_its_identity_and_mount);
