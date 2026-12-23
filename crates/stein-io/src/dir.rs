//! Synchronous directory listing. `io_uring` has no getdents opcode.
//!
//! `getdents64(2)` on Linux. `getattrlistbulk(2)` on Apple targets, which moves the
//! directory position past exactly the entries it returns, so a [`pack`] resumes where
//! the last one stopped as it does on Linux.

use core::mem::MaybeUninit;

use rustix::fs::FileType;
#[cfg(any(target_os = "linux", target_os = "android"))]
use rustix::fs::RawDir;
use rustix::io::Errno;
use std::os::fd::BorrowedFd;

/// One directory entry, as [`entries`] reads it. More fields may come, so it is read, not
/// built or destructured whole outside this crate.
#[derive(Debug)]
#[non_exhaustive]
pub struct DirEntry<'a> {
    /// Bare name. Never `.` or `..`.
    pub name: &'a [u8],
    /// [`FileType::Unknown`] means stat to find out.
    pub kind: FileType,
}

/// Call `f` for every entry of the directory behind `fd`. Advances the
/// descriptor, so listing twice needs a fresh open.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn list(
    fd: BorrowedFd<'_>,
    buf: &mut [MaybeUninit<u8>],
    mut f: impl FnMut(DirEntry<'_>),
) -> Result<(), Errno> {
    let mut dir = RawDir::new(fd, buf);
    while let Some(entry) = dir.next() {
        let e = entry?;
        let name = e.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        f(DirEntry {
            name,
            kind: e.file_type(),
        });
    }
    Ok(())
}

/// Packed entry header. `u16` name length, one type byte.
pub const PACK_HEAD: usize = 3;

/// Longest entry name in bytes, Linux's `NAME_MAX`. [`PACK_HEAD`] plus this is room for any
/// one entry, so a [`pack`] into that many bytes never fails with `EINVAL`.
pub const NAME_MAX: usize = 255;

/// Pack as many whole entries as fit into `out`, as [`entries`] reads them.
/// Returns bytes written, zero at end. The descriptor is left at the first
/// entry that did not fit. `EINVAL` if none fit.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn pack(fd: BorrowedFd<'_>, out: &mut [u8]) -> Result<usize, Errno> {
    use rustix::fs::{SeekFrom, seek, tell};
    let mut raw = [MaybeUninit::<u8>::uninit(); 4096];
    // A cookie names the entry after the one carrying it, so this trails by one.
    let mut keep = tell(fd)?;
    let mut used = 0usize;
    let mut full = false;
    let mut dir = RawDir::new(fd, &mut raw);
    while let Some(entry) = dir.next() {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            keep = entry.next_entry_cookie();
            continue;
        }
        let Some(end) = used
            .checked_add(PACK_HEAD)
            .and_then(|body| body.checked_add(name.len()))
        else {
            full = true;
            break;
        };
        if end > out.len() {
            full = true;
            break;
        }
        let Ok(name_len) = u16::try_from(name.len()) else {
            return Err(Errno::OVERFLOW);
        };
        keep = entry.next_entry_cookie();
        out[used..used + 2].copy_from_slice(&name_len.to_ne_bytes());
        out[used + 2] = type_code(entry.file_type());
        out[used + PACK_HEAD..end].copy_from_slice(name);
        used = end;
    }
    if !full {
        return Ok(used);
    }
    seek(fd, SeekFrom::Start(keep))?;
    if used == 0 {
        return Err(Errno::INVAL);
    }
    Ok(used)
}

/// Call `f` for every entry of the directory behind `fd`. Advances the
/// descriptor, so listing twice needs a fresh open. `buf` holds at least one entry,
/// `ERANGE` otherwise.
#[cfg(target_vendor = "apple")]
pub fn list(
    fd: BorrowedFd<'_>,
    buf: &mut [MaybeUninit<u8>],
    mut f: impl FnMut(DirEntry<'_>),
) -> Result<(), Errno> {
    loop {
        let got = bulk::read(fd, buf.as_mut_ptr().cast(), buf.len())?;
        if got.count == 0 {
            return Ok(());
        }
        // SAFETY: the kernel wrote `got.len` bytes from the start.
        let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), got.len) };
        for e in bulk::records(bytes, got.count) {
            f(e);
        }
    }
}

