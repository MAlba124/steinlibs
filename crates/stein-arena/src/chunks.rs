//! One reservation split into equal chunks, handed out in runs and taken back in any order.

use crate::{ArenaError, MAX_RESERVATION, discard_pages, map, page, reservation, unmap};

/// Chunks next to each other, handed out by [`Chunks::take`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// Index of the first chunk.
    pub at: u32,
    /// Chunks in the run.
    pub count: u32,
}

/// One bit a chunk.
struct Bits(Box<[u64]>);

impl Bits {
    fn clear(len: u32) -> Bits {
        Bits(vec![0; len.div_ceil(64) as usize].into_boxed_slice())
    }

    fn set(&mut self, run: Run, value: bool) {
        let (mut at, end) = (run.at, run.at + run.count);
        while at < end {
            let bit = at % 64;
            let span = (64 - bit).min(end - at);
            let mask = (u64::MAX >> (64 - span)) << bit;
            let word = &mut self.0[(at / 64) as usize];
            *word = if value { *word | mask } else { *word & !mask };
            at += span;
        }
    }

    /// The first bit in `at..end` that is `value`, `end` when none is.
    fn find(&self, value: bool, mut at: u32, end: u32) -> u32 {
        let flip = if value { 0 } else { u64::MAX };
        while at < end {
            let rest = (self.0[(at / 64) as usize] ^ flip) >> (at % 64);
            if rest != 0 {
                return (at + rest.trailing_zeros()).min(end);
            }
            at += 64 - at % 64;
        }
        end
    }
}

/// A reservation of equal chunks. The lowest free run that fits is handed out first, so
/// chunks in use before are used again ahead of untouched ones.
///
/// Chunks are reached through raw pointers, which stay valid until this is dropped. Taking
/// and giving back make no system call, [`Chunks::discard`] is what returns memory to the
/// kernel. `Send` and `Sync`.
pub struct Chunks {
    base: *mut u8,
    chunk: usize,
    total: u32,
    out: u32,
    /// No chunk below it is free, so a take looks from here.
    low: u32,
    /// Free chunks that may hold pages.
    idle: u32,
    taken: Bits,
    /// Handed out since the last discard, so its pages may be resident.
    used: Bits,
    /// The whole mapping, more than the chunks when their alignment is past a page.
    mapping: *mut u8,
    bytes: usize,
}

// SAFETY: the mapping is exclusively owned.
unsafe impl Send for Chunks {}
// SAFETY: `&self` only reads the tables and computes addresses.
unsafe impl Sync for Chunks {}

impl Chunks {
    /// Reserve `bytes` of address space, rounded up to whole chunks of `chunk` bytes, a power
    /// of two raised to the page size. Every chunk is aligned to its size. Pages are committed
    /// on first write.
    pub fn reserve(bytes: usize, chunk: usize) -> Result<Chunks, ArenaError> {
        if !chunk.is_power_of_two() {
            return Err(ArenaError::BadAlign(chunk));
        }
        let chunk = chunk.max(page());
        let spare = if chunk > page() { chunk } else { 0 };
        let cap =
            reservation(bytes, chunk, MAX_RESERVATION - spare).ok_or(ArenaError::BadCap(bytes))?;
        // The sum of two indices stays within a u32.
        let total = u32::try_from(cap / chunk)
            .ok()
            .filter(|total| *total <= u32::MAX / 2)
            .ok_or(ArenaError::BadCap(bytes))?;
        let mapping = map(cap + spare)?;
        let skip = (mapping as usize).wrapping_neg() & (chunk - 1);
        Ok(Chunks {
            // SAFETY: `skip` is below `chunk`, 0 when nothing is spare.
            base: unsafe { mapping.add(skip) },
            chunk,
            total,
            out: 0,
            low: 0,
            idle: 0,
            taken: Bits::clear(total),
            used: Bits::clear(total),
            mapping,
            bytes: cap + spare,
        })
    }

    /// Bytes in a chunk.
    pub fn chunk_size(&self) -> usize {
        self.chunk
    }

    /// Chunks reserved.
    pub fn total(&self) -> u32 {
        self.total
    }

    /// Chunks handed out.
    pub fn out(&self) -> u32 {
        self.out
    }

    /// Free chunks that may still hold memory, what [`Chunks::discard`] can return.
    pub fn idle(&self) -> u32 {
        self.idle
    }

