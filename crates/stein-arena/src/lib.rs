#![doc = include_str!("../README.md")]
#![warn(missing_docs)]
// Kani's compiler is from before the allocator API was stable. stein-io's proofs build this.
#![cfg_attr(kani, feature(allocator_api))]

#[cfg(any(
    not(unix),
    target_os = "espidf",
    target_os = "horizon",
    target_os = "vita",
    target_os = "redox",
    target_os = "hurd",
))]
compile_error!(
    "stein-arena supports Unix targets with mmap and madvise only, such as Linux, Android, \
     macOS and the BSDs. This target is not one of them."
);

use core::fmt;
#[cfg(not(miri))]
use rustix::mm::{Advice, MapFlags, ProtFlags};

/// Address space [`Arena::new`] reserves. 8 GiB on 64-bit, 256 MiB on 32-bit where the
/// whole process has 2 to 4 GiB. Reserved, not committed. Small under Miri, which commits
/// all of it.
pub const DEFAULT_CAP: usize = if cfg!(miri) {
    4 << 20
} else if cfg!(target_pointer_width = "64") {
    8 << 30
} else {
    256 << 20
};

const _: () = assert!(DEFAULT_CAP > 0 && DEFAULT_CAP <= MAX_RESERVATION);

/// Byte range of an [`Arena`]. A stale span reads wrong bytes, never dangles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    /// Offset of the first byte from the start of the arena.
    pub at: usize,
    /// Length in bytes.
    pub len: usize,
}

/// Why a reservation or an allocation was refused. Nothing was reserved or handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ArenaError {
    /// The kernel refused the reservation. Carries the raw OS error code, which
    /// `std::io::Error::from_raw_os_error` turns into an `io::Error`.
    Map(i32),
    /// Capacity exhausted. Both counts are in the unit of the call, bytes for byte
    /// allocations and elements for [`Grow`]. A [`Bump::alloc_slice`] or [`Bump::zeroed`]
    /// whose byte count overflows reports its element count with nothing left.
    Full {
        /// What the call asked for.
        asked: usize,
        /// What was left before the call, alignment padding not taken off.
        left: usize,
    },
    /// Zero, or past `isize::MAX` bytes once rounded up to whole pages.
    BadCap(usize),
    /// A [`Grow`] of a zero sized type, which has no bytes to reserve.
    ZeroSized,
    /// Alignment is not a power of two. Carries the requested alignment.
    BadAlign(usize),
    /// A [`Run`] given back to a [`Chunks`] that does not have all of it handed out.
    NotOut(Run),
}

impl fmt::Display for ArenaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Map(code) => write!(
                f,
                "reserving the mapping failed, {}",
                std::io::Error::from_raw_os_error(*code)
            ),
            Self::Full { asked, left } => {
                write!(f, "arena full, {asked} bytes asked, {left} left")
            }
            Self::BadCap(c) => write!(
                f,
                "unusable capacity {c}, zero or past isize::MAX once rounded to pages"
            ),
            Self::ZeroSized => write!(f, "zero sized element type"),
            Self::BadAlign(align) => write!(f, "alignment {align} is not a power of two"),
            Self::NotOut(run) => write!(f, "{} chunks at {} are not out", run.count, run.at),
        }
    }
}

impl core::error::Error for ArenaError {}

/// One reserved mapping and a cursor, handing out [`Span`] offsets from `&mut self`.
///
/// Reads go through [`Arena::bytes`] with `&self`, so an arena can be shared across threads
/// once filled. `Send` and `Sync`.
pub struct Arena {
    base: *mut u8,
    cap: usize,
    len: usize,
}

// SAFETY: the mapping is exclusively owned.
unsafe impl Send for Arena {}
// SAFETY: `&self` only reads below the cursor, writes need `&mut self`.
unsafe impl Sync for Arena {}

impl Arena {
    /// Reserve `cap` bytes of address space. Committed on first write.
    pub fn reserve(cap: usize) -> Result<Arena, ArenaError> {
        let cap = reservation(cap, page(), MAX_RESERVATION).ok_or(ArenaError::BadCap(cap))?;
        Ok(Arena {
            base: map(cap)?,
            cap,
            len: 0,
        })
    }

    /// [`Arena::reserve`] at [`DEFAULT_CAP`].
    pub fn new() -> Result<Arena, ArenaError> {
        Arena::reserve(DEFAULT_CAP)
    }

