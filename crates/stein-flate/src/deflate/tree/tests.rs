#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::huff::Table;
use std::collections::BinaryHeap;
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

fn build(freq: &[u32], max: usize) -> Vec<u8> {
    let mut out = vec![0xaa; freq.len()];
    lengths(freq, max, &mut out);
    out
}

fn cost(freq: &[u32], lens: &[u8]) -> u64 {
    freq.iter()
        .zip(lens)
        .map(|(&f, &l)| u64::from(f) * u64::from(l))
        .sum()
}

/// Complete, within the limit, a code for every used symbol, and none for
/// an unused one past the two a code always has.
fn valid(freq: &[u32], max: usize) -> Vec<u8> {
    let lens = build(freq, max);
    let used = freq.iter().filter(|&&f| f > 0).count();
    let coded = lens.iter().filter(|&&l| l > 0).count();
    assert_eq!(coded, used.max(2), "{freq:?} gave {lens:?}");
    let mut kraft = 0u64;
    for (&f, &l) in freq.iter().zip(&lens) {
        assert!(usize::from(l) <= max, "{l} bits past {max}");
        assert!(f == 0 || l > 0, "a used symbol has no code");
        if l > 0 {
            kraft += 1 << (max - usize::from(l));
        }
    }
    assert_eq!(kraft, 1 << max, "{freq:?} gave {lens:?}, not complete");
    // What the decoder makes of them, which is the test that matters.
    Table::build(&lens).expect("the decoder takes the lengths");
    // A rarer symbol never has the shorter code.
    for (a, &fa) in freq.iter().enumerate() {
        for (b, &fb) in freq.iter().enumerate() {
            assert!(
                !(fa > 0 && fb > fa && lens[b] > lens[a]),
                "{a} at {fa} got {} and {b} at {fb} got {}",
                lens[a],
                lens[b]
            );
        }
    }
    lens
}

/// Huffman's algorithm with a heap, as the textbook has it. The cost of
/// the optimal code with no limit, and its longest length.
fn textbook(freq: &[u32]) -> (u64, usize) {
    let mut heap: BinaryHeap<(std::cmp::Reverse<u64>, usize)> = freq
        .iter()
        .filter(|&&f| f > 0)
        .map(|&f| (std::cmp::Reverse(u64::from(f)), 0))
        .collect();
    let mut total = 0;
    while heap.len() > 1 {
        let (a, da) = heap.pop().unwrap();
        let (b, db) = heap.pop().unwrap();
        total += a.0 + b.0;
        heap.push((std::cmp::Reverse(a.0 + b.0), da.max(db) + 1));
    }
    (total, heap.pop().map_or(0, |(_, d)| d))
}

/// Package merge, the optimal cost under a limit, slow and plain.
fn package_merge(freq: &[u32], max: usize) -> u64 {
    let mut leaves: Vec<(u64, Vec<usize>)> = freq
        .iter()
        .enumerate()
        .filter(|(_, f)| **f > 0)
        .map(|(s, &f)| (u64::from(f), vec![s]))
        .collect();
    leaves.sort();
    let mut row = leaves.clone();
    for _ in 1..max {
        let mut next = leaves.clone();
        for pair in row.as_chunks::<2>().0 {
            let mut syms = pair[0].1.clone();
            syms.extend_from_slice(&pair[1].1);
            next.push((pair[0].0 + pair[1].0, syms));
        }
        next.sort();
        row = next;
    }
    let mut lens = vec![0u8; freq.len()];
    for (_, syms) in row.iter().take(2 * leaves.len() - 2) {
        for &s in syms {
            lens[s] += 1;
        }
    }
    cost(freq, &lens)
}

#[test]
fn no_symbol_and_one_symbol_still_make_a_code_of_two() {
    assert_eq!(valid(&[0, 0, 0, 0], 15), [1, 1, 0, 0]);
    assert_eq!(valid(&[5, 0, 0, 0], 15), [1, 1, 0, 0]);
    assert_eq!(valid(&[0, 5, 0, 0], 15), [1, 1, 0, 0]);
    assert_eq!(valid(&[0, 0, 0, 5], 15), [1, 0, 0, 1]);
    let mut freq = [0u32; 286];
    freq[256] = 1;
    let lens = valid(&freq, 15);
    assert_eq!((lens[0], lens[256]), (1, 1));
}

#[test]
fn two_symbols_take_a_bit_each() {
    assert_eq!(valid(&[1, 1_000_000], 15), [1, 1]);
    assert_eq!(valid(&[0, 3, 0, 9, 0], 7), [0, 1, 0, 1, 0]);
}

