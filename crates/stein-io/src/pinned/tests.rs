//! For Miri, a thread plays the kernel on pinned memory. Plain runs check the values.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

/// A pointer the kernel got.
struct Lent(*mut u32);

// SAFETY: each test reads what the thread wrote only after joining it.
unsafe impl Send for Lent {}

/// Writes `value` to `len` elements at `lent`, as the kernel does, on its own thread.
fn kernel_fills(lent: Lent, len: usize, value: u32) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let lent = &lent;
        for at in 0..len {
            // SAFETY: the test lends `len` elements and leaves them alone until the join.
            unsafe { lent.0.add(at).write(value) };
        }
    })
}

/// Element `at`, which nobody writes meanwhile.
fn read(pinned: &Pinned<u32>, at: usize) -> u32 {
    assert!(at < pinned.len());
    // SAFETY: by the check above and the caller.
    unsafe { pinned.at(at).read() }
}

#[test]
fn an_owner_moves_while_the_kernel_writes_its_memory() {
    let pinned = Pinned::new(vec![1u32; 8].into_boxed_slice());
    let kernel = kernel_fills(Lent(pinned.at(4)), 4, 7);
    // Both the owner and its box change places, neither may claim the memory anew.
    let moved = Box::new(pinned);
    let pinned = *moved;
    assert_eq!(read(&pinned, 0), 1);
    kernel.join().expect("kernel");
    assert_eq!(
        (read(&pinned, 3), read(&pinned, 4), read(&pinned, 7)),
        (1, 7, 7)
    );
}

#[test]
fn borrowed_memory_is_reached_whole_and_left_to_its_owner() {
    let mut memory = [0u32; 6];
    let pinned = Pinned::borrowed(&mut memory);
    let kernel = kernel_fills(Lent(pinned.at(1)), 5, 9);
    assert_eq!(read(&pinned, 0), 0);
    kernel.join().expect("kernel");
    drop(pinned);
    assert_eq!(memory, [0, 9, 9, 9, 9, 9]);
}

#[test]
fn an_index_is_clamped_to_the_end() {
    let pinned = Pinned::new(vec![0u32; 3].into_boxed_slice());
    let end = pinned.at(3);
    assert_eq!(pinned.at(0).wrapping_add(3), end);
    assert_eq!((pinned.at(4), pinned.at(usize::MAX)), (end, end));
    let empty = Pinned::<u32>::new(Box::default());
    assert_eq!((empty.len(), empty.at(5)), (0, empty.at(0)));
}

#[test]
fn a_view_dies_before_its_memory() {
    let owner = Pinned::new(vec![5u32; 4].into_boxed_slice());
    // SAFETY: the last two elements, reached through the view alone while it lives.
    let view = unsafe { Pinned::view(NonNull::new(owner.at(2)).unwrap(), 2) };
    kernel_fills(Lent(view.at(0)), 2, 6).join().expect("kernel");
    assert_eq!(read(&view, 1), 6);
    drop(view);
    assert_eq!((read(&owner, 1), read(&owner, 2)), (5, 6));
}

#[test]
fn leaked_memory_is_still_there_for_the_kernel() {
    let mut pinned = Pinned::new(vec![0u32; 4].into_boxed_slice());
    let at = pinned.at(0);
    pinned.leak();
    drop(pinned);
    kernel_fills(Lent(at), 4, 3).join().expect("kernel");
    // SAFETY: leaked above, so this is the only owner. Freed for Miri's leak check.
    let back = unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(at, 4)) };
    assert_eq!(*back, [3; 4]);
}
