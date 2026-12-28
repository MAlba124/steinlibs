//! `&Bump` as an `Allocator`, driven through `Vec<T, &Bump>` and raw calls.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::alloc::{Allocator, Layout};

use stein_arena::Bump;

mod rng;
use rng::Rng;

#[test]
fn a_vec_grows_the_newest_block_in_place_and_its_drop_rewinds() {
    let bump = Bump::reserve(1 << 20).unwrap();
    {
        let mut squares: Vec<u64, &Bump> = Vec::new_in(&bump);
        for index in 0..500u64 {
            squares.push(index * index);
        }
        assert_eq!(squares.len(), 500);
        assert!(
            squares
                .iter()
                .enumerate()
                .all(|(index, square)| *square == (index * index) as u64)
        );
        let used = bump.len();
        assert!(used <= 512 * 8 + 64, "grew by moving, {used} bytes used");
    }
    assert_eq!(bump.len(), 0, "the newest block was not given back on drop");
}

#[test]
fn a_vec_behind_another_block_moves_and_keeps_its_data() {
    let bump = Bump::reserve(1 << 20).unwrap();
    let mut values: Vec<u32, &Bump> = Vec::with_capacity_in(4, &bump);
    values.extend_from_slice(&[1, 2, 3, 4]);
    let fence = bump.alloc_bytes(8).unwrap();
    fence.fill(9);
    values.push(5);
    assert_eq!(values.as_slice(), &[1, 2, 3, 4, 5]);
    assert!(
        fence.iter().all(|byte| *byte == 9),
        "the move overwrote a live block"
    );
}

#[test]
fn zero_sized_requests_never_reach_the_bump() {
    let bump = Bump::reserve(1 << 16).unwrap();
    let mut units: Vec<(), &Bump> = Vec::new_in(&bump);
    for _ in 0..1000 {
        units.push(());
    }
    assert_eq!(units.len(), 1000);
    let empty = (&bump)
        .allocate(Layout::from_size_align(0, 4096).unwrap())
        .unwrap();
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.cast::<u8>().as_ptr().addr() % 4096, 0);
    // SAFETY: the block came from this allocator with this layout.
    unsafe { (&bump).deallocate(empty.cast(), Layout::from_size_align(0, 4096).unwrap()) };
    assert_eq!(bump.len(), 0, "a zero sized request moved the cursor");
    let mut empty_vec: Vec<u64, &Bump> = Vec::new_in(&bump);
    empty_vec.reserve(0);
    assert_eq!(bump.len(), 0);
}

#[test]
fn blocks_are_aligned_even_above_the_page() {
    let bump = Bump::reserve(1 << 20).unwrap();
    bump.alloc_bytes(1).unwrap();
    for align in [64usize, 4096, 1 << 14, 1 << 16] {
        let layout = Layout::from_size_align(24, align).unwrap();
        let block = (&bump).allocate(layout).unwrap();
        assert_eq!(block.len(), 24, "the length is not exact");
        assert_eq!(
            block.cast::<u8>().as_ptr().addr() % align,
            0,
            "align {align}"
        );
    }
}

#[test]
fn an_in_place_grow_refuses_a_larger_alignment() {
    let bump = Bump::reserve(1 << 16).unwrap();
    bump.alloc_raw(8, 8).unwrap();
    let old = Layout::from_size_align(16, 8).unwrap();
    let block = (&bump).allocate(old).unwrap().cast::<u8>();
    assert_ne!(
        block.as_ptr().addr() % 64,
        0,
        "the test needs a block off a 64 byte line"
    );
    // SAFETY: the block holds 16 bytes and is only written through this pointer.
    unsafe {
        block
            .as_ptr()
            .copy_from_nonoverlapping([3u8; 16].as_ptr(), 16)
    };
    let new = Layout::from_size_align(32, 64).unwrap();
    // SAFETY: `block` is live with layout `old`, and `new` is not smaller.
    let grown = unsafe { (&bump).grow(block, old, new) }.unwrap();
    assert_eq!(grown.len(), 32);
    let start = grown.cast::<u8>();
    assert_eq!(
        start.as_ptr().addr() % 64,
        0,
        "kept a block below the new alignment"
    );
    // SAFETY: the first 16 bytes were copied from the old block.
    let copied = unsafe { core::slice::from_raw_parts(start.as_ptr(), 16) };
    assert_eq!(copied, &[3u8; 16]);
}