    /// The lowest `count` free chunks next to each other, `None` when no gap is that long or
    /// `count` is 0. A fresh or discarded chunk reads zero on Linux, any other holds its old
    /// bytes.
    pub fn take(&mut self, count: u32) -> Option<Run> {
        if count == 0 || count > self.total - self.out {
            return None;
        }
        let mut at = self.taken.find(false, self.low, self.total);
        self.low = at;
        while count <= self.total - at {
            let end = self.taken.find(true, at, at + count);
            if end == at + count {
                let run = Run { at, count };
                self.idle -= self.used_in(run);
                self.taken.set(run, true);
                self.used.set(run, true);
                self.out += count;
                return Some(run);
            }
            at = self.taken.find(false, end, self.total);
        }
        None
    }

    /// Take `run` back, whole or a part of what was handed out. [`ArenaError::NotOut`] and no
    /// change when any chunk of it is free or past the end.
    pub fn give(&mut self, run: Run) -> Result<(), ArenaError> {
        let end = run
            .at
            .checked_add(run.count)
            .filter(|end| *end <= self.total);
        if !end.is_some_and(|end| self.taken.find(false, run.at, end) == end) {
            return Err(ArenaError::NotOut(run));
        }
        self.taken.set(run, false);
        self.low = self.low.min(run.at);
        self.out -= run.count;
        self.idle += run.count;
        Ok(())
    }

    /// The first byte of chunk `at`, aligned to the chunk size. Null past the end.
    pub fn ptr(&self, at: u32) -> *mut u8 {
        if at >= self.total {
            return core::ptr::null_mut();
        }
        // SAFETY: a chunk below `total` lies in the mapping.
        unsafe { self.base.add(at as usize * self.chunk) }
    }

    /// Return the memory of idle chunks to the kernel, the highest first, until at most `keep`
    /// are idle. Returns how many went. One system call a run.
    pub fn discard(&mut self, keep: u32) -> u32 {
        let before = self.idle;
        while let Some(run) = self.take_idle(keep) {
            // SAFETY: just taken, so no one else has it, and the mapping is ours.
            unsafe { discard_run(self.ptr(run.at), self.chunk, run.count) };
            self.give_discarded(run);
        }
        before - self.idle
    }

    /// The highest run of idle chunks, cut to what is past `keep`, handed out to its caller.
    /// `None` when at most `keep` are idle.
    ///
    /// With [`discard_run`] and [`Chunks::give_discarded`] this is [`Chunks::discard`] in
    /// parts, for a caller that must not hold its lock over the system call.
    pub fn take_idle(&mut self, keep: u32) -> Option<Run> {
        let most = self.idle.checked_sub(keep).filter(|most| *most > 0)?;
        let idle_word = |word: usize| self.used.0[word] & !self.taken.0[word];
        let top = (0..self.used.0.len())
            .rev()
            .find(|word| idle_word(*word) != 0)?;
        let last = top as u32 * 64 + 63 - idle_word(top).leading_zeros();
        // Whole words down from `last`, each counted from the bit the run reached.
        let mut count = 0;
        while count < most && count <= last {
            let at = last - count;
            let (word, bit) = ((at / 64) as usize, at % 64);
            let ones = (idle_word(word) << (63 - bit)).leading_ones();
            count += ones;
            if ones <= bit {
                break;
            }
        }
        let count = count.min(most);
        let run = Run {
            at: last + 1 - count,
            count,
        };
        self.taken.set(run, true);
        self.out += count;
        self.idle -= count;
        Some(run)
    }

    /// Take back a run whose memory [`discard_run`] returned. Refused as [`Chunks::give`] does,
    /// quietly.
    pub fn give_discarded(&mut self, run: Run) {
        if self.give(run).is_ok() {
            self.used.set(run, false);
            self.idle -= run.count;
        }
    }

    fn used_in(&self, run: Run) -> u32 {
        let (mut at, end, mut count) = (run.at, run.at + run.count, 0);
        while at < end {
            let first = self.used.find(true, at, end);
            at = self.used.find(false, first, end);
            count += at - first;
        }
        count
    }
}

/// Return the memory of `count` chunks of `chunk` bytes at `start` to the kernel. They stay
/// mapped and read zero on Linux and Android, elsewhere the advice is a hint.
///
/// # Safety
///
/// `start` is the [`Chunks::ptr`] of a run of at least `count` that is out, `chunk` its
/// [`Chunks::chunk_size`]. The `Chunks` is not dropped meanwhile and nothing else reads or
/// writes the run.
pub unsafe fn discard_run(start: *mut u8, chunk: usize, count: u32) {
    // SAFETY: page aligned and inside a live mapping by the contract.
    unsafe { discard_pages(start, 0, chunk * count as usize) };
}

impl Drop for Chunks {
    fn drop(&mut self) {
        // SAFETY: the mapping `reserve` created, unmapped once.
        unsafe { unmap(self.mapping, self.bytes) };
    }
}

#[cfg(kani)]
mod kani_proofs;
