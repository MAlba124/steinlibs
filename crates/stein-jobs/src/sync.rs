//! What the pool and the ring synchronise with, `loom`'s versions under `cfg(loom)`.

#[cfg(not(loom))]
pub(crate) use self::cell::UnsafeCell;
#[cfg(not(loom))]
pub(crate) use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicUsize},
    thread::{JoinHandle, spawn},
};

#[cfg(loom)]
pub(crate) use loom::{
    cell::UnsafeCell,
    sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicUsize},
    thread::{JoinHandle, spawn},
};

/// `core`'s cell behind the calls `loom`'s has, which end each access where the closure does.
#[cfg(not(loom))]
mod cell {
    pub(crate) struct UnsafeCell<T>(core::cell::UnsafeCell<T>);

    impl<T> UnsafeCell<T> {
        pub(crate) const fn new(value: T) -> UnsafeCell<T> {
            UnsafeCell(core::cell::UnsafeCell::new(value))
        }

        #[inline(always)]
        pub(crate) fn with<Out>(&self, read: impl FnOnce(*const T) -> Out) -> Out {
            read(self.0.get())
        }

        #[inline(always)]
        pub(crate) fn with_mut<Out>(&self, write: impl FnOnce(*mut T) -> Out) -> Out {
            write(self.0.get())
        }
    }
}
