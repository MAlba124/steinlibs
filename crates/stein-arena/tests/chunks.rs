//! `Chunks` against a plain model, and that discarded memory is gone.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_arena::chunks::discard_run;
use stein_arena::{ArenaError, Chunks, Run};

mod rng;
use rng::Rng;

const CHUNK: usize = 64 << 10;
const SEEDS: u64 = if cfg!(miri) { 2 } else { 64 };
const STEPS: u32 = if cfg!(miri) { 150 } else { 3000 };

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Fresh,
    Idle,
    Out(u8),
}

/// Writes the first and the last byte of every chunk, enough to see an overlap.
fn mark(chunks: &Chunks, run: Run, tag: u8) {
    for at in run.at..run.at + run.count {
        let start = chunks.ptr(at);
        // SAFETY: a chunk that is out, reached by this test alone.
        unsafe {
            start.write(tag);
            start.add(chunks.chunk_size() - 1).write(tag);
        }
    }
}

fn ends(chunks: &Chunks, at: u32) -> (u8, u8) {
    let start = chunks.ptr(at);
    // SAFETY: mapped and initialised, a mapping reads zero before any write.
    unsafe { (start.read(), start.add(chunks.chunk_size() - 1).read()) }
}

fn lowest_gap(model: &[State], count: u32) -> Option<u32> {
    let is_free = |state: &State| !matches!(state, State::Out(_));
    model
        .windows(count as usize)
        .position(|window| window.iter().all(is_free))
        .map(|at| at as u32)
}

fn assert_same(chunks: &Chunks, model: &[State], at_step: (u64, u32)) {
    let count = |wanted: fn(&State) -> bool| model.iter().filter(|state| wanted(state)).count();
    assert_eq!(
        chunks.out() as usize,
        count(|state| matches!(state, State::Out(_))),
        "{at_step:?}"
    );
    assert_eq!(
        chunks.idle() as usize,
        count(|state| *state == State::Idle),
        "{at_step:?}"
    );
    for (at, state) in model.iter().enumerate() {
        match state {
            State::Out(tag) => {
                assert_eq!(ends(chunks, at as u32), (*tag, *tag), "{at_step:?} {at}")
            }
            State::Fresh if cfg!(any(target_os = "linux", miri)) => {
                assert_eq!(ends(chunks, at as u32), (0, 0), "{at_step:?} {at}");
            }
            _ => {}
        }
    }
}

fn discard_in_model(model: &mut [State], keep: u32) -> u32 {
    let idle = model.iter().filter(|state| **state == State::Idle).count() as u32;
    let going = idle.saturating_sub(keep);
    let highest = model
        .iter_mut()
        .rev()
        .filter(|state| **state == State::Idle);
    highest
        .take(going as usize)
        .for_each(|state| *state = State::Fresh);
    going
}

#[test]
fn random_calls_match_a_plain_model() {
    for seed in 0..SEEDS {
        let mut rng = Rng::seeded(seed + 1);
        // Around the 64 bits of a table word.
        let total = [1, 7, 63, 64, 65, 130][(seed % 6) as usize];
        let total = if cfg!(miri) { 66 } else { total };
        let mut chunks = Chunks::reserve(total * CHUNK, CHUNK).unwrap();
        let mut model = vec![State::Fresh; total];
        let mut live: Vec<Run> = Vec::new();
        for step in 0..STEPS {
            match rng.below(16) {
                0..=7 => {
                    let most = if rng.below(8) == 0 {
                        total as u64 + 2
                    } else {
                        5
                    };
                    let count = rng.below(most) as u32;
                    let expected = lowest_gap_or_none(&model, count);
                    let got = chunks.take(count);
                    assert_eq!(
                        got.map(|run| run.at),
                        expected,
                        "{seed} {step} take {count}"
                    );
                    if let Some(run) = got {
                        let tag = rng.below(255) as u8 + 1;
                        mark(&chunks, run, tag);
                        let range = run.at as usize..(run.at + run.count) as usize;
                        model[range].fill(State::Out(tag));
                        live.push(run);
                    }
                }
                8..=13 if !live.is_empty() => {
                    let run = live.swap_remove(rng.below(live.len() as u64) as usize);
                    chunks.give(run).unwrap();
                    let range = run.at as usize..(run.at + run.count) as usize;
                    model[range].fill(State::Idle);
                    assert_eq!(chunks.give(run), Err(ArenaError::NotOut(run)));
                }
                14 => {
                    let keep = rng.below(6) as u32;
                    assert_eq!(chunks.discard(keep), discard_in_model(&mut model, keep));
                }
                _ => {}
            }
            if step % 16 == 0 {
                assert_same(&chunks, &model, (seed, step));
            }
        }
        assert_same(&chunks, &model, (seed, STEPS));
    }
}

fn lowest_gap_or_none(model: &[State], count: u32) -> Option<u32> {
    if count == 0 || count as usize > model.len() {
        return None;
    }
    lowest_gap(model, count)
}

