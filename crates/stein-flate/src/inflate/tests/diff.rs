//! Differential tests. Random streams from a small writer below, with long
//! codes, subtables, overlapping matches and all three block kinds, decode
//! to what the writer meant, and so do their truncations and corruptions
//! through the fast decoder and the original one alike.

use std::vec;
use std::vec::Vec;

use super::oracle;
use super::{BitWriter, rev};
use crate::FlateError;
use crate::inflate::inflate;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// splitmix64, seeded per case so a failure names its seed.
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

    fn chance(&mut self, in_n: usize) -> bool {
        self.below(in_n) == 0
    }
}

/// A random complete code over `syms`, `k` of them used, none past `max`
/// bits. Splitting the newest leaf half the time grows long chains, which is
/// what reaches the subtables.
fn random_lengths(rng: &mut Rng, syms: usize, k: usize, max: u8, must: &[usize]) -> Vec<u8> {
    let k = k.clamp(1, syms);
    let mut depths = vec![if k == 1 { 1 } else { 0u8 }];
    let mut newest = 0;
    while depths.len() < k {
        let pick = if rng.chance(2) {
            newest
        } else {
            rng.below(depths.len())
        };
        let i = if depths[pick] < max {
            pick
        } else {
            match depths.iter().position(|&d| d < max) {
                Some(i) => i,
                None => break,
            }
        };
        depths[i] += 1;
        depths.push(depths[i]);
        newest = if rng.chance(2) { i } else { depths.len() - 1 };
    }
    let mut order: Vec<usize> = must.to_vec();
    let mut rest: Vec<usize> = (0..syms).filter(|s| !must.contains(s)).collect();
    while !rest.is_empty() {
        order.push(rest.swap_remove(rng.below(rest.len())));
    }
    let mut lengths = vec![0u8; syms];
    for (d, &s) in depths.iter().zip(&order) {
        lengths[s] = *d;
    }
    lengths
}

/// Canonical codes, most significant bit first as the format defines them.
fn codes(lengths: &[u8]) -> Vec<u32> {
    let mut count = [0u32; 16];
    for &l in lengths {
        count[usize::from(l)] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; 16];
    let mut code = 0;
    for bits in 1..16 {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
    }
    lengths
        .iter()
        .map(|&l| {
            let c = next[usize::from(l)];
            next[usize::from(l)] += 1;
            c
        })
        .collect()
}

struct Code {
    lengths: Vec<u8>,
    codes: Vec<u32>,
}

impl Code {
    fn new(lengths: Vec<u8>) -> Code {
        let codes = codes(&lengths);
        Code { lengths, codes }
    }

    fn put(&self, w: &mut BitWriter, sym: usize) {
        let l = u32::from(self.lengths[sym]);
        assert!(l > 0, "symbol {sym} has no code");
        w.put(rev(self.codes[sym], l), l);
    }

    fn used(&self, keep: impl Fn(usize) -> bool) -> Vec<usize> {
        (0..self.lengths.len())
            .filter(|&s| self.lengths[s] > 0 && keep(s))
            .collect()
    }
}

/// The stream being written and what it decodes to.
struct Stream {
    w: BitWriter,
    plain: Vec<u8>,
}

fn align(w: &mut BitWriter) {
    let pad = (8 - w.n % 8) % 8;
    w.put(0, pad);
}

fn stored(rng: &mut Rng, s: &mut Stream) {
    align(&mut s.w);
    let cap = if rng.chance(4) { 70_000 } else { 300 };
    let len = rng.below(cap).min(65_535);
    s.w.put(len as u32, 16);
    s.w.put(!len as u32 & 0xffff, 16);
    for _ in 0..len {
        let b = rng.next() as u8;
        s.w.put(u32::from(b), 8);
        s.plain.push(b);
    }
}

fn fixed_codes() -> (Code, Code) {
    let lit = (0..288)
        .map(|i| match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        })
        .collect();
    (Code::new(lit), Code::new(vec![5; 30]))
}

/// A literal/length and a distance code, random in size and shape.
fn dynamic_codes(rng: &mut Rng) -> (Code, Code) {
    let lit_k = match rng.below(4) {
        0 => 2 + rng.below(8),
        1 => 286,
        _ => 2 + rng.below(285),
    };
    let lit = random_lengths(rng, 286, lit_k, 15, &[256]);
    let dist_k = match rng.below(4) {
        0 => 1,
        1 => 30,
        _ => 1 + rng.below(30),
    };
    let small: Vec<usize> = (0..rng.below(5)).collect();
    let dist = random_lengths(rng, 30, dist_k.max(small.len()), 15, &small);
    (Code::new(lit), Code::new(dist))
}

