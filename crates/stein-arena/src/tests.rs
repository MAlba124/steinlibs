#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

#[test]
fn round_up_matches_the_divide_and_stops_at_the_top() {
    for to in [1usize, 2, 8, 64, 4096, 1 << 20] {
        for v in [
            0usize,
            1,
            3,
            7,
            8,
            9,
            4095,
            4096,
            4097,
            123_456_789,
            usize::MAX - 4096,
        ] {
            let m = v % to;
            let want = if m == 0 {
                Some(v)
            } else {
                v.checked_add(to - m)
            };
            assert_eq!(round_up(v, to), want, "{v} to {to}");
        }
        assert_eq!(
            round_up(usize::MAX - (to - 1), to),
            Some(usize::MAX - (to - 1))
        );
        if to > 1 {
            assert_eq!(round_up(usize::MAX, to), None);
            assert_eq!(round_up(usize::MAX - (to - 2), to), None);
        }
    }
    assert_eq!(round_up(usize::MAX, 1), Some(usize::MAX));
}

#[test]
fn a_default_reservation_is_cheap_and_usable() {
    let mut a = Arena::new().expect("reserve");
    assert_eq!(a.capacity(), DEFAULT_CAP);
    assert!(a.is_empty());
    let s = a.push_bytes(b"hello").expect("alloc");
    assert_eq!(a.bytes(s), b"hello");
}

#[test]
fn allocations_respect_alignment() {
    let mut a = Arena::reserve(1 << 20).expect("reserve");
    a.push_bytes(b"x").expect("one byte");
    let s = a.alloc(16, 8).expect("aligned");
    assert_eq!(s.at % 8, 0);
    let s = a.alloc(1, 64).expect("aligned");
    assert_eq!(s.at % 64, 0);
}

#[test]
fn the_capacity_is_a_real_ceiling() {
    let mut a = Arena::reserve(1 << 16).expect("reserve");
    let cap = a.capacity();
    a.alloc(cap - 8, 1).expect("almost all of it");
    let e = a.alloc(64, 1);
    assert!(
        matches!(e, Err(ArenaError::Full { asked: 64, .. })),
        "{e:?}"
    );
    a.alloc(8, 1).expect("the tail is still usable");
}

#[test]
fn spans_survive_later_allocations() {
    let mut a = Arena::reserve(1 << 24).expect("reserve");
    let first = a.push_bytes(b"stable").expect("first");
    let count = if cfg!(miri) { 500 } else { 10_000u32 };
    for i in 0..count {
        a.push_bytes(&i.to_ne_bytes()).expect("more");
    }
    assert_eq!(a.bytes(first), b"stable", "the base moved");
}

#[test]
fn a_stale_span_reads_empty_not_wild() {
    let mut a = Arena::reserve(1 << 16).expect("reserve");
    let s = a.push_bytes(b"gone").expect("alloc");
    a.reset();
    assert_eq!(a.bytes(s), b"", "a span past the cursor leaked bytes");
    assert_eq!(
        a.bytes(Span {
            at: usize::MAX,
            len: 2
        }),
        b""
    );
}

#[test]
fn reset_reuses_the_same_addresses() {
    let mut a = Arena::reserve(1 << 20).expect("reserve");
    let s1 = a.push_bytes(b"one").expect("alloc");
    a.reset();
    let s2 = a.push_bytes(b"two").expect("alloc");
    assert_eq!(s1.at, s2.at);
    assert_eq!(a.bytes(s2), b"two");
}

#[test]
fn shrink_keeps_the_kept_prefix_readable() {
    let mut a = Arena::reserve(1 << 20).expect("reserve");
    let keep = a.push_bytes(&[7u8; 4096]).expect("head");
    a.alloc(1 << 19, 1).expect("bulk");
    a.shrink(8192);
    assert!(a.bytes(keep).iter().all(|b| *b == 7), "kept bytes changed");
    a.push_bytes(b"after").expect("still allocates");
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn room_handed_out_past_a_shrink_reads_zero_before_any_write() {
    let mut arena = Arena::reserve(1 << 20).expect("reserve");
    let page = page();
    let bulk = if cfg!(miri) { 4 * page } else { 1 << 19 };
    let head = arena.push_bytes(&[7u8; 64]).expect("head");
    arena.push_bytes(&vec![9u8; bulk]).expect("bulk");
    arena.shrink(1);
    assert_eq!(arena.len(), page, "the cursor stops at the kept page");
    let reused = arena.alloc(bulk, 1).expect("room past the kept page");
    assert!(
        arena.bytes(reused).iter().all(|byte| *byte == 0),
        "released pages still hold their old bytes"
    );
    assert!(
        arena.bytes(head).iter().all(|byte| *byte == 7),
        "kept bytes changed"
    );
}

#[test]
fn zero_capacity_is_refused() {
    assert!(matches!(Arena::reserve(0), Err(ArenaError::BadCap(0))));
}

#[cfg(target_pointer_width = "64")]
#[test]
fn a_refused_mapping_carries_the_raw_os_error() {
    let refused = Bump::reserve(1 << 62).err();
    let Some(ArenaError::Map(code)) = refused else {
        panic!("a mapping past the address space was not refused, {refused:?}");
    };
    let os_error = std::io::Error::from_raw_os_error(code);
    assert_eq!(os_error.kind(), std::io::ErrorKind::OutOfMemory);
    assert_eq!(
        ArenaError::Map(code).to_string(),
        format!("reserving the mapping failed, {os_error}")
    );
}

#[test]
fn arena_errors_are_core_errors_with_messages() {
    let full: &dyn core::error::Error = &ArenaError::Full { asked: 64, left: 8 };
    assert_eq!(full.to_string(), "arena full, 64 bytes asked, 8 left");
    assert_eq!(
        ArenaError::BadCap(0).to_string(),
        "unusable capacity 0, zero or past isize::MAX once rounded to pages"
    );
    assert_eq!(ArenaError::ZeroSized.to_string(), "zero sized element type");
}

#[test]
fn reservations_stop_at_a_32_bit_isize_max() {
    let limit = i32::MAX as usize;
    for page in [4096usize, 16384, 65536] {
        let last_page = limit + 1 - page;
        assert_eq!(reservation(last_page, page, limit), Some(last_page));
        assert_eq!(reservation(last_page - 1, page, limit), Some(last_page));
        assert_eq!(reservation(last_page + 1, page, limit), None, "page {page}");
        assert_eq!(reservation(limit, page, limit), None, "page {page}");
        assert_eq!(reservation(3 << 30, page, limit), None, "page {page}");
        assert_eq!(reservation(1, page, limit), Some(page));
        assert_eq!(reservation(0, page, limit), None);
        assert_eq!(reservation(usize::MAX, page, usize::MAX), None);
    }
}

#[test]
fn a_reservation_past_isize_max_is_a_bad_capacity() {
    let past = isize::MAX as usize + 1;
    let rounds_past = isize::MAX as usize;
    assert_eq!(Arena::reserve(past).err(), Some(ArenaError::BadCap(past)));
    assert_eq!(
        Arena::reserve(rounds_past).err(),
        Some(ArenaError::BadCap(rounds_past))
    );
    assert_eq!(Bump::reserve(past).err(), Some(ArenaError::BadCap(past)));
    assert_eq!(
        Bump::reserve(rounds_past).err(),
        Some(ArenaError::BadCap(rounds_past))
    );
    let elements = past / 8;
    assert_eq!(
        Grow::<u64>::reserve(elements).err(),
        Some(ArenaError::BadCap(elements))
    );
}
