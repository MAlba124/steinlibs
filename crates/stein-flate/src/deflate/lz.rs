//! Finding matches in the window, through the hash table and its chains.
//!
//! ```text
//!  win   [ history ........ | s ... lookahead ... end |  free  ]
//!  head  hash of the bytes at a position --> the last position with it
//!  prev  a position --> how far back the one before it with that hash is
//! ```
//!
//! Positions in `head` are absolute, counted over the whole life of the
//! state and not from the start of the window, which buys two things. The
//! window slides by moving bytes alone, no table is rewritten. And a new
//! stream starts by stepping the count past everything the last one could
//! reach, so its entries read as too far back and nothing is cleared. The
//! count is 32 bits, and when it nears the top the live entries are moved
//! down, which changes nothing a search can see.
//!
//! `prev` holds distances and not positions, so 16 bits do for it and it
//! never needs moving either. A slot is only ever reached from a position
//! that wrote it, through `head` or through the chain, so stale slots are
//! never read as links.
//!
//! A position is searched only once [`LOOKAHEAD`] bytes follow it, or the
//! caller has said no more are coming before the flush. That is what makes
//! the output the same however the input was cut up.

use super::emit::{LEN_SYM, dist_code};
use super::{Deflater, Lz, MAX_MATCH, MIN_MATCH, Tune};

/// A longest match, the bytes to hash at the position after it, and one.
pub const LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;

/// The end of the window buffer left unused, so an eight byte load at any
/// position holding data stays inside it.
const PAD: usize = 8;

/// Input taken into the window at a time. What a call can have to search
/// is this, the lookahead and its own input, whatever came before.
pub const PULL: usize = 4096;

/// A match of the minimum length this far back costs more than its three
/// literals do.
const TOO_FAR: usize = 4096;

/// Where absolute positions start, far enough that a zeroed table reads
/// as out of reach.
pub const START: u32 = 1 << 16;
/// Past this the positions are moved down.
pub const LIMIT: u32 = u32::MAX - (1 << 17);

/// An odd multiplier near 2^32 over the golden ratio, the top bits of the
/// product are the slot.
const MUL: u32 = 0x9E37_79B1;

#[inline(always)]
fn load32(win: &[u8], p: usize) -> u32 {
    match win.get(p..p + 4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

/// The slot of the three or four bytes in `x`.
#[inline(always)]
fn slot<const H: usize>(x: u32, four: bool) -> usize {
    let x = if four { x } else { x << 8 };
    (x.wrapping_mul(MUL) >> (32 - H.trailing_zeros())) as usize & (H - 1)
}

/// Enter position `p` and return the one that had its slot.
#[inline(always)]
fn insert<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    p: usize,
    four: bool,
) -> u32 {
    let h = slot::<H>(load32(&d.win, p), four);
    let cur = d.lz.base.wrapping_add(p as u32);
    let cand = d.head[h];
    d.head[h] = cur;
    if C > 1 {
        let back = cur.wrapping_sub(cand) as usize;
        d.prev[cur as usize & (C - 1)] = if back <= W / 2 { back as u16 } else { 0 };
    }
    cand
}

/// Enter the positions a match covers, as far as they have bytes to hash.
#[inline(always)]
fn cover<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    from: usize,
    to: usize,
    four: bool,
) {
    let to = to.min((d.lz.end + 1).saturating_sub(4));
    for p in from..to {
        insert(d, p, four);
    }
}

/// How many leading bytes two equally long slices share.
#[inline(always)]
fn common(a: &[u8], b: &[u8]) -> usize {
    let (ac, at) = a.as_chunks::<8>();
    let (bc, bt) = b.as_chunks::<8>();
    for (i, (x, y)) in ac.iter().zip(bc).enumerate() {
        let diff = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if diff != 0 {
            return i * 8 + (diff.trailing_zeros() >> 3) as usize;
        }
    }
    let tail = at.iter().zip(bt).take_while(|(x, y)| x == y).count();
    ac.len() * 8 + tail
}

