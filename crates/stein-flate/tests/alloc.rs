//! Compressing allocates nothing. Not a stream fed in slices with a flush
//! in the middle, not its end, a reset, or the next stream on the same
//! state.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_arena::counting;
use stein_flate::deflate::{Large, Single, Small, Standard};
use stein_flate::wrap::Format;
use stein_flate::{Deflater, Flush, Frame, Level, Step, gunzip, inflate, unzlib};

#[global_allocator]
static ALLOC: stein_arena::Counting = stein_arena::Counting;

const LEVELS: [Level; 4] = [Level::Fastest, Level::Fast, Level::Default, Level::High];

/// Words, a run and bytes that do not repeat, enough for several blocks
/// of every kind and a slide of the window.
fn input() -> Vec<u8> {
    let mut v = Vec::new();
    let mut s = 0x1234_5678u32;
    while v.len() < 150_000 {
        s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        match s >> 30 {
            0 => v.extend_from_slice(b"the window holds what was said before "),
            1 => v.extend_from_slice(&[(s >> 8) as u8; 40]),
            _ => v.extend((0..60).map(|i| (s >> (i % 24)) as u8 ^ i as u8)),
        }
    }
    v
}

/// One stream through `d`, input and output in slices of the given sizes,
/// a sync flush half way. The bytes written.
fn stream<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    format: Format,
    data: &[u8],
    (step_in, step_out): (usize, usize),
    out: &mut [u8],
) -> usize {
    let mut f = Frame::new(format);
    let (mut at, mut w) = (0, 0);
    loop {
        let end = (at + step_in).min(data.len());
        let flush = match end {
            e if e == data.len() => Flush::Finish,
            e if e >= data.len() / 2 && at < data.len() / 2 => Flush::Sync,
            _ => Flush::None,
        };
        let room = (w + step_out).min(out.len());
        let t = f.deflate(d, &data[at..end], &mut out[w..room], flush);
        at += t.read;
        w += t.written;
        if t.step == Step::Done {
            return w;
        }
    }
}

fn exercise<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    data: &[u8],
    out: &mut [u8],
    back: &mut [u8],
) {
    for level in LEVELS {
        for (format, steps) in [
            (Format::Raw, (data.len(), out.len())),
            (Format::Zlib, (4096, 1024)),
            (Format::Gzip, (333, 7)),
        ] {
            d.reset(level);
            let n = stream(d, format, data, steps, out);
            let got = match format {
                Format::Raw => inflate(&out[..n], back),
                Format::Zlib => unzlib(&out[..n], back),
                Format::Gzip => gunzip(&out[..n], back),
            };
            assert_eq!(got, Ok(data.len()));
            assert!(back == data);
        }
    }
}

#[test]
fn compressing_does_not_allocate() {
    // Reserved once at startup, as a server does.
    let data = input();
    let mut out = vec![0u8; Large::bound(data.len(), 1) + 18];
    let mut back = vec![0u8; data.len()];
    let mut large = Box::new(Large::new(Level::Default));
    let mut standard = Box::new(Standard::new(Level::Default));
    let mut small = Box::new(Small::new(Level::Default));
    let mut single = Box::new(Single::new(Level::Default));
    counting::arm();
    let before = counting::thread_count();

    exercise(&mut *large, &data, &mut out, &mut back);
    exercise(&mut *standard, &data, &mut out, &mut back);
    exercise(&mut *small, &data, &mut out, &mut back);
    exercise(&mut *single, &data, &mut out, &mut back);

    assert_eq!(
        counting::thread_count() - before,
        0,
        "allocations while compressing"
    );
}
