//! A block on its way out, what it costs each way and its bits.
//!
//! ```text
//!  symbols and counts --> stored, fixed or dynamic, the fewest bits
//!                     --> items (header) --> body (symbols) or raw bytes
//! ```
//!
//! Everything written goes through [`Bits`], which packs into a 64 bit
//! word and stores whole bytes eight at a time. When the output has fewer
//! than eight bytes left the bytes go to a spill of the same size, and
//! whatever of it does not fit waits for the next call. So no step ever
//! needs to know how much room there is, only whether the last store
//! spilled.
//!
//! The header is a list of items, a value and a bit count each, built when
//! the block is closed and written out one by one, so a header can stop
//! anywhere and go on in the next call like the symbols do.

use super::tree::{self, code_of, len_of};
use super::{Deflater, Phase};
use crate::inflate::ORDER;
use crate::inflate::Step;
use crate::lut::{DIST_BASE, DIST_EXTRA, LEN_BASE, LEN_EXTRA};

/// Literal and length symbols a block can use, 286 and 287 never occur.
pub const LITS: usize = 286;
/// Distance symbols a block can use, 30 and 31 never occur.
pub const DISTS: usize = 30;
/// The end of block symbol.
const END: usize = 256;
/// The block header, the three counts, the code length code, and a run
/// per code length at most.
const ITEMS: usize = 2 + 19 + LITS + DISTS;
/// An item that pads to the next byte instead of writing bits.
const ALIGN: u32 = 0xff << 24;

const BTYPE_STORED: u32 = 0;
const BTYPE_FIXED: u32 = 1;
const BTYPE_DYNAMIC: u32 = 2;

/// Extra bits behind the code length symbols 16, 17 and 18.
const CL_EXTRA: [u32; 19] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];

const fn item(value: u32, count: u32) -> u32 {
    value | (count << 24)
}

/// RFC 1951 3.2.6.
const FIXED_LIT_LEN: [u8; 288] = {
    let mut t = [8u8; 288];
    let mut i = 144;
    while i < 280 {
        t[i] = if i < 256 { 9 } else { 7 };
        i += 1;
    }
    t
};
const FIXED_LIT: [u32; 288] = tree::codes(&FIXED_LIT_LEN);
const FIXED_DIST: [u32; 32] = tree::codes(&[5; 32]);

/// The length symbol, less 257, of every match length less 3.
pub const LEN_SYM: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut sym = 0;
    while sym < 29 {
        let base = LEN_BASE[sym] as usize - 3;
        let mut i = 0;
        while i < (1 << LEN_EXTRA[sym]) && base + i < 256 {
            t[base + i] = sym as u8;
            i += 1;
        }
        sym += 1;
    }
    t
};

/// A distance symbol's base and, above it, its count of extra bits.
const DIST_X: [u32; 32] = {
    let mut t = [0u32; 32];
    let mut i = 0;
    while i < DISTS {
        t[i] = DIST_BASE[i] as u32 | ((DIST_EXTRA[i] as u32) << 16);
        i += 1;
    }
    t
};

/// The distance symbol of a distance from 1 to 32768. Past the first four
/// a symbol is the position of the top bit of `dist - 1` and the bit under
/// it.
#[inline(always)]
pub fn dist_code(dist: u32) -> u32 {
    let d = dist.wrapping_sub(1);
    if d < 2 {
        return d;
    }
    let top = 31 - d.leading_zeros();
    2 * top + ((d >> (top - 1)) & 1)
}

/// The bit accumulator and what did not fit the output.
#[derive(Clone, Copy)]
pub struct Bits {
    acc: u64,
    n: u32,
    spill: [u8; 8],
    held: u8,
    sent: u8,
}

impl Bits {
    pub const fn new() -> Bits {
        Bits {
            acc: 0,
            n: 0,
            spill: [0; 8],
            held: 0,
            sent: 0,
        }
    }

    /// Needs `n + count` under 64, which a [`Bits::store`] at 16 or more
    /// buffered bits keeps for anything up to 48 bits.
    #[inline(always)]
    fn put(&mut self, value: u64, count: u32) {
        self.acc |= value << self.n;
        self.n += count;
    }

    fn align(&mut self) {
        self.n = (self.n + 7) & !7;
    }

    /// Bits of the last byte in use, where the next block's header starts.
    pub fn odd(&self) -> u32 {
        self.n & 7
    }

