//! Decode tables for the hot loop, two levels with each entry a whole answer.
//!
//! ```text
//!  bits --> main[low ROOT bits] --> literal, length base + extra, end
//!                     +-- subtable --> the same, for codes past ROOT
//! ```
//!
//! [`crate::huff::Table`] answers with a symbol and leaves the caller to look
//! up what a length or distance symbol means, and walks bit by bit past its
//! direct index. Here a lookup gives the finished meaning, a literal byte or
//! a base with the count of extra bits that follow the code, so decoding a
//! length is one load and one shift. Codes longer than the root go through a
//! second table sized for the longest code under that prefix, so no code is
//! ever decoded a bit at a time.
//!
//! An entry is one `u32`.
//!
//! ```text
//!  31        16 15  13 12    9 8   6  5  4     0
//!  [   value   ][spare][extra ][kind][0][ bits ]
//! ```
//!
//! `bits` is the whole code's length, root and subtable together, and zero
//! marks a pattern no code maps. Bit 5 stays clear so the low six bits are
//! the length, and a 64 bit shift by the whole entry consumes the code. For
//! a subtable pointer `extra` is the subtable's index width and `value` its
//! offset.

use crate::huff::{MAX_BITS, MAX_SYMBOLS};
use crate::{ErrorKind, FlateError};

/// Root index widths. Eleven covers nearly every literal and length code of
/// real streams while the main table stays at 8 KiB.
pub const LIT_ROOT: u32 = 11;
pub const DIST_ROOT: u32 = 8;

/// Entries the tables have room for, root and subtables. The literal bound is
/// libdeflate's worst case for 288 symbols at root 11. The distance one is
/// kept generous, since a stream may declare 32 distance symbols.
const LIT_CAP: usize = 2342;
const DIST_CAP: usize = 1024;

pub const KIND_LIT: u32 = 0;
pub const KIND_LEN: u32 = 1;
pub const KIND_END: u32 = 2;
pub const KIND_SUB: u32 = 3;
pub const KIND_DIST: u32 = 4;
/// A pattern no code maps, or a symbol that means nothing. Zero bits, so the
/// careful loop and the distance lookups catch it by length alone.
pub const KIND_BAD: u32 = 7;
pub const BAD: u32 = entry(0, KIND_BAD, 0, 0);

/// Length codes 257 to 285: the base length and how many extra bits follow.
pub const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
pub const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Distance codes 0 to 29.
pub const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
pub const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

#[inline]
const fn entry(bits: u32, kind: u32, extra: u32, value: u32) -> u32 {
    bits | (kind << 6) | (extra << 9) | (value << 16)
}

/// The code length an entry consumes, zero for none.
#[inline]
pub const fn bits(e: u32) -> u32 {
    e & 31
}

#[inline]
pub const fn kind(e: u32) -> u32 {
    (e >> 6) & 7
}

#[inline]
pub const fn extra(e: u32) -> u32 {
    (e >> 9) & 15
}

#[inline]
pub const fn value(e: u32) -> u32 {
    e >> 16
}

/// Marks a symbol that exists in a code and means nothing.
const NONE: u32 = u32::MAX;

/// A symbol's entry less its code length, which the builder ors in.
const fn lit_result(sym: usize) -> u32 {
    match sym {
        0..=255 => entry(0, KIND_LIT, 0, sym as u32),
        256 => entry(0, KIND_END, 0, 0),
        // 286 and 287 exist in the fixed code and mean nothing.
        257..=285 => entry(
            0,
            KIND_LEN,
            LEN_EXTRA[sym - 257] as u32,
            LEN_BASE[sym - 257] as u32,
        ),
        _ => NONE,
    }
}

/// 30 and 31 exist in the fixed code and mean nothing.
const fn dist_result(sym: usize) -> u32 {
    if sym < 30 {
        entry(0, KIND_DIST, DIST_EXTRA[sym] as u32, DIST_BASE[sym] as u32)
    } else {
        NONE
    }
}

const LIT_RESULTS: [u32; MAX_SYMBOLS] = {
    let mut t = [0u32; MAX_SYMBOLS];
    let mut i = 0;
    while i < MAX_SYMBOLS {
        t[i] = lit_result(i);
        i += 1;
    }
    t
};

const DIST_RESULTS: [u32; 32] = {
    let mut t = [0u32; 32];
    let mut i = 0;
    while i < 32 {
        t[i] = dist_result(i);
        i += 1;
    }
    t
};

/// Most symbols a code may have, the literal alphabet.
const SYMS: usize = MAX_SYMBOLS;

/// One two level table, rebuilt in place for every block.
pub struct Lut<const CAP: usize, const ROOT: u32> {
    pub e: [u32; CAP],
}