#[test]
fn every_chunk_is_aligned_to_its_size() {
    for chunk in [4 << 10, 64 << 10, 256 << 10, 2 << 20] {
        let chunks = Chunks::reserve(3 * chunk, chunk).unwrap();
        assert_eq!(chunks.total(), 3);
        for at in 0..3 {
            assert_eq!(chunks.ptr(at) as usize % chunk, 0, "chunk {at} of {chunk}");
        }
        assert!(chunks.ptr(3).is_null());
    }
}

#[test]
fn a_part_of_a_run_can_be_given_back() {
    let mut chunks = Chunks::reserve(8 * CHUNK, CHUNK).unwrap();
    assert_eq!(chunks.take(6), Some(Run { at: 0, count: 6 }));
    chunks.give(Run { at: 2, count: 2 }).unwrap();
    assert_eq!(chunks.take(3), None, "2 free at 2 and 2 at 6");
    assert_eq!(chunks.take(2), Some(Run { at: 2, count: 2 }));
}

#[test]
fn a_run_that_is_not_all_out_is_refused_and_changes_nothing() {
    let mut chunks = Chunks::reserve(8 * CHUNK, CHUNK).unwrap();
    chunks.take(3).unwrap();
    for (at, count) in [(2, 2), (3, 1), (7, 2), (u32::MAX, 2), (9, 0)] {
        let run = Run { at, count };
        assert_eq!(chunks.give(run), Err(ArenaError::NotOut(run)));
    }
    assert_eq!((chunks.out(), chunks.idle()), (3, 0));
}

#[test]
fn a_run_taken_to_discard_is_not_handed_out_until_it_is_back() {
    let mut chunks = Chunks::reserve(4 * CHUNK, CHUNK).unwrap();
    let all = chunks.take(4).unwrap();
    mark(&chunks, all, 9);
    chunks.give(all).unwrap();
    let going = chunks.take_idle(1).unwrap();
    assert_eq!(going, Run { at: 1, count: 3 });
    assert_eq!(chunks.take(2), None);
    // SAFETY: the run is out to this test, the mapping lives.
    unsafe { discard_run(chunks.ptr(going.at), chunks.chunk_size(), going.count) };
    chunks.give_discarded(going);
    assert_eq!((chunks.out(), chunks.idle()), (0, 1));
    assert_eq!(chunks.take_idle(1), None);
    assert_eq!(chunks.take(4), Some(all));
}

#[test]
fn sizes_no_mapping_can_have_are_refused() {
    assert_eq!(Chunks::reserve(0, CHUNK).err(), Some(ArenaError::BadCap(0)));
    assert_eq!(
        Chunks::reserve(CHUNK, 3).err(),
        Some(ArenaError::BadAlign(3))
    );
    assert_eq!(
        Chunks::reserve(CHUNK, 0).err(),
        Some(ArenaError::BadAlign(0))
    );
    for bytes in [
        usize::MAX,
        isize::MAX as usize,
        isize::MAX as usize - CHUNK + 1,
    ] {
        assert_eq!(
            Chunks::reserve(bytes, CHUNK).err(),
            Some(ArenaError::BadCap(bytes))
        );
    }
}

/// Resident bytes of the chunks. By page, smaps would add mappings the kernel merged with it.
#[cfg(all(target_os = "linux", not(miri)))]
fn resident(chunks: &Chunks) -> usize {
    use std::os::unix::fs::FileExt;
    const PRESENT: u64 = 1 << 63;
    let page = rustix::param::page_size();
    let pages = chunks.total() as usize * chunks.chunk_size() / page;
    let mut entries = vec![0; pages * 8];
    let first = chunks.ptr(0) as usize / page;
    let table = std::fs::File::open("/proc/self/pagemap").unwrap();
    table.read_exact_at(&mut entries, first as u64 * 8).unwrap();
    let (entries, _) = entries.as_chunks::<8>();
    let is_present = |entry: &&[u8; 8]| u64::from_ne_bytes(**entry) & PRESENT != 0;
    entries.iter().filter(is_present).count() * page
}

#[test]
#[cfg(all(target_os = "linux", not(miri)))]
fn memory_follows_the_chunks_in_use_across_sizes() {
    let mut chunks = Chunks::reserve(256 * CHUNK, CHUNK).unwrap();
    let fill = |chunks: &Chunks, run: Run| {
        // SAFETY: the run is out to this test alone.
        unsafe {
            chunks
                .ptr(run.at)
                .write_bytes(1, run.count as usize * CHUNK)
        };
    };
    // Each size peaks at 16 chunks in turn, as frame sizes do from scene to scene.
    for count in [1, 2, 4, 8, 16] {
        let runs: Vec<Run> = (0..16 / count)
            .map(|_| chunks.take(count).unwrap())
            .collect();
        runs.iter().for_each(|run| fill(&chunks, *run));
        runs.iter().for_each(|run| chunks.give(*run).unwrap());
    }
    assert_eq!(
        resident(&chunks),
        16 * CHUNK,
        "the peak, not the sum of 5 peaks"
    );
    assert_eq!(chunks.discard(4), 12);
    assert_eq!(resident(&chunks), 4 * CHUNK);
}