    /// Move the whole bytes out. False when some went to the spill, which
    /// has to be drained before the next store.
    #[inline(always)]
    fn store(&mut self, out: &mut [u8], at: &mut usize) -> bool {
        let k = (self.n >> 3) as usize;
        let word = self.acc.to_le_bytes();
        let ok = match out.get_mut(*at..*at + 8) {
            Some(dst) => fast_store(dst, word, k, at),
            None => self.squeeze(word, k, out, at),
        };
        self.acc >>= 8 * k as u32;
        self.n &= 7;
        ok
    }

    #[cold]
    fn squeeze(&mut self, word: [u8; 8], k: usize, out: &mut [u8], at: &mut usize) -> bool {
        let fit = k.min(out.len().saturating_sub(*at));
        if let Some(dst) = out.get_mut(*at..*at + fit) {
            dst.copy_from_slice(&word[..fit]);
        }
        *at += fit;
        self.spill = word;
        self.sent = fit as u8;
        self.held = k as u8;
        fit == k
    }

    /// Write what an earlier store could not. True when nothing is left.
    pub fn drain(&mut self, out: &mut [u8], at: &mut usize) -> bool {
        let rest = &self.spill[usize::from(self.sent)..usize::from(self.held)];
        let fit = rest.len().min(out.len().saturating_sub(*at));
        if let Some(dst) = out.get_mut(*at..*at + fit) {
            dst.copy_from_slice(&rest[..fit]);
        }
        *at += fit;
        self.sent += fit as u8;
        self.sent == self.held
    }
}

#[inline(always)]
fn fast_store(dst: &mut [u8], word: [u8; 8], k: usize, at: &mut usize) -> bool {
    dst.copy_from_slice(&word);
    *at += k;
    true
}

/// What follows a block's items.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    Body,
    Raw,
    Scan,
    Done,
}

/// The counts of the block being gathered and the codes of the one being
/// written.
pub struct Block {
    pub lit_freq: [u32; LITS],
    /// 32 so a distance symbol indexes it without a check.
    pub dist_freq: [u32; 32],
    lit: [u32; LITS],
    /// By match length less 3, the code and the extra bits as one value.
    len: [u32; 256],
    dist: [u32; 32],
    items: [u32; ITEMS],
    n_items: usize,
    /// The next item, symbol or stored byte, by phase.
    at: usize,
    /// Symbols in the block being written.
    count: usize,
    raw_len: usize,
    after: After,
    last: bool,
}

impl Block {
    pub const fn new() -> Block {
        Block {
            lit_freq: [0; LITS],
            dist_freq: [0; 32],
            lit: [0; LITS],
            len: [0; 256],
            dist: [0; 32],
            items: [0; ITEMS],
            n_items: 0,
            at: 0,
            count: 0,
            raw_len: 0,
            after: After::Scan,
            last: false,
        }
    }

    pub fn clear(&mut self) {
        self.lit_freq.fill(0);
        self.dist_freq.fill(0);
    }

    fn start(&mut self, n_items: usize, after: After) {
        self.n_items = n_items;
        self.at = 0;
        self.after = after;
    }
}

/// Extra bits of every length and distance in the block.
fn extra_bits(b: &Block) -> u32 {
    let len = b.lit_freq[257..].iter().zip(&LEN_EXTRA);
    let dist = b.dist_freq.iter().zip(&DIST_EXTRA);
    len.chain(dist).map(|(&f, &x)| f * u32::from(x)).sum()
}

fn fixed_bits(b: &Block) -> u32 {
    let lit = b.lit_freq.iter().zip(&FIXED_LIT_LEN);
    let lit: u32 = lit.map(|(&f, &l)| f * u32::from(l)).sum();
    lit + 5 * b.dist_freq.iter().sum::<u32>()
}

fn coded_bits(b: &Block, ll: &[u8; LITS], dl: &[u8; DISTS]) -> u32 {
    let lit = b.lit_freq.iter().zip(ll);
    let dist = b.dist_freq.iter().zip(dl);
    lit.chain(dist).map(|(&f, &l)| f * u32::from(l)).sum()
}