pub type LitLut = Lut<LIT_CAP, LIT_ROOT>;
pub type DistLut = Lut<DIST_CAP, DIST_ROOT>;

impl LitLut {
    pub fn lit(&mut self, lengths: &[u8]) -> Result<(), FlateError> {
        self.build(lengths, &LIT_RESULTS)
    }
}

impl DistLut {
    pub fn dist(&mut self, lengths: &[u8]) -> Result<(), FlateError> {
        self.build(lengths, &DIST_RESULTS)
    }
}

/// Where the builder is in canonical order, the code length, how many codes
/// of it are left, and the current code bit reversed.
struct Walk {
    len: usize,
    left: u16,
    code: u32,
}

fn bad() -> FlateError {
    FlateError::new(ErrorKind::BadCodeLengths, 0)
}

impl<const CAP: usize, const ROOT: u32> Lut<CAP, ROOT> {
    pub const fn new() -> Self {
        Lut { e: [BAD; CAP] }
    }

    /// The entry the low bits of `acc` select. Needs [`MAX_BITS`] of real or
    /// padded lookahead.
    #[inline(always)]
    pub fn get(&self, acc: u64) -> u32 {
        let e = self.e[(acc & ((1 << ROOT) - 1)) as usize];
        if kind(e) != KIND_SUB {
            return e;
        }
        let at = value(e) as usize + ((acc >> ROOT) & ((1 << extra(e)) - 1)) as usize;
        self.e.get(at).copied().unwrap_or(BAD)
    }

    /// libdeflate's construction. Codes are handed out in canonical order,
    /// each root code is written once at its first slot, and the table
    /// doubles by copying itself every time the length grows, so the root
    /// costs a few block copies instead of a store per slot.
    fn build(&mut self, lengths: &[u8], results: &[u32]) -> Result<(), FlateError> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &l in lengths.iter().take(SYMS) {
            *counts.get_mut(usize::from(l)).ok_or_else(bad)? += 1;
        }
        counts[0] = 0;
        let total: u16 = counts.iter().sum();
        if total <= 1 {
            return self.single(lengths, results);
        }
        complete(&counts)?;
        let mut sorted = [0u16; SYMS];
        sort_by_length(lengths, &counts, &mut sorted);
        let mut syms = sorted
            .iter()
            .take(usize::from(total))
            .map(|&s| results.get(usize::from(s)).copied().unwrap_or(NONE));
        match fill_root(&mut self.e, ROOT, &counts, &mut syms)? {
            Some(w) => fill_subtables(&mut self.e, ROOT, w, &counts, &mut syms),
            None => Ok(()),
        }
    }

    /// No code or one code alone. Every other pattern decodes as nothing.
    fn single(&mut self, lengths: &[u8], results: &[u32]) -> Result<(), FlateError> {
        let root = 1usize << ROOT;
        self.e[..root].fill(BAD);
        let Some((sym, &l)) = lengths.iter().enumerate().find(|(_, l)| **l > 0) else {
            return Ok(());
        };
        let l = usize::from(l);
        let e = with_len(results.get(sym).copied(), l);
        if l <= ROOT as usize {
            self.e
                .iter_mut()
                .take(root)
                .step_by(1 << l)
                .for_each(|s| *s = e);
            return Ok(());
        }
        let sb = l - ROOT as usize;
        let sub = self.e.get_mut(root..root + (1 << sb)).ok_or_else(bad)?;
        sub.fill(BAD);
        sub[0] = e;
        self.e[0] = entry(ROOT, KIND_SUB, sb as u32, root as u32);
        Ok(())
    }
}

/// Codes up to the root width. The walk is handed on when longer codes
/// remain, None when the last code fit in the root.
fn fill_root(
    e: &mut [u32],
    root: u32,
    counts: &[u16; MAX_BITS + 1],
    syms: &mut impl Iterator<Item = u32>,
) -> Result<Option<Walk>, FlateError> {
    let root = root as usize;
    let len = counts.iter().position(|&c| c > 0).ok_or_else(bad)?;
    if len > root {
        return Err(bad());
    }
    let mut w = Walk {
        len,
        left: counts[len],
        code: 0,
    };
    let mut end = 1usize << len;
    while w.len <= root {
        *e.get_mut(w.code as usize).ok_or_else(bad)? = with_len(syms.next(), w.len);
        if w.code as usize == end - 1 {
            double_to(e, end, 1 << root);
            return Ok(None);
        }
        w.code = next_code(w.code, w.len);
        w.left -= 1;
        end = next_len(e, &mut w, counts, root, end)?;
    }
    Ok(Some(w))
}

