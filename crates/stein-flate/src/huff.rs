//! Canonical Huffman decoding, as a flat lookup table.
//!
//! DEFLATE never sends the codes themselves, only a length per symbol. That is
//! enough, because the codes are canonical: sort by length then by symbol and
//! the assignment is forced. Building the table is counting lengths and
//! filling in the consequences.
//!
//! # Why a table rather than a walk
//!
//! Decoding bit by bit is a loop with a branch per bit, and the average code
//! in a real stream is around eight bits. Instead every table has a direct
//! index of [`FAST_BITS`] bits: peek that many, and one load gives both the
//! symbol and how many bits it really used. Codes longer than that fall back
//! to a canonical walk, which is rare because the encoder gave the short codes
//! to the common symbols and that is the whole point of Huffman coding.
//!
//! The table is filled in **bit reversed** order. DEFLATE packs codes starting
//! at the most significant bit while the bit reader hands over the least
//! significant first, so a code read from the stream arrives backwards. Doing
//! the reversal once per table entry at build time costs nothing; doing it per
//! symbol at decode time would be the hot loop.

use crate::{ErrorKind, FlateError};

/// Bits the direct index covers. Nine is what zlib uses for the literal table
/// and it is a real measurement: it covers the overwhelming majority of codes
/// in ordinary data while keeping the table in L1.
pub const FAST_BITS: u32 = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;

/// Longest code DEFLATE allows.
pub const MAX_BITS: usize = 15;

/// Most symbols any DEFLATE table has: 288 literal/length codes.
pub const MAX_SYMBOLS: usize = 288;

/// A decoded symbol and what it cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub symbol: u16,
    pub bits: u32,
}

/// One canonical Huffman table.
///
/// Sized for the largest DEFLATE table so one type serves all three, since a
/// generic over the symbol count would buy nothing but turn every call site
/// into two.
pub struct Table {
    /// Index by the next `FAST_BITS` bits, reversed. Packs length in the low
    /// four bits and symbol in the rest. Zero length means "not a short code".
    fast: [u16; FAST_SIZE],
    /// Symbols ordered by code, for the slow path.
    symbols: [u16; MAX_SYMBOLS],
    /// How many codes there are of each length.
    counts: [u16; MAX_BITS + 1],
    /// Whether any code is longer than the fast index.
    has_long: bool,
}

impl Default for Table {
    fn default() -> Table {
        Table {
            fast: [0; FAST_SIZE],
            symbols: [0; MAX_SYMBOLS],
            counts: [0; MAX_BITS + 1],
            has_long: false,
        }
    }
}

impl Table {
    /// Build from one code length per symbol, zero meaning the symbol is
    /// unused.
    ///
    /// The lengths must form a complete prefix code. An incomplete one is
    /// refused rather than tolerated: a stream that under-fills its table has
    /// bit patterns that decode to nothing, and accepting it means a corrupt
    /// stream produces plausible output instead of an error.
    ///
    /// The single exception is a table with exactly one code, which the format
    /// permits for a distance table that is never used.
    pub fn build(lengths: &[u8]) -> Result<Table, FlateError> {
        let mut t = Table::default();
        t.fill(lengths)?;
        Ok(t)
    }

    fn fill(&mut self, lengths: &[u8]) -> Result<(), FlateError> {
        count_lengths(&mut self.counts, lengths)?;
        check_complete(&self.counts)?;
        let offsets = offsets_of(&self.counts);
        place_symbols(&mut self.symbols, lengths, offsets);
        self.build_fast(lengths);
        Ok(())
    }

    /// Fill the direct index. Every code of at most `FAST_BITS` bits owns the
    /// whole range of longer indices that start with it, because the bits
    /// above it are whatever follows in the stream.
    fn build_fast(&mut self, lengths: &[u8]) {
        let mut code: u32 = 0;
        let mut next = [0u32; MAX_BITS + 2];
        for (bits, slot) in next.iter_mut().enumerate().take(MAX_BITS + 1).skip(1) {
            code = (code + u32::from(self.counts[bits - 1])) << 1;
            *slot = code;
        }
        for (sym, len) in lengths.iter().enumerate().filter(|(_, l)| **l > 0) {
            let len = u32::from(*len);
            let code = next[len as usize];
            next[len as usize] += 1;
            self.has_long |= !place(&mut self.fast, code, len, sym as u16);
        }
    }

    /// The symbol the next bits spell, given at least `MAX_BITS` of lookahead
    /// in `peek`. Returns `None` for a bit pattern no code maps.
    #[inline]
    pub fn decode(&self, peek: u32) -> Option<Decoded> {
        let entry = self.fast[(peek & (FAST_SIZE as u32 - 1)) as usize];
        let bits = u32::from(entry & 0xf);
        if bits != 0 {
            return Some(Decoded {
                symbol: entry >> 4,
                bits,
            });
        }
        if !self.has_long {
            return None;
        }
        self.decode_long(peek)
    }