/// The match length at `at` against `scan`, zero when it cannot beat
/// `best`, which the byte just past `best` decides before anything else.
#[inline(always)]
fn extent(win: &[u8], at: usize, scan: &[u8], best: usize) -> usize {
    let Some(from) = win.get(at..at + scan.len()) else {
        return 0;
    };
    if from.get(best) != scan.get(best) {
        return 0;
    }
    common(from, scan)
}

/// What a search is after.
#[derive(Clone, Copy)]
struct Want {
    /// The longest a match can be here.
    max: usize,
    /// Only longer than this counts.
    best: usize,
    /// Long enough to stop looking.
    nice: usize,
    depth: u32,
}

/// Walk the chain from `cand` for the longest match at `s`. The length and
/// the distance, zero when nothing beat `want.best`.
#[inline(always)]
fn longest<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &Deflater<W, H, C, S>,
    s: usize,
    mut cand: u32,
    want: Want,
) -> (usize, usize) {
    let cur = d.lz.base.wrapping_add(s as u32);
    let reach = s.min(W / 2);
    let (mut best, mut dist) = (want.best, 0);
    let Some(scan) = d.win.get(s..s + want.max) else {
        return (best, 0);
    };
    let depth = if C > 1 { want.depth } else { 1 };
    for _ in 0..depth {
        let back = cur.wrapping_sub(cand) as usize;
        if back.wrapping_sub(1) >= reach || best >= want.nice {
            break;
        }
        let n = extent(&d.win, s - back, scan, best);
        if n > best {
            (best, dist) = (n, back);
        }
        let step = d.prev[cand as usize & (C - 1)];
        if step == 0 {
            break;
        }
        cand = cand.wrapping_sub(u32::from(step));
    }
    (best, dist)
}

/// Enter `s` and search from what was there.
#[inline(always)]
fn find<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    s: usize,
    look: usize,
    (best, depth): (usize, u32),
    t: Tune,
) -> (usize, usize) {
    let cand = insert(d, s, t.four);
    let max = look.min(MAX_MATCH);
    let want = Want {
        max,
        best,
        nice: usize::from(t.nice).min(max),
        depth,
    };
    longest(d, s, cand, want)
}

#[inline(always)]
fn literal<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    z: &mut Lz,
    at: usize,
) {
    let byte = d.win[at & (W - 1)];
    if let Some(slot) = d.syms.get_mut(z.nsym) {
        *slot = u32::from(byte);
    }
    d.blk.lit_freq[usize::from(byte)] += 1;
    z.nsym += 1;
}

/// A symbol is the length less three, the distance above it and the
/// distance symbol above that, so writing it out looks nothing up twice.
#[inline(always)]
fn matched<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    z: &mut Lz,
    len: usize,
    dist: usize,
) {
    let dc = dist_code(dist as u32);
    let l = (len - MIN_MATCH) & 0xff;
    if let Some(slot) = d.syms.get_mut(z.nsym) {
        *slot = l as u32 | ((dist as u32) << 8) | (dc << 24);
    }
    d.blk.lit_freq[257 + usize::from(LEN_SYM[l])] += 1;
    d.blk.dist_freq[dc as usize & 31] += 1;
    z.nsym += 1;
}

/// Bytes a block may cover before it is closed. With the longest match on
/// top it is still inside the history a slide keeps, so the block's bytes
/// are there when it is written, and a stored block's length fits 16 bits.
pub const fn block_max(wbuf: usize) -> usize {
    wbuf / 2 - LOOKAHEAD
}

/// Whether the block being gathered can take one more symbol.
#[inline(always)]
pub fn has_room<const W: usize, const S: usize>(z: &Lz) -> bool {
    z.nsym < S && z.s - z.block < block_max(W)
}

/// Take the first match found, or a literal. Positions inside a match are
/// entered only when the match is short.
pub fn greedy<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    need: usize,
    t: Tune,
) {
    let mut z = d.lz;
    while z.end - z.s >= need && has_room::<W, S>(&z) {
        let look = z.end - z.s;
        let (len, dist) = if look >= 4 {
            find(d, z.s, look, (MIN_MATCH - 1, u32::from(t.chain)), t)
        } else {
            (0, 0)
        };
        if dist == 0 {
            let at = z.s;
            literal(d, &mut z, at);
            z.s += 1;
            continue;
        }
        matched(d, &mut z, len, dist);
        if len <= usize::from(t.lazy) {
            cover(d, z.s + 1, z.s + len, t.four);
        }
        z.s += len;
    }
    d.lz = z;
}

