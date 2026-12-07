//! Linux types the queue's API names, for Apple targets. Same names, values and layouts,
//! so code over the queue builds unchanged. See the `kqueue` module for what honors them.

use core::ops::{BitOr, BitOrAssign};

/// `RESOLVE_*` flags for [`super::Op::Open2`], numbered as on Linux.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ResolveFlags(u64);

impl ResolveFlags {
    /// `RESOLVE_NO_XDEV`, the walk stays on the mount of `dir`.
    pub const NO_XDEV: ResolveFlags = ResolveFlags(0x01);
    /// `RESOLVE_NO_MAGICLINKS`, no `/proc` style magic link is followed.
    pub const NO_MAGICLINKS: ResolveFlags = ResolveFlags(0x02);
    /// `RESOLVE_NO_SYMLINKS`, no symlink is followed anywhere in the path.
    pub const NO_SYMLINKS: ResolveFlags = ResolveFlags(0x04);
    /// `RESOLVE_BENEATH`, the walk never leaves `dir`, `EXDEV` if it would.
    pub const BENEATH: ResolveFlags = ResolveFlags(0x08);
    /// `RESOLVE_IN_ROOT`, `dir` acts as the root, `..` and absolute links stop there.
    pub const IN_ROOT: ResolveFlags = ResolveFlags(0x10);
    /// `RESOLVE_CACHED`, only a lookup the cache answers, `EAGAIN` otherwise.
    pub const CACHED: ResolveFlags = ResolveFlags(0x20);

    /// No flags, an unrestricted walk.
    pub const fn empty() -> ResolveFlags {
        ResolveFlags(0)
    }

    /// The raw `RESOLVE_*` bits.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Flags from raw bits, unknown ones kept.
    pub const fn from_bits_retain(bits: u64) -> ResolveFlags {
        ResolveFlags(bits)
    }

    /// No bit set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Every bit of `other` is set.
    pub const fn contains(self, other: ResolveFlags) -> bool {
        self.0 & other.0 == other.0
    }

    /// Any bit of `other` is set.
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

/// `struct statx_timestamp`. Non-exhaustive with the derives of `rustix`'s, so code that
/// builds on Apple targets builds on Linux too.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct StatxTimestamp {
    /// Seconds since the epoch.
    pub tv_sec: i64,
    /// Nanoseconds past `tv_sec`, below one billion.
    pub tv_nsec: u32,
    /// Padding, zero.
    pub __reserved: i32,
}

/// Linux's `struct statx`, which the `kqueue` backend fills from `fstatat(2)`.
/// Non-exhaustive with the derives of `rustix`'s, as [`StatxTimestamp`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Statx {
    /// `STATX_*` bits of the fields filled, the basic stats and the birth time here,
    /// never `STATX_MNT_ID`.
    pub stx_mask: u32,
    /// Preferred I/O block size.
    pub stx_blksize: u32,
    /// `STATX_ATTR_*` bits, zero here.
    pub stx_attributes: u64,
    /// Hard links.
    pub stx_nlink: u32,
    /// Owner's user id.
    pub stx_uid: u32,
    /// Owner's group id.
    pub stx_gid: u32,
    /// File type and permission bits, as `st_mode`.
    pub stx_mode: u16,
    /// Padding, zero.
    pub __spare0: [u16; 1],
    /// Inode number.
    pub stx_ino: u64,
    /// Length in bytes.
    pub stx_size: u64,
    /// 512-byte blocks allocated.
    pub stx_blocks: u64,
    /// Which `stx_attributes` bits the file system supports, zero here.
    pub stx_attributes_mask: u64,
    /// Last access.
    pub stx_atime: StatxTimestamp,
    /// Creation, which Darwin keeps.
    pub stx_btime: StatxTimestamp,
    /// Last status change.
    pub stx_ctime: StatxTimestamp,
    /// Last modification.
    pub stx_mtime: StatxTimestamp,
    /// Major number of the device a device file stands for.
    pub stx_rdev_major: u32,
    /// Minor number of the device a device file stands for.
    pub stx_rdev_minor: u32,
    /// Major number of the device holding the file, Darwin's 8-bit major.
    pub stx_dev_major: u32,
    /// Minor number of the device holding the file, Darwin's 24-bit minor.
    pub stx_dev_minor: u32,
    /// Mount id, zero here as Darwin has none.
    pub stx_mnt_id: u64,
    /// Reserved, zero.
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
    // SAFETY: integers and arrays of integers, all zeros is a value.
    let zero: Statx = unsafe { core::mem::zeroed() };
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
        ..zero
    }
}