#[test]
fn equal_counts_make_a_flat_code() {
    assert_eq!(valid(&[7; 256], 15), [8; 256]);
    assert_eq!(valid(&[1; 16], 7), [4; 16]);
    // Not a power of two: 286 is 60 codes of nine bits and 226 of eight.
    let lens = valid(&[1; 286], 15);
    let nines = lens.iter().filter(|&&l| l == 9).count();
    assert_eq!((nines, lens.len() - nines), (60, 226));
    assert!(lens.iter().all(|&l| l == 8 || l == 9));
    assert_eq!(valid(&[1; 19], 7).iter().filter(|&&l| l == 5).count(), 6);
}

/// The example of RFC 1951 3.2.2, lengths and the codes they stand for.
#[test]
fn the_rfc_example_gets_the_rfc_codes() {
    let packed = codes(&[3, 3, 3, 3, 3, 2, 4, 4]);
    let want: [(u32, u32); 8] = [
        (0b010, 3),
        (0b011, 3),
        (0b100, 3),
        (0b101, 3),
        (0b110, 3),
        (0b00, 2),
        (0b1110, 4),
        (0b1111, 4),
    ];
    for (p, (code, len)) in packed.iter().zip(want) {
        let reversed = (0..len).fold(0, |r, i| r | (((code >> i) & 1) << (len - 1 - i)));
        assert_eq!((code_of(*p), len_of(*p)), (u64::from(reversed), len));
    }
    assert_eq!(codes(&[0, 2, 0, 1, 2])[0], 0);
}

/// Counts that grow like Fibonacci numbers make the deepest tree there
/// is, one level a symbol, which is what the limit exists for.
#[test]
fn a_fibonacci_distribution_is_held_to_the_limit() {
    for (n, max) in [(19, 7), (30, 15), (40, 15), (286, 15)] {
        let mut freq = vec![1u32, 1];
        while freq.len() < n {
            let next = freq[freq.len() - 1].saturating_add(freq[freq.len() - 2]);
            freq.push(next.min(1 << 22));
        }
        let (_, deepest) = textbook(&freq[..n.min(30)]);
        assert!(deepest > max, "{n} symbols only reach {deepest}");
        let lens = valid(&freq, max);
        assert_eq!(usize::from(*lens.iter().max().unwrap()), max);
        let best = package_merge(&freq, max);
        let got = cost(&freq, &lens);
        assert!(got >= best, "{got} beats the optimum {best}");
        // The limit is met by moving counts, not by an optimal search.
        // Measured: 11% over at seven bits, under 0.2% at fifteen.
        let slack = if max == 7 { 112 } else { 101 };
        assert!(got * 100 <= best * slack, "{n} at {max}: {got} to {best}");
    }
}

#[test]
fn random_counts_make_valid_and_optimal_codes() {
    for seed in 0..600u64 {
        let mut rng = Rng(seed);
        let (n, max) = if seed % 3 == 0 { (19, 7) } else { (286, 15) };
        let n = if seed % 5 == 0 {
            n
        } else {
            2 + rng.below(n - 1)
        };
        let shape = rng.below(4);
        let freq: Vec<u32> = (0..n)
            .map(|_| match shape {
                0 => rng.below(4) as u32,
                1 => rng.below(1000) as u32,
                2 => 1 << rng.below(22),
                _ => (rng.below(3) == 0) as u32 * rng.below(60_000) as u32,
            })
            .collect();
        let lens = valid(&freq, max);
        let (best, deepest) = textbook(&freq);
        let got = cost(&freq, &lens);
        if deepest <= max && freq.iter().filter(|&&f| f > 0).count() >= 2 {
            assert_eq!(got, best, "seed {seed} is not optimal");
        } else if deepest > max {
            let limited = package_merge(&freq, max);
            assert!(got >= limited, "seed {seed} beats the optimum");
            assert!(
                got * 100 <= limited * 108,
                "seed {seed}: {got} to {limited}"
            );
        }
    }
}

/// Every code decodes to its symbol through the decoder's table.
#[test]
fn the_codes_are_the_ones_the_decoder_reads() {
    for seed in 0..100u64 {
        let mut rng = Rng(seed);
        let freq: Vec<u32> = (0..286).map(|_| 1 << rng.below(20)).collect();
        let mut lens = [0u8; 286];
        lengths(&freq, 15, &mut lens);
        let packed = codes(&lens);
        let table = Table::build(&lens).unwrap();
        for (sym, &p) in packed.iter().enumerate() {
            let junk = (rng.next() as u32) << len_of(p);
            let got = table.decode(code_of(p) as u32 | junk).unwrap();
            assert_eq!((usize::from(got.symbol), got.bits), (sym, len_of(p)));
        }
    }
}