/// The dynamic header. Counts, the code length code, then every length run
/// length coded at random so repeats and zero runs are all exercised.
fn header(rng: &mut Rng, w: &mut BitWriter, lit: &Code, dist: &Code) {
    let hlit = lit
        .lengths
        .iter()
        .rposition(|&l| l > 0)
        .unwrap_or(0)
        .max(256)
        + 1;
    let hdist = dist.lengths.iter().rposition(|&l| l > 0).unwrap_or(0) + 1;
    w.put((hlit - 257) as u32, 5);
    w.put((hdist - 1) as u32, 5);
    w.put(15, 4);
    // Thirteen codes of four bits and six of five, a complete code.
    let mut cl = [0u8; 19];
    for (i, &at) in ORDER.iter().enumerate() {
        cl[at] = if i < 13 { 4 } else { 5 };
    }
    for &at in &ORDER {
        w.put(u32::from(cl[at]), 3);
    }
    let clc = Code::new(cl.to_vec());
    let all: Vec<u8> = lit.lengths[..hlit]
        .iter()
        .chain(&dist.lengths[..hdist])
        .copied()
        .collect();
    run_lengths(rng, w, &clc, &all);
}

fn run_lengths(rng: &mut Rng, w: &mut BitWriter, clc: &Code, all: &[u8]) {
    let mut i = 0;
    while i < all.len() {
        let v = all[i];
        let same = all[i..].iter().take_while(|&&x| x == v).count();
        if v == 0 && same >= 11 && rng.chance(2) {
            let n = 11 + rng.below(same.min(138) - 10);
            clc.put(w, 18);
            w.put((n - 11) as u32, 7);
            i += n;
        } else if v == 0 && same >= 3 && rng.chance(2) {
            let n = 3 + rng.below(same.min(10) - 2);
            clc.put(w, 17);
            w.put((n - 3) as u32, 3);
            i += n;
        } else if i > 0 && all[i - 1] == v && same >= 3 && rng.chance(2) {
            let n = 3 + rng.below(same.min(6) - 2);
            clc.put(w, 16);
            w.put((n - 3) as u32, 2);
            i += n;
        } else {
            clc.put(w, usize::from(v));
            i += 1;
        }
    }
}

/// Symbols until the end code. Matches lean on short distances and long
/// lengths half the time, the overlapping copies a PNG row is made of.
fn symbols(rng: &mut Rng, s: &mut Stream, lit: &Code, dist: &Code, count: usize) {
    let lits = lit.used(|x| x < 256);
    let lens = lit.used(|x| x > 256 && x < 286);
    let dists = dist.used(|_| true);
    for _ in 0..count {
        let want_match = !lens.is_empty() && (lits.is_empty() || rng.chance(3));
        let fits: Vec<usize> = dists
            .iter()
            .copied()
            .filter(|&d| usize::from(DIST_BASE[d]) <= s.plain.len().min(32_768))
            .collect();
        if want_match && !fits.is_empty() {
            let sym = pick_biased(rng, &lens, lens.len() - 1);
            let d = pick_biased(rng, &fits, 0);
            one_match(rng, s, lit, dist, sym, d);
        } else if !lits.is_empty() {
            let sym = lits[rng.below(lits.len())];
            lit.put(&mut s.w, sym);
            s.plain.push(sym as u8);
        }
    }
    lit.put(&mut s.w, 256);
}

/// `from[at]` half the time, else any of them.
fn pick_biased(rng: &mut Rng, from: &[usize], at: usize) -> usize {
    let i = if rng.chance(2) {
        at
    } else {
        rng.below(from.len())
    };
    from[i]
}

fn one_match(rng: &mut Rng, s: &mut Stream, lit: &Code, dist: &Code, sym: usize, d: usize) {
    let (lb, lx) = (
        usize::from(LEN_BASE[sym - 257]),
        u32::from(LEN_EXTRA[sym - 257]),
    );
    let le = rng.below(1 << lx);
    lit.put(&mut s.w, sym);
    s.w.put(le as u32, lx);
    let (db, dx) = (usize::from(DIST_BASE[d]), u32::from(DIST_EXTRA[d]));
    let dist_v = (db + rng.below(1 << dx)).min(s.plain.len().min(32_768));
    dist.put(&mut s.w, d);
    s.w.put((dist_v - db) as u32, dx);
    let from = s.plain.len() - dist_v;
    for i in 0..lb + le {
        let b = s.plain[from + i];
        s.plain.push(b);
    }
}

/// One random stream of one to five blocks.
fn stream(seed: u64) -> (Vec<u8>, Vec<u8>) {
    let mut rng = Rng(seed);
    let mut s = Stream {
        w: BitWriter::default(),
        plain: Vec::new(),
    };
    let blocks = 1 + rng.below(5);
    for b in 0..blocks {
        s.w.put(u32::from(b + 1 == blocks), 1);
        let kind = [0, 1, 2, 2, 2, 2][rng.below(6)];
        s.w.put(kind, 2);
        let cap = if rng.chance(4) { 8_000 } else { 600 };
        let count = rng.below(cap);
        match kind {
            0 => stored(&mut rng, &mut s),
            1 => {
                let (lit, dist) = fixed_codes();
                symbols(&mut rng, &mut s, &lit, &dist, count);
            }
            _ => {
                let (lit, dist) = dynamic_codes(&mut rng);
                header(&mut rng, &mut s.w, &lit, &dist);
                symbols(&mut rng, &mut s, &lit, &dist, count);
            }
        }
    }
    (s.w.done(), s.plain)
}

