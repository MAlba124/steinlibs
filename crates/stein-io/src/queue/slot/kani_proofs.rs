//! Where the kernel's tables lie in their mapping, for any size a caller asks.

use super::*;

const PAGE: usize = 4096;
/// Pages a mapping may start past an address aligned for every ring page size.
const SLACK_PAGES: usize = 64;

/// Whether the last mapping asked for was made. Kani runs one thread.
static mut MADE: bool = false;

/// A mapping at any page, not touched, or a refusal.
fn map_anywhere(bytes: usize) -> Result<*mut u8, ArenaError> {
    let pages: usize = kani::any();
    kani::assume(pages < SLACK_PAGES);
    if kani::any() || bytes > 1 << 46 {
        return Err(ArenaError::Map(libc::ENOMEM));
    }
    let Ok(layout) = core::alloc::Layout::from_size_align(bytes + pages * PAGE, PAGE) else {
        return Err(ArenaError::Map(libc::ENOMEM));
    };
    // SAFETY: one thread. The size is not zero, and the start stays inside its allocation.
    unsafe { MADE = true };
    Ok(unsafe { std::alloc::alloc(layout).add(pages * PAGE) })
}

unsafe fn unmap_nothing(_base: *mut u8, _bytes: usize) {}

fn page_is() -> usize {
    PAGE
}

/// One ring page size a call, so its products are by a constant.
fn reserve_with(page_bytes: usize) {
    let (ops, pages): (usize, usize) = (kani::any(), kani::any());
    let sides_fit = ops.checked_mul(size_of::<Side>());
    let rings_fit = pages.checked_mul(page_bytes);
    match reserve_kernel(ops, pages, page_bytes) {
        Ok(tables) => {
            let (base, held) = (tables.map.alloc_raw(0, 1), tables.map.capacity());
            assert!(base.is_ok());
            assert!(sides_fit.is_some() && rings_fit.is_some());
            let (Some(side_bytes), Some(ring_bytes)) = (sides_fit, rings_fit) else {
                return;
            };
            let (ring_start, ring_end) = (
                tables.rings.at(0).addr(),
                tables.rings.at(ring_bytes).addr(),
            );
            let (side_start, side_end) = (tables.sides.at(0).addr(), tables.sides.at(ops).addr());
            assert!(ring_start.is_multiple_of(page_bytes));
            assert!(ring_end - ring_start == ring_bytes);
            // The views are as long as asked, `at` stops at their end.
            assert!(tables.rings.at(usize::MAX).addr() == ring_end);
            assert!(tables.sides.at(usize::MAX).addr() == side_end);
            assert!(side_start.is_multiple_of(align_of::<Side>()));
            assert!(side_end - side_start == side_bytes);
            // Rings first, sides after, both inside the mapping.
            assert!(ring_end <= side_start);
            let used = tables.map.len();
            assert!(used <= held);
            if let Ok(end) = base {
                assert!(side_end == end.as_ptr().addr());
                assert!(ring_start >= end.as_ptr().addr() - used);
            }
            kani::cover!(pages > 0 && ops > 1, "rings and sides");
            kani::cover!(pages == 0, "a queue without rings");
            kani::cover!(
                used > ring_bytes + side_bytes && pages > 0,
                "a start the rings had to be aligned past"
            );
            core::mem::forget(tables);
        }
        Err(error) => {
            // The mapping was refused or is past the address space, no room is ever missing
            // in one that was made.
            // SAFETY: one thread.
            assert!(!unsafe { MADE });
            assert!(matches!(error, IoError::Kernel(Errno::NOMEM)));
            kani::cover!(rings_fit.is_none(), "ring bytes past the address space");
            kani::cover!(sides_fit.is_none(), "side bytes past the address space");
        }
    }
}

#[kani::proof]
#[kani::stub(stein_arena::map, map_anywhere)]
#[kani::stub(stein_arena::unmap, unmap_nothing)]
#[kani::stub(stein_arena::page, page_is)]
fn slot_reserve_kernel_places_rings_and_sides_apart() {
    if kani::any() {
        reserve_with(PAGE);
    } else {
        reserve_with(1 << 16);
    }
}

#[kani::proof]
fn slot_refused_keeps_a_mapping_error_and_no_other() {
    let code: i32 = kani::any();
    let asked: usize = kani::any();
    let error = match kani::any::<u8>() {
        0 => ArenaError::Map(code),
        1 => ArenaError::BadCap(asked),
        2 => ArenaError::Full { asked, left: 0 },
        3 => ArenaError::BadAlign(asked),
        _ => ArenaError::ZeroSized,
    };
    let IoError::Kernel(errno) = refused(error) else {
        assert!(false);
        return;
    };
    let expected = match error {
        ArenaError::Map(1..4096) => code,
        ArenaError::Map(_) => libc::EIO,
        _ => libc::ENOMEM,
    };
    assert!(errno.raw_os_error() == expected);
    kani::cover!(errno == Errno::AGAIN, "over the locked memory limit");
    kani::cover!(expected == libc::EIO && code < 0, "no error code at all");
}