    /// Bytes handed out, the cursor's offset, alignment padding included.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing is handed out since the reservation or the last reset.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes reserved, the requested capacity rounded up to whole pages.
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Room the caller fills, `align` a power of two. Not written by the arena. Fresh pages
    /// read zero, room reused after [`Arena::reset`] holds its old bytes, and room past the
    /// kept part of a [`Arena::shrink`] reads as the shrink left it.
    ///
    /// `align` applies to the offset. The base is page aligned, so the address is aligned
    /// too for any `align` up to the page size. [`ArenaError::BadAlign`] when it is not a
    /// power of two, zero included.
    #[inline]
    pub fn alloc(&mut self, len: usize, align: usize) -> Result<Span, ArenaError> {
        if !align.is_power_of_two() {
            return Err(ArenaError::BadAlign(align));
        }
        let at = round_up(self.len, align).ok_or(ArenaError::Full {
            asked: len,
            left: self.cap - self.len,
        })?;
        let end = at.checked_add(len).ok_or(ArenaError::Full {
            asked: len,
            left: self.cap - self.len,
        })?;
        if end > self.cap {
            return Err(ArenaError::Full {
                asked: len,
                left: self.cap - self.len,
            });
        }
        self.len = end;
        Ok(Span { at, len })
    }

    /// Copy `bytes` in, unaligned, and return where they landed.
    #[inline]
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<Span, ArenaError> {
        let span = self.alloc(bytes.len(), 1)?;
        self.bytes_mut(span).copy_from_slice(bytes);
        Ok(span)
    }

    /// The bytes of `span`. A span past the cursor reads empty.
    #[inline]
    pub fn bytes(&self, span: Span) -> &[u8] {
        let Some(end) = span.at.checked_add(span.len) else {
            return &[];
        };
        if end > self.len {
            return &[];
        }
        // SAFETY: below the cursor, inside the mapping, writes need `&mut self`.
        unsafe { core::slice::from_raw_parts(self.base.add(span.at), span.len) }
    }

    /// The bytes of `span` to write. A span past the cursor reads empty.
    #[inline]
    pub fn bytes_mut(&mut self, span: Span) -> &mut [u8] {
        let Some(end) = span.at.checked_add(span.len) else {
            return &mut [];
        };
        if end > self.len {
            return &mut [];
        }
        // SAFETY: as `bytes`, `&mut self` makes this exclusive.
        unsafe { core::slice::from_raw_parts_mut(self.base.add(span.at), span.len) }
    }

    /// Rewind to empty. Pages stay committed, [`Arena::shrink`] releases them.
    pub fn reset(&mut self) {
        self.len = 0;
    }

    /// Give the pages past `keep`, rounded up to a page, back to the kernel now. The
    /// reservation stays and the cursor drops to at most the kept part.
    ///
    /// On Linux and Android the released pages read zero from here on, and touching them
    /// again costs a page fault each. Elsewhere the advice is a hint that keeps their bytes.
    /// Either way they read the same until the program writes them.
    pub fn shrink(&mut self, keep: usize) {
        let keep = round_up(keep.min(self.cap), page()).unwrap_or(self.cap);
        if keep >= self.cap {
            return;
        }
        // SAFETY: page-aligned tail of our mapping, stays mapped.
        unsafe { discard_pages(self.base, keep, self.cap) };
        self.len = self.len.min(keep);
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        // SAFETY: the mapping `reserve` created, unmapped once.
        unsafe { unmap(self.base, self.cap) };
    }
}

/// Released at once while mapped. Linux refills with zeroes on the next touch, the POSIX
/// hint elsewhere keeps the bytes. Never a lazy free, which lets bytes behind a live
/// `&[u8]` turn to zero without a write.
#[cfg(all(not(miri), any(target_os = "linux", target_os = "android")))]
const DISPOSABLE: Advice = Advice::LinuxDontNeed;
#[cfg(all(not(miri), not(any(target_os = "linux", target_os = "android"))))]
const DISPOSABLE: Advice = Advice::DontNeed;

/// NORESERVE keeps a big cap out of the commit charge. The targets listed are the ones
/// rustix has no NORESERVE for.
#[cfg(all(
    not(miri),
    not(any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "aix",
        target_os = "hurd",
        target_os = "nto",
        target_os = "redox",
    ))
))]
const RESERVE: MapFlags = MapFlags::PRIVATE.union(MapFlags::NORESERVE);
#[cfg(all(
    not(miri),
    any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "aix",
        target_os = "hurd",
        target_os = "nto",
        target_os = "redox",
    )
))]
const RESERVE: MapFlags = MapFlags::PRIVATE;

