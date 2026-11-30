#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::frame::Frame;
use crate::inflate::inflate;
use crate::wrap::{Format, gunzip, unzlib};
use std::boxed::Box;
use std::format;
use std::string::String;
use std::vec;
use std::vec::Vec;

use crate::inflate::tests::vectors;

mod sweep;

/// Blocks of sixteen symbols in a 512 byte window, so every boundary the
/// encoder has is crossed within a few hundred bytes.
type Tiny = Deflater<1024, 64, 512, 16>;

const LEVELS: [Level; 4] = [Level::Fastest, Level::Fast, Level::Default, Level::High];
/// The most input a test gives [`Level::High`] where it gives every level
/// the same.
pub const HIGH_MOST: usize = 20_000;
const FORMATS: [Format; 3] = [Format::Raw, Format::Zlib, Format::Gzip];

/// splitmix64, seeded per case so a failure names its seed.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    pub fn chance(&mut self, in_n: usize) -> bool {
        self.below(in_n) == 0
    }
}

pub fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut rng = Rng(seed);
    (0..n).map(|_| rng.next() as u8).collect()
}

const WORDS: [&str; 16] = [
    "the", "window", "of", "a", "stream", "holds", "what", "was", "said", "before", "and",
    "compress", "ion", "finds", "it", "again",
];

pub fn text(seed: u64, n: usize) -> Vec<u8> {
    let mut rng = Rng(seed);
    let mut v = Vec::with_capacity(n + 16);
    while v.len() < n {
        v.extend_from_slice(WORDS[rng.below(16)].as_bytes());
        v.push(if rng.chance(12) { b'\n' } else { b' ' });
    }
    v.truncate(n);
    v
}

/// How one run cuts its input and output, and where it flushes.
pub struct Cuts {
    pub rng: Rng,
    /// Largest input slice and largest output slice, each at least one.
    pub max_in: usize,
    pub max_out: usize,
    /// Offsets into the input where a sync flush falls, ascending.
    pub syncs: Vec<usize>,
    /// Finish with an empty slice after the input, not with its last one.
    pub late: bool,
}

impl Cuts {
    pub fn whole() -> Cuts {
        Cuts {
            rng: Rng(0),
            max_in: usize::MAX,
            max_out: usize::MAX,
            syncs: Vec::new(),
            late: false,
        }
    }

    pub fn of(max_in: usize, max_out: usize) -> Cuts {
        Cuts {
            max_in,
            max_out,
            ..Cuts::whole()
        }
    }
}

/// The stream and, for each sync flush, how much input and output there
/// was when it completed.
pub struct Packed {
    pub bytes: Vec<u8>,
    pub marks: Vec<(usize, usize)>,
}

/// One slice of input offered with one flush until the encoder has taken
/// it, the output drained through slices the cuts choose. True at the end
/// of the stream.
fn feed<const W: usize, const H: usize, const C: usize, const S: usize>(
    (d, f): (&mut Deflater<W, H, C, S>, &mut Frame),
    piece: &[u8],
    flush: Flush,
    cuts: &mut Cuts,
    out: &mut Vec<u8>,
) -> bool {
    let mut buf = vec![0u8; cuts.max_out.min(1 << 17)];
    let mut fed = 0;
    for _ in 0..piece.len() * 4 + (1 << 20) {
        let room = 1 + cuts.rng.below(buf.len());
        let t = f.deflate(d, &piece[fed..], &mut buf[..room], flush);
        fed += t.read;
        out.extend_from_slice(&buf[..t.written]);
        match t.step {
            Step::Done => return true,
            Step::NeedInput => {
                assert_eq!(fed, piece.len(), "wanted input with some left");
                return false;
            }
            Step::OutputFull => {}
        }
    }
    panic!("the encoder stopped making progress");
}