#[test]
fn only_the_newest_block_goes_back_at_its_exact_length() {
    let bump = Bump::reserve(1 << 16).unwrap();
    let layout = Layout::from_size_align(64, 8).unwrap();
    let older = (&bump).allocate(layout).unwrap();
    let after_older = bump.len();
    let newer = (&bump).allocate(layout).unwrap();
    let after_newer = bump.len();
    // SAFETY: each block came from this allocator with `layout` and is not used again.
    unsafe {
        (&bump).deallocate(older.cast(), layout);
        assert_eq!(bump.len(), after_newer, "an interior free rewound");
        (&bump).deallocate(newer.cast(), layout);
    }
    assert_eq!(bump.len(), after_older, "the newest free did not rewind");
}

#[test]
fn shrinking_the_newest_block_gives_the_rest_back() {
    let bump = Bump::reserve(1 << 16).unwrap();
    let mut values: Vec<u8, &Bump> = Vec::with_capacity_in(1000, &bump);
    values.push(7);
    values.shrink_to_fit();
    assert_eq!(bump.len(), 1);
    assert_eq!(values.as_slice(), &[7]);
    drop(values);
    assert_eq!(bump.len(), 0, "the shrunk block was not given back on drop");
}

#[test]
fn bytes_given_back_by_a_shrink_a_drop_or_a_reset_read_zero_again() {
    let mut bump = Bump::reserve(1 << 16).unwrap();
    let mut values: Vec<u8, &Bump> = Vec::with_capacity_in(1000, &bump);
    values.resize(1000, 0xff);
    values.truncate(10);
    values.shrink_to_fit();
    let after_shrink = bump.alloc_bytes(2000).unwrap();
    assert!(after_shrink.iter().all(|byte| *byte == 0), "after a shrink");

    let mut dropped: Vec<u8, &Bump> = Vec::with_capacity_in(3000, &bump);
    dropped.resize(3000, 0xff);
    drop(dropped);
    let after_drop = bump.alloc_bytes(4000).unwrap();
    assert!(after_drop.iter().all(|byte| *byte == 0), "after a drop");

    after_drop.fill(0xff);
    drop(values);
    bump.reset();
    let after_reset = bump.alloc_bytes(8000).unwrap();
    assert!(after_reset.iter().all(|byte| *byte == 0), "after a reset");
}

#[test]
fn shrinking_on_a_full_bump_works() {
    let bump = Bump::reserve(4096).unwrap();
    let capacity = bump.capacity();
    let mut older: Vec<u8, &Bump> = Vec::with_capacity_in(64, &bump);
    older.push(1);
    let mut newest: Vec<u8, &Bump> = Vec::with_capacity_in(capacity - 64, &bump);
    newest.resize(capacity - 100, 9);
    older.shrink_to_fit();
    assert_eq!(bump.len(), capacity, "an older block moved the cursor");
    let boxed = newest.into_boxed_slice();
    assert_eq!(bump.len(), capacity - 36);
    assert!(boxed.iter().all(|byte| *byte == 9));
    drop(older);
    assert_eq!(bump.len(), capacity - 36, "an older free rewound");
}

