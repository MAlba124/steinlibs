//! Streaming to a worker: a bounded single-producer single-consumer ring
//! of plain values, and a slice lent across threads by contract.
//!
//! ```text
//! loop thread --> Sender::push --> [ring] --> Receiver::pop --> worker
//! ```
//!
//! The ring never allocates or locks. One atomic each way per transfer,
//! the producer owning the tail and the consumer the head, and the split
//! into two handles is what makes it sound: there is exactly one of each,
//! and `push` and `pop` take them by `&mut`.
//!
//! # Why a loan crosses by pointer
//!
//! A piece to hash lives in an arena the loop thread owns, and copying
//! megabytes to hand them over would cost what the worker saves. A
//! [`Loan`] is the bytes' address and length, and the promise, made by
//! whoever lends, that nothing writes or frees them until the loan is
//! back. That promise is the crate's one job here, as with the pool's
//! closure, so the unsafe lives in this file and callers stay safe.

use core::mem::MaybeUninit;
use core::sync::atomic::Ordering;

use crate::sync::{Arc, AtomicUsize, UnsafeCell};

/// A slice lent to another thread.
///
/// The lender promises the bytes stay readable and unchanged from the
/// lend until it takes the loan back, however that is signalled. Nothing
/// here can check it; a borrower reading after the lender moved on reads
/// garbage or freed memory.
#[derive(Clone, Copy, Debug)]
pub struct Loan {
    ptr: *const u8,
    len: usize,
}

// SAFETY: a loan is only ever read, and the lender's promise (see the type)
// keeps the bytes alive and unchanged while it is out.
unsafe impl Send for Loan {}
unsafe impl Sync for Loan {}

impl Loan {
    pub const fn new(bytes: &[u8]) -> Loan {
        Loan {
            ptr: bytes.as_ptr(),
            len: bytes.len(),
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The lent bytes. Sound while the lender keeps its promise.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: made from a valid slice by `new`, and the lender keeps it
        // alive and unwritten until the loan is back.
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

/// The ring both handles share. `N` slots, of which `N - 1` are usable, so
/// full and empty tell apart without a counter.
struct Ring<T, const N: usize> {
    slots: [UnsafeCell<MaybeUninit<T>>; N],
    /// Next slot to read, moved by the consumer alone.
    head: AtomicUsize,
    /// Next slot to write, moved by the producer alone.
    tail: AtomicUsize,
}

// SAFETY: a slot is written only by the producer, at tail, before tail is
// published with release; and read only by the consumer, at head, after
// loading tail with acquire. Neither side ever touches a slot the other may
// be on, so sharing the ring between the two threads is sound.
unsafe impl<T: Send, const N: usize> Sync for Ring<T, N> {}
unsafe impl<T: Send, const N: usize> Send for Ring<T, N> {}

/// The producing end of a ring.
pub struct Sender<T: Copy, const N: usize> {
    ring: Arc<Ring<T, N>>,
}

/// The consuming end of a ring.
pub struct Receiver<T: Copy, const N: usize> {
    ring: Arc<Ring<T, N>>,
}

/// A ring holding `N - 1` values at most. `N` a power of two keeps the
/// index arithmetic a mask, but any `N` above one works.
pub fn spsc<T: Copy, const N: usize>() -> (Sender<T, N>, Receiver<T, N>) {
    let ring = Arc::new(Ring {
        slots: core::array::from_fn(|_| UnsafeCell::new(MaybeUninit::uninit())),
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (
        Sender {
            ring: Arc::clone(&ring),
        },
        Receiver { ring },
    )
}

impl<T: Copy, const N: usize> Sender<T, N> {
    /// Queue a value, or hand it back when the ring is full.
    pub fn push(&mut self, v: T) -> Result<(), T> {
        let r = &*self.ring;
        let tail = r.tail.load(Ordering::Relaxed);
        let next = (tail + 1) % N;
        if next == r.head.load(Ordering::Acquire) {
            return Err(v);
        }
        // SAFETY: the producer alone writes at tail, and the consumer will
        // not read this slot until tail moves past it below.
        r.slots[tail].with_mut(|slot| unsafe { (*slot).write(v) });
        r.tail.store(next, Ordering::Release);
        Ok(())
    }

    /// Values queued and not yet taken.
    pub fn len(&self) -> usize {
        let r = &*self.ring;
        (r.tail.load(Ordering::Relaxed) + N - r.head.load(Ordering::Acquire)) % N
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T: Copy, const N: usize> Receiver<T, N> {
    /// The oldest value, if any.
    pub fn pop(&mut self) -> Option<T> {
        let r = &*self.ring;
        let head = r.head.load(Ordering::Relaxed);
        if head == r.tail.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: tail moved past head with release, so the producer wrote
        // this slot and will not write it again until head moves on below.
        let v = r.slots[head].with(|slot| unsafe { (*slot).assume_init() });
        r.head.store((head + 1) % N, Ordering::Release);
        Some(v)
    }

    /// Values waiting.
    pub fn len(&self) -> usize {
        let r = &*self.ring;
        (r.tail.load(Ordering::Acquire) + N - r.head.load(Ordering::Relaxed)) % N
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
