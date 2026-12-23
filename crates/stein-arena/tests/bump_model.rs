//! Seeded sequences of `Bump` calls against a model of its cursor and live regions.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_arena::{ArenaError, Bump};

mod rng;
use rng::Rng;

const ALIGNS: [usize; 7] = [1, 2, 4, 8, 16, 64, 4096];
#[cfg(not(miri))]
const SEEDS: u64 = 64;
#[cfg(miri)]
const SEEDS: u64 = 2;
#[cfg(not(miri))]
const STEPS: u32 = 3000;
#[cfg(miri)]
const STEPS: u32 = 300;
/// Small, so sequences run into a full bump often.
const CAP: usize = 4 << 12;

/// Seed and step of a failing call.
type At = (u64, u32);

/// A live region, read and written only through its raw start. Empty ones are kept too.
struct Region {
    start: *mut u8,
    offset: usize,
    len: usize,
    fill: u8,
}

impl Region {
    fn end(&self) -> usize {
        self.offset + self.len
    }

    fn assert_intact(&self, at: At) {
        // SAFETY: a live region of the bump, written whole by `fill_all`.
        let bytes = unsafe { core::slice::from_raw_parts(self.start, self.len) };
        assert!(
            bytes.iter().all(|byte| *byte == self.fill),
            "{at:?} region at {} lost its bytes",
            self.offset
        );
    }

    fn fill_all(&self) {
        // SAFETY: a live region of the bump that no other region overlaps.
        unsafe { self.start.write_bytes(self.fill, self.len) };
    }
}

struct Model {
    base: usize,
    cap: usize,
    cursor: usize,
    live: Vec<Region>,
    next_fill: u8,
}

impl Model {
    fn new(bump: &Bump) -> Model {
        Model {
            base: bump.alloc_raw(0, 1).unwrap().as_ptr().addr(),
            cap: bump.capacity(),
            cursor: 0,
            live: Vec::new(),
            next_fill: 1,
        }
    }

    /// Offset a take of `len` at `align` lands on, `None` when it does not fit.
    fn fits(&self, len: usize, align: usize) -> Option<usize> {
        let aligned = (self.base + self.cursor).next_multiple_of(align) - self.base;
        let end = aligned.checked_add(len)?;
        (end <= self.cap).then_some(aligned)
    }

    /// Record a region the bump handed out at `start`, where the model says it lands.
    fn handed_out(&mut self, start: *mut u8, len: usize, align: usize, at: At) {
        let offset = start.addr() - self.base;
        assert_eq!(
            Some(offset),
            self.fits(len, align),
            "{at:?} landed elsewhere"
        );
        assert!(
            self.live
                .iter()
                .all(|region| region.len == 0 || region.end() <= offset),
            "{at:?} overlaps a live region"
        );
        self.cursor = offset + len;
        let region = Region {
            start,
            offset,
            len,
            fill: self.next_fill,
        };
        self.next_fill = self.next_fill.wrapping_add(1).max(1);
        region.fill_all();
        self.live.push(region);
    }

    fn refused(&self, result: ArenaError, len: usize, align: usize, at: At) {
        assert!(
            matches!(result, ArenaError::Full { .. }),
            "{at:?} {result:?}"
        );
        assert_eq!(self.fits(len, align), None, "{at:?} refused room that fits");
    }

    fn assert_all_intact(&self, at: At) {
        for region in &self.live {
            region.assert_intact(at);
        }
    }

    fn random_region(&self, rng: &mut Rng) -> Option<usize> {
        (!self.live.is_empty()).then(|| rng.below(self.live.len() as u64) as usize)
    }

    /// Below `typical` mostly, else one byte under, at or over the room left.
    fn length(&self, rng: &mut Rng, typical: u64) -> usize {
        if rng.below(8) > 0 {
            return rng.below(typical) as usize;
        }
        (self.cap - self.cursor + rng.below(3) as usize).saturating_sub(1)
    }
}

fn alloc_raw(bump: &Bump, model: &mut Model, rng: &mut Rng, at: At) {
    let len = model.length(rng, 300);
    let align = ALIGNS[rng.below(ALIGNS.len() as u64) as usize];
    match bump.alloc_raw(len, align) {
        Ok(start) => model.handed_out(start.as_ptr(), len, align, at),
        Err(error) => model.refused(error, len, align, at),
    }
}

