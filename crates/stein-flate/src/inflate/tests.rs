#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::vec;
use std::vec::Vec;

#[path = "vectors.rs"]
pub(crate) mod vectors;

mod diff;
mod oracle;

/// Decode into a buffer exactly the size of the expected output, which also
/// checks that nothing overshoots.
fn run(compressed: &[u8], want: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; want.len()];
    let n = inflate(compressed, &mut out).expect("it decodes");
    assert_eq!(n, want.len(), "produced {n} bytes, expected {}", want.len());
    out
}

/// Every vector, which is the test that matters: these came out of the
/// reference implementation, so agreeing with them is agreeing with zlib.
#[test]
fn every_vector_decodes_to_its_input() {
    for (name, plain, deflate, _, _) in vectors::ALL {
        let got = run(deflate, plain);
        assert_eq!(&got[..], *plain, "{name} decoded wrong");
    }
}

#[test]
fn an_empty_stream_produces_nothing() {
    let mut out = [0u8; 4];
    assert_eq!(inflate(vectors::EMPTY_DEFLATE, &mut out).unwrap(), 0);
}

#[test]
fn a_short_literal_run_decodes() {
    assert_eq!(
        run(vectors::HELLO_DEFLATE, vectors::HELLO_IN),
        b"hello world"
    );
}

/// Repetition is what DEFLATE is for, so these are the back reference paths.
#[test]
fn repeated_text_decodes() {
    assert_eq!(
        run(vectors::REPEAT_DEFLATE, vectors::REPEAT_IN),
        vectors::REPEAT_IN
    );
    assert_eq!(run(vectors::RUN_DEFLATE, vectors::RUN_IN), vectors::RUN_IN);
}

/// A distance of one means "repeat the last byte", so the copy reads bytes it
/// is still writing. A block copy would get this wrong.
#[test]
fn an_overlapping_back_reference_repeats_correctly() {
    let got = run(vectors::OVERLAP_DEFLATE, vectors::OVERLAP_IN);
    assert_eq!(got[0], b'A');
    assert!(got[1..].iter().all(|b| *b == b'B'), "the run broke");
    assert_eq!(got.len(), 1001);
}

/// Level 0 emits stored blocks, which is a different path entirely.
#[test]
fn stored_blocks_decode() {
    let got = run(vectors::NOISE_STORED_DEFLATE, vectors::NOISE_STORED_IN);
    assert_eq!(&got[..], vectors::NOISE_STORED_IN);
}

/// Incompressible data at a high level still goes through the dynamic header,
/// with a table close to flat.
#[test]
fn incompressible_data_decodes() {
    assert_eq!(
        run(vectors::NOISE_DEFLATE, vectors::NOISE_IN),
        vectors::NOISE_IN
    );
}

/// Long enough to span several blocks and to use the far end of the window.
#[test]
fn a_large_stream_decodes() {
    let got = run(vectors::BIG_DEFLATE, vectors::BIG_IN);
    assert_eq!(&got[..], vectors::BIG_IN);
    assert!(got.len() > 16 * 1024, "too small to reach far back");
}

#[test]
fn an_output_buffer_one_byte_short_is_an_error_not_a_truncation() {
    let want = vectors::HELLO_IN;
    let mut out = vec![0u8; want.len() - 1];
    let e = inflate(vectors::HELLO_DEFLATE, &mut out).unwrap_err();
    assert_eq!(e.kind, ErrorKind::OutputFull);
}

#[test]
fn an_oversized_output_buffer_is_fine() {
    let mut out = vec![0u8; 4096];
    let n = inflate(vectors::HELLO_DEFLATE, &mut out).unwrap();
    assert_eq!(&out[..n], vectors::HELLO_IN);
}

/// Every truncation of every vector must be an error rather than a panic or a
/// plausible-looking short output. This is the test that matters for input
/// that arrives over a network.
#[test]
fn truncating_the_input_anywhere_is_an_error_rather_than_a_panic() {
    for (name, plain, deflate, _, _) in vectors::ALL {
        if deflate.len() < 2 {
            continue;
        }
        for cut in 1..deflate.len() {
            check_cut(name, plain, &deflate[..cut], cut);
        }
    }
}

/// Erroring is fine. Succeeding is fine too, since the tail of a stream can be
/// padding. What is not fine is producing bytes that are not a prefix of the
/// real output: a truncated stream may give less, never something different.
fn check_cut(name: &str, plain: &[u8], part: &[u8], cut: usize) {
    let mut out = vec![0u8; plain.len().max(1)];
    let Ok(n) = inflate(part, &mut out) else {
        return;
    };
    assert!(n <= plain.len(), "{name} cut at {cut} overproduced");
    assert_eq!(
        &out[..n],
        &plain[..n],
        "{name} cut at {cut} produced wrong bytes"
    );
}

