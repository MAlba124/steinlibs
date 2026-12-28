//! Strings in, dense ids out, each distinct string stored once.
//!
//! Ids are assigned in first-sight order, independent of table layout.

use crate::{Arena, ArenaError, MAX_RESERVATION, Span};

/// Marks an empty probe slot. Also the id ceiling.
const EMPTY: u32 = u32::MAX;

/// Strings in, dense `u32` ids out in first-sight order, each distinct string stored once
/// in an [`Arena`]. Ids are never reused and a string keeps its id for the interner's life.
pub struct Interner {
    bytes: Arena,
    /// Indexed by id.
    spans: Vec<Span>,
    /// Open-addressed probe table of ids, power of two length.
    table: Vec<u32>,
    /// Indexed by id, so a rehash never re-reads the bytes.
    hashes: Vec<u64>,
}

const _: () = assert!(
    Interner::DEFAULT_CAP > 0
        && Interner::DEFAULT_CAP <= MAX_RESERVATION
        && Interner::DEFAULT_CAP <= crate::DEFAULT_CAP
);

impl Interner {
    /// Address space [`Interner::new`] reserves. 1 GiB on 64-bit, 64 MiB on 32-bit where the
    /// whole process has 2 to 4 GiB. Reserved, not committed. Small under Miri, which commits
    /// all of it.
    pub const DEFAULT_CAP: usize = if cfg!(miri) {
        1 << 20
    } else if cfg!(target_pointer_width = "64") {
        1 << 30
    } else {
        64 << 20
    };

    /// An interner whose byte arena reserves `cap`.
    pub fn reserve(cap: usize) -> Result<Interner, ArenaError> {
        Ok(Interner {
            bytes: Arena::reserve(cap)?,
            spans: Vec::new(),
            table: vec![EMPTY; 64],
            hashes: Vec::new(),
        })
    }

    /// [`Interner::reserve`] at [`Interner::DEFAULT_CAP`].
    pub fn new() -> Result<Interner, ArenaError> {
        Interner::reserve(Interner::DEFAULT_CAP)
    }

    /// Distinct strings held, also the next id.
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// Whether no string is interned.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// The id for `s`, interned on first sight.
    pub fn intern(&mut self, s: &str) -> Result<u32, ArenaError> {
        let h = hash(s.as_bytes());
        let (at, found) = self.probe(s, h);
        if let Some(id) = found {
            return Ok(id);
        }
        if self.spans.len() as u32 >= EMPTY {
            return Err(ArenaError::Full {
                asked: s.len(),
                left: 0,
            });
        }
        let id = self.spans.len() as u32;
        let span = self.bytes.push_bytes(s.as_bytes())?;
        self.spans.push(span);
        self.hashes.push(h);
        self.table[at] = id;
        self.maybe_grow();
        Ok(id)
    }

    /// Unknown ids read empty.
    pub fn get(&self, id: u32) -> &str {
        // SAFETY: every span was pushed from a `&str` and nothing writes the arena after.
        unsafe { core::str::from_utf8_unchecked(self.held(id)) }
    }

    #[inline]
    fn held(&self, id: u32) -> &[u8] {
        self.spans
            .get(id as usize)
            .map_or(&[], |span| self.bytes.bytes(*span))
    }

    /// Slot of `s` with its id, or the empty slot to fill.
    fn probe(&self, s: &str, h: u64) -> (usize, Option<u32>) {
        let mask = self.table.len() - 1;
        let mut at = (h as usize) & mask;
        loop {
            match self.table[at] {
                EMPTY => return (at, None),
                id if self.hashes[id as usize] == h && self.held(id) == s.as_bytes() => {
                    return (at, Some(id));
                }
                _ => at = (at + 1) & mask,
            }
        }
    }

    /// Keep the table under two-thirds full.
    fn maybe_grow(&mut self) {
        if self.spans.len() * 3 < self.table.len() * 2 {
            return;
        }
        let cap = self.table.len() * 2;
        let mask = cap - 1;
        let mut table = vec![EMPTY; cap];
        for (id, h) in self.hashes.iter().enumerate() {
            let at = free_slot(&table, mask, *h);
            table[at] = id as u32;
        }
        self.table = table;
    }
}

/// The first empty slot on `h`'s probe path.
fn free_slot(table: &[u32], mask: usize, h: u64) -> usize {
    let mut at = (h as usize) & mask;
    while table[at] != EMPTY {
        at = (at + 1) & mask;
    }
    at
}

/// Eight bytes a step. Not keyed, so whoever picks the strings can still make them collide.
fn hash(bytes: &[u8]) -> u64 {
    let (words, rest) = bytes.as_chunks::<8>();
    let mut state = start(bytes.len());
    for word in words {
        state = step(state, u64::from_le_bytes(*word));
    }
    // At most seven bytes are left, their count goes in the eighth. Gathered in a register,
    // as a word loaded right after narrower stores stalls.
    let mut last = 0;
    for byte in rest.iter().rev() {
        last = last << 8 | u64::from(*byte);
    }
    step(state, last | (rest.len() as u64) << 56)
}

#[inline]
fn start(len: usize) -> u64 {
    0x9e37_79b9_7f4a_7c15 ^ len as u64
}

/// A folded multiply. It is zero for a `word` equal to `state`, so the state is kept in.
#[inline]
fn step(state: u64, word: u64) -> u64 {
    let wide = u128::from(state ^ word) * 0xd6e8_feb8_6659_fd93;
    state ^ wide as u64 ^ (wide >> 64) as u64
}

#[cfg(test)]
mod tests;