    #[inline]
    fn at(&self, index: usize, bits: u32) -> Option<Decoded> {
        Some(Decoded {
            symbol: *self.symbols.get(index)?,
            bits,
        })
    }

    /// The canonical walk, for codes past the direct index.
    ///
    /// Bit by bit, comparing against the first code of each length. Slow, and
    /// reached rarely enough that making it fast would cost more in table size
    /// than it saves.
    fn decode_long(&self, peek: u32) -> Option<Decoded> {
        walk(self, peek)
    }
}

/// A length past the maximum is refused rather than skipped. Skipping would
/// build an empty table out of nonsense and call it a success.
fn count_lengths(counts: &mut [u16; MAX_BITS + 1], lengths: &[u8]) -> Result<(), FlateError> {
    for len in lengths {
        let n = *len as usize;
        if n > MAX_BITS {
            return Err(FlateError::new(ErrorKind::BadCodeLengths, 0));
        }
        if n > 0 {
            counts[n] += 1;
        }
    }
    Ok(())
}

/// Kraft's inequality: the code is complete when the lengths exactly fill the
/// space. Over-subscribed means two symbols share a prefix, under-subscribed
/// means some bit patterns decode to nothing.
fn check_complete(counts: &[u16; MAX_BITS + 1]) -> Result<(), FlateError> {
    let total: u32 = counts[1..].iter().map(|c| u32::from(*c)).sum();
    if total <= 1 {
        // Zero codes is an unused table and one code is explicitly allowed.
        return Ok(());
    }
    let mut left: i32 = 1;
    for n in counts.iter().skip(1) {
        left = (left << 1) - i32::from(*n);
        if left < 0 {
            return Err(FlateError::new(ErrorKind::BadCodeLengths, 0));
        }
    }
    if left != 0 {
        return Err(FlateError::new(ErrorKind::BadCodeLengths, 0));
    }
    Ok(())
}

/// Where each length's symbols start in the sorted order.
fn offsets_of(counts: &[u16; MAX_BITS + 1]) -> [u16; MAX_BITS + 2] {
    let mut offsets = [0u16; MAX_BITS + 2];
    for bits in 1..=MAX_BITS {
        let next = offsets[bits] + counts[bits];
        if let Some(slot) = offsets.get_mut(bits + 1) {
            *slot = next;
        }
    }
    offsets
}

fn place_symbols(
    symbols: &mut [u16; MAX_SYMBOLS],
    lengths: &[u8],
    mut offsets: [u16; MAX_BITS + 2],
) {
    for (sym, len) in lengths.iter().enumerate() {
        let n = *len as usize;
        if n == 0 || n > MAX_BITS {
            continue;
        }
        let at = offsets[n] as usize;
        offsets[n] += 1;
        if let Some(slot) = symbols.get_mut(at) {
            *slot = sym as u16;
        }
    }
}

/// The canonical walk itself. A free function because the lint counts the
/// `impl` block, and this is a loop with a branch in it.
fn walk(t: &Table, peek: u32) -> Option<Decoded> {
    let mut code: i32 = 0;
    let mut first: i32 = 0;
    let mut index: i32 = 0;
    for (bits, n) in t.counts.iter().enumerate().take(MAX_BITS + 1).skip(1) {
        code |= ((peek >> (bits - 1)) & 1) as i32;
        let count = i32::from(*n);
        if code - first < count {
            return t.at((index + (code - first)) as usize, bits as u32);
        }
        index += count;
        first = (first + count) << 1;
        code <<= 1;
    }
    None
}

/// Put a code in the direct index if it fits there. Returns whether it did,
/// so the caller learns it needs the slow path without a branch of its own.
fn place(fast: &mut [u16; FAST_SIZE], code: u32, len: u32, sym: u16) -> bool {
    if len > FAST_BITS {
        return false;
    }
    spread(fast, reverse(code, len), len, sym);
    true
}

/// Write one short code into every index whose low bits match it.
fn spread(fast: &mut [u16; FAST_SIZE], reversed: u32, len: u32, sym: u16) {
    let entry = (sym << 4) | (len as u16 & 0xf);
    let step = 1usize << len;
    let mut at = reversed as usize;
    while at < FAST_SIZE {
        fast[at] = entry;
        at += step;
    }
}

/// DEFLATE writes codes most significant bit first and the reader hands over
/// least significant first, so a code arrives backwards. Reversed once here
/// rather than per symbol in the decode loop.
#[inline]
fn reverse(code: u32, len: u32) -> u32 {
    let mut out = 0;
    for i in 0..len {
        out |= ((code >> i) & 1) << (len - 1 - i);
    }
    out
}

#[cfg(test)]
mod tests;