/// Codes past the root, each root prefix pointing at a subtable just
/// wide enough for the codes under it.
fn fill_subtables(
    e: &mut [u32],
    root: u32,
    mut w: Walk,
    counts: &[u16; MAX_BITS + 1],
    syms: &mut impl Iterator<Item = u32>,
) -> Result<(), FlateError> {
    let mask = (1u32 << root) - 1;
    let mut prefix = u32::MAX;
    let (mut start, mut end) = (0usize, 1usize << root);
    loop {
        if w.code & mask != prefix {
            prefix = w.code & mask;
            (start, end) = open_subtable(e, root, &w, counts, prefix, end)?;
        }
        let v = with_len(syms.next(), w.len);
        let first = start + (w.code >> root) as usize;
        let slots = e.get_mut(first..end).ok_or_else(bad)?;
        let stride = 1usize << (w.len - root as usize);
        slots.iter_mut().step_by(stride).for_each(|s| *s = v);
        if w.code == (1 << w.len) - 1 {
            return Ok(());
        }
        w.code = next_code(w.code, w.len);
        w.left -= 1;
        next_len(e, &mut w, counts, root as usize, 0)?;
    }
}

/// Point root slot `prefix` at a subtable placed at `end`, just wide enough
/// for the codes left under that prefix. Its start and end.
fn open_subtable(
    e: &mut [u32],
    root: u32,
    w: &Walk,
    counts: &[u16; MAX_BITS + 1],
    prefix: u32,
    end: usize,
) -> Result<(usize, usize), FlateError> {
    let sb = sub_width(counts, w.len, w.left, root as usize);
    let (start, end) = (end, end + (1 << sb));
    if end > e.len() {
        return Err(bad());
    }
    *e.get_mut(prefix as usize).ok_or_else(bad)? = entry(root, KIND_SUB, sb as u32, start as u32);
    Ok((start, end))
}

/// Step past lengths with no codes left. Each step within the root doubles
/// the part of the table filled so far, whose new end comes back.
fn next_len(
    e: &mut [u32],
    w: &mut Walk,
    counts: &[u16; MAX_BITS + 1],
    root: usize,
    mut end: usize,
) -> Result<usize, FlateError> {
    while w.left == 0 {
        w.len += 1;
        if w.len <= root {
            double_to(e, end, end << 1);
            end <<= 1;
        }
        w.left = *counts.get(w.len).ok_or_else(bad)?;
    }
    Ok(end)
}

/// Copy the first `end` entries after themselves until `to` are filled.
fn double_to(e: &mut [u32], mut end: usize, to: usize) {
    while end < to && end * 2 <= e.len() {
        e.copy_within(..end, end);
        end <<= 1;
    }
}

/// A symbol's finished entry, [`BAD`] when it means nothing.
#[inline]
fn with_len(result: Option<u32>, len: usize) -> u32 {
    match result {
        Some(r) if r != NONE => r | len as u32,
        _ => BAD,
    }
}

/// The next code of `len` bits in canonical order, bit reversed. Adding one
/// to a reversed number means carrying from the top down.
#[inline]
fn next_code(code: u32, len: usize) -> u32 {
    let last = (1u32 << len) - 1;
    let bit = 1u32 << (31 - (code ^ last).leading_zeros());
    (code & (bit - 1)) | bit
}

/// How wide a subtable starting at a code of `len` bits must be so that the
/// codes left under its prefix fill it exactly.
fn sub_width(counts: &[u16; MAX_BITS + 1], len: usize, left: u16, root: usize) -> usize {
    let mut sb = len - root;
    let mut used = u32::from(left);
    while used < 1 << sb && root + sb < MAX_BITS {
        sb += 1;
        used = (used << 1) + u32::from(counts[root + sb]);
    }
    sb
}

/// Symbols grouped by code length, each group in symbol order, which is the
/// order canonical codes are handed out in.
fn sort_by_length(lengths: &[u8], counts: &[u16; MAX_BITS + 1], sorted: &mut [u16; SYMS]) {
    let mut at = [0u16; MAX_BITS + 1];
    let mut sum = 0u16;
    for (slot, &c) in at.iter_mut().zip(counts).skip(1) {
        *slot = sum;
        sum += c;
    }
    for (sym, &l) in lengths.iter().enumerate().take(SYMS) {
        if l == 0 {
            continue;
        }
        let slot = &mut at[usize::from(l)];
        if let Some(s) = sorted.get_mut(usize::from(*slot)) {
            *s = sym as u16;
        }
        *slot += 1;
    }
}

/// A complete prefix code. The one code alone case never gets here.
fn complete(counts: &[u16; MAX_BITS + 1]) -> Result<(), FlateError> {
    let mut left: i32 = 1;
    for &c in &counts[1..] {
        left = (left << 1) - i32::from(c);
        if left < 0 {
            return Err(bad());
        }
    }
    if left != 0 {
        return Err(bad());
    }
    Ok(())
}
