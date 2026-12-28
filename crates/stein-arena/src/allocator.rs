//! `&Bump` as an [`Allocator`], so `Vec<T, &Bump>` and other collections allocate from it.
//!
//! Every block lives until [`Bump::reset`], which needs `&mut Bump` and so outlives every
//! `&Bump` the collections hold. Only the newest block goes back on a free or grows in
//! place, an older one stays until the reset. A shrink never moves a block, unless it raises
//! the alignment.

use core::alloc::{AllocError, Allocator, Layout};
use core::ptr::NonNull;

use crate::Bump;

/// A non-null pointer aligned to `align`, for zero sized blocks that are never read.
fn dangling(align: usize) -> Result<NonNull<u8>, AllocError> {
    NonNull::new(core::ptr::without_provenance_mut::<u8>(align)).ok_or(AllocError)
}

// SAFETY: blocks come from `alloc_raw`, which never overlaps a live region, and stay valid
// until a reset, which needs `&mut Bump` and so no `&Bump` copy can still be alive. Each
// block is exactly `layout.size()` long and grows in place to exactly the new size, so the
// size `deallocate` passes to `free_last` is the block's exact current length. Zero sized
// blocks never reach the bump, so a block whose end is the cursor is always the newest. An
// older block that shrank ends below every later one, so its new end is never the cursor.
unsafe impl Allocator for &Bump {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(NonNull::slice_from_raw_parts(dangling(layout.align())?, 0));
        }
        let start = self
            .alloc_raw(layout.size(), layout.align())
            .map_err(|_| AllocError)?;
        Ok(NonNull::slice_from_raw_parts(start, layout.size()))
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return self.allocate(layout);
        }
        let start = self
            .alloc_raw_zeroed(layout.size(), layout.align())
            .map_err(|_| AllocError)?;
        Ok(NonNull::slice_from_raw_parts(start, layout.size()))
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() > 0 {
            // SAFETY: `ptr` is a live block of `layout.size()` bytes from this bump, and the
            // caller never touches it again.
            unsafe { self.free_last(ptr.as_ptr(), layout.size()) };
        }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if old_layout.size() > 0 && new_layout.align() <= old_layout.align() {
            let more = new_layout.size() - old_layout.size();
            if let Some(grown) = self.grow_last(ptr.as_ptr(), old_layout.size(), more) {
                return Ok(NonNull::slice_from_raw_parts(grown, new_layout.size()));
            }
        }
        let fresh = self.allocate(new_layout)?;
        // SAFETY: `fresh` holds at least `old_layout.size()` bytes and overlaps no live block,
        // `ptr` holds `old_layout.size()` readable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                fresh.cast::<u8>().as_ptr(),
                old_layout.size(),
            );
        }
        Ok(fresh)
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if old_layout.size() > 0 && new_layout.align() <= old_layout.align() {
            let more = new_layout.size() - old_layout.size();
            if let Some(grown) = self.grow_last_zeroed(ptr.as_ptr(), old_layout.size(), more) {
                return Ok(NonNull::slice_from_raw_parts(grown, new_layout.size()));
            }
        }
        let fresh = self.allocate_zeroed(new_layout)?;
        // SAFETY: as in `grow`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                fresh.cast::<u8>().as_ptr(),
                old_layout.size(),
            );
        }
        Ok(fresh)
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if new_layout.size() == 0 {
            let empty = dangling(new_layout.align())?;
            // SAFETY: the caller hands over the block with its layout and never uses it again.
            unsafe { self.deallocate(ptr, old_layout) };
            return Ok(NonNull::slice_from_raw_parts(empty, 0));
        }
        if ptr.addr().get().is_multiple_of(new_layout.align())
            && let Some(kept) =
                self.shrink_last_from(ptr.as_ptr(), old_layout.size(), new_layout.size())
        {
            return Ok(NonNull::slice_from_raw_parts(kept, new_layout.size()));
        }
        let fresh = self.allocate(new_layout)?;
        // SAFETY: both blocks hold `new_layout.size()` bytes and `fresh` overlaps no live one.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ptr.as_ptr(),
                fresh.cast::<u8>().as_ptr(),
                new_layout.size(),
            );
        }
        Ok(fresh)
    }
}
