//! [`crate::op::Kind::Stat`] buffer layout, the head of `struct statx` on every backend.
//! The `kqueue` backend writes Linux's layout too.

use std::os::fd::BorrowedFd;

use rustix::fs::FileType;
use rustix::io::Errno;

use crate::queue::Statx;

/// Bytes of the statx head [`meta`] reads. Ends after `stx_mnt_id` at 144.
pub const META_LEN: u32 = 152;

/// What a stat says about a file, as [`meta`] reads it. More fields may come, so outside
/// this crate one is built from [`FileMeta::default`] and its public fields set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileMeta {
    /// Type and permission bits as in `st_mode`.
    pub mode: u16,
    /// Length in bytes.
    pub size: u64,
    /// Last modification, seconds since the epoch.
    pub mtime_sec: i64,
    /// Nanoseconds past `mtime_sec`.
    pub mtime_nsec: u32,
    /// Inode number, unique within `dev`.
    pub ino: u64,
    /// `makedev(stx_dev_major, stx_dev_minor)`, as std's `MetadataExt::dev`.
    pub dev: u64,
    /// Set when `stx_mask` has `STATX_MNT_ID`, which kernels before 5.8 never give.
    pub mnt_id: Option<u64>,
}

impl FileMeta {
    /// The type bits of `mode`.
    pub fn file_type(&self) -> FileType {
        // `RawMode` is `u32` on Linux and `u16` on Apple targets.
        let mode = self.mode as rustix::fs::RawMode;
        FileType::from_raw_mode(mode)
    }

    /// A regular file.
    pub fn is_regular(&self) -> bool {
        self.file_type() == FileType::RegularFile
    }

    /// A directory.
    pub fn is_dir(&self) -> bool {
        self.file_type() == FileType::Directory
    }

    /// Any execute bit set.
    pub fn is_executable(&self) -> bool {
        self.mode & 0o111 != 0
    }
}

/// `struct statx` field offsets. Kernel ABI.
const AT_MASK: usize = 0;
const AT_MODE: usize = 28;
const AT_INO: usize = 32;
const AT_SIZE: usize = 40;
const AT_MTIME: usize = 112;
const AT_DEV_MAJOR: usize = 136;
const AT_DEV_MINOR: usize = 140;
const AT_MNT_ID: usize = 144;
const MNT_ID: u32 = crate::queue::STATX_MNT_ID;

/// Parse a stat buffer. `None` if shorter than [`META_LEN`].
pub fn meta(bytes: &[u8]) -> Option<FileMeta> {
    if bytes.len() < META_LEN as usize {
        return None;
    }
    let mask = u32::from_ne_bytes(take(bytes, AT_MASK)?);
    let mnt_id = u64::from_ne_bytes(take(bytes, AT_MNT_ID)?);
    let major = u32::from_ne_bytes(take(bytes, AT_DEV_MAJOR)?);
    let minor = u32::from_ne_bytes(take(bytes, AT_DEV_MINOR)?);
    Some(FileMeta {
        mode: u16::from_ne_bytes(take(bytes, AT_MODE)?),
        size: u64::from_ne_bytes(take(bytes, AT_SIZE)?),
        mtime_sec: i64::from_ne_bytes(take(bytes, AT_MTIME)?),
        mtime_nsec: u32::from_ne_bytes(take(bytes, AT_MTIME + 8)?),
        ino: u64::from_ne_bytes(take(bytes, AT_INO)?),
        dev: makedev(major, minor),
        mnt_id: (mask & MNT_ID != 0).then_some(mnt_id),
    })
}

/// `makedev` widened as std's `MetadataExt::dev`, which sign-extends Darwin's `i32`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn makedev(major: u32, minor: u32) -> u64 {
    rustix::fs::makedev(major, minor)
}

/// `makedev` widened as std's `MetadataExt::dev`, which sign-extends Darwin's `i32`.
#[cfg(target_vendor = "apple")]
fn makedev(major: u32, minor: u32) -> u64 {
    rustix::fs::makedev(major, minor) as u64
}

/// Major and minor of a [`FileMeta::dev`].
#[cfg(any(target_os = "linux", target_os = "android"))]
fn split_dev(dev: u64) -> (u32, u32) {
    (rustix::fs::major(dev), rustix::fs::minor(dev))
}