/// Close the block gathered so far and choose how it goes out, by cost in
/// bits. It covers the window from the block's start to the scan position,
/// which stays put until the block is written, so stored is always there
/// to fall back on and no block costs more than its bytes and a header.
pub fn build<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    last: bool,
) {
    let end = d.lz.s - usize::from(d.lz.held);
    let len = end.saturating_sub(d.lz.block);
    let b = &mut d.blk;
    b.lit_freq[END] += 1;
    let extra = extra_bits(b);
    let fixed = 3 + extra + fixed_bits(b);
    let (mut ll, mut dl) = ([0u8; LITS], [0u8; DISTS]);
    tree::lengths(&b.lit_freq, 15, &mut ll);
    tree::lengths(&b.dist_freq[..DISTS], 15, &mut dl);
    let (n_items, head) = header(&ll, &dl, &mut b.items);
    let dynamic = 3 + head + extra + coded_bits(b, &ll, &dl);
    // The header's three bits, then padding to a byte, LEN and NLEN.
    let pad = 5u32.wrapping_sub(d.bits.odd()) & 7;
    let stored = 3 + pad + 32 + 8 * len as u32;
    let fin = u32::from(last);
    if stored <= fixed.min(dynamic) && len <= 0xffff {
        b.items[0] = item(fin | (BTYPE_STORED << 1), 3);
        b.items[1] = ALIGN;
        b.items[2] = item(len as u32, 16);
        b.items[3] = item(!len as u32 & 0xffff, 16);
        b.raw_len = len;
        b.start(4, After::Raw);
    } else if fixed <= dynamic {
        b.items[0] = item(fin | (BTYPE_FIXED << 1), 3);
        b.lit.copy_from_slice(&FIXED_LIT[..LITS]);
        b.dist = FIXED_DIST;
        len_table(&b.lit, &mut b.len);
        b.start(1, After::Body);
    } else {
        b.items[0] = item(fin | (BTYPE_DYNAMIC << 1), 3);
        b.lit = tree::codes(&ll);
        b.dist[..DISTS].copy_from_slice(&tree::codes(&dl));
        len_table(&b.lit, &mut b.len);
        b.start(n_items, After::Body);
    }
    b.count = d.lz.nsym;
    b.last = last;
    b.clear();
    d.raw_at = d.lz.block;
    d.lz.nsym = 0;
    d.lz.block = end;
    d.phase = Phase::Items;
}

/// A length's code with its extra bits above it, as one value to put.
fn len_table(lit: &[u32; LITS], out: &mut [u32; 256]) {
    for (l, slot) in out.iter_mut().enumerate() {
        let sym = usize::from(LEN_SYM[l]);
        let c = lit[257 + sym];
        let extra = (l + 3 - usize::from(LEN_BASE[sym])) as u32;
        let count = len_of(c) + u32::from(LEN_EXTRA[sym]);
        *slot = item(code_of(c) as u32 | (extra << len_of(c)), count);
    }
}

/// The dynamic header of RFC 1951 3.2.7 as items from the second on, the
/// first being the block's own three bits. The count of items, the first
/// included, and the header's bits.
fn header(ll: &[u8; LITS], dl: &[u8; DISTS], items: &mut [u32; ITEMS]) -> (usize, u32) {
    let hlit = ll.iter().rposition(|&l| l > 0).map_or(257, |i| i + 1);
    let hlit = hlit.max(257);
    let hdist = dl.iter().rposition(|&l| l > 0).map_or(1, |i| i + 1);
    let mut seq = [0u8; LITS + DISTS];
    seq[..hlit].copy_from_slice(&ll[..hlit]);
    seq[hlit..hlit + hdist].copy_from_slice(&dl[..hdist]);
    let mut runs = [0u16; LITS + DISTS];
    let mut freq = [0u32; 19];
    let n = run_lengths(&seq[..hlit + hdist], &mut runs, &mut freq);
    let mut cl = [0u8; 19];
    tree::lengths(&freq, 7, &mut cl);
    let codes = tree::codes(&cl);
    let hclen = ORDER.iter().rposition(|&s| cl[s] > 0).map_or(4, |i| i + 1);
    let hclen = hclen.max(4);
    let counts = (hlit - 257) | ((hdist - 1) << 5) | ((hclen - 4) << 10);
    items[1] = item(counts as u32, 14);
    let mut bits = 14 + 3 * hclen as u32;
    let mut at = 2;
    for &s in &ORDER[..hclen] {
        items[at] = item(u32::from(cl[s]), 3);
        at += 1;
    }
    for &r in &runs[..n] {
        let (sym, extra) = (usize::from(r & 0xff), u32::from(r >> 8));
        let c = codes[sym];
        let count = len_of(c) + CL_EXTRA[sym];
        items[at] = item(code_of(c) as u32 | (extra << len_of(c)), count);
        bits += count;
        at += 1;
    }
    (at, bits)
}