/// Miri cannot overcommit virtual address space, so cap heap-backed test mappings.
#[cfg(miri)]
const MIRI_MAX_MAP: usize = 32 << 20;

/// A fresh anonymous mapping of `bytes`, page aligned, untouched.
#[cfg(not(miri))]
pub(crate) fn map(bytes: usize) -> Result<*mut u8, ArenaError> {
    // SAFETY: fresh anonymous mapping at a kernel-chosen address.
    let base = unsafe {
        rustix::mm::mmap_anonymous(
            core::ptr::null_mut(),
            bytes,
            ProtFlags::READ | ProtFlags::WRITE,
            RESERVE,
        )
    }
    .map_err(|errno| ArenaError::Map(errno.raw_os_error()))?;
    Ok(base.cast())
}

/// Heap-backed stand-in under Miri so aliasing and provenance checks run on all types.
#[cfg(miri)]
pub(crate) fn map(bytes: usize) -> Result<*mut u8, ArenaError> {
    const ENOMEM: i32 = 12;
    if bytes > MIRI_MAX_MAP {
        return Err(ArenaError::Map(ENOMEM));
    }
    let Ok(layout) = core::alloc::Layout::from_size_align(bytes, page()) else {
        return Err(ArenaError::Map(ENOMEM));
    };
    // SAFETY: `bytes` is a positive page multiple.
    let base = unsafe { std::alloc::alloc_zeroed(layout) };
    if base.is_null() {
        return Err(ArenaError::Map(ENOMEM));
    }
    Ok(base)
}

/// Release a mapping created by `map`.
#[cfg(not(miri))]
pub(crate) unsafe fn unmap(base: *mut u8, bytes: usize) {
    // SAFETY: caller passes a live mapping from `map(bytes)`.
    let _ = unsafe { rustix::mm::munmap(base.cast(), bytes) };
}

/// Release a Miri heap-backed stand-in created by `map`.
#[cfg(miri)]
pub(crate) unsafe fn unmap(base: *mut u8, bytes: usize) {
    if let Ok(layout) = core::alloc::Layout::from_size_align(bytes, page()) {
        // SAFETY: `base` came from `map(bytes)` with the same layout.
        unsafe { std::alloc::dealloc(base, layout) };
    }
}

/// Release pages in `keep..cap`, zeroing them on Linux/Miri semantics.
#[cfg(not(miri))]
unsafe fn discard_pages(base: *mut u8, keep: usize, cap: usize) {
    // SAFETY: caller passes a page-aligned tail inside its own mapping.
    let _ = unsafe { rustix::mm::madvise(base.add(keep).cast(), cap - keep, DISPOSABLE) };
}

/// Zero the discarded tail under Miri to match Linux `MADV_DONTNEED`.
#[cfg(miri)]
unsafe fn discard_pages(base: *mut u8, keep: usize, cap: usize) {
    // SAFETY: caller passes a page-aligned tail inside its own allocation.
    unsafe { base.add(keep).write_bytes(0, cap - keep) };
}

#[cfg(not(miri))]
fn page() -> usize {
    rustix::param::page_size()
}

#[cfg(miri)]
fn page() -> usize {
    4096
}

/// `v` rounded up to a multiple of `to`, a power of two, `None` past `usize::MAX`.
#[inline]
fn round_up(v: usize, to: usize) -> Option<usize> {
    debug_assert!(to.is_power_of_two(), "round to {to}");
    Some(v.checked_add(to - 1)? & !(to - 1))
}

/// The most bytes one mapping may span. Slices and pointer offsets past it are invalid,
/// and a 32-bit process can map more than that.
pub(crate) const MAX_RESERVATION: usize = isize::MAX as usize;

/// `bytes` rounded up to whole pages, `None` when zero or past `limit` once rounded.
pub(crate) fn reservation(bytes: usize, page: usize, limit: usize) -> Option<usize> {
    if bytes == 0 {
        return None;
    }
    round_up(bytes, page).filter(|rounded| *rounded <= limit)
}

mod allocator;
pub mod bump;
pub mod chunks;
pub mod counting;
pub mod grow;
pub mod interner;
pub mod prefetch;
pub mod text;
pub use bump::{Bump, Zero};
pub use chunks::{Chunks, Run};
pub use counting::Counting;
pub use grow::Grow;
pub use interner::Interner;
pub use prefetch::prefetch;
pub use text::Text;

#[cfg(test)]
mod tests;
