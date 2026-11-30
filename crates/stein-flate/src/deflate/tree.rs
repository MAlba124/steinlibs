//! Code lengths from symbol counts, and the codes those lengths stand for.
//!
//! ```text
//!  counts --> sort --> depths of the optimal tree --> limit --> lengths
//! ```
//!
//! The depths come from Moffat and Katajainen's in place construction, which
//! turns a sorted array of weights into the depth of every leaf with no
//! tree and no heap. DEFLATE then caps a code at 15 bits, or 7 for the code
//! that describes the others, and an optimal tree does not care. The cap is
//! applied to the count of codes per length, never to a tree:
//!
//! ```text
//!  every depth past the cap becomes the cap     too many codes, by `over`
//!  a leaf above the cap takes a sibling         one less, exactly
//!  from the capped ones, `over` times
//! ```
//!
//! Each such move lowers the Kraft sum by one unit of the cap's width, so
//! `over` of them land on a complete code without ever passing it. The
//! lengths are then handed out longest first to the rarest symbols.

use crate::huff::{MAX_BITS, MAX_SYMBOLS};

/// A symbol's code, bit reversed so it goes out least significant bit first,
/// with its length in the top byte. Zero for a symbol with no code.
#[inline(always)]
pub const fn code_of(packed: u32) -> u64 {
    (packed & 0x00ff_ffff) as u64
}

#[inline(always)]
pub const fn len_of(packed: u32) -> u32 {
    packed >> 24
}

/// One length per symbol of `freq`, none over `max`, forming a complete
/// prefix code. Unused symbols get zero, except that two symbols always get
/// a code, which costs a bit at most and means no decoder ever sees the one
/// code table the format treats specially.
pub fn lengths(freq: &[u32], max: usize, out: &mut [u8]) {
    out.fill(0);
    let mut items = [0u64; MAX_SYMBOLS];
    let n = gather(freq, &mut items);
    let Some(items) = items.get_mut(..n) else {
        return;
    };
    // By weight, then by symbol, so equal weights have one order.
    items.sort_unstable();
    let mut depth = [0u32; MAX_SYMBOLS];
    for (d, it) in depth.iter_mut().zip(items.iter()) {
        *d = (it >> 16) as u32;
    }
    depths(&mut depth[..n]);
    let mut counts = [0u16; MAX_BITS + 1];
    for &d in &depth[..n] {
        counts[(d as usize).min(max)] += 1;
    }
    limit(&mut counts, max);
    // Longest first, to the rarest.
    let lens = (1..=max)
        .rev()
        .flat_map(|len| core::iter::repeat_n(len as u8, usize::from(counts[len])));
    for (it, len) in items.iter().zip(lens) {
        if let Some(slot) = out.get_mut((it & 0xffff) as usize) {
            *slot = len;
        }
    }
}

/// The used symbols as weight and symbol in one word. When fewer than two
/// are used, the lowest unused ones join at weight zero.
fn gather(freq: &[u32], items: &mut [u64; MAX_SYMBOLS]) -> usize {
    let mut n = 0;
    for (sym, &f) in freq.iter().enumerate().take(MAX_SYMBOLS) {
        if f > 0 {
            items[n] = (u64::from(f) << 16) | sym as u64;
            n += 1;
        }
    }
    let mut spare = 0u64;
    while n < 2 {
        if n == 1 && items[0] & 0xffff == spare {
            spare += 1;
        }
        items[n] = spare;
        spare += 1;
        n += 1;
    }
    n
}

/// Moffat and Katajainen, "In-place calculation of minimum-redundancy
/// codes". Weights ascending in, the depth of each leaf out, deepest first.
/// Needs two weights at least.
fn depths(a: &mut [u32]) {
    let n = a.len();
    // Pair the two lightest of leaves and finished nodes, n - 1 times. A
    // node's weight is replaced by its parent's index once it is paired.
    a[0] += a[1];
    let mut heads = (0, 2);
    for next in 1..n - 1 {
        a[next] = lightest(a, next, &mut heads);
        let second = lightest(a, next, &mut heads);
        a[next] += second;
    }
    // Parent indices into depths of the inner nodes, root first.
    a[n - 2] = 0;
    for next in (0..n - 2).rev() {
        a[next] = a[a[next] as usize] + 1;
    }
    leaf_depths(a);
}

/// Take the lighter of the next finished node and the next leaf, `heads`,
/// for node `next`, and return its weight. A node taken has its weight
/// replaced by `next`, its parent.
fn lightest(a: &mut [u32], next: usize, (root, leaf): &mut (usize, usize)) -> u32 {
    let node = *leaf >= a.len() || (*root < next && a[*root] < a[*leaf]);
    if !node {
        *leaf += 1;
        return a[*leaf - 1];
    }
    let w = a[*root];
    a[*root] = next as u32;
    *root += 1;
    w
}

/// Depths of the inner nodes, in `a[..n - 1]`, into depths of the leaves.
/// A level has twice the inner nodes of the one above, the rest are leaves.
fn leaf_depths(a: &mut [u32]) {
    let n = a.len();
    let (mut open, mut depth) = (1usize, 0u32);
    // One past the next inner node and the next leaf slot, both going down.
    let (mut root, mut next) = (n - 1, n);
    while open > 0 {
        let mut inner = 0;
        while root > 0 && a[root - 1] == depth {
            inner += 1;
            root -= 1;
        }
        for _ in inner..open {
            next -= 1;
            a[next] = depth;
        }
        open = 2 * inner;
        depth += 1;
    }
}

/// Make counts with every depth past `max` folded into `max` a complete
/// code again. See the module docs for why this lands exactly.
fn limit(counts: &mut [u16; MAX_BITS + 1], max: usize) {
    let sum: u32 = (1..=max).map(|l| u32::from(counts[l]) << (max - l)).sum();
    let over = sum.saturating_sub(1 << max);
    for _ in 0..over {
        let Some(len) = (1..max).rev().find(|&l| counts[l] > 0) else {
            return;
        };
        counts[len] -= 1;
        counts[len + 1] += 2;
        counts[max] -= 1;
    }
}

/// Canonical codes for `lens`, as RFC 1951 3.2.2 assigns them, each packed
/// for [`code_of`] and [`len_of`].
pub const fn codes<const N: usize>(lens: &[u8; N]) -> [u32; N] {
    let mut counts = [0u32; MAX_BITS + 1];
    let mut i = 0;
    while i < N {
        counts[lens[i] as usize] += 1;
        i += 1;
    }
    counts[0] = 0;
    let mut next = [0u32; MAX_BITS + 1];
    let mut code = 0;
    let mut bits = 1;
    while bits <= MAX_BITS {
        code = (code + counts[bits - 1]) << 1;
        next[bits] = code;
        bits += 1;
    }
    let mut out = [0u32; N];
    let mut i = 0;
    while i < N {
        let len = lens[i] as u32;
        if len > 0 {
            let c = next[len as usize] as u16;
            next[len as usize] += 1;
            out[i] = ((c.reverse_bits() >> (16 - len)) as u32) | (len << 24);
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests;
