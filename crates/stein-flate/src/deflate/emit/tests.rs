#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::inflate::inflate;
use std::vec;
use std::vec::Vec;

/// splitmix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[test]
fn every_distance_gets_the_symbol_whose_range_holds_it() {
    for dist in 1..=32_768u32 {
        let dc = dist_code(dist) as usize;
        let base = u32::from(DIST_BASE[dc]);
        assert!(dc < DISTS, "distance {dist} got symbol {dc}");
        assert!(base <= dist && dist - base < 1 << DIST_EXTRA[dc], "{dist}");
        assert_eq!(DIST_X[dc], base | (u32::from(DIST_EXTRA[dc]) << 16));
    }
}

/// 258 has a symbol of its own, though 284 with all its extra bits set
/// would reach it too.
#[test]
fn every_length_gets_the_symbol_whose_range_holds_it() {
    for len in 3..=258usize {
        let sym = usize::from(LEN_SYM[len - 3]);
        let base = usize::from(LEN_BASE[sym]);
        assert!(base <= len && len - base < 1 << LEN_EXTRA[sym], "{len}");
    }
    assert_eq!(LEN_SYM[255], 28);
    assert_eq!(LEN_SYM[254], 27);
}

/// The fixed codes of RFC 1951 3.2.6, by the ends of each range.
#[test]
fn the_fixed_codes_are_the_ones_in_the_rfc() {
    let rfc = [
        (0, 0b0011_0000, 8),
        (143, 0b1011_1111, 8),
        (144, 0b1_1001_0000, 9),
        (255, 0b1_1111_1111, 9),
        (256, 0b000_0000, 7),
        (279, 0b001_0111, 7),
        (280, 0b1100_0000, 8),
        (287, 0b1100_0111, 8),
    ];
    for (sym, code, len) in rfc {
        let reversed = (0..len).fold(0u64, |r, i| r | (((code >> i) & 1) << (len - 1 - i)));
        let c = FIXED_LIT[sym];
        assert_eq!((code_of(c), len_of(c)), (reversed, len as u32), "{sym}");
    }
    assert!(FIXED_DIST.iter().all(|&c| len_of(c) == 5));
    assert_eq!(code_of(FIXED_DIST[1]), 0b10000);
}

/// Bits put and stored through outputs of every small size come out as
/// the same bytes a plain bit writer gives.
#[test]
fn bits_survive_any_output_size() {
    let mut rng = Rng(1);
    let values: Vec<(u64, u32)> = (0..3000)
        .map(|_| {
            let count = 1 + rng.below(48) as u32;
            (rng.next() & ((1 << count) - 1), count)
        })
        .collect();
    let mut want = Vec::new();
    let (mut acc, mut n) = (0u128, 0);
    for &(v, c) in &values {
        acc |= u128::from(v) << n;
        n += c;
        while n >= 8 {
            want.push(acc as u8);
            acc >>= 8;
            n -= 8;
        }
    }
    for room in [1, 2, 3, 7, 8, 9, 15, 16, 17, 100] {
        assert!(spool(&values, room) == want, "room {room}");
    }
}

/// The values through a buffer of `room` bytes, emptied when it fills.
fn spool(values: &[(u64, u32)], room: usize) -> Vec<u8> {
    let mut b = Bits::new();
    let (mut got, mut buf, mut at) = (Vec::new(), vec![0u8; room], 0);
    let mut i = 0;
    while i < values.len() {
        if b.drain(&mut buf, &mut at) && (b.n < 16 || b.store(&mut buf, &mut at)) {
            b.put(values[i].0, values[i].1);
            i += 1;
            continue;
        }
        got.extend_from_slice(&buf[..at]);
        at = 0;
    }
    while !(b.drain(&mut buf, &mut at) && b.store(&mut buf, &mut at)) {
        got.extend_from_slice(&buf[..at]);
        at = 0;
    }
    got.extend_from_slice(&buf[..at]);
    got
}

