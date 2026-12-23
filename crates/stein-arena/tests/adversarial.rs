//! Adversarial tests probing provenance, aliasing, ZSTs, and cursor edge cases.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::alloc::{Allocator, Layout};
use std::ptr::NonNull;

use stein_arena::{Arena, ArenaError, Bump};

/// Miri under Stacked Borrows fails this when a grow returns the narrowed pointer it was
/// given. A plain run cannot tell.
#[test]
fn a_vec_rebuilt_from_a_leaked_slice_grows_past_the_borrow() {
    let bump = Bump::reserve(4096).unwrap();
    let mut vec: Vec<u8, &Bump> = Vec::with_capacity_in(16, &bump);
    vec.extend_from_slice(&[0x77u8; 16]);
    let narrowed: &mut [u8] = vec.leak();
    // SAFETY: the pointer, length, capacity and allocator are those of the leaked vec.
    let mut rebuilt = unsafe { Vec::from_raw_parts_in(narrowed.as_mut_ptr(), 16, 16, &bump) };
    rebuilt.push(0x88);
    assert_eq!(rebuilt[..16], [0x77u8; 16]);
    assert_eq!(rebuilt[16], 0x88);
}

/// The shrink counterpart, the block grows again after it.
#[test]
fn a_shrunk_block_can_grow_back() {
    let bump = Bump::reserve(4096).unwrap();
    let mut vec: Vec<u8, &Bump> = Vec::with_capacity_in(64, &bump);
    vec.extend_from_slice(&[0x11u8; 16]);
    let boxed: Box<[u8], &Bump> = vec.into_boxed_slice();
    assert_eq!(bump.len(), 16);
    let mut vec_again = boxed.into_vec();
    vec_again.extend_from_slice(&[0x22u8; 48]);
    assert_eq!(vec_again[..16], [0x11u8; 16]);
    assert_eq!(vec_again[16..], [0x22u8; 48]);
    assert_eq!(bump.len(), vec_again.capacity());
}

#[test]
fn allocator_grow_from_mut_slice_reborrow() {
    let bump = Bump::reserve(4096).unwrap();
    let old_layout = Layout::from_size_align(16, 8).unwrap();
    let new_layout = Layout::from_size_align(32, 8).unwrap();
    let mut block = (&bump).allocate(old_layout).unwrap();
    // SAFETY: `block` is live and exclusively owned.
    let raw_from_mut = unsafe {
        let slice: &mut [u8] = block.as_mut();
        slice.fill(0x44);
        NonNull::new(slice.as_mut_ptr()).unwrap()
    };
    // SAFETY: `raw_from_mut` denotes the block allocated with `old_layout`.
    let grown = unsafe { (&bump).grow(raw_from_mut, old_layout, new_layout) }.unwrap();
    // SAFETY: `grown` is a live 32-byte allocation.
    let full = unsafe { core::slice::from_raw_parts_mut(grown.cast::<u8>().as_ptr(), 32) };
    assert!(full[..16].iter().all(|byte| *byte == 0x44));
    full[16..32].fill(0x55);
    assert!(full[16..32].iter().all(|byte| *byte == 0x55));
    // SAFETY: `grown` matches `new_layout`.
    unsafe { (&bump).deallocate(grown.cast(), new_layout) };
}

#[test]
fn alloc_slice_of_a_zero_sized_type_neither_loops_nor_moves_the_cursor() {
    #[derive(Clone, Copy)]
    #[repr(align(8192))]
    struct AlignedZst;

    let bump = Bump::reserve(4096).unwrap();
    // Off every alignment, so padding for one would show at any base address.
    bump.alloc_bytes(1).unwrap();
    let units = bump.alloc_slice(usize::MAX, ()).unwrap();
    assert_eq!(units.len(), usize::MAX);
    assert_eq!(bump.len(), 1);
    let aligned = bump.alloc_slice(16, AlignedZst).unwrap();
    assert_eq!(aligned.len(), 16);
    assert_eq!(aligned.as_ptr().addr() % 8192, 0);
    assert_eq!(bump.len(), 1);
}