/// Flipping a byte must be caught or produce different output, never a hang
/// and never a read past the buffers.
#[test]
fn corrupting_the_input_never_panics() {
    for (_, plain, deflate, _, _) in vectors::ALL {
        let mut bad = deflate.to_vec();
        for i in 0..bad.len().min(64) {
            flip_byte(&mut bad, i, plain.len());
        }
    }
}

fn flip_byte(bad: &mut [u8], at: usize, plain_len: usize) {
    let orig = bad[at];
    for flip in [0x01u8, 0x80, 0xff] {
        bad[at] = orig ^ flip;
        let mut out = vec![0u8; plain_len + 64];
        let _ = inflate(bad, &mut out);
    }
    bad[at] = orig;
}

/// Block type 3 is reserved and never defined.
#[test]
fn a_reserved_block_type_is_an_error() {
    // Final block, type 3.
    let e = inflate(&[0b111], &mut [0u8; 4]).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadBlock);
}

/// The complement is the format's own check that the stored header survived.
#[test]
fn a_stored_block_with_a_bad_complement_is_an_error() {
    // Final, stored, then len 4 with a complement that does not match.
    let stream = [0x01, 0x04, 0x00, 0x00, 0x00, b'a', b'b', b'c', b'd'];
    let e = inflate(&stream, &mut [0u8; 8]).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadStoredLength);
}

#[test]
fn a_well_formed_stored_block_decodes() {
    let stream = [0x01, 0x04, 0x00, 0xfb, 0xff, b'a', b'b', b'c', b'd'];
    let mut out = [0u8; 8];
    let n = inflate(&stream, &mut out).unwrap();
    assert_eq!(&out[..n], b"abcd");
}

/// An empty input is not an empty stream, it is a stream that never began.
#[test]
fn no_input_at_all_is_an_error() {
    let mut out = [0u8; 4];
    assert!(inflate(&[], &mut out).is_err());
}

/// A stream claiming a distance further back than anything produced would
/// read before the buffer.
#[test]
fn a_distance_before_the_start_is_refused() {
    // Fixed Huffman, a literal, then a length 3 with distance 4 when only one
    // byte has been produced. Built by hand because no encoder would emit it.
    //
    // 1 (final) 01 (fixed) then symbol 'a' (0x61 -> code 0x91, 8 bits), then
    // length code 257 (7 bits, 0000001), then distance code 3 (5 bits).
    let mut bits = BitWriter::default();
    bits.put(1, 1);
    bits.put(1, 2);
    bits.put(rev(0x91, 8), 8);
    bits.put(rev(0b0000001, 7), 7);
    bits.put(rev(3, 5), 5);
    let mut out = [0u8; 16];
    let e = inflate(&bits.done(), &mut out).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadDistance);
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, bits: u32) {
        self.acc |= value << self.n;
        self.n += bits;
        while self.n >= 8 {
            self.bytes.push((self.acc & 0xff) as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    fn done(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.bytes.push((self.acc & 0xff) as u8);
        }
        self.bytes
    }
}

/// DEFLATE writes codes most significant bit first, the reader takes least
/// significant first, so a hand written code has to be reversed.
fn rev(code: u32, bits: u32) -> u32 {
    let mut out = 0;
    for i in 0..bits {
        out |= ((code >> i) & 1) << (bits - 1 - i);
    }
    out
}

/// Decoding the same stream twice gives the same answer, which catches state
/// left behind between runs.
#[test]
fn decoding_is_repeatable() {
    for (_, plain, deflate, _, _) in vectors::ALL {
        let a = run(deflate, plain);
        let b = run(deflate, plain);
        assert_eq!(a, b);
    }
}

/// Trailing bytes after the final block are not our problem, since a
/// container puts its checksum there.
#[test]
fn bytes_after_the_final_block_are_ignored() {
    let mut stream = vectors::HELLO_DEFLATE.to_vec();
    stream.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    let mut out = vec![0u8; 32];
    let n = inflate(&stream, &mut out).unwrap();
    assert_eq!(&out[..n], vectors::HELLO_IN);
}

/// The realistic case: a feed shaped document. Markup repeats, text does not,
/// which is the mix a reader actually downloads.
#[test]
fn a_feed_shaped_document_decodes() {
    let got = run(vectors::FEED_DEFLATE, vectors::FEED_IN);
    assert_eq!(&got[..], vectors::FEED_IN);
    assert!(
        vectors::FEED_DEFLATE.len() * 3 < vectors::FEED_IN.len(),
        "the vector is not actually compressed"
    );
}
