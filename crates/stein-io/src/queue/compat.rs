//! Linux types the queue's API names, for Apple targets. Same names, values and layouts,
//! so code over the queue builds unchanged. See the `kqueue` module for what honors them.

use core::ops::{BitOr, BitOrAssign};

/// `RESOLVE_*` flags for [`super::Op::Open2`], numbered as on Linux.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ResolveFlags(u64);

impl ResolveFlags {
    pub const NO_XDEV: ResolveFlags = ResolveFlags(0x01);
    pub const NO_MAGICLINKS: ResolveFlags = ResolveFlags(0x02);
    pub const NO_SYMLINKS: ResolveFlags = ResolveFlags(0x04);
    pub const BENEATH: ResolveFlags = ResolveFlags(0x08);
    pub const IN_ROOT: ResolveFlags = ResolveFlags(0x10);
    pub const CACHED: ResolveFlags = ResolveFlags(0x20);

    pub const fn empty() -> ResolveFlags {
        ResolveFlags(0)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn from_bits_retain(bits: u64) -> ResolveFlags {
        ResolveFlags(bits)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: ResolveFlags) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersects(self, other: ResolveFlags) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for ResolveFlags {
    type Output = ResolveFlags;

    fn bitor(self, other: ResolveFlags) -> ResolveFlags {
        ResolveFlags(self.0 | other.0)
    }
}

impl BitOrAssign for ResolveFlags {
    fn bitor_assign(&mut self, other: ResolveFlags) {
        self.0 |= other.0;
    }
}

/// `struct statx_timestamp`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatxTimestamp {
    pub tv_sec: i64,
    pub tv_nsec: u32,
    pub __reserved: i32,
}

/// Linux's `struct statx`, which the `kqueue` backend fills from `fstatat(2)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statx {
    pub stx_mask: u32,
    pub stx_blksize: u32,
    pub stx_attributes: u64,
    pub stx_nlink: u32,
    pub stx_uid: u32,
    pub stx_gid: u32,
    pub stx_mode: u16,
    pub __spare0: [u16; 1],
    pub stx_ino: u64,
    pub stx_size: u64,
    pub stx_blocks: u64,
    pub stx_attributes_mask: u64,
    pub stx_atime: StatxTimestamp,
    pub stx_btime: StatxTimestamp,
    pub stx_ctime: StatxTimestamp,
    pub stx_mtime: StatxTimestamp,
    pub stx_rdev_major: u32,
    pub stx_rdev_minor: u32,
    pub stx_dev_major: u32,
    pub stx_dev_minor: u32,
    pub stx_mnt_id: u64,
    pub __spare3: [u64; 13],
}

const _: () = assert!(size_of::<Statx>() == 256);
const _: () = assert!(core::mem::offset_of!(Statx, stx_mtime) == 112);
const _: () = assert!(core::mem::offset_of!(Statx, stx_mnt_id) == 144);

/// `STATX_BTIME`, Apple keeps a birth time.
const STATX_BTIME: u32 = 0x800;

/// Seconds and nanoseconds as a statx timestamp. Nanoseconds out of range read as zero.
fn stamp(sec: i64, nsec: i64) -> StatxTimestamp {
    StatxTimestamp {
        tv_sec: sec,
        tv_nsec: u32::try_from(nsec).unwrap_or(0),
        __reserved: 0,
    }
}

/// `dev_t` split as Darwin's `major` and `minor` do.
fn split(dev: i32) -> (u32, u32) {
    let dev = dev as u32;
    ((dev >> 24) & 0xff, dev & 0x00ff_ffff)
}

/// A `struct stat` in statx shape. No mount id, Darwin has none.
pub(super) fn from_stat(st: &libc::stat) -> Statx {
    let (dev_major, dev_minor) = split(st.st_dev);
    let (rdev_major, rdev_minor) = split(st.st_rdev);
    Statx {
        stx_mask: super::STATX_BASIC_STATS | STATX_BTIME,
        stx_blksize: st.st_blksize as u32,
        stx_nlink: u32::from(st.st_nlink),
        stx_uid: st.st_uid,
        stx_gid: st.st_gid,
        stx_mode: st.st_mode,
        stx_ino: st.st_ino,
        stx_size: st.st_size as u64,
        stx_blocks: st.st_blocks as u64,
        stx_atime: stamp(st.st_atime, st.st_atime_nsec),
        stx_btime: stamp(st.st_birthtime, st.st_birthtime_nsec),
        stx_ctime: stamp(st.st_ctime, st.st_ctime_nsec),
        stx_mtime: stamp(st.st_mtime, st.st_mtime_nsec),
        stx_rdev_major: rdev_major,
        stx_rdev_minor: rdev_minor,
        stx_dev_major: dev_major,
        stx_dev_minor: dev_minor,
        ..Statx::default()
    }
}