/// Counts of one shape or another, the degenerate ones first.
fn counts(seed: u64) -> ([u32; LITS], [u32; 32]) {
    let mut rng = Rng(seed);
    let (mut lit, mut dist) = ([0u32; LITS], [0u32; 32]);
    let (lits, dists) = match seed {
        0 => (0, 0),
        1 => (1, 0),
        2 => (1, 1),
        3 => (LITS, DISTS),
        4 => (2, DISTS),
        _ => (rng.below(LITS + 1), rng.below(DISTS + 1)),
    };
    let shape = rng.below(3);
    for i in 0..lits {
        let at = if lits == LITS { i } else { rng.below(LITS) };
        lit[at] = match shape {
            0 => 1,
            1 => 1 + rng.below(50_000) as u32,
            _ => 1 << rng.below(24).min(i),
        };
    }
    for i in 0..dists {
        let at = if dists == DISTS { i } else { rng.below(DISTS) };
        let most = 1 << rng.below(20);
        dist[at] = 1 + rng.below(most) as u32;
    }
    lit[END] += 1;
    (lit, dist)
}

/// A dynamic block of nothing but its header and the end symbol, from
/// counts of every shape. The decoder has to take the header, and with
/// it both codes the header describes.
#[test]
fn every_dynamic_header_is_one_the_decoder_accepts() {
    for seed in 0..800 {
        let (lit, dist) = counts(seed);
        let (mut ll, mut dl) = ([0u8; LITS], [0u8; DISTS]);
        tree::lengths(&lit, 15, &mut ll);
        tree::lengths(&dist[..DISTS], 15, &mut dl);
        let mut items = [0u32; ITEMS];
        let (n, bits) = header(&ll, &dl, &mut items);
        items[0] = item(1 | (BTYPE_DYNAMIC << 1), 3);
        let end = tree::codes(&ll)[END];
        let mut b = Bits::new();
        let mut out = vec![0u8; 1024];
        let mut at = 0;
        let mut total = 0;
        for &it in &items[..n] {
            assert!(b.n < 16 || b.store(&mut out, &mut at));
            b.put(u64::from(it & 0x00ff_ffff), it >> 24);
            total += it >> 24;
        }
        assert_eq!(total, 3 + bits, "seed {seed} counted its bits wrong");
        assert!(b.store(&mut out, &mut at));
        b.put(code_of(end), len_of(end));
        b.align();
        assert!(b.store(&mut out, &mut at));
        let got = inflate(&out[..at], &mut [0u8; 8]);
        assert_eq!(got, Ok(0), "seed {seed}, {ll:?} {dl:?}");
    }
}

/// The runs spell the lengths they were made from.
#[test]
fn run_lengths_expand_to_what_they_encode() {
    for seed in 0..300u64 {
        let mut rng = Rng(seed);
        let n = 1 + rng.below(LITS + DISTS);
        let mut seq = Vec::new();
        while seq.len() < n {
            let v = (rng.below(2) * rng.below(16)) as u8;
            let most = 1 << rng.below(8);
            let run = 1 + rng.below(most);
            seq.extend(std::iter::repeat_n(v, run));
        }
        seq.truncate(n);
        let mut runs = [0u16; LITS + DISTS];
        let mut freq = [0u32; 19];
        let count = run_lengths(&seq, &mut runs, &mut freq);
        let mut back: Vec<u8> = Vec::new();
        for &r in &runs[..count] {
            let (sym, extra) = (usize::from(r & 0xff), usize::from(r >> 8));
            assert!(extra < 1 << CL_EXTRA[sym], "seed {seed}");
            match sym {
                16 => back.extend(std::iter::repeat_n(*back.last().unwrap(), 3 + extra)),
                17 => back.extend(std::iter::repeat_n(0, 3 + extra)),
                18 => back.extend(std::iter::repeat_n(0, 11 + extra)),
                _ => back.push(sym as u8),
            }
        }
        assert_eq!(back, seq, "seed {seed}");
        assert_eq!(freq.iter().sum::<u32>() as usize, count);
    }
}
