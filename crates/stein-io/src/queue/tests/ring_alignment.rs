//! Runtime page alignment and multi-group allocation tests for provided buffer rings.

use super::*;

const PAGE_4K: usize = 4096;
const PAGE_16K: usize = 16384;
const PAGE_64K: usize = 65536;
const TEST_PAGE_SIZES: [usize; 3] = [PAGE_4K, PAGE_16K, PAGE_64K];

#[test]
fn normalize_page_size_validates_sysconf_output() {
    assert_eq!(normalize_page_size(4096), PAGE_4K);
    assert_eq!(normalize_page_size(8192), 8192);
    assert_eq!(normalize_page_size(16384), PAGE_16K);
    assert_eq!(normalize_page_size(65536), PAGE_64K);
    assert_eq!(normalize_page_size(-1), PAGE_4K);
    assert_eq!(normalize_page_size(0), PAGE_4K);
    assert_eq!(normalize_page_size(2048), PAGE_4K);
    assert_eq!(normalize_page_size(12288), PAGE_4K);
    let runtime = page_size();
    assert!(runtime >= PAGE_4K && runtime.is_power_of_two());
}

#[test]
fn ring_pages_for_matches_4k_16k_and_64k_kernels() {
    let cases = [
        (0usize, 0, 0, 0),
        (1, 1, 1, 1),
        (4, 1, 1, 1),
        (256, 1, 1, 1),
        (257, 2, 1, 1),
        (512, 2, 1, 1),
        (1024, 4, 1, 1),
        (1025, 5, 2, 1),
        (4096, 16, 4, 1),
        (4097, 17, 5, 2),
        (32768, 128, 32, 8),
    ];
    for (entries, expect_4k, expect_16k, expect_64k) in cases {
        assert_eq!(ring_pages_for(entries, PAGE_4K), expect_4k, "4K {entries}");
        assert_eq!(
            ring_pages_for(entries, PAGE_16K),
            expect_16k,
            "16K {entries}"
        );
        assert_eq!(
            ring_pages_for(entries, PAGE_64K),
            expect_64k,
            "64K {entries}"
        );
    }
}

#[test]
fn valid_ring_group_checks_runtime_page_alignment() {
    for page_bytes in TEST_PAGE_SIZES {
        assert!(valid_ring_group(page_bytes, 4, page_bytes));
        assert!(valid_ring_group(page_bytes * 3, 1 << 15, page_bytes));
        assert!(!valid_ring_group(0, 4, page_bytes));
        assert!(!valid_ring_group(page_bytes, 0, page_bytes));
        assert!(!valid_ring_group(page_bytes, 3, page_bytes));
        assert!(!valid_ring_group(page_bytes, 32769, page_bytes));
        assert!(!valid_ring_group(page_bytes + RING_ENTRY, 4, page_bytes));
        assert!(!valid_ring_group(page_bytes + 1, 4, page_bytes));
    }
    // 4 KiB-only addresses fail on 16 KiB and 64 KiB kernels.
    assert!(!valid_ring_group(PAGE_4K, 4, PAGE_16K));
    assert!(!valid_ring_group(PAGE_4K * 3, 4, PAGE_16K));
    assert!(!valid_ring_group(PAGE_16K + PAGE_4K, 4, PAGE_16K));
    assert!(!valid_ring_group(PAGE_4K, 4, PAGE_64K));
    assert!(!valid_ring_group(PAGE_16K, 4, PAGE_64K));
    assert!(!valid_ring_group(PAGE_64K + PAGE_16K, 4, PAGE_64K));
    // Invalid page sizes are rejected.
    assert!(!valid_ring_group(PAGE_4K, 4, 0));
    assert!(!valid_ring_group(PAGE_4K, 4, 2048));
    assert!(!valid_ring_group(PAGE_4K, 4, 12288));
}

#[test]
fn plan_ring_slice_lays_out_multiple_groups_per_page_size() {
    let group_entries: [u16; 4] = [4, 512, 2048, 8192];
    for page_bytes in TEST_PAGE_SIZES {
        let total_pages: usize = group_entries
            .iter()
            .map(|&entries| ring_pages_for(entries as usize, page_bytes))
            .sum();
        let mut used_pages = 0usize;
        let mut prev_end = 0usize;
        for entries in group_entries {
            let slice = plan_ring_slice(used_pages, total_pages, entries, page_bytes)
                .expect("group fits in store");
            let byte_offset = slice.page_offset * page_bytes;
            assert_eq!(slice.page_offset, used_pages);
            assert!(byte_offset.is_multiple_of(page_bytes));
            assert!(byte_offset >= prev_end);
            assert!(slice.byte_len >= entries as usize * RING_ENTRY);
            assert!(slice.byte_len.is_multiple_of(page_bytes));
            prev_end = byte_offset + slice.byte_len;
            used_pages += slice.pages;
        }
        assert_eq!(used_pages, total_pages);
        let overflow = plan_ring_slice(used_pages, total_pages, 4, page_bytes);
        assert!(matches!(
            overflow,
            Err(IoError::BadArena { bytes, buffer })
                if bytes == total_pages * page_bytes && buffer == 4 * RING_ENTRY
        ));
        let bad_entries = plan_ring_slice(0, total_pages, 3, page_bytes);
        assert!(matches!(
            bad_entries,
            Err(IoError::BadArena {
                bytes: 3,
                buffer: 0
            })
        ));
        let wrapped = plan_ring_slice(usize::MAX, total_pages, 4, page_bytes);
        assert!(matches!(wrapped, Err(IoError::BadArena { .. })));
    }
}