/// Hold a match back one position and take it only if the next position
/// has none longer, else the held position goes out as a literal and the
/// longer match is held in turn.
pub fn lazy<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    need: usize,
    t: Tune,
) {
    let mut z = d.lz;
    while z.end - z.s >= need && has_room::<W, S>(&z) {
        let (len, dist) = search(d, &z, t);
        if z.len >= MIN_MATCH && len <= z.len {
            let (len, dist) = (z.len, z.dist);
            matched(d, &mut z, len, dist);
            cover(d, z.s + 1, z.s + len - 1, t.four);
            z.s += len - 1;
            (z.held, z.len, z.dist) = (false, MIN_MATCH - 1, 0);
            continue;
        }
        if z.held {
            let at = z.s - 1;
            literal(d, &mut z, at);
        }
        (z.held, z.len, z.dist) = (true, len, dist);
        z.s += 1;
    }
    d.lz = z;
}

/// The match at `z.s` if it beats the held one. A held match that is long
/// enough stops the search, and a good one shortens it.
#[inline(always)]
fn search<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    z: &Lz,
    t: Tune,
) -> (usize, usize) {
    let look = z.end - z.s;
    if look < 4 {
        return (MIN_MATCH - 1, 0);
    }
    if z.len >= usize::from(t.lazy) {
        insert(d, z.s, t.four);
        return (MIN_MATCH - 1, 0);
    }
    let chain = u32::from(t.chain);
    let depth = if z.len >= usize::from(t.good) {
        chain >> 2
    } else {
        chain
    };
    let (len, dist) = find(d, z.s, look, (z.len, depth), t);
    if dist == 0 || (len == MIN_MATCH && dist > TOO_FAR) {
        return (MIN_MATCH - 1, 0);
    }
    (len, dist)
}

/// The input is over for now, so a held literal goes out.
pub fn settle<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
) {
    let mut z = d.lz;
    if z.held {
        let at = z.s - 1;
        literal(d, &mut z, at);
    }
    (z.held, z.len, z.dist) = (false, MIN_MATCH - 1, 0);
    d.lz = z;
}

/// Take input into the window, sliding it first when it is full.
pub fn pull<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    input: &[u8],
    read: &mut usize,
) {
    let cap = W - PAD;
    if d.lz.end >= cap {
        slide(d);
    }
    let rest = input.get(*read..).unwrap_or(&[]);
    let n = (cap - d.lz.end).min(rest.len()).min(PULL);
    d.win[d.lz.end..d.lz.end + n].copy_from_slice(&rest[..n]);
    d.lz.end += n;
    *read += n;
    d.synced = false;
}

/// Keep half the buffer of history behind the scan position and drop the
/// rest. Only called with less than the lookahead left, so the position
/// is in the upper half, and the open block starts inside what is kept.
fn slide<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
) {
    let z = &mut d.lz;
    let by = z.s.saturating_sub(W / 2).min(z.block);
    d.win.copy_within(by..z.end, 0);
    z.s -= by;
    z.end -= by;
    z.block -= by;
    z.base += by as u32;
    if z.base > LIMIT {
        rebase(d);
    }
}

/// Move every position down by a multiple of the chain size, so chain
/// slots stay where they are, and forget those out of reach.
fn rebase<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
) {
    let shift = (d.lz.base - 2 * START) & !0xffff;
    let cur = d.lz.base.wrapping_add(d.lz.s as u32);
    for e in d.head.iter_mut() {
        let live = cur.wrapping_sub(*e) as usize <= W / 2;
        *e = if live { *e - shift } else { 0 };
    }
    d.lz.base -= shift;
}

/// The state of a new stream. Its positions start past the reach of the
/// last one's, so the tables are left as they are.
pub fn fresh<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
) {
    let mut base = d.lz.base.saturating_add((d.lz.end + W) as u32);
    if base > LIMIT {
        d.head.fill(0);
        base = START;
    }
    d.lz = Lz::new(base);
}
