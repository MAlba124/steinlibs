//! Memory the kernel reads or writes by address.
//!
//! Held as a raw pointer, so no Rust reference ever covers bytes the kernel may touch.
//! Owned memory is freed on drop unless leaked, which a drain that timed out does since
//! the kernel may still use it.

use core::marker::PhantomData;
use core::ptr::NonNull;
use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};

pub(crate) struct Pinned<T> {
    ptr: NonNull<T>,
    len: usize,
    /// Freed on drop. False for borrowed or leaked memory.
    owned: bool,
    _own: PhantomData<T>,
}

// SAFETY: sole owner of its memory, or of a unique borrow of it, like `Box<[T]>`.
unsafe impl<T: Send> Send for Pinned<T> {}

impl<T> Pinned<T> {
    pub(crate) fn new(b: Box<[T]>) -> Pinned<T> {
        let len = b.len();
        let raw = Box::into_raw(b).cast::<T>();
        Pinned {
            // A boxed slice is never null, even when empty.
            ptr: NonNull::new(raw).unwrap_or(NonNull::dangling()),
            len,
            owned: true,
            _own: PhantomData,
        }
    }

    /// Over borrowed memory, never freed. The caller keeps the borrow alive as long.
    #[cfg(feature = "driver")]
    pub(crate) fn borrowed(s: &mut [T]) -> Pinned<T> {
        let len = s.len();
        Pinned {
            ptr: NonNull::new(s.as_mut_ptr()).unwrap_or(NonNull::dangling()),
            len,
            owned: false,
            _own: PhantomData,
        }
    }

    #[cfg(feature = "driver")]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Element `i`, or the end for `i == len`. Clamped, never past the end.
    pub(crate) fn at(&self, i: usize) -> *mut T {
        self.ptr.as_ptr().wrapping_add(i.min(self.len))
    }

    /// Never free it. The kernel may still use it.
    pub(crate) fn leak(&mut self) {
        self.owned = false;
    }

    /// The box back, for owned memory not leaked.
    pub(crate) fn into_box(mut self) -> Option<Box<[T]>> {
        if !self.owned {
            return None;
        }
        self.owned = false;
        let raw = core::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), self.len);
        // SAFETY: made by `Box::into_raw` in `new`, and `owned` was set until now, so
        // nothing freed or took it back.
        Some(unsafe { Box::from_raw(raw) })
    }
}

impl<T> Drop for Pinned<T> {
    fn drop(&mut self) {
        if self.owned {
            let raw = core::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), self.len);
            // SAFETY: as in `into_box`.
            drop(unsafe { Box::from_raw(raw) });
        }
    }
}

/// Layout for `pages` runtime OS pages of `page_size` bytes aligned to `page_size`.
pub(crate) fn ring_layout(pages: usize, page_size: usize) -> Option<Layout> {
    if pages == 0 || page_size == 0 || page_size > u32::MAX as usize || !page_size.is_power_of_two()
    {
        return None;
    }
    let bytes = pages.checked_mul(page_size)?;
    Layout::from_size_align(bytes, page_size).ok()
}

/// As a `Vec` past the address space does, since no allocation was tried or failed.
#[cold]
#[expect(clippy::panic, reason = "a caller's mistake, as an oversized Vec is")]
fn capacity_overflow(pages: usize, page_size: usize) -> ! {
    panic!("{pages} ring pages of {page_size} bytes are past the address space");
}

/// Runtime page-aligned kernel memory for provided buffer rings.
///
/// Allocated with the OS page size as alignment and freed on drop unless leaked
/// or moved out via [`PinnedPages::take`].
pub(crate) struct PinnedPages {
    ptr: NonNull<u8>,
    pages: usize,
    page_size: u32,
    /// Freed on drop. False after `leak` or `take`.
    owned: bool,
}

// SAFETY: sole owner of its heap allocation, like `Box<[u8]>`.
unsafe impl Send for PinnedPages {}

impl PinnedPages {
    /// Allocate `pages` zeroed pages of `page_size` bytes aligned to `page_size`.
    pub(crate) fn new(pages: usize, page_size: usize) -> PinnedPages {
        if pages == 0 {
            return PinnedPages {
                ptr: NonNull::dangling(),
                pages: 0,
                page_size: u32::try_from(page_size).unwrap_or(0),
                owned: true,
            };
        }
        let Some(layout) = ring_layout(pages, page_size) else {
            capacity_overflow(pages, page_size);
        };
        // SAFETY: `ring_layout` guarantees a non-zero size and valid power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            handle_alloc_error(layout);
        };
        PinnedPages {
            ptr,
            pages,
            page_size: page_size as u32,
            owned: true,
        }
    }

    fn empty(page_size: u32) -> PinnedPages {
        PinnedPages {
            ptr: NonNull::dangling(),
            pages: 0,
            page_size,
            owned: false,
        }
    }

    pub(crate) fn pages(&self) -> usize {
        self.pages
    }

    pub(crate) fn page_size(&self) -> usize {
        self.page_size as usize
    }

    /// Pointer to `page_index`, clamped to the end of the allocation.
    pub(crate) fn page_ptr(&self, page_index: usize) -> *mut u8 {
        let clamped = page_index.min(self.pages);
        let offset = clamped.saturating_mul(self.page_size());
        self.ptr.as_ptr().wrapping_add(offset)
    }

    /// Never free it. The kernel may still use it.
    pub(crate) fn leak(&mut self) {
        self.owned = false;
    }

    /// Move owned pages out, leaving an empty unowned handle behind.
    pub(crate) fn take(&mut self) -> Option<PinnedPages> {
        if !self.owned {
            return None;
        }
        let replacement = PinnedPages::empty(self.page_size);
        Some(core::mem::replace(self, replacement))
    }
}

impl Drop for PinnedPages {
    fn drop(&mut self) {
        if !self.owned || self.pages == 0 {
            return;
        }
        if let Some(layout) = ring_layout(self.pages, self.page_size()) {
            // SAFETY: allocated by `alloc_zeroed` with this exact `layout` in `new`,
            // and `owned` remained true until drop.
            unsafe { dealloc(self.ptr.as_ptr(), layout) };
        }
    }
}