/// Compress `data` in `format` the way `cuts` says.
pub fn pack<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    format: Format,
    data: &[u8],
    cuts: &mut Cuts,
) -> Packed {
    let mut f = Frame::new(format);
    let mut p = Packed {
        bytes: Vec::new(),
        marks: Vec::new(),
    };
    let (mut at, mut next) = (0, 0);
    loop {
        let stop = cuts.syncs.get(next).copied().unwrap_or(data.len());
        let n = (1 + cuts.rng.below(cuts.max_in.min(1 << 17))).min(stop - at);
        let piece = &data[at..at + n];
        at += n;
        let flush = if at == data.len() && !cuts.late {
            Flush::Finish
        } else if at == stop && at < data.len() {
            Flush::Sync
        } else {
            Flush::None
        };
        if feed((d, &mut f), piece, flush, cuts, &mut p.bytes) {
            return p;
        }
        if flush == Flush::Sync {
            next += 1;
            p.marks.push((at, p.bytes.len()));
        }
        if at == data.len() {
            assert!(feed((d, &mut f), &[], Flush::Finish, cuts, &mut p.bytes));
            return p;
        }
    }
}

pub fn unpack(format: Format, bytes: &[u8], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let n = match format {
        Format::Raw => inflate(bytes, &mut out),
        Format::Zlib => unzlib(bytes, &mut out),
        Format::Gzip => gunzip(bytes, &mut out),
    };
    let n = n.unwrap_or_else(|e| panic!("{format:?} did not decode: {e}"));
    out.truncate(n);
    out
}

fn header_len(format: Format) -> usize {
    match format {
        Format::Raw => 0,
        Format::Zlib => 2,
        Format::Gzip => 10,
    }
}

/// Decodes to the input, stays inside the bound, and at every sync flush
/// the output so far ends on the marker and decodes to the input so far.
pub fn check<const W: usize, const H: usize, const C: usize, const S: usize>(
    what: &str,
    format: Format,
    data: &[u8],
    p: &Packed,
) {
    let got = unpack(format, &p.bytes, data.len());
    assert!(got == data, "{what} decoded to something else");
    let bound = Deflater::<W, H, C, S>::bound(data.len(), p.marks.len());
    let most = bound + Frame::overhead(format);
    assert!(
        p.bytes.len() <= most,
        "{what} grew to {} past the bound {most}",
        p.bytes.len()
    );
    for &(plain, packed) in &p.marks {
        let so_far = &p.bytes[..packed];
        assert!(so_far.ends_with(&[0, 0, 0xff, 0xff]), "{what} no marker");
        // A final empty stored block ends it for the one shot decoder.
        let mut ended = so_far[header_len(format)..].to_vec();
        ended.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
        let got = unpack(Format::Raw, &ended, plain);
        assert!(got == data[..plain], "{what} flush at {plain} lost bytes");
    }
}

/// Every level and format through one state. The containers hold the raw
/// stream, and slicing changes nothing, a byte at a time for both sides
/// when the input is short, odd sizes when it is long.
fn round<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    name: &str,
    data: &[u8],
) {
    for level in LEVELS {
        // The longest chains take too long unoptimised on long inputs.
        let data = match level {
            Level::High => &data[..data.len().min(HIGH_MOST)],
            _ => data,
        };
        d.reset(level);
        let raw = pack(d, Format::Raw, data, &mut Cuts::whole()).bytes;
        for format in FORMATS {
            let what = format!("{name} {level:?} {format:?}");
            d.reset(level);
            let whole = pack(d, format, data, &mut Cuts::whole());
            check::<W, H, C, S>(&what, format, data, &whole);
            let tail = Frame::overhead(format) - header_len(format);
            let body = &whole.bytes[header_len(format)..whole.bytes.len() - tail];
            assert!(body == raw, "{what} is not the raw stream framed");
        }
        let mut cuts = match data.len() {
            0..=3000 => Cuts::of(1, 1),
            _ => Cuts::of(997, 613),
        };
        d.reset(level);
        let fine = pack(d, Format::Raw, data, &mut cuts);
        assert!(fine.bytes == raw, "{name} {level:?} differs when sliced");
    }
}

/// Every size of state for a short input. A long one leaves out the two
/// that differ from [`Standard`] in table sizes alone and the one whose
/// blocks are a few bytes, which the sweep plays anyway.
fn round_all(name: &str, data: &[u8]) {
    round(&mut *Box::new(Standard::new(Level::Default)), name, data);
    round(&mut *Box::new(Small::new(Level::Default)), name, data);
    if data.len() <= 10_000 {
        round(&mut *Box::new(Tiny::new(Level::Default)), name, data);
        round(&mut *Box::new(Large::new(Level::Default)), name, data);
        round(&mut *Box::new(Single::new(Level::Default)), name, data);
    }
}

