//! Whole files and directories in one blocking call, for startup and tools.
//!
//! ```text
//! read:  open --> stat --> region of the size --> reads until full
//!        --> buffer reads until one moves nothing --> close --> Vec
//! write: region of the bytes --> open, create, truncate --> writes until done --> close
//! ```
//!
//! Each call runs on a small driver of its own, so it never takes another
//! driver's completions and holds nothing once it returns. Regions are never
//! freed, which is why the driver is not borrowed: every call would spend one
//! of a shared driver's eight. Setting up a ring costs tens of microseconds,
//! nothing next to the file. A read copies the file out of its region once.
//! Paths are bytes, `OsStrExt::as_bytes` of a `Path`, relative ones against
//! the working directory.

use core::fmt;
use std::time::Duration;

use rustix::io::Errno;

use crate::driver::{Io, Storage};
use crate::op::{Completion, Kind, OpId};
use crate::queue::{CWD, MAX_RW_COUNT};
use crate::{IoError, Mode, OFlags};

/// Path buffer of the driver each call makes. The longest path it takes.
const PATH_BYTES: u32 = 4096;
/// Largest single read or write. Bigger files take several.
const CHUNK: u32 = 1 << 26;
/// One tick's wait. A file op always completes, this only bounds a tick.
const TICK: Duration = Duration::from_secs(1);

/// Why a whole file call failed. More reasons may come, so a match needs a wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum WholeError {
    /// The driver itself failed or refused the op.
    Driver(IoError),
    /// The op failed with `errno`.
    Os {
        /// The operation that failed.
        op: Kind,
        /// What the kernel said.
        errno: Errno,
    },
    /// A write moved nothing at `at`, before the `size` it had to move. A read never
    /// gives it, a file that ends before its stat size comes back as it is.
    Short {
        /// Bytes moved before it stopped.
        at: u64,
        /// Bytes it should have moved.
        size: u64,
    },
    /// The stat came back without metadata.
    NoStat,
    /// The file is longer than this target's address space can hold.
    TooLarge {
        /// The length its stat gave.
        size: u64,
    },
}

impl fmt::Display for WholeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WholeError::Driver(e) => write!(f, "io driver: {e}"),
            WholeError::Os { op, errno } => write!(f, "{op} failed: {errno}"),
            WholeError::Short { at, size } => write!(f, "stopped at {at} of {size} bytes"),
            WholeError::NoStat => write!(f, "stat gave no metadata"),
            WholeError::TooLarge { size } => write!(f, "{size} bytes do not fit in memory"),
        }
    }
}

impl std::error::Error for WholeError {}

impl From<IoError> for WholeError {
    fn from(e: IoError) -> Self {
        WholeError::Driver(e)
    }
}

/// The driver of one call, on the best backend there is.
fn own() -> Result<Io, WholeError> {
    Ok(Io::new(Storage::new(4, 4), PATH_BYTES)?)
}

/// Every byte of the file at `path`, to its end. The length its stat gives is read into one
/// region, then reads go on a driver buffer at a time until one moves nothing. The stat size
/// is only a hint, so a file that states size zero, as `/proc` ones do, one that states more
/// than it holds, as `/sys` ones do, or one that grew or shrank since, comes back whole, as
/// with `std::fs::read`. A file that never ends, `/dev/zero` say, never returns.
/// [`WholeError::TooLarge`] when the length passes `usize` or memory.
pub fn read(path: &[u8]) -> Result<Vec<u8>, WholeError> {
    read_in(&mut own()?, path, CHUNK)
}

/// Create or truncate the file at `path`, mode 0644 less the umask, and
/// write `bytes` to it. Not synced.
pub fn write(path: &[u8], bytes: impl Into<Box<[u8]>>) -> Result<(), WholeError> {
    write_in(&mut own()?, path, bytes.into(), CHUNK)
}

/// Make the directory `path`, `mode` less the umask. `EEXIST` comes back as
/// [`WholeError::Os`] when the name is taken.
pub fn mkdir(path: &[u8], mode: Mode) -> Result<(), WholeError> {
    mkdir_in(&mut own()?, path, mode)
}

/// Tick until `id` completes. The driver is this call's own, so nothing
/// else can complete, and a buffer one hands back is released by the
/// caller that asked for it.
fn wait(io: &mut Io, id: OpId) -> Result<Completion, WholeError> {
    loop {
        if let Some(done) = io.next_completion() {
            if done.op != id {
                if let Some(buf) = done.buf {
                    io.release(buf);
                }
                continue;
            }
            if let Err(errno) = done.result {
                if let Some(buf) = done.buf {
                    io.release(buf);
                }
                return Err(WholeError::Os {
                    op: done.kind,
                    errno,
                });
            }
            return Ok(done);
        }
        io.tick(Some(TICK))?;
    }
}

/// The size `fd`'s stat gives.
fn size_of(io: &mut Io, fd: i32) -> Result<u64, WholeError> {
    let id = io.stat_fd(fd)?;
    let done = wait(io, id)?;
    let buf = done.buf.ok_or(WholeError::NoStat)?;
    let meta = crate::meta(io.filled(&buf));
    io.release(buf);
    Ok(meta.ok_or(WholeError::NoStat)?.size)
}

