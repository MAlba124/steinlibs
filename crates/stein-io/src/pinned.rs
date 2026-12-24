//! Memory the kernel reads or writes by address.
//!
//! Held as a raw pointer, so no Rust reference ever covers bytes the kernel may touch.
//! Owned memory is freed on drop unless leaked, which a drain that timed out does since
//! the kernel may still use it. A view is freed by whoever holds the memory.

use core::marker::PhantomData;
use core::ptr::NonNull;

pub(crate) struct Pinned<T> {
    ptr: NonNull<T>,
    len: usize,
    /// Freed on drop. False for a view and for borrowed or leaked memory.
    owned: bool,
    _own: PhantomData<T>,
}

// SAFETY: sole user of its memory, owned, borrowed or viewed, like `Box<[T]>`.
unsafe impl<T: Send> Send for Pinned<T> {}

impl<T> Pinned<T> {
    #[cfg(feature = "driver")]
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

    /// View of `len` elements at `ptr`, never freed here.
    ///
    /// # Safety
    ///
    /// `ptr` is aligned and names `len` elements that stay mapped while the view is used.
    /// No other view or reference covers them.
    pub(crate) unsafe fn view(ptr: NonNull<T>, len: usize) -> Pinned<T> {
        Pinned {
            ptr,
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
    #[cfg(feature = "driver")]
    pub(crate) fn leak(&mut self) {
        self.owned = false;
    }
}

impl<T> Drop for Pinned<T> {
    fn drop(&mut self) {
        if self.owned {
            let raw = core::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), self.len);
            // SAFETY: made by `Box::into_raw` in `new`, freed once.
            drop(unsafe { Box::from_raw(raw) });
        }
    }
}

#[cfg(all(kani, feature = "driver"))]
mod kani_proofs;

#[cfg(all(test, feature = "driver"))]
mod tests;