#[test]
fn free_last_after_growing_zero_sized_raw_region() {
    let bump = Bump::reserve(4096).unwrap();
    let first = bump.alloc_raw(16, 1).unwrap();
    let second = bump.alloc_raw(0, 1).unwrap();
    assert_eq!(bump.grow_last(second.as_ptr(), 0, 16), Some(second));
    assert_eq!(bump.len(), 32);
    // SAFETY: `second` began at offset 16 and grew to 16 bytes; caller owns it exclusively.
    let freed = unsafe { bump.free_last(second.as_ptr(), 16) };
    assert!(freed);
    assert_eq!(bump.len(), 16);
    // SAFETY: `first` is now the newest region and is not used again.
    assert!(unsafe { bump.free_last(first.as_ptr(), 16) });
    assert_eq!(bump.len(), 0);
}

#[test]
fn zero_len_mut_slice_survives_subsequent_allocation() {
    let bump = Bump::reserve(4096).unwrap();
    let empty = bump.alloc_bytes(0).unwrap();
    let data = bump.alloc_bytes(16).unwrap();
    data.fill(0x5a);
    assert_eq!(empty.len(), 0);
    assert!(data.iter().all(|byte| *byte == 0x5a));
}

#[test]
fn zeroed_blocks_clear_reused_bytes_and_grow_in_place() {
    let mut bump = Bump::reserve(4096).unwrap();
    bump.alloc_bytes(48).unwrap().fill(0xff);
    bump.reset();
    let [small, middle, large] = [16, 40, 64].map(|size| Layout::from_size_align(size, 8).unwrap());
    let read = |block: NonNull<[u8]>| {
        // SAFETY: the block is live and every byte of it is initialized.
        unsafe { block.as_ref() }.to_vec()
    };
    let first = (&bump).allocate_zeroed(small).unwrap();
    assert_eq!(read(first), [0; 16]);
    // SAFETY: the block is 16 bytes long.
    unsafe { first.cast::<u8>().as_ptr().write_bytes(7, 16) };
    // SAFETY: the block is live with `small`.
    let grown = unsafe { (&bump).grow_zeroed(first.cast(), small, middle) }.unwrap();
    assert_eq!(grown.cast::<u8>(), first.cast(), "the newest block moved");
    assert_eq!(bump.len(), 40);
    // Past the 48 dirty bytes too.
    // SAFETY: the block is live with `middle`.
    let grown = unsafe { (&bump).grow_zeroed(grown.cast(), middle, large) }.unwrap();
    assert_eq!(bump.len(), 64);
    assert_eq!(read(grown)[..16], [7; 16]);
    assert_eq!(read(grown)[16..], [0; 48]);
    // An older block moves, with its bytes.
    bump.alloc_bytes(1).unwrap();
    let wide = Layout::from_size_align(128, 8).unwrap();
    // SAFETY: the block is live with `large`.
    let moved = unsafe { (&bump).grow_zeroed(grown.cast(), large, wide) }.unwrap();
    assert_ne!(moved.cast::<u8>(), grown.cast());
    assert_eq!(read(moved)[..16], [7; 16]);
    assert_eq!(read(moved)[16..], [0; 112]);
}

#[test]
fn arena_alloc_zero_len_at_full_capacity() {
    let mut arena = Arena::reserve(4096).unwrap();
    let cap = arena.capacity();
    let full = arena.alloc(cap, 1).unwrap();
    assert_eq!(full.len, cap);
    let tail = arena.alloc(0, 1).unwrap();
    assert_eq!(tail.at, cap);
    assert_eq!(tail.len, 0);
    assert_eq!(arena.bytes(tail), b"");
    assert_eq!(arena.bytes_mut(tail), b"");
}

#[test]
fn non_power_of_two_alignment_returns_bad_align() {
    let mut arena = Arena::reserve(4096).unwrap();
    let bump = Bump::reserve(4096).unwrap();
    arena.push_bytes(b"abc").unwrap();
    bump.alloc_bytes(3).unwrap();
    for bad in [0usize, 3, 5, 6, 12, usize::MAX] {
        assert_eq!(arena.alloc(8, bad), Err(ArenaError::BadAlign(bad)));
        assert_eq!(bump.alloc_raw(8, bad), Err(ArenaError::BadAlign(bad)));
    }
    assert_eq!(arena.len(), 3);
    assert_eq!(bump.len(), 3);
    assert_eq!(
        ArenaError::BadAlign(6).to_string(),
        "alignment 6 is not a power of two"
    );
}