fn raw(level: Level, data: &[u8]) -> Vec<u8> {
    let mut d = Box::new(Standard::new(level));
    pack(&mut *d, Format::Raw, data, &mut Cuts::whole()).bytes
}

/// BTYPE of a stream's first block.
fn first_kind(stream: &[u8]) -> u8 {
    (stream[0] >> 1) & 3
}

#[test]
fn empty_input_is_the_stream_zlib_writes() {
    round_all("empty", &[]);
    for level in LEVELS {
        assert_eq!(raw(level, &[]), vectors::EMPTY_DEFLATE);
    }
    let mut d = Box::new(Standard::new(Level::Default));
    let z = pack(&mut *d, Format::Zlib, &[], &mut Cuts::whole());
    assert_eq!(z.bytes, vectors::EMPTY_ZLIB);
}

/// No match in it, so there is one way to write it, and zlib's bytes are
/// in the decoder's vectors.
#[test]
fn a_short_literal_run_is_the_stream_zlib_writes() {
    for level in LEVELS {
        assert_eq!(raw(level, vectors::HELLO_IN), vectors::HELLO_DEFLATE);
    }
    let mut d = Box::new(Standard::new(Level::Default));
    let z = pack(&mut *d, Format::Zlib, vectors::HELLO_IN, &mut Cuts::whole());
    assert_eq!(z.bytes, vectors::HELLO_ZLIB);
}

#[test]
fn one_byte_round_trips() {
    for b in [0u8, 1, b'a', 143, 144, 255] {
        round_all("one byte", &[b]);
    }
}

#[test]
fn runs_of_one_byte_round_trip() {
    for n in [2, 3, 4, 257, 258, 259, 260, 516, 517, 1000, 70_000] {
        round_all(&format!("{n} zeros"), &vec![0u8; n]);
        round_all(&format!("{n} sevens"), &vec![7u8; n]);
    }
    let packed = raw(Level::Default, &vec![0u8; 70_000]);
    assert!(packed.len() < 200, "70000 zeros took {}", packed.len());
}

/// Bytes with nothing to find go out stored, and cost what the bound says.
#[test]
fn incompressible_data_falls_back_to_stored_blocks() {
    for n in [1, 100, 5000, 32_506, 65_535, 65_536, 100_000] {
        let data = noise(n as u64, n);
        round_all(&format!("{n} random"), &data);
    }
    let data = noise(9, 200_000);
    for level in LEVELS {
        let packed = raw(level, &data);
        assert_eq!(first_kind(&packed), 0, "{level:?} did not store");
        assert!(packed.len() <= Standard::bound(data.len(), 0));
        // Stored all the way, five bytes a block.
        let blocks = packed.len() - data.len();
        assert!(
            blocks.is_multiple_of(5) && blocks <= 5 * 30,
            "{level:?} {blocks}"
        );
    }
}

#[test]
fn the_bound_is_the_stated_one() {
    // Blocks of at most 8192 symbols, so at least that many bytes.
    assert_eq!(Standard::bound(0, 0), 5);
    assert_eq!(Standard::bound(8192, 0), 8192 + 10);
    assert_eq!(Standard::bound(100_000, 2), 100_000 + 5 * 13 + 20);
    assert_eq!(Small::bound(2048, 0), 2048 + 10);
    assert_eq!(Tiny::bound(16, 0), 16 + 10);
    // With room for more symbols than the window lets a block cover, a
    // block is closed by its bytes, 512 - 262 - 1 of them at least.
    assert_eq!(Deflater::<1024, 64, 512, 4096>::bound(249, 0), 249 + 10);
}

#[test]
fn text_compresses_with_dynamic_codes() {
    let data = text(3, 60_000);
    round_all("text", &data);
    for level in LEVELS {
        let packed = raw(level, &data);
        assert_eq!(first_kind(&packed), 2, "{level:?} is not dynamic");
        assert!(packed.len() * 3 < data.len(), "{level:?} {}", packed.len());
    }
    // A handful of bytes is cheaper with the fixed codes.
    assert_eq!(first_kind(&raw(Level::Default, b"abcabcabcabc")), 1);
}