#[test]
fn a_shrink_to_nothing_or_to_a_larger_alignment_is_sound() {
    let bump = Bump::reserve(1 << 16).unwrap();
    bump.alloc_raw(8, 8).unwrap();
    let old = Layout::from_size_align(32, 8).unwrap();
    let block = (&bump).allocate(old).unwrap().cast::<u8>();
    assert_ne!(block.as_ptr().addr() % 64, 0);
    // SAFETY: the block holds 32 bytes.
    unsafe { block.as_ptr().write_bytes(5, 32) };
    let wide = Layout::from_size_align(16, 64).unwrap();
    // SAFETY: `block` is live with layout `old`, and `wide` is not larger.
    let moved = unsafe { (&bump).shrink(block, old, wide) }.unwrap();
    assert_eq!(moved.len(), 16);
    let start = moved.cast::<u8>();
    assert_eq!(start.as_ptr().addr() % 64, 0);
    // SAFETY: the shrink copied 16 bytes.
    assert_eq!(
        unsafe { core::slice::from_raw_parts(start.as_ptr(), 16) },
        &[5u8; 16]
    );
    let used = bump.len();
    let none = Layout::from_size_align(0, 4096).unwrap();
    // SAFETY: `start` is live with layout `wide`.
    let empty = unsafe { (&bump).shrink(start, wide, none) }.unwrap();
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.cast::<u8>().as_ptr().addr() % 4096, 0);
    assert_eq!(bump.len(), used - 16);
}

#[test]
fn a_spent_bump_is_an_alloc_error_not_an_abort() {
    let bump = Bump::reserve(1).unwrap();
    let capacity = bump.capacity();
    let mut bytes: Vec<u8, &Bump> = Vec::new_in(&bump);
    assert!(bytes.try_reserve_exact(capacity + 1).is_err());
    assert!(bytes.try_reserve_exact(capacity).is_ok());
    assert!(
        (&bump)
            .allocate(Layout::from_size_align(8, 8).unwrap())
            .is_err()
    );
}

const VEC_COUNT: usize = 4;

/// Interleaved vecs on one bump against plain vecs, so blocks grow in place, move and
/// go back in every order.
#[test]
fn interleaved_vecs_on_one_bump_match_plain_vecs() {
    #[cfg(not(miri))]
    let (seed_count, step_count, cap) = (64u64, 2000u32, 1 << 20);
    #[cfg(miri)]
    let (seed_count, step_count, cap) = (2u64, 150u32, 1 << 16);
    for seed in 1..=seed_count {
        let mut bump = Bump::reserve(cap).unwrap();
        let mut rng = Rng::seeded(seed);
        {
            let mut vecs: [Vec<u32, &Bump>; VEC_COUNT] =
                core::array::from_fn(|_| Vec::new_in(&bump));
            let mut models: [Vec<u32>; VEC_COUNT] = core::array::from_fn(|_| Vec::new());
            for step in 0..step_count {
                let which = rng.below(VEC_COUNT as u64) as usize;
                let (vec, model) = (&mut vecs[which], &mut models[which]);
                match rng.below(8) {
                    0..=2 => {
                        vec.push(step);
                        model.push(step);
                    }
                    3 => {
                        let run: Vec<u32> = (0..rng.below(40) as u32)
                            .map(|offset| step ^ offset)
                            .collect();
                        vec.extend_from_slice(&run);
                        model.extend_from_slice(&run);
                    }
                    4 => assert_eq!(vec.pop(), model.pop(), "seed {seed} step {step}"),
                    5 => {
                        let keep = rng.below(model.len() as u64 + 1) as usize;
                        vec.truncate(keep);
                        model.truncate(keep);
                    }
                    6 => vec.shrink_to_fit(),
                    _ => {
                        *vec = Vec::new_in(&bump);
                        model.clear();
                    }
                }
                assert_eq!(vec.as_slice(), model.as_slice(), "seed {seed} step {step}");
                assert!(bump.len() <= bump.capacity());
            }
            for (vec, model) in vecs.iter().zip(&models) {
                assert_eq!(vec.as_slice(), model.as_slice(), "seed {seed} at the end");
            }
        }
        bump.reset();
        assert!(bump.is_empty());
    }
}