/// [`read`] on `io`, `chunk` bytes a read at most.
pub(crate) fn read_in(io: &mut Io, path: &[u8], chunk: u32) -> Result<Vec<u8>, WholeError> {
    let id = io.open(path)?;
    let fd = wait(io, id)?.fd;
    let result = read_fd(io, fd, chunk.clamp(1, MAX_RW_COUNT));
    io.close(fd);
    result
}

fn read_fd(io: &mut Io, fd: i32, chunk: u32) -> Result<Vec<u8>, WholeError> {
    let size = size_of(io, fd)?;
    let (mut bytes, ended) = match size {
        0 => (Vec::new(), false),
        _ => read_sized(io, fd, size, chunk)?,
    };
    if !ended {
        read_rest(io, fd, &mut bytes)?;
    }
    Ok(bytes)
}

/// The `size` bytes a stat gave, into one region. A read that moves nothing before them
/// ends the file there, and the bool says so.
fn read_sized(io: &mut Io, fd: i32, size: u64, chunk: u32) -> Result<(Vec<u8>, bool), WholeError> {
    let region = io.add_region(zeroed(size)?)?;
    let mut at = 0u64;
    while at < size {
        let len = (size - at).min(u64::from(chunk)) as u32;
        let id = io.read_mem(fd, at, region, at as usize, len)?;
        let moved = wait(io, id)?.result.unwrap_or(0);
        if moved == 0 {
            // `at` is below `size`, which fit `usize`.
            return Ok((io.region(region)[..at as usize].to_vec(), true));
        }
        at += u64::from(moved);
    }
    Ok((io.region(region).to_vec(), false))
}

/// `size` zero bytes, or [`WholeError::TooLarge`] when the length passes `usize` or the
/// allocator refuses it. Zeroed by the allocator, so a large region costs no pass over it.
fn zeroed(size: u64) -> Result<Box<[u8]>, WholeError> {
    let too_large = || WholeError::TooLarge { size };
    let room = usize::try_from(size).map_err(|_| too_large())?;
    if room == 0 {
        return Ok(Box::default());
    }
    let layout = std::alloc::Layout::array::<u8>(room).map_err(|_| too_large())?;
    // SAFETY: a layout of nonzero size.
    let base = unsafe { std::alloc::alloc_zeroed(layout) };
    if base.is_null() {
        return Err(too_large());
    }
    // SAFETY: `room` zeroed bytes from the global allocator in the layout of a `[u8]` of that
    // length, which the box owns and frees from here.
    Ok(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(base, room)) })
}

/// Bytes past what the stat said, read a driver buffer at a time until a read moves none.
fn read_rest(io: &mut Io, fd: i32, bytes: &mut Vec<u8>) -> Result<(), WholeError> {
    loop {
        let at = bytes.len() as u64;
        let id = io.read_at(fd, at)?;
        let done = wait(io, id)?;
        let Some(buf) = done.buf else {
            return Ok(());
        };
        let filled = io.filled(&buf);
        let moved = filled.len();
        let room = bytes.try_reserve(moved);
        if room.is_ok() {
            bytes.extend_from_slice(filled);
        }
        io.release(buf);
        if room.is_err() {
            let size = at.saturating_add(moved as u64);
            return Err(WholeError::TooLarge { size });
        }
        if moved == 0 {
            return Ok(());
        }
    }
}

/// [`write`] on `io`, `chunk` bytes a write at most.
pub(crate) fn write_in(
    io: &mut Io,
    path: &[u8],
    bytes: Box<[u8]>,
    chunk: u32,
) -> Result<(), WholeError> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC;
    let id = io.open_with(CWD, path, flags, Mode::from_raw_mode(0o644))?;
    let fd = wait(io, id)?.fd;
    let result = write_fd(io, fd, bytes, chunk.clamp(1, MAX_RW_COUNT));
    io.close(fd);
    result
}

fn write_fd(io: &mut Io, fd: i32, bytes: Box<[u8]>, chunk: u32) -> Result<(), WholeError> {
    let size = bytes.len() as u64;
    if size == 0 {
        return Ok(());
    }
    let region = io.add_region(bytes)?;
    let mut at = 0u64;
    while at < size {
        let len = (size - at).min(u64::from(chunk)) as u32;
        let id = io.write_mem(fd, at, region, at as usize, len)?;
        let moved = wait(io, id)?.result.unwrap_or(0);
        if moved == 0 {
            return Err(WholeError::Short { at, size });
        }
        at += u64::from(moved);
    }
    Ok(())
}

/// [`mkdir`] on `io`.
pub(crate) fn mkdir_in(io: &mut Io, path: &[u8], mode: Mode) -> Result<(), WholeError> {
    let id = io.mkdir(CWD, path, mode)?;
    wait(io, id).map(|_| ())
}

#[cfg(test)]
mod tests;
