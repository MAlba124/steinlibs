//! The seeded sweep. Inputs of random structure through random slices of
//! input and output with random flushes, at every level. The stream decodes
//! to the input, stays inside the bound, and is the same bytes however it
//! was sliced and whatever the state did before.
//!
//! ```text
//! cargo test -p stein-flate sweep                       fixed and random seeds
//! FLATE_LONG=20000 cargo test -p stein-flate sweep      that many random ones
//! FLATE_BASE=77 cargo test -p stein-flate sweep         the random ones again
//! FLATE_SEED=5 cargo test -p stein-flate one_seed       one seed
//! ```

use std::boxed::Box;
use std::eprintln;
use std::format;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::OnceLock;
use std::vec::Vec;

use super::{Cuts, FORMATS, HIGH_MOST, LEVELS, Rng, Tiny, WORDS, check, hex, pack};
use crate::deflate::{Deflater, Large, Level, Single, Small, Standard};
use crate::wrap::Format;

/// Seeds every run plays, and the random ones on top.
const FIXED: u64 = 25;
const RANDOM: u64 = 25;

fn var(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok())
}

/// The base of this run's random seeds. From `FLATE_BASE`, else from the
/// clock, one for the whole run.
fn base() -> u64 {
    static BASE: OnceLock<u64> = OnceLock::new();
    *BASE.get_or_init(|| {
        var("FLATE_BASE").unwrap_or_else(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64);
            Rng(nanos | 1).next() >> 20
        })
    })
}

/// Runs, repeats from random distances back, words, noise and bytes of a
/// small alphabet, in pieces. Mostly short, sometimes several windows.
fn input(rng: &mut Rng) -> Vec<u8> {
    let target = match rng.below(20) {
        0 => rng.below(4),
        1..=11 => rng.below(3000),
        12..=18 => rng.below(20_000),
        _ => rng.below(150_000),
    };
    let mut v = Vec::with_capacity(target + 2048);
    while v.len() < target {
        piece(rng, &mut v);
    }
    v.truncate(target);
    v
}

fn piece(rng: &mut Rng, v: &mut Vec<u8>) {
    match rng.below(5) {
        0 => {
            let b = rng.next() as u8;
            v.extend(std::iter::repeat_n(b, 1 + rng.below(600)));
        }
        1 if !v.is_empty() => {
            let from = v.len() - 1 - rng.below(v.len().min(40_000));
            for i in 0..3 + rng.below(700) {
                v.push(v[from + i]);
            }
        }
        2 => {
            for _ in 0..1 + rng.below(200) {
                v.extend_from_slice(WORDS[rng.below(16)].as_bytes());
                v.push(b' ');
            }
        }
        3 => v.extend((0..1 + rng.below(2000)).map(|_| rng.next() as u8)),
        _ => v.extend((0..1 + rng.below(2000)).map(|_| b"acgt"[rng.below(4)])),
    }
}

/// Slice sizes for one run, a byte at a time for either side now and then.
fn cuts(rng: &mut Rng, syncs: &[usize]) -> Cuts {
    let sizes = [1, 1, 7, 100, 1000, 5000, 70_000, usize::MAX];
    Cuts {
        rng: Rng(rng.next()),
        max_in: sizes[rng.below(sizes.len())],
        max_out: sizes[rng.below(sizes.len())],
        syncs: syncs.to_vec(),
        late: rng.chance(3),
    }
}

/// One input, each level, on one size of state. Twice with different
/// slices, once on a state that has a history and once on a new one.
fn play<const W: usize, const H: usize, const C: usize, const S: usize>(
    seed: u64,
    rng: &mut Rng,
    used: &mut Deflater<W, H, C, S>,
) -> usize {
    let data = input(rng);
    let format = FORMATS[rng.below(3)];
    let mut syncs: Vec<usize> = (0..rng.below(4))
        .map(|_| rng.below(data.len() + 1))
        .collect();
    syncs.sort_unstable();
    for level in LEVELS {
        // The longest chains over repetitive input take too long unoptimised.
        let data = match level {
            Level::High => &data[..data.len().min(HIGH_MOST)],
            _ => &data[..],
        };
        let syncs: Vec<usize> = syncs.iter().map(|&s| s.min(data.len())).collect();
        let what = format!("seed {seed} {level:?} {format:?} {} bytes", data.len());
        used.reset(level);
        let a = pack(used, format, data, &mut cuts(rng, &syncs));
        check::<W, H, C, S>(&what, format, data, &a);
        let mut new = Box::new(Deflater::<W, H, C, S>::new(level));
        let b = pack(&mut *new, format, data, &mut cuts(rng, &syncs));
        assert!(
            a.bytes == b.bytes,
            "{what} sliced differently gave {} and {}",
            hex(&a.bytes),
            hex(&b.bytes)
        );
        assert_eq!(a.marks, b.marks, "{what} flushed elsewhere");
    }
    data.len()
}

struct States {
    large: Box<Large>,
    standard: Box<Standard>,
    small: Box<Small>,
    single: Box<Single>,
    tiny: Box<Tiny>,
}

impl States {
    fn new() -> States {
        States {
            large: Box::new(Large::new(Level::Default)),
            standard: Box::new(Standard::new(Level::Default)),
            small: Box::new(Small::new(Level::Default)),
            single: Box::new(Single::new(Level::Default)),
            tiny: Box::new(Tiny::new(Level::Default)),
        }
    }
}

fn run(seed: u64, st: &mut States) -> usize {
    let mut rng = Rng(seed);
    match seed % 5 {
        0 => play(seed, &mut rng, &mut *st.large),
        1 => play(seed, &mut rng, &mut *st.standard),
        2 => play(seed, &mut rng, &mut *st.small),
        3 => play(seed, &mut rng, &mut *st.single),
        _ => play(seed, &mut rng, &mut *st.tiny),
    }
}

/// Run a seed, and on failure say how to play it again.
fn replay(seed: u64, st: &mut States) -> usize {
    match catch_unwind(AssertUnwindSafe(|| run(seed, st))) {
        Ok(n) => n,
        Err(e) => {
            eprintln!(
                "seed {seed} failed, replay it with: FLATE_SEED={seed} \
                 cargo test -p stein-flate one_seed -- --nocapture"
            );
            resume_unwind(e)
        }
    }
}

#[test]
fn one_seed_from_the_environment() {
    let Some(seed) = var("FLATE_SEED") else {
        return;
    };
    let n = run(seed, &mut States::new());
    eprintln!("seed {seed}, {n} bytes");
}

#[test]
fn random_inputs_through_random_slices_decode_to_the_input() {
    let (base, random) = (base(), var("FLATE_LONG").unwrap_or(RANDOM));
    eprintln!("seeds 0..{FIXED} and {random} from FLATE_BASE={base}");
    let mut st = States::new();
    let mut bytes = 0;
    for seed in (0..FIXED).chain(base..base.saturating_add(random)) {
        bytes += replay(seed, &mut st);
    }
    eprintln!("{} seeds, {bytes} bytes of input", FIXED + random);
}

/// The same seed twice is the same bytes, the property the server's
/// simulator leans on.
#[test]
fn a_seed_replays_the_same_stream() {
    for seed in [3, 11, 29] {
        let mut out = Vec::new();
        for _ in 0..2 {
            let mut rng = Rng(seed);
            let data = input(&mut rng);
            let mut d = Box::new(Standard::new(Level::Default));
            let c = &mut cuts(&mut rng, &[data.len() / 2]);
            out.push(pack(&mut *d, Format::Gzip, &data, c).bytes);
        }
        assert!(out[0] == out[1], "seed {seed} replayed differently");
    }
}