fn alloc_bytes(bump: &Bump, model: &mut Model, rng: &mut Rng, at: At) {
    let len = model.length(rng, 300);
    match bump.alloc_bytes(len) {
        Ok(bytes) => {
            assert!(bytes.iter().all(|byte| *byte == 0), "{at:?} bytes not zero");
            model.handed_out(bytes.as_mut_ptr(), len, 1, at);
        }
        Err(error) => model.refused(error, len, 1, at),
    }
}

fn zeroed(bump: &Bump, model: &mut Model, rng: &mut Rng, at: At) {
    let count = rng.below(80) as usize;
    match bump.zeroed::<u32>(count) {
        Ok(words) => {
            assert!(words.iter().all(|word| *word == 0), "{at:?} words not zero");
            model.handed_out(words.as_mut_ptr().cast(), count * 4, 4, at);
        }
        Err(error) => model.refused(error, count * 4, 4, at),
    }
}

fn alloc_slice(bump: &Bump, model: &mut Model, rng: &mut Rng, at: At) {
    let count = rng.below(120) as usize;
    let init = rng.next() as u16;
    match bump.alloc_slice(count, init) {
        Ok(halves) => {
            assert!(halves.iter().all(|half| *half == init), "{at:?} not filled");
            model.handed_out(halves.as_mut_ptr().cast(), count * 2, 2, at);
        }
        Err(error) => model.refused(error, count * 2, 2, at),
    }
}

fn grow_last(bump: &Bump, model: &mut Model, rng: &mut Rng, at: At) {
    let Some(index) = model.random_region(rng) else {
        return;
    };
    let more = model.length(rng, 200);
    let region = &model.live[index];
    let expected = region.end() == model.cursor && model.cursor + more <= model.cap;
    let grown = bump.grow_last(region.start, region.len, more);
    assert_eq!(
        grown.map(|start| start.as_ptr().addr()),
        expected.then(|| region.start.addr()),
        "{at:?} grow of the region at {}",
        region.offset
    );
    if let Some(start) = grown {
        model.cursor += more;
        let region = &mut model.live[index];
        region.start = start.as_ptr();
        region.assert_intact(at);
        region.len += more;
        region.fill_all();
    }
}

fn free_last(bump: &Bump, model: &mut Model, rng: &mut Rng, at: At) {
    let Some(index) = model.random_region(rng) else {
        return;
    };
    let region = model.live.remove(index);
    region.assert_intact(at);
    let expected = region.end() == model.cursor;
    // SAFETY: the exact current length of a region of this bump, never touched again.
    let freed = unsafe { bump.free_last(region.start, region.len) };
    assert_eq!(
        freed, expected,
        "{at:?} free of the region at {}",
        region.offset
    );
    if freed {
        model.cursor = region.offset;
    }
}

#[test]
fn seeded_sequences_keep_the_cursor_regions_and_zeroing_of_the_model() {
    for seed in 1..=SEEDS {
        let mut bump = Bump::reserve(CAP).unwrap();
        let mut model = Model::new(&bump);
        let mut rng = Rng::seeded(seed);
        for step in 0..STEPS {
            let at = (seed, step);
            match rng.below(16) {
                0..=2 => alloc_raw(&bump, &mut model, &mut rng, at),
                3..=4 => alloc_bytes(&bump, &mut model, &mut rng, at),
                5..=6 => zeroed(&bump, &mut model, &mut rng, at),
                7..=8 => alloc_slice(&bump, &mut model, &mut rng, at),
                9..=11 => grow_last(&bump, &mut model, &mut rng, at),
                12..=14 => free_last(&bump, &mut model, &mut rng, at),
                _ => {
                    model.assert_all_intact(at);
                    model.live.clear();
                    model.cursor = 0;
                    bump.reset();
                }
            }
            assert_eq!(bump.len(), model.cursor, "{at:?} cursor");
        }
        model.assert_all_intact((seed, STEPS));
    }
}
