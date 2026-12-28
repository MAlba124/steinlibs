//! A table indexed by descriptor number.
//!
//! It lives on reserved zero pages and an empty entry is all zeros, so only the pages of
//! descriptors in use take memory, however high their numbers are.

use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

use stein_arena::{ArenaError, Bump};

/// Least numbers reserved, so a table rarely moves. Address space only.
const LEAST_ROOM: usize = 1 << 16;

/// An entry of a [`FdTable`].
///
/// # Safety
///
/// All zero bytes are a valid value, equal to `EMPTY`.
pub(crate) unsafe trait Entry: Copy + PartialEq {
    const EMPTY: Self;
}

/// Entries for the numbers below its length, which only grows. Derefs to them.
pub(crate) struct FdTable<T> {
    base: NonNull<T>,
    len: usize,
    /// Numbers reserved. Those from `len` on were never written.
    room: usize,
    /// Holds what `base` points into. `None` before the first growth.
    map: Option<Bump>,
}

// SAFETY: sole user of its mapping, like `Box<[T]>`.
unsafe impl<T: Send> Send for FdTable<T> {}
// Only the cursor in `map` is a `Cell`, and nothing reads or moves it after the reservation.
impl<T: core::panic::RefUnwindSafe> core::panic::RefUnwindSafe for FdTable<T> {}

impl<T: Entry> FdTable<T> {
    /// No entries and no mapping.
    pub(crate) const fn new() -> FdTable<T> {
        FdTable {
            base: NonNull::dangling(),
            len: 0,
            room: 0,
            map: None,
        }
    }

    /// Empty entries for the numbers below `len`.
    pub(crate) fn with_len(len: usize) -> Result<FdTable<T>, ArenaError> {
        let mut table = FdTable::new();
        table.cover(len)?;
        Ok(table)
    }

    /// Grow to `len` entries, the new ones empty. In place up to the room, past it the table
    /// moves. On an error it is as it was.
    pub(crate) fn cover(&mut self, len: usize) -> Result<(), ArenaError> {
        if len > self.room {
            self.relocate(len)?;
        }
        self.len = self.len.max(len);
        Ok(())
    }

    /// [`FdTable::cover`], ending the process like a `Vec` when there is no memory.
    pub(crate) fn cover_or_abort(&mut self, len: usize) {
        if self.cover(len).is_err() {
            let one = core::alloc::Layout::new::<T>();
            let whole = core::alloc::Layout::array::<T>(len).unwrap_or(one);
            std::alloc::handle_alloc_error(whole);
        }
    }

    #[cold]
    fn relocate(&mut self, len: usize) -> Result<(), ArenaError> {
        let refused = ArenaError::BadCap(len);
        let room = len.checked_next_power_of_two().ok_or(refused)?;
        let room = room.max(LEAST_ROOM);
        let bytes = room.checked_mul(size_of::<T>()).ok_or(refused)?;
        let map = Bump::reserve(bytes)?;
        let base = map.alloc_raw_zeroed(bytes, align_of::<T>())?.cast::<T>();
        for (number, entry) in self.iter().enumerate() {
            // Writing an empty one would take its page.
            if *entry != T::EMPTY {
                // SAFETY: `number` is below the old length, so below `room`.
                unsafe { base.add(number).write(*entry) };
            }
        }
        (self.base, self.room, self.map) = (base, room, Some(map));
        Ok(())
    }

    /// Cut to `len` entries, as if the others were never covered.
    #[cfg(all(test, feature = "driver"))]
    pub(crate) fn truncate(&mut self, len: usize) {
        if let Some(cut) = self.get_mut(len..) {
            cut.fill(T::EMPTY);
            self.len = len;
        }
    }

    #[cfg(test)]
    pub(crate) fn room(&self) -> usize {
        self.room
    }

    /// Over `len` written entries at `base`, for proofs that model no mapping.
    ///
    /// # Safety
    ///
    /// `base` names `len` written entries nothing else uses while the table lives.
    #[cfg(kani)]
    pub(crate) unsafe fn lent(base: NonNull<T>, len: usize) -> FdTable<T> {
        FdTable {
            base,
            len,
            room: len,
            map: None,
        }
    }
}

impl<T: Entry> Deref for FdTable<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: `len` entries of the mapping, zeros are valid ones. Dangling only for none.
        unsafe { core::slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }
}

impl<T: Entry> DerefMut for FdTable<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as above, and `&mut self` makes the borrow unique.
        unsafe { core::slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }
}

/// Whether the page of `at` is in memory, `None` if it is not mapped.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn page_resident(at: *const u8) -> Option<bool> {
    let page_start = at.map_addr(|addr| addr & !(crate::queue::page_size() - 1));
    let mut resident = 0u8;
    // SAFETY: only asks about one page, and writes one byte for it.
    let code = unsafe { libc::mincore(page_start.cast_mut().cast(), 1, &mut resident) };
    (code == 0).then_some(resident & 1 == 1)
}

#[cfg(test)]
mod tests;