#[test]
fn the_decoders_vectors_round_trip() {
    for (name, plain, _, _, _) in vectors::ALL {
        round_all(name, plain);
    }
}

/// Lengths around every size the encoder has, which are the window, its
/// buffer, the pad at its end, a block's symbols and its bytes, the pull.
#[test]
fn inputs_around_every_boundary_round_trip() {
    let edges = [
        258, 262, 512, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_528, 65_536,
    ];
    let mut standard = Box::new(Standard::new(Level::Default));
    for edge in edges {
        for n in edge - 1..=edge + 1 {
            round(&mut *standard, &format!("{n} text"), &text(n as u64, n));
        }
        for n in (edge - 1..=edge + 1).filter(|&n| n <= 8200) {
            round_all(&format!("{n} text"), &text(n as u64, n));
        }
        let mixed: Vec<u8> = text(edge as u64, edge)
            .into_iter()
            .chain(noise(edge as u64, edge / 2))
            .chain(vec![b'x'; edge + 1])
            .collect();
        round(&mut *standard, &format!("{edge} mixed"), &mixed);
    }
    // The smaller window's own edges.
    let mut small = Box::new(Small::new(Level::Default));
    for n in [8183, 8184, 8192, 16_375, 16_376, 16_377, 16_384, 40_000] {
        round(&mut *small, &format!("{n} text"), &text(n as u64, n));
    }
}

/// A match of every length, each a distance back that only it is found at.
#[test]
fn every_match_length_round_trips() {
    let mut data = Vec::new();
    for len in 3..=300usize {
        let piece = noise(len as u64, len);
        data.extend_from_slice(&piece);
        data.extend_from_slice(&[len as u8, 0xfe]);
        data.extend_from_slice(&piece);
        data.push(0xfd);
    }
    round_all("every length", &data);
}

/// Repeats at the far edge of the window. At exactly 32768 the match is
/// still found, a byte further it cannot be expressed.
#[test]
fn distances_around_the_window_round_trip() {
    for dist in [1, 2, 8191, 8192, 8193, 32_767, 32_768, 32_769, 40_000] {
        let mut data = noise(dist as u64, dist);
        data.extend_from_within(..dist.min(3000));
        data.extend_from_within(..dist.min(3000));
        round_all(&format!("distance {dist}"), &data);
    }
    let size = |dist: usize| {
        let mut data = noise(1, dist);
        data.extend_from_within(..);
        let mut d = Box::new(Large::new(Level::Default));
        pack(&mut *d, Format::Raw, &data, &mut Cuts::whole())
            .bytes
            .len()
    };
    assert!(size(32_768) < 32_768 + 1000, "{}", size(32_768));
    assert!(size(32_769) > 65_000);
}

/// A sync flush asked twice with nothing between writes one marker.
#[test]
fn a_sync_flush_with_nothing_new_writes_nothing() {
    let mut d = Box::new(Standard::new(Level::Default));
    let mut out = [0u8; 256];
    let t = d.deflate(b"some bytes", &mut out, Flush::Sync);
    assert_eq!((t.read, t.step), (10, Step::NeedInput));
    assert!(out[..t.written].ends_with(&[0, 0, 0xff, 0xff]));
    let again = d.deflate(&[], &mut out, Flush::Sync);
    assert_eq!((again.written, again.step), (0, Step::NeedInput));
    // On a new stream there is nothing but the marker.
    d.reset(Level::Default);
    let t = d.deflate(&[], &mut out, Flush::Sync);
    assert_eq!(&out[..t.written], [0, 0, 0, 0xff, 0xff]);
}

#[test]
fn a_finished_stream_takes_no_more() {
    let mut d = Box::new(Standard::new(Level::Default));
    let mut out = [0u8; 64];
    let t = d.deflate(b"abc", &mut out, Flush::Finish);
    assert_eq!(t.step, Step::Done);
    let more = d.deflate(b"def", &mut out, Flush::None);
    assert_eq!((more.read, more.written, more.step), (0, 0, Step::Done));
}