/// Major and minor of a [`FileMeta::dev`].
#[cfg(target_vendor = "apple")]
fn split_dev(dev: u64) -> (u32, u32) {
    let dev = dev as i32;
    (rustix::fs::major(dev), rustix::fs::minor(dev))
}

/// Stat an open descriptor now, as [`meta`] would read it.
#[cfg(target_os = "linux")]
pub(crate) fn stat_now(fd: BorrowedFd<'_>) -> Result<FileMeta, Errno> {
    #[cfg(all(test, sim))]
    use crate::sim::shim::rx as rustix;
    use rustix::fs::{AtFlags, StatxFlags};
    let mask = StatxFlags::from_bits_retain(crate::queue::STATX_MASK);
    let sx = rustix::fs::statx(fd, "", AtFlags::EMPTY_PATH, mask)?;
    Ok(from_statx(&sx))
}

/// Stat an open descriptor now, as [`meta`] would read it. `fstat`, as app seccomp before
/// Android 11 kills on `statx`. No mount id.
#[cfg(target_os = "android")]
pub(crate) fn stat_now(fd: BorrowedFd<'_>) -> Result<FileMeta, Errno> {
    let st = rustix::fs::fstat(fd)?;
    Ok(FileMeta {
        mode: st.st_mode as u16,
        size: st.st_size as u64,
        mtime_sec: st.st_mtime as i64,
        mtime_nsec: u32::try_from(st.st_mtime_nsec).unwrap_or(0),
        ino: st.st_ino as u64,
        dev: st.st_dev as u64,
        mnt_id: None,
    })
}

/// Stat an open descriptor now, as [`meta`] would read it. No mount id on Darwin.
#[cfg(target_vendor = "apple")]
pub(crate) fn stat_now(fd: BorrowedFd<'_>) -> Result<FileMeta, Errno> {
    let st = rustix::fs::fstat(fd)?;
    Ok(FileMeta {
        mode: st.st_mode,
        size: st.st_size as u64,
        mtime_sec: st.st_mtime,
        mtime_nsec: u32::try_from(st.st_mtime_nsec).unwrap_or(0),
        ino: st.st_ino,
        dev: st.st_dev as u64,
        mnt_id: None,
    })
}

/// The fields of a statx [`meta`] would read from its bytes.
pub fn from_statx(sx: &Statx) -> FileMeta {
    FileMeta {
        mode: sx.stx_mode,
        size: sx.stx_size,
        mtime_sec: sx.stx_mtime.tv_sec,
        mtime_nsec: sx.stx_mtime.tv_nsec,
        ino: sx.stx_ino,
        dev: makedev(sx.stx_dev_major, sx.stx_dev_minor),
        mnt_id: (sx.stx_mask & MNT_ID != 0).then_some(sx.stx_mnt_id),
    }
}

fn take<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    let end = at.checked_add(N)?;
    bytes.get(at..end)?.try_into().ok()
}

/// Write a statx in the layout [`meta`] reads. Zeroes the rest of the head.
pub fn serialize(sx: &Statx, out: &mut [u8]) {
    encode(&from_statx(sx), out);
}

/// Write a [`FileMeta`] in the layout [`meta`] reads. `stx_mask` carries `MNT_ID` alone.
pub fn encode(m: &FileMeta, out: &mut [u8]) {
    let n = (META_LEN as usize).min(out.len());
    out[..n].fill(0);
    let mask = if m.mnt_id.is_some() { MNT_ID } else { 0 };
    put(out, AT_MASK, &mask.to_ne_bytes());
    put(out, AT_MODE, &m.mode.to_ne_bytes());
    put(out, AT_INO, &m.ino.to_ne_bytes());
    put(out, AT_SIZE, &m.size.to_ne_bytes());
    put(out, AT_MTIME, &m.mtime_sec.to_ne_bytes());
    put(out, AT_MTIME + 8, &m.mtime_nsec.to_ne_bytes());
    let (major, minor) = split_dev(m.dev);
    put(out, AT_DEV_MAJOR, &major.to_ne_bytes());
    put(out, AT_DEV_MINOR, &minor.to_ne_bytes());
    put(out, AT_MNT_ID, &m.mnt_id.unwrap_or(0).to_ne_bytes());
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(slot) = at
        .checked_add(bytes.len())
        .and_then(|end| out.get_mut(at..end))
    {
        slot.copy_from_slice(bytes);
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
