#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::ErrorKind;
use std::vec::Vec;

/// The error a build fails with.
///
/// `Table` has no `Debug`, and giving it one would mean printing a 512 entry
/// array nobody wants to read.
fn kind_of(lengths: &[u8]) -> ErrorKind {
    match Table::build(lengths) {
        Err(e) => e.kind,
        Ok(_) => panic!("{lengths:?} was accepted"),
    }
}

/// Canonical codes, computed independently of the table so the test is not
/// checking the implementation against itself.
fn codes_of(lengths: &[u8]) -> Vec<(u16, u32, u32)> {
    let mut counts = [0u32; MAX_BITS + 1];
    for l in lengths {
        if *l > 0 {
            counts[*l as usize] += 1;
        }
    }
    let mut next = [0u32; MAX_BITS + 2];
    let mut code = 0;
    for bits in 1..=MAX_BITS {
        code = (code + counts[bits - 1]) << 1;
        next[bits] = code;
    }
    let mut out = Vec::new();
    for (sym, len) in lengths.iter().enumerate() {
        if *len == 0 {
            continue;
        }
        let n = *len as u32;
        out.push((sym as u16, next[n as usize], n));
        next[n as usize] += 1;
    }
    out
}

/// Feed a code to the table the way the stream would: reversed, with whatever
/// follows it in the high bits.
fn peek_of(code: u32, len: u32, tail: u32) -> u32 {
    let mut rev = 0;
    for i in 0..len {
        rev |= ((code >> i) & 1) << (len - 1 - i);
    }
    rev | (tail << len)
}

/// Every symbol of a table must decode back to itself, whatever follows it in
/// the stream. The tail is what catches a table that only works when the
/// unused high bits happen to be zero.
fn round_trip(lengths: &[u8]) {
    let t = Table::build(lengths).expect("the lengths are a prefix code");
    for (sym, code, len) in codes_of(lengths) {
        for tail in [0u32, 1, 0x2a, 0x7fff] {
            let peek = peek_of(code, len, tail);
            let got = t.decode(peek).expect("the code decodes");
            assert_eq!(got.symbol, sym, "symbol for code {code:b} of {len} bits");
            assert_eq!(got.bits, len, "length for symbol {sym}");
        }
    }
}

#[test]
fn a_two_symbol_table_round_trips() {
    round_trip(&[1, 1]);
}

#[test]
fn an_uneven_table_round_trips() {
    // The classic example: lengths 2, 1, 3, 3.
    round_trip(&[2, 1, 3, 3]);
}

/// The fixed literal table, which is the one every stream may use.
#[test]
fn the_fixed_literal_table_round_trips() {
    let mut lengths = [0u8; MAX_SYMBOLS];
    for (i, slot) in lengths.iter_mut().enumerate() {
        *slot = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    round_trip(&lengths);
}

#[test]
fn the_fixed_distance_table_round_trips() {
    round_trip(&[5u8; 32]);
}

/// Codes longer than the direct index take the slow path, so a table that has
/// them must still decode every symbol.
#[test]
fn codes_longer_than_the_fast_index_still_decode() {
    // One symbol at every length from 1 to 15, which forces a 15 bit code.
    let mut lengths = Vec::new();
    for bits in 1..=MAX_BITS {
        lengths.push(bits as u8);
    }
    // That is not yet complete: lengths 1..15 leave one slot, filled by a
    // second code of the longest length.
    lengths.push(MAX_BITS as u8);
    round_trip(&lengths);
    assert!(
        lengths.iter().any(|l| u32::from(*l) > FAST_BITS),
        "the test did not actually exercise the slow path"
    );
}

/// A table whose codes are all short never consults the slow path, and must
/// say so rather than falling through to it.
#[test]
fn a_table_of_short_codes_needs_no_slow_path() {
    let t = Table::build(&[2, 2, 2, 2]).unwrap();
    // Every 9 bit pattern must resolve, since four 2 bit codes cover the space.
    for peek in 0..(1u32 << FAST_BITS) {
        assert!(
            t.decode(peek).is_some(),
            "pattern {peek:b} decoded to nothing"
        );
    }
}

/// Over-subscribed means two symbols share a prefix.
#[test]
fn an_over_subscribed_table_is_refused() {
    assert_eq!(kind_of(&[1, 1, 1]), ErrorKind::BadCodeLengths);
}

/// Under-subscribed means some bit patterns decode to nothing, which is how a
/// corrupt stream produces plausible output instead of an error.
#[test]
fn an_under_subscribed_table_is_refused() {
    assert_eq!(kind_of(&[1, 2]), ErrorKind::BadCodeLengths);
    assert_eq!(kind_of(&[2, 2, 2]), ErrorKind::BadCodeLengths);
}

/// The format allows a table with exactly one code, for a distance table in a
/// block that never refers back.
#[test]
fn a_single_code_table_is_allowed() {
    let t = Table::build(&[1]).expect("one code is legal");
    assert_eq!(t.decode(0).map(|d| d.symbol), Some(0));
}

#[test]
fn an_empty_table_is_allowed_but_decodes_nothing() {
    let t = Table::build(&[0, 0, 0]).expect("an unused table is legal");
    assert!(t.decode(0).is_none());
}

/// Lengths past the format's maximum are not a table.
///
/// A real stream cannot carry one, since the code length alphabet only goes
/// to 15. Refused anyway, because silently ignoring them would build an empty
/// table out of nonsense and report success.
#[test]
fn a_length_past_the_maximum_is_refused() {
    assert_eq!(kind_of(&[16, 16]), ErrorKind::BadCodeLengths);
    assert_eq!(kind_of(&[1, 1, 255]), ErrorKind::BadCodeLengths);
}

/// The reversal is the part that is easy to get backwards, so check it
/// directly rather than only through a round trip.
#[test]
fn codes_are_indexed_bit_reversed() {
    // Lengths 1, 2, 3, 3 give codes 0, 10, 110, 111.
    let t = Table::build(&[1, 2, 3, 3]).unwrap();
    // Code 10 reversed is 01, so the index whose low bits are 01 is symbol 1.
    let got = t.decode(0b01).expect("decodes");
    assert_eq!(got.symbol, 1);
    assert_eq!(got.bits, 2);
    // Code 110 reversed is 011.
    let got = t.decode(0b011).expect("decodes");
    assert_eq!(got.symbol, 2);
    assert_eq!(got.bits, 3);
}

/// Building the same lengths twice gives the same table.
#[test]
fn building_is_deterministic() {
    let lengths = [3u8, 3, 3, 3, 3, 2, 4, 4];
    let a = Table::build(&lengths).unwrap();
    let b = Table::build(&lengths).unwrap();
    for peek in 0..(1u32 << FAST_BITS) {
        assert_eq!(
            a.decode(peek).map(|d| (d.symbol, d.bits)),
            b.decode(peek).map(|d| (d.symbol, d.bits))
        );
    }
}
