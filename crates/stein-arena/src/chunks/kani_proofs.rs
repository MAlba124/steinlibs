//! [`Chunks`] against a model of one bit a chunk, each call from any state it can be in, so
//! what holds after one call holds after any number.

use super::*;

/// Chunks in two words, so runs cross from one to the next.
const WIDE: u32 = 128;

fn wide(bits: &Bits) -> u128 {
    u128::from(bits.0[0]) | u128::from(bits.0[1]) << 64
}

fn bits_of(value: u128) -> Bits {
    Bits(Box::new([value as u64, (value >> 64) as u64]))
}

/// The bits of `at..at + count`, `count` at most [`WIDE`].
fn mask(at: u32, count: u32) -> u128 {
    if count == 0 || at >= WIDE {
        return 0;
    }
    (u128::MAX >> (WIDE - count)) << at
}

fn bit(value: u128, at: u32) -> bool {
    value >> at & 1 == 1
}

#[kani::proof]
#[kani::unwind(4)]
fn chunks_bits_set_and_find_match_a_wide_word() {
    let before: u128 = kani::any();
    let mut bits = bits_of(before);
    let run = Run {
        at: kani::any(),
        count: kani::any(),
    };
    kani::assume(run.at <= WIDE && run.count <= WIDE - run.at);
    let value: bool = kani::any();
    let end = run.at + run.count;

    let found = bits.find(value, run.at, end);
    assert!(run.at <= found && found <= end);
    assert!(found == end || bit(before, found) == value);
    let probe: u32 = kani::any();
    kani::assume(probe < WIDE);
    assert!(!(run.at <= probe && probe < found) || bit(before, probe) != value);

    bits.set(run, value);
    let covered = mask(run.at, run.count);
    let expected = if value {
        before | covered
    } else {
        before & !covered
    };
    assert!(wide(&bits) == expected);

    kani::cover!(
        run.at < 64 && found > 64 && found < end,
        "found in the second word"
    );
    kani::cover!(found == end && run.count == WIDE, "nothing in two words");
    kani::cover!(run.at == 63 && run.count == 2, "a run across the words");
    kani::cover!(run.count == 0 && run.at == WIDE, "an empty run at the end");
}

/// Any state of `total` chunks whose free ones lie in `free`. A chunk that is out was
/// handed out since the last discard. Built and not assumed, so the bits outside of `free`
/// are constants to the solver.
fn any_chunks(total: u32, free: u128) -> (Chunks, u128, u128) {
    let all = mask(0, total);
    let taken = all & (kani::any::<u128>() | !free);
    let used = taken | (all & free & kani::any::<u128>());
    (chunks_with(total, taken, used), taken, used)
}

fn chunks_with(total: u32, taken: u128, used: u128) -> Chunks {
    let low = kani::any();
    kani::assume(low <= taken.trailing_ones().min(total));
    Chunks {
        low,
        base: core::ptr::null_mut(),
        chunk: 4096,
        total,
        out: taken.count_ones(),
        idle: (used & !taken).count_ones(),
        taken: bits_of(taken),
        used: bits_of(used),
        mapping: core::ptr::null_mut(),
        bytes: 0,
    }
}

/// The counts match the bits, and what is out was used.
fn well_formed(chunks: &Chunks) {
    let (taken, used) = (wide(&chunks.taken), wide(&chunks.used));
    let all = mask(0, chunks.total);
    assert!(taken & !all == 0 && used & !all == 0);
    assert!(taken & !used == 0);
    assert!(chunks.out == taken.count_ones());
    assert!(chunks.idle == (used & !taken).count_ones());
    assert!(chunks.low <= taken.trailing_ones().min(chunks.total));
}

/// Leaves the mapping alone, there is none.
unsafe fn unmap_nothing(_base: *mut u8, _bytes: usize) {}

/// Five chunks around the end of the first word, the ones that may be free.
const FIRST: u32 = 62;
const WINDOW: u32 = 5;

/// The bits of `at..at + count`, a run inside of the window.
fn in_window(at: u32, count: u32) -> u128 {
    assert!(at >= FIRST && count >= 1 && count <= FIRST + WINDOW - at);
    u128::from((u8::MAX >> (8 - count)) << (at - FIRST)) << FIRST
}