/// The code lengths as code length symbols, each with its extra value
/// above it, and how often each symbol is used. Greedy, a symbol takes
/// the longest run it can.
fn run_lengths(seq: &[u8], runs: &mut [u16; LITS + DISTS], freq: &mut [u32; 19]) -> usize {
    let (mut i, mut n) = (0, 0);
    while i < seq.len() {
        let v = seq[i];
        let same = seq[i..].iter().take_while(|&&x| x == v).count();
        let (sym, extra, used) = if v == 0 && same >= 11 {
            (18, same.min(138) - 11, same.min(138))
        } else if v == 0 && same >= 3 {
            (17, same - 3, same)
        } else if i > 0 && seq[i - 1] == v && same >= 3 {
            (16, same.min(6) - 3, same.min(6))
        } else {
            (usize::from(v), 0, 1)
        };
        runs[n] = (sym | (extra << 8)) as u16;
        freq[sym] += 1;
        n += 1;
        i += used;
    }
    n
}

/// The empty stored block a sync flush ends on, which leaves the output
/// byte aligned with everything before it decodable.
pub fn mark<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
) {
    let b = &mut d.blk;
    b.items[0] = item(BTYPE_STORED << 1, 3);
    b.items[1] = ALIGN;
    b.items[2] = item(0, 16);
    b.items[3] = item(0xffff, 16);
    b.start(4, After::Scan);
    d.synced = true;
    d.phase = Phase::Items;
}

/// Write items until they are out or a store spills.
pub fn items<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    out: &mut [u8],
    at: &mut usize,
) -> Option<Step> {
    let mut b = d.bits;
    let mut i = d.blk.at;
    while i < d.blk.n_items {
        if b.n >= 16 && !b.store(out, at) {
            break;
        }
        let it = d.blk.items[i];
        if it >= ALIGN {
            b.align();
        } else {
            b.put(u64::from(it & 0x00ff_ffff), it >> 24);
        }
        i += 1;
    }
    d.blk.at = i;
    if i == d.blk.n_items {
        d.blk.at = 0;
        d.phase = match d.blk.after {
            After::Body => Phase::Body,
            After::Raw => Phase::Raw,
            After::Scan => Phase::Scan,
            After::Done => Phase::Done,
        };
        // Whole bytes from here on, or nothing more at all.
        if d.blk.after != After::Body {
            b.store(out, at);
        }
    }
    d.bits = b;
    None
}

/// A literal, or a length and a distance with their extra bits, 48 bits
/// at most.
#[inline(always)]
fn symbol(blk: &Block, b: &mut Bits, v: u32) {
    let dist = (v >> 8) & 0xffff;
    if dist == 0 {
        let c = blk.lit[(v & 0xff) as usize];
        b.put(code_of(c), len_of(c));
        return;
    }
    let c = blk.len[(v & 0xff) as usize];
    b.put(code_of(c), len_of(c));
    let dc = (v >> 24) as usize & 31;
    let c = blk.dist[dc];
    b.put(code_of(c), len_of(c));
    let x = DIST_X[dc];
    b.put(u64::from(dist - (x & 0xffff)), x >> 16);
}

/// Write symbols until the block is out or a store spills.
pub fn body<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    out: &mut [u8],
    at: &mut usize,
) -> Option<Step> {
    let mut b = d.bits;
    let syms = d.syms.get(d.blk.at..d.blk.count).unwrap_or(&[]);
    let mut done = 0;
    for &v in syms {
        if b.n >= 16 && !b.store(out, at) {
            break;
        }
        symbol(&d.blk, &mut b, v);
        done += 1;
    }
    let ended = done == syms.len() && (b.n < 16 || b.store(out, at));
    if ended {
        let c = d.blk.lit[END];
        b.put(code_of(c), len_of(c));
    }
    d.bits = b;
    d.blk.at += done;
    if ended {
        next_block(d);
    }
    None
}

/// Copy a stored block's bytes out of the window, as many as fit.
pub fn raw<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    out: &mut [u8],
    at: &mut usize,
) -> Option<Step> {
    let n = d.blk.raw_len.min(out.len().saturating_sub(*at));
    let from = d.win.get(d.raw_at..d.raw_at + n);
    if let (Some(from), Some(dst)) = (from, out.get_mut(*at..*at + n)) {
        dst.copy_from_slice(from);
    }
    *at += n;
    d.raw_at += n;
    d.blk.raw_len -= n;
    if d.blk.raw_len > 0 {
        return Some(Step::OutputFull);
    }
    next_block(d);
    None
}

/// After the last block the stream is padded to a byte and is over.
fn next_block<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
) {
    if !d.blk.last {
        d.phase = Phase::Scan;
        return;
    }
    d.blk.items[0] = ALIGN;
    d.blk.start(1, After::Done);
    d.phase = Phase::Items;
}

#[cfg(test)]
mod tests;