/// Pack as many whole entries as fit into `out`, as [`entries`] reads them.
/// Returns bytes written, zero at end. The descriptor is left at the first
/// entry that did not fit. `EINVAL` if none fit.
///
/// The kernel is offered at most the room left, and its record of an entry is longer
/// than the packed one, so every entry it returns fits and none is lost.
#[cfg(target_vendor = "apple")]
pub fn pack(fd: BorrowedFd<'_>, out: &mut [u8]) -> Result<usize, Errno> {
    let mut raw = [MaybeUninit::<u8>::uninit(); 4096];
    let mut used = 0usize;
    loop {
        let room = out.len().saturating_sub(used).min(raw.len());
        let got = match bulk::read(fd, raw.as_mut_ptr().cast(), room) {
            Ok(got) if got.count > 0 => got,
            Ok(_) => return Ok(used),
            Err(Errno::RANGE) if used > 0 => return Ok(used),
            Err(Errno::RANGE) => return Err(Errno::INVAL),
            Err(err) => return Err(err),
        };
        // SAFETY: the kernel wrote `got.len` bytes from the start.
        let bytes = unsafe { core::slice::from_raw_parts(raw.as_ptr().cast::<u8>(), got.len) };
        for entry in bulk::records(bytes, got.count) {
            let Ok(name_len) = u16::try_from(entry.name.len()) else {
                return Err(Errno::OVERFLOW);
            };
            let Some(end) = used
                .checked_add(PACK_HEAD)
                .and_then(|body| body.checked_add(entry.name.len()))
            else {
                return Err(Errno::OVERFLOW);
            };
            let Some(slot) = out.get_mut(used..end) else {
                // Unreachable by the sizes above, refused rather than cut.
                return Err(Errno::OVERFLOW);
            };
            slot[..2].copy_from_slice(&name_len.to_ne_bytes());
            slot[2] = type_code(entry.kind);
            slot[PACK_HEAD..].copy_from_slice(entry.name);
            used = end;
        }
    }
}

/// `getattrlistbulk(2)` asking each entry's name and type.
#[cfg(any(target_vendor = "apple", test, kani))]
mod bulk {
    #[cfg(target_vendor = "apple")]
    use std::os::fd::{AsRawFd, BorrowedFd};

    use rustix::fs::FileType;
    #[cfg(target_vendor = "apple")]
    use rustix::io::Errno;

    use super::DirEntry;

    /// Entries returned and the bytes they take.
    #[cfg(target_vendor = "apple")]
    pub(super) struct Got {
        pub(super) count: usize,
        pub(super) len: usize,
    }

    /// Record head, length then the returned attribute set.
    pub(super) const LEN: usize = 4;
    const RETURNED: usize = 20;
    const ATTR_REF: usize = 8;
    /// Name reference, offset from itself and length with the NUL.
    pub(super) const NAME_AT: usize = LEN + RETURNED;
    pub(super) const TYPE_AT: usize = NAME_AT + ATTR_REF;
    pub(super) const ATTR_CMN_NAME: u32 = 0x0000_0001;
    pub(super) const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;

    #[cfg(target_vendor = "apple")]
    const _: () = {
        assert!(RETURNED == size_of::<libc::attribute_set_t>());
        assert!(ATTR_REF == size_of::<libc::attrreference_t>());
        assert!(ATTR_CMN_NAME == libc::ATTR_CMN_NAME);
        assert!(ATTR_CMN_OBJTYPE == libc::ATTR_CMN_OBJTYPE);
    };