/// Free chunks lie in the window, all others are out.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(crate::unmap, unmap_nothing)]
fn chunks_take_hands_out_the_lowest_free_run() {
    let total = FIRST + WINDOW;
    let (mut chunks, taken, used) = any_chunks(total, mask(FIRST, WINDOW));
    let count: u32 = kani::any();
    let got = chunks.take(count);
    well_formed(&chunks);
    // Any other run of this length, one that starts below the window is out.
    let other: u32 = kani::any();
    let other_free = (FIRST..total).contains(&other)
        && count > 0
        && count <= total - other
        && taken & in_window(other, count) == 0;
    match got {
        Some(run) => {
            assert!(run.count == count && (FIRST..total).contains(&run.at));
            let covered = in_window(run.at, count);
            // Never what is out already.
            assert!(taken & covered == 0);
            assert!(!other_free || run.at <= other);
            assert!(wide(&chunks.taken) == taken | covered);
            assert!(wide(&chunks.used) == used | covered);
            kani::cover!(used & covered == 0, "untouched chunks");
        }
        None => {
            assert!(!other_free);
            assert!(wide(&chunks.taken) == taken && wide(&chunks.used) == used);
        }
    }
    kani::cover!(
        got == Some(Run { at: 62, count: 4 }),
        "a run across the words"
    );
    kani::cover!(
        got == Some(Run { at: 64, count: 2 }) && !bit(taken, 62),
        "past a short gap"
    );
    kani::cover!(
        got.is_none() && count == 2 && chunks.out == 64,
        "three single gaps"
    );
}

/// Any run back into any state of eight chunks, and one that starts past chunk 55 into any
/// state of 68 whose free ones lie in eight around the end of the first word.
#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(crate::unmap, unmap_nothing)]
fn chunks_give_takes_back_only_what_is_out() {
    let run = Run {
        at: kani::any(),
        count: kani::any(),
    };
    if kani::any() {
        let (chunks, taken, used) = any_chunks(8, mask(0, 8));
        give_to(chunks, taken, used, run);
    } else {
        kani::assume(run.at > 55);
        let (chunks, taken, used) = any_chunks(68, mask(60, 8));
        give_to(chunks, taken, used, run);
    }
}

fn give_to(mut chunks: Chunks, taken: u128, used: u128, run: Run) {
    let total = chunks.total;
    let discarded: bool = kani::any();
    let given = if discarded {
        let out = chunks.out;
        chunks.give_discarded(run);
        chunks.out != out
    } else {
        chunks.give(run).is_ok()
    };
    well_formed(&chunks);
    let inside = run.at <= total && run.count <= total - run.at;
    let covered = if inside { mask(run.at, run.count) } else { 0 };
    let whole = inside && taken & covered == covered;
    assert!(given == whole || (discarded && run.count == 0));
    if whole {
        assert!(wide(&chunks.taken) == taken & !covered);
        assert!(wide(&chunks.used) == if discarded { used & !covered } else { used });
        // A second time is refused.
        assert!(run.count == 0 || chunks.give(run) == Err(ArenaError::NotOut(run)));
    } else {
        assert!(wide(&chunks.taken) == taken && wide(&chunks.used) == used);
    }
    kani::cover!(
        given && run.at < 64 && run.at + run.count > 64,
        "a run across the words"
    );
    kani::cover!(
        !given && inside && taken & covered != 0,
        "a run with a free chunk in it"
    );
    kani::cover!(
        run.at.checked_add(run.count).is_none(),
        "a run past the last index"
    );
    kani::cover!(discarded && whole && run.count > 0, "given back empty");
}

/// Any state of eight chunks, and one of 68 whose idle ones lie across the words.
#[kani::proof]
#[kani::unwind(70)]
#[kani::stub(crate::unmap, unmap_nothing)]
fn chunks_take_idle_never_takes_what_is_out() {
    if kani::any() {
        let (chunks, taken, used) = any_chunks(8, mask(0, 8));
        take_idle_from(chunks, taken, used);
        return;
    }
    // Out are 61, 67 and all below 40, untouched are 66 and all in between.
    let used = mask(0, 40) | mask(61, 5) | mask(67, 1);
    let taken = mask(0, 40) | mask(61, 1) | mask(67, 1);
    take_idle_from(chunks_with(68, taken, used), taken, used);
}