/// No room at all is an answer and not a hang. The input is taken as far
/// as the window holds it, and the block waits.
#[test]
fn no_output_room_is_reported() {
    let data = text(1, 300_000);
    let mut d = Box::new(Standard::new(Level::Fastest));
    let t = d.deflate(&data, &mut [], Flush::Finish);
    assert_eq!(t.step, Step::OutputFull);
    assert!(t.read > 0 && t.read < data.len());
    let again = d.deflate(&data[t.read..], &mut [], Flush::Finish);
    assert_eq!((again.read, again.step), (0, Step::OutputFull));
}

/// What a call can have to search is its own input, one pull and the
/// lookahead, so input is not taken faster than it is searched.
#[test]
fn input_is_taken_only_as_it_is_searched() {
    let data = text(2, 200_000);
    let mut d = Box::new(Standard::new(Level::Default));
    let mut out = vec![0u8; 1 << 16];
    let (mut at, mut calls) = (0, 0);
    while at < data.len() {
        let piece = &data[at..(at + 1000).min(data.len())];
        let t = d.deflate(piece, &mut out, Flush::None);
        at += t.read;
        calls += 1;
        let backlog = d.lz.end - d.lz.s;
        assert!(backlog < lz::LOOKAHEAD + lz::PULL, "{backlog} unsearched");
    }
    assert!(calls >= 200);
}

/// A state that compressed other streams, or whose positions are about
/// to run out of bits, writes what a new one does.
#[test]
fn the_output_does_not_depend_on_what_came_before() {
    let data: Vec<u8> = text(5, 150_000)
        .into_iter()
        .chain(noise(5, 3000))
        .chain(text(5, 150_000))
        .collect();
    for level in LEVELS {
        let fresh = raw(level, &data);
        let mut d = Box::new(Standard::new(Level::High));
        for other in [text(6, 70_000), noise(7, 500), text(5, 150_000)] {
            pack(&mut *d, Format::Raw, &other, &mut Cuts::of(999, 77));
            d.reset(level);
        }
        let used = pack(&mut *d, Format::Raw, &data, &mut Cuts::whole());
        assert!(used.bytes == fresh, "{level:?} after other streams");
        // Left in the middle of a stream, then reset.
        d.reset(level);
        d.deflate(&data[..50_000], &mut [0u8; 100], Flush::Sync);
        d.reset(level);
        let used = pack(&mut *d, Format::Raw, &data, &mut Cuts::whole());
        assert!(used.bytes == fresh, "{level:?} after an abandoned stream");
    }
}

#[test]
fn positions_running_out_are_moved_down_unseen() {
    let data: Vec<u8> = text(8, 200_000);
    for level in LEVELS {
        let fresh = raw(level, &data);
        // The limit is crossed by a slide in the middle of the stream.
        let mut d = Box::new(Standard::new(level));
        d.lz.base = lz::LIMIT - 70_000;
        let moved = pack(&mut *d, Format::Raw, &data, &mut Cuts::whole());
        assert!(d.lz.base < 1 << 20, "the positions were not moved");
        assert!(moved.bytes == fresh, "{level:?} across the move");
        // And by a reset, which clears the table instead.
        d.lz.base = lz::LIMIT - 10;
        d.reset(level);
        assert_eq!(d.lz.base, lz::START);
        let cleared = pack(&mut *d, Format::Raw, &data, &mut Cuts::whole());
        assert!(cleared.bytes == fresh, "{level:?} after the clear");
    }
}

/// The levels are ordered by what they find on text.
#[test]
fn a_higher_level_is_not_larger_on_text() {
    let data = text(11, 120_000);
    let sizes: Vec<usize> = LEVELS.iter().map(|&l| raw(l, &data).len()).collect();
    assert!(
        sizes.windows(2).all(|w| w[0] >= w[1]),
        "sizes by level {sizes:?}"
    );
}

#[test]
fn the_presets_are_the_sizes_the_docs_say() {
    // The tables, and 5048 bytes of counts, codes and a header's items.
    assert_eq!(size_of::<Large>(), 320 * 1024 + 5048);
    assert_eq!(size_of::<Standard>(), 224 * 1024 + 5048);
    assert_eq!(size_of::<Small>(), 56 * 1024 + 5048);
    assert_eq!(size_of::<Single>(), 160 * 1024 + 5048);
    assert_eq!(Standard::WINDOW, crate::WINDOW);
}

/// A name for a failure, short enough to read.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().take(32).map(|b| format!("{b:02x}")).collect()
}