    /// Fill up to `len` bytes at `buf`. `ERANGE` when the next entry does not fit.
    #[cfg(target_vendor = "apple")]
    pub(super) fn read(fd: BorrowedFd<'_>, buf: *mut u8, len: usize) -> Result<Got, Errno> {
        let mut attrs = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_OBJTYPE,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let attrs_ptr: *mut libc::attrlist = &mut attrs;
        loop {
            // SAFETY: `buf` holds `len` writable bytes, the attribute list is a local.
            let res = unsafe {
                libc::getattrlistbulk(fd.as_raw_fd(), attrs_ptr.cast(), buf.cast(), len, 0)
            };
            if res >= 0 {
                return Ok(Got {
                    count: res as usize,
                    len: written(buf, len, res as usize),
                });
            }
            let err = Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO);
            if err != Errno::INTR {
                return Err(err);
            }
        }
    }

    /// Bytes `count` whole records take from `buf`, stepping by their lengths. Reads only
    /// length words the kernel wrote, each inside the records before it ends.
    pub(super) fn written(buf: *const u8, len: usize, count: usize) -> usize {
        let mut used = 0usize;
        for _ in 0..count {
            let Some(head_end) = used.checked_add(LEN) else {
                break;
            };
            if head_end > len {
                break;
            }
            // SAFETY: inside `buf`, at the head of a record the kernel wrote.
            let size = unsafe { buf.add(used).cast::<u32>().read_unaligned() } as usize;
            let Some(next) = used.checked_add(size) else {
                break;
            };
            if size < LEN || next > len {
                break;
            }
            used = next;
        }
        used
    }

    /// Offset and length of each of `count` records, stopping at a malformed one.
    pub(super) fn walk(bytes: &[u8], count: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut at = 0usize;
        (0..count).map_while(move |_| {
            let head_end = at.checked_add(LEN)?;
            let size = u32::from_ne_bytes(bytes.get(at..head_end)?.try_into().ok()?) as usize;
            let next = at.checked_add(size)?;
            if size < TYPE_AT || next > bytes.len() {
                return None;
            }
            let here = at;
            at = next;
            Some((here, size))
        })
    }

    /// The entries of `count` records, `.` and `..` left out.
    pub(super) fn records(bytes: &[u8], count: usize) -> impl Iterator<Item = DirEntry<'_>> {
        walk(bytes, count).filter_map(|(at, size)| {
            let rec_end = at.checked_add(size)?;
            let rec = bytes.get(at..rec_end)?;
            let word = |pos: usize| {
                let end = pos.checked_add(4)?;
                Some(u32::from_ne_bytes(rec.get(pos..end)?.try_into().ok()?))
            };
            let returned = word(LEN)?;
            if returned & ATTR_CMN_NAME == 0 {
                return None;
            }
            let has_type = returned & ATTR_CMN_OBJTYPE != 0;
            let data_start = if has_type { TYPE_AT + 4 } else { TYPE_AT };
            let offset = word(NAME_AT)? as i32;
            let name_len = word(NAME_AT + 4)? as usize;
            let start = i64::try_from(NAME_AT)
                .ok()?
                .checked_add(i64::from(offset))
                .and_then(|pos| usize::try_from(pos).ok())?;
            if start < data_start {
                return None;
            }
            let body_len = name_len.checked_sub(1).filter(|&len| len > 0)?;
            let raw_end = start.checked_add(name_len)?;
            let raw = rec.get(start..raw_end)?;
            if *raw.last()? != 0 {
                return None;
            }
            // Without the NUL.
            let name = raw.get(..body_len)?;
            let kind = match has_type {
                false => FileType::Unknown,
                true => kind_of(word(TYPE_AT)?),
            };
            (name != b"." && name != b"..").then_some(DirEntry { name, kind })
        })
    }

    /// `enum vtype` from `<sys/vnode.h>`.
    pub(super) fn kind_of(vtype: u32) -> FileType {
        match vtype {
            1 => FileType::RegularFile,
            2 => FileType::Directory,
            3 => FileType::BlockDevice,
            4 => FileType::CharacterDevice,
            5 => FileType::Symlink,
            6 => FileType::Socket,
            7 => FileType::Fifo,
            _ => FileType::Unknown,
        }
    }
}

/// Walk what [`pack`] wrote. Stops at the first partial entry.
pub fn entries(bytes: &[u8]) -> Entries<'_> {
    Entries { bytes }
}

/// Iterator over the entries [`pack`] wrote, see [`entries`].
pub struct Entries<'a> {
    bytes: &'a [u8],
}

impl<'a> Iterator for Entries<'a> {
    type Item = DirEntry<'a>;

    fn next(&mut self) -> Option<DirEntry<'a>> {
        let name_len = u16::from_ne_bytes(self.bytes.get(..2)?.try_into().ok()?) as usize;
        let kind = type_of(*self.bytes.get(2)?);
        let end = PACK_HEAD.checked_add(name_len)?;
        let name = self.bytes.get(PACK_HEAD..end)?;
        self.bytes = self.bytes.get(end..)?;
        Some(DirEntry { name, kind })
    }
}

/// `d_type` numbering.
fn type_code(t: FileType) -> u8 {
    match t {
        FileType::Fifo => 1,
        FileType::CharacterDevice => 2,
        FileType::Directory => 4,
        FileType::BlockDevice => 6,
        FileType::RegularFile => 8,
        FileType::Symlink => 10,
        FileType::Socket => 12,
        FileType::Unknown => 0,
    }
}

fn type_of(code: u8) -> FileType {
    match code {
        1 => FileType::Fifo,
        2 => FileType::CharacterDevice,
        4 => FileType::Directory,
        6 => FileType::BlockDevice,
        8 => FileType::RegularFile,
        10 => FileType::Symlink,
        12 => FileType::Socket,
        _ => FileType::Unknown,
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