#[test]
fn ring_pages_are_aligned_zeroed_and_clear_of_the_sides_for_4k_16k_64k() {
    for page_bytes in TEST_PAGE_SIZES {
        for pages in [0usize, 1, 3] {
            let tables = slot::reserve_kernel(5, pages, page_bytes).expect("a mapping");
            let base = tables.rings.at(0);
            for page_index in 0..pages {
                let ptr = tables.rings.at(page_index * page_bytes);
                assert!(valid_ring_group(ptr.addr(), 4, page_bytes));
                assert_eq!(ptr.addr() - base.addr(), page_index * page_bytes);
                // SAFETY: one of the mapping's ring pages, which nothing else touches.
                let bytes = unsafe { core::slice::from_raw_parts(ptr, page_bytes) };
                assert!(bytes.iter().all(|&byte| byte == 0));
            }
            let sides = tables.sides.at(0);
            assert!(sides.is_aligned());
            assert!(sides.addr() >= base.addr() + pages * page_bytes);
            let end = tables.sides.at(5).addr();
            assert!(end <= base.addr() + tables.map.capacity());
        }
    }
}

fn add_group_rejects_misaligned_and_invalid_inputs(want: Want) {
    let page = ring_mem(1);
    let mut ring_queue = queue(want);
    let aligned = page.rings.at(0);
    let misaligned = aligned.wrapping_add(RING_ENTRY);

    // SAFETY: refused before registration due to alignment or shape checks.
    assert!(matches!(
        unsafe { ring_queue.add_group(core::ptr::null_mut(), 4) },
        Err(IoError::BadArena {
            bytes: 4,
            buffer: 0
        })
    ));
    // SAFETY: refused before registration due to misalignment.
    assert!(matches!(
        unsafe { ring_queue.add_group(misaligned.cast(), 4) },
        Err(IoError::BadArena {
            bytes: 4,
            buffer: 0
        })
    ));
    // SAFETY: refused before registration due to zero entries.
    assert!(matches!(
        unsafe { ring_queue.add_group(aligned.cast(), 0) },
        Err(IoError::BadArena {
            bytes: 0,
            buffer: 0
        })
    ));
    // SAFETY: refused before registration due to non-power-of-two entries.
    assert!(matches!(
        unsafe { ring_queue.add_group(aligned.cast(), 3) },
        Err(IoError::BadArena {
            bytes: 3,
            buffer: 0
        })
    ));
    drop(ring_queue);
    drop(page);
}

fn multi_group_store_rings_align_and_survive_into_store(want: Want) {
    let setup = Setup::new(want);
    let pages_needed = ring_pages(4) + ring_pages(512);
    let store = Owned::with_rings(8, 64, pages_needed);
    assert_eq!(store.ring_pages(), pages_needed);

    let mut first_queue = Queue::new(store, setup).expect("first queue");
    let group_one = first_queue.add_ring(4).expect("first ring");
    let group_two = first_queue.add_ring(512).expect("second ring");
    assert_ne!(group_one, group_two);
    assert!(matches!(
        first_queue.add_ring(4),
        Err(IoError::BadArena { .. })
    ));

    let returned = first_queue.into_store().expect("store returned");
    assert_eq!(returned.ring_pages(), pages_needed);

    let mut second_queue = Queue::new(returned, setup).expect("second queue");
    second_queue.add_ring(4).expect("reused first ring");
    second_queue.add_ring(512).expect("reused second ring");
}

both!(
    add_group_rejects_misaligned_and_invalid_inputs,
    multi_group_store_rings_align_and_survive_into_store,
    a_page_count_past_the_address_space_is_refused,
);

#[test]
fn ring_pages_for_is_usable_in_a_constant() {
    const PAGES: usize = ring_pages_for(1024, 4096);
    assert_eq!(PAGES, 4);
    assert_eq!(ring_pages(1024), ring_pages_for(1024, page_size()));
    // Pages smaller than an entry, and no page size at all.
    assert_eq!(ring_pages_for(3, 8), 6);
    assert_eq!(ring_pages_for(3, 0), 0);
}

/// The constructors only keep sizes, so the queue refuses them, and the store comes back.
fn a_page_count_past_the_address_space_is_refused(want: Want) {
    let page_bytes = page_size();
    // Past what a product, a pointer and the kernel's address space hold.
    let counts = [
        usize::MAX / 2,
        usize::MAX / page_bytes - 1,
        isize::MAX as usize / page_bytes - 2,
    ];
    for pages in counts {
        let refused = Queue::new(Owned::with_rings(1, 7, pages), Setup::new(want))
            .err()
            .expect("mapped the address space");
        assert!(
            matches!(refused.error, IoError::Kernel(Errno::NOMEM)),
            "{want:?} {pages} {}",
            refused.error
        );
        let store = refused.store;
        assert_eq!((store.ops, store.fds, store.pages), (1, 7, pages));
    }
}