fn take_idle_from(mut chunks: Chunks, taken: u128, used: u128) {
    let (keep, idle, total) = (kani::any(), chunks.idle, chunks.total);
    let got = chunks.take_idle(keep);
    well_formed(&chunks);
    assert!(wide(&chunks.used) == used);
    match got {
        Some(run) => {
            let covered = mask(run.at, run.count);
            assert!(run.count > 0 && run.at < total && run.count <= total - run.at);
            assert!(taken & covered == 0 && used & covered == covered);
            assert!(wide(&chunks.taken) == taken | covered);
            assert!(chunks.idle == idle - run.count && chunks.idle >= keep);
            // The highest idle chunk, and as many below it as may go.
            assert!((used & !taken) >> (run.at + run.count) == 0);
            let longer = run.at > 0 && bit(used & !taken, run.at - 1);
            assert!(!longer || chunks.idle == keep);
        }
        None => {
            assert!(idle <= keep);
            assert!(wide(&chunks.taken) == taken);
        }
    }
    kani::cover!(
        got == Some(Run { at: 62, count: 4 }),
        "a run across the words"
    );
    kani::cover!(
        got.is_some() && chunks.idle == keep && keep == 3,
        "cut to what is past keep"
    );
    kani::cover!(got.is_none() && idle == 0, "nothing idle");
}

/// Room for a base that is only page aligned.
const SLACK_PAGES: usize = 1 << 18;

/// A mapping at any page of the address space, not touched.
fn map_anywhere(bytes: usize) -> Result<*mut u8, ArenaError> {
    assert!(bytes > 0 && bytes.is_multiple_of(4096));
    let pages: usize = kani::any();
    kani::assume(pages < SLACK_PAGES);
    if kani::any() || bytes > 1 << 46 {
        return Err(ArenaError::Map(12));
    }
    let Ok(layout) = core::alloc::Layout::from_size_align(bytes + pages * 4096, 4096) else {
        return Err(ArenaError::Map(12));
    };
    // SAFETY: the size is not zero. It stays inside its own allocation.
    Ok(unsafe { std::alloc::alloc(layout).add(pages * 4096) })
}

fn page_is() -> usize {
    4096
}

fn no_bits(_len: u32) -> Bits {
    Bits(Box::new([]))
}

/// One chunk size a call, so the divisions are by constants.
fn reserve_at(chunk: usize) {
    let bytes: usize = kani::any();
    let size = chunk.max(4096);
    match Chunks::reserve(bytes, chunk) {
        Ok(chunks) => {
            assert!(bytes > 0);
            assert!(chunks.chunk_size() == size && chunks.total() > 0);
            assert!(chunks.out() == 0 && chunks.idle() == 0);
            let total = chunks.total() as usize;
            // Whole chunks, no fewer than asked and no spare one.
            assert!(total * size >= bytes && (total - 1) * size < bytes);
            let at: u32 = kani::any();
            let start = chunks.ptr(at);
            if at < chunks.total() {
                assert!(start.addr().is_multiple_of(size));
                let offset = start.addr() - chunks.mapping.addr();
                assert!(start.addr() >= chunks.mapping.addr());
                assert!(offset <= chunks.bytes - size);
                assert!(start.addr() - chunks.base.addr() == at as usize * size);
            } else {
                assert!(start.is_null());
            }
            kani::cover!(
                at > 0 && at == chunks.total() - 1 && chunks.base != chunks.mapping,
                "the last chunk past a skipped start"
            );
        }
        Err(error) => {
            assert!(error == ArenaError::BadCap(bytes) || error == ArenaError::Map(12));
            kani::cover!(
                error == ArenaError::BadCap(bytes) && bytes > 0,
                "too many chunks"
            );
        }
    }
}

#[kani::proof]
#[kani::stub(crate::unmap, unmap_nothing)]
#[kani::stub(crate::map, map_anywhere)]
#[kani::stub(crate::page, page_is)]
#[kani::stub(Bits::clear, no_bits)]
fn chunks_reserve_places_every_chunk_in_the_mapping() {
    match kani::any::<u8>() {
        0 => reserve_at(512),
        1 => reserve_at(1 << 16),
        _ => reserve_at(1 << 21),
    }
}