/// Both decoders into buffers of `room` bytes. They agree on success and on
/// the produced bytes, and on the kind of error.
fn agree(name: &str, src: &[u8], room: usize) -> Result<Vec<u8>, FlateError> {
    let mut a = vec![0u8; room];
    let mut b = vec![0u8; room];
    let got = inflate(src, &mut a);
    let want = oracle::inflate(src, &mut b);
    match (got, want) {
        (Ok(n), Ok(m)) => {
            assert_eq!(n, m, "{name} produced {n}, the oracle {m}");
            assert!(a[..n] == b[..m], "{name} decoded different bytes");
            Ok(a[..n].to_vec())
        }
        (Err(e), Err(f)) => {
            // Offsets are a hint and may differ by the bits of a symbol.
            assert_eq!(e.kind, f.kind, "{name} failed differently");
            Err(e)
        }
        (g, w) => panic!("{name} disagrees, got {g:?} and the oracle {w:?}"),
    }
}

#[test]
fn random_streams_decode_to_what_was_written() {
    for seed in 0..150 {
        let (src, plain) = stream(seed);
        let name = std::format!("seed {seed}");
        let got = agree(&name, &src, plain.len()).expect("it decodes");
        assert!(got == plain, "{name} decoded wrong");
        let got = agree(&name, &src, plain.len() + 1 + seed as usize % 400).expect("it decodes");
        assert!(got == plain, "{name} decoded wrong into a larger buffer");
        if !plain.is_empty() {
            let _ = agree(&name, &src, plain.len() - 1).expect_err("one byte short");
        }
    }
}

#[test]
fn random_truncations_agree_with_the_oracle() {
    for seed in 0..80 {
        let (src, plain) = stream(seed);
        let mut rng = Rng(seed ^ 0xDEAD);
        for _ in 0..16 {
            let cut = rng.below(src.len());
            let name = std::format!("seed {seed} cut at {cut}");
            let got = agree(&name, &src[..cut], plain.len()).unwrap_or_default();
            assert!(plain.starts_with(&got), "{name} is not a prefix");
        }
    }
}

#[test]
fn random_corruptions_agree_with_the_oracle() {
    for seed in 0..80 {
        let (mut src, plain) = stream(seed);
        let mut rng = Rng(seed ^ 0xBEEF);
        for _ in 0..16 {
            let at = rng.below(src.len());
            let flip = 1u8 << rng.below(8);
            src[at] ^= flip;
            let name = std::format!("seed {seed} flip {flip:#x} at {at}");
            let _ = agree(&name, &src, plain.len() + rng.below(600));
            src[at] ^= flip;
        }
    }
}

/// What a table entry says, as the symbol it stands for, so the two level
/// table can be held against the bit by bit one.
fn symbol_of(e: u32) -> Option<(u16, u32)> {
    use crate::lut;
    let (bits, v) = (lut::bits(e), lut::value(e));
    let sym = match lut::kind(e) {
        lut::KIND_LIT => v,
        lut::KIND_END => 256,
        lut::KIND_LEN => 257 + LEN_BASE.iter().position(|&b| u32::from(b) == v)? as u32,
        lut::KIND_DIST => DIST_BASE.iter().position(|&b| u32::from(b) == v)? as u32,
        _ => return None,
    };
    Some((sym as u16, bits))
}

#[test]
fn the_two_level_tables_decode_every_pattern_like_the_bit_by_bit_one() {
    use crate::huff::Table;
    use crate::lut::{DistLut, LitLut};
    let mut lit = std::boxed::Box::new(LitLut::new());
    let mut dist = std::boxed::Box::new(DistLut::new());
    for seed in 0..150 {
        let mut rng = Rng(seed);
        let (l, d) = dynamic_codes(&mut rng);
        lit.lit(&l.lengths).unwrap();
        dist.dist(&d.lengths).unwrap();
        let (tl, td) = (
            Table::build(&l.lengths).unwrap(),
            Table::build(&d.lengths).unwrap(),
        );
        for p in 0..1u32 << 15 {
            let want = tl.decode(p).map(|x| (x.symbol, x.bits));
            assert_eq!(
                symbol_of(lit.get(u64::from(p))),
                want,
                "seed {seed} lit pattern {p:#x}"
            );
            let want = td.decode(p).map(|x| (x.symbol, x.bits));
            assert_eq!(
                symbol_of(dist.get(u64::from(p))),
                want,
                "seed {seed} dist pattern {p:#x}"
            );
        }
    }
}
