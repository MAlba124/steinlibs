//! Bump reset, and growing and freeing the newest raw region in place.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_arena::{ArenaError, Bump};

#[test]
fn reset_reuses_the_same_bytes_and_they_read_zero() {
    let mut b = Bump::reserve(1 << 20).unwrap();
    let first = b.alloc_bytes(64).unwrap();
    first.fill(0xAA);
    let addr = first.as_ptr();
    let w = b.zeroed::<u32>(16).unwrap();
    w.fill(u32::MAX);
    b.reset();
    assert!(b.is_empty());
    let again = b.alloc_bytes(64).unwrap();
    assert_eq!(again.as_ptr(), addr, "reset did not rewind");
    assert!(again.iter().all(|&x| x == 0), "reused bytes kept old data");
    let w = b.zeroed::<u32>(16).unwrap();
    assert!(w.iter().all(|&x| x == 0), "reused table kept old data");
    let s = b.alloc_slice::<u16>(8, 7).unwrap();
    assert!(s.iter().all(|&x| x == 7));
}

#[test]
fn a_region_straddling_the_old_high_water_is_zero_throughout() {
    let mut b = Bump::reserve(1 << 20).unwrap();
    b.alloc_bytes(100).unwrap().fill(0xFF);
    b.reset();
    let r = b.alloc_bytes(4096).unwrap();
    assert!(r.iter().all(|&x| x == 0));
}

#[test]
fn raw_allocations_are_aligned_and_disjoint() {
    let b = Bump::reserve(1 << 20).unwrap();
    let a = b.alloc_raw(3, 1).unwrap();
    let c = b.alloc_raw(64, 64).unwrap();
    assert_eq!(c.as_ptr().addr() % 64, 0);
    assert!(c.as_ptr().addr() >= a.as_ptr().addr() + 3);
    let z = b.alloc_raw(8, 1).unwrap();
    assert!(z.as_ptr().addr() >= c.as_ptr().addr() + 64);
}

#[test]
fn raw_zeroed_bytes_are_aligned_and_zero_over_reused_ones() {
    let mut b = Bump::reserve(1 << 20).unwrap();
    b.alloc_bytes(100).unwrap().fill(0xFF);
    b.reset();
    b.alloc_raw(3, 1).unwrap();
    let start = b.alloc_raw_zeroed(4096, 64).unwrap();
    assert_eq!(start.as_ptr().addr() % 64, 0);
    // SAFETY: just handed out, zeroed and not written since.
    let bytes = unsafe { core::slice::from_raw_parts(start.as_ptr(), 4096) };
    assert!(bytes.iter().all(|&x| x == 0));
    assert_eq!(b.alloc_raw_zeroed(1, 3), Err(ArenaError::BadAlign(3)));
}

#[test]
fn only_the_newest_region_grows_in_place() {
    let b = Bump::reserve(1 << 16).unwrap();
    let a = b.alloc_raw(16, 8).unwrap();
    assert_eq!(b.grow_last(a.as_ptr(), 16, 48), Some(a));
    assert_eq!(b.len(), a.as_ptr().addr() - base(&b) + 64);
    let c = b.alloc_raw(8, 8).unwrap();
    assert_eq!(b.grow_last(a.as_ptr(), 64, 8), None, "an older region grew");
    assert_eq!(b.grow_last(c.as_ptr(), 8, 8), Some(c));
    let left = b.capacity() - b.len();
    assert_eq!(b.grow_last(c.as_ptr(), 16, left + 1), None);
    assert_eq!(b.grow_last(c.as_ptr(), 16, left), Some(c));
    assert!(matches!(b.alloc_raw(1, 1), Err(ArenaError::Full { .. })));
}

#[test]
fn only_the_newest_region_goes_back() {
    let b = Bump::reserve(1 << 16).unwrap();
    let a = b.alloc_raw(32, 8).unwrap();
    let after_a = b.len();
    let c = b.alloc_raw(32, 8).unwrap();
    let after_c = b.len();
    // SAFETY: neither region is used again.
    unsafe {
        assert!(!b.free_last(a.as_ptr(), 32), "an interior free rewound");
        assert_eq!(b.len(), after_c);
        assert!(b.free_last(c.as_ptr(), 32));
    }
    assert_eq!(b.len(), after_a);
    let d = b.alloc_raw(32, 8).unwrap();
    assert_eq!(d, c, "the freed region was not reused");
}

#[test]
fn frees_go_back_newest_first_at_their_current_length() {
    let b = Bump::reserve(1 << 16).unwrap();
    let a = b.alloc_raw(32, 8).unwrap();
    let c = b.alloc_raw(16, 8).unwrap();
    assert_eq!(b.grow_last(c.as_ptr(), 16, 16), Some(c));
    // SAFETY: each region is the newest when freed and never used again.
    unsafe {
        assert!(
            !b.free_last(c.as_ptr(), 16),
            "the pre-growth length rewound"
        );
        assert!(b.free_last(c.as_ptr(), 32));
        assert!(b.free_last(a.as_ptr(), 32));
    }
    assert!(b.is_empty());
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "free_last")]
fn an_oversized_free_over_a_newer_region_is_caught() {
    let b = Bump::reserve(1 << 16).unwrap();
    let a = b.alloc_raw(32, 8).unwrap();
    b.alloc_raw(32, 8).unwrap();
    // SAFETY: breaks the contract on purpose, the debug check stops the rewind.
    unsafe { b.free_last(a.as_ptr(), 64) };
}

/// A zero-length region at the cursor hides nothing once the newest region grows.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "free_last")]
fn an_oversized_free_over_a_grown_region_is_caught() {
    let b = Bump::reserve(1 << 16).unwrap();
    let a = b.alloc_raw(16, 8).unwrap();
    let c = b.alloc_raw(16, 8).unwrap();
    b.alloc_raw(0, 1).unwrap();
    assert_eq!(b.grow_last(c.as_ptr(), 16, 16), Some(c));
    // SAFETY: breaks the contract on purpose, the debug check stops the rewind.
    unsafe { b.free_last(a.as_ptr(), 48) };
}

/// Miri fails this when the grown bytes are out of the returned pointer's reach.
#[test]
fn a_grown_slice_region_is_written_through_the_returned_pointer() {
    let b = Bump::reserve(1 << 16).unwrap();
    let slice = b.alloc_bytes(16).unwrap();
    slice.fill(3);
    let grown = b.grow_last(slice.as_ptr(), 16, 16).unwrap();
    // SAFETY: the region is 32 bytes now and `slice` is not used again.
    let whole = unsafe {
        grown.as_ptr().add(16).write_bytes(4, 16);
        core::slice::from_raw_parts(grown.as_ptr(), 32)
    };
    assert_eq!(whole[..16], [3; 16]);
    assert_eq!(whole[16..], [4; 16]);
}

#[test]
fn a_pointer_outside_the_mapping_is_refused() {
    let b = Bump::reserve(1 << 16).unwrap();
    b.alloc_raw(8, 8).unwrap();
    let other = [0u8; 8];
    assert_eq!(b.grow_last(other.as_ptr(), 8, 8), None);
    // SAFETY: refused, nothing is reused.
    assert!(!unsafe { b.free_last(other.as_ptr(), 8) });
    assert!(!unsafe { b.free_last(core::ptr::null(), 8) });
}

/// The mapping's base address.
fn base(b: &Bump) -> usize {
    let len = b.len();
    let p = b.alloc_raw(0, 1).unwrap().as_ptr().addr();
    p - len
}
