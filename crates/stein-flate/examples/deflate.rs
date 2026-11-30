//! What compression costs.
//!
//! ```text
//! cargo run --release -p stein-flate --example deflate -- speed FILE...
//! cargo run --release -p stein-flate --example deflate -- small FILE
//! cargo run --release -p stein-flate --example deflate -- slice FILE
//! cargo run --release -p stein-flate --example deflate -- once FILE
//! ```
//!
//! `speed` is megabytes of input a second and the ratio, by level. `small`
//! is the time for one whole response of 64 bytes, which is nearly all
//! fixed cost, and of 1, 4 and 16 KiB, reset included,
//! which is what a server compresses most. `slice` is how much input fits
//! a step of 100 microseconds, and the longest call seen when a body is
//! fed in pieces of that size. `once` is one run of each level on the
//! standard state and nothing else, as `level seconds bytes`, for a script
//! that takes turns with another compressor so both see the same machine.
//!
//! Best of several, in time the thread spent on a core and not time on
//! the wall, so being scheduled out is not counted. Sharing the core's
//! caches and its sibling still is, so on a machine that is doing other
//! things the numbers stay noisy. Pin it: `taskset -c 5`.

use std::time::{Duration, Instant};

use stein_flate::deflate::{Large, Single, Small, Standard};
use stein_flate::wrap::Format;
use stein_flate::{Deflater, Flush, Frame, Level, Step, gunzip, inflate};

const LEVELS: [Level; 4] = [Level::Fastest, Level::Fast, Level::Default, Level::High];

/// Files are cut to this, enough to be past every warm up.
const MOST: usize = 16 << 20;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mode, files) = match args.split_first() {
        Some((mode, files)) if !files.is_empty() => (mode.as_str(), files),
        _ => return eprintln!("usage: deflate speed|small|slice|once FILE..."),
    };
    if mode != "once" {
        sizes();
    }
    for path in files {
        let Ok(mut data) = std::fs::read(path) else {
            eprintln!("cannot read {path}");
            continue;
        };
        data.truncate(MOST);
        let name = path.rsplit('/').next().unwrap_or(path);
        match mode {
            "speed" => speed(name, &data),
            "small" => small(name, &data),
            "once" => once(&data),
            _ => slice(name, &data),
        }
    }
}

fn sizes() {
    println!("state  Large {} B", size_of::<Large>());
    println!("state  Standard {} B", size_of::<Standard>());
    println!("state  Small {} B", size_of::<Small>());
    println!("state  Single {} B", size_of::<Single>());
    let mut d = Box::new(Standard::new(Level::Default));
    let reps = 20_000_000;
    let best = time(5, || {
        for _ in 0..reps {
            std::hint::black_box(&mut *d).reset(Level::Default);
        }
    });
    println!(
        "reset  {:.1} ns\n",
        best.as_secs_f64() * 1e9 / f64::from(reps)
    );
}

/// Nanoseconds this thread has run, as the scheduler counts them. The
/// wall clock where there is no such file.
fn on_cpu(start: Instant) -> Duration {
    let ran = std::fs::read_to_string("/proc/thread-self/schedstat").ok();
    let ns = ran.and_then(|s| s.split(' ').next()?.parse::<u64>().ok());
    ns.map_or(start.elapsed(), Duration::from_nanos)
}

/// The shortest of `runs` runs. Each has to last many scheduler ticks,
/// the count is only brought up to date on one.
fn time(runs: usize, mut f: impl FnMut()) -> Duration {
    let start = Instant::now();
    let mut best = Duration::MAX;
    for _ in 0..runs {
        let t = on_cpu(start);
        f();
        best = best.min(on_cpu(start) - t);
    }
    best
}

/// The whole of `data` in one call. Bytes written.
fn whole<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    level: Level,
    data: &[u8],
    out: &mut [u8],
) -> usize {
    d.reset(level);
    let t = d.deflate(data, out, Flush::Finish);
    assert_eq!(t.step, Step::Done, "the output buffer was too small");
    t.written
}

fn speed_on<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    what: &str,
    data: &[u8],
) {
    let mut out = vec![0u8; Deflater::<W, H, C, S>::bound(data.len(), 0)];
    let mut back = vec![0u8; data.len()];
    for level in LEVELS {
        let mut n = 0;
        let runs = if level == Level::High { 2 } else { 4 };
        let best = time(runs, || {
            n = whole(d, level, std::hint::black_box(data), &mut out);
            std::hint::black_box(&out[..n]);
        });
        assert_eq!(inflate(&out[..n], &mut back), Ok(data.len()));
        assert!(back == data, "{what} {level:?} decoded wrong");
        println!(
            "{what:<24} {:<8} {:>7.1} MB/s   {:>6.2}% of original   {n} B",
            format!("{level:?}"),
            data.len() as f64 / best.as_secs_f64() / 1e6,
            n as f64 / data.len() as f64 * 100.0,
        );
    }
}

fn once(data: &[u8]) {
    let d = &mut *Box::new(Standard::new(Level::Default));
    let mut out = vec![0u8; Standard::bound(data.len(), 0)];
    for level in LEVELS {
        let mut n = 0;
        let best = time(1, || {
            n = whole(d, level, std::hint::black_box(data), &mut out);
            std::hint::black_box(&out[..n]);
        });
        println!("{level:?} {} {n}", best.as_secs_f64());
    }
}

fn speed(name: &str, data: &[u8]) {
    let standard = &mut *Box::new(Standard::new(Level::Default));
    speed_on(standard, &format!("{name} Standard"), data);
    speed_on(
        &mut *Box::new(Large::new(Level::Default)),
        &format!("{name} Large"),
        data,
    );
    speed_on(
        &mut *Box::new(Small::new(Level::Default)),
        &format!("{name} Small"),
        data,
    );
    speed_on(
        &mut *Box::new(Single::new(Level::Default)),
        &format!("{name} Single"),
        data,
    );
    println!();
}

/// One gzip response, which is a reset, a frame and one call. Nanoseconds
/// and bytes.
fn respond<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    level: Level,
    body: &[u8],
) -> (f64, usize) {
    let mut out = vec![0u8; body.len() + 64];
    let mut back = vec![0u8; body.len()];
    let reps = (16 << 20) / body.len().max(1);
    let mut n = 0;
    let best = time(7, || {
        for _ in 0..reps {
            d.reset(level);
            let mut f = Frame::new(Format::Gzip);
            let t = f.deflate(d, std::hint::black_box(body), &mut out, Flush::Finish);
            n = t.written;
            std::hint::black_box(&out[..n]);
        }
    });
    assert_eq!(gunzip(&out[..n], &mut back), Ok(body.len()));
    (best.as_secs_f64() * 1e9 / reps as f64, n)
}

fn small(name: &str, data: &[u8]) {
    let standard = &mut *Box::new(Standard::new(Level::Default));
    let small = &mut *Box::new(Small::new(Level::Default));
    let single = &mut *Box::new(Single::new(Level::Default));
    for size in [64, 1024, 4096, 16_384] {
        let body = &data[..size.min(data.len())];
        for level in [Level::Fastest, Level::Default] {
            let a = respond(standard, level, body);
            let b = respond(small, level, body);
            let c = respond(single, level, body);
            println!(
                "{name} {size:>6} B {:<8} Standard {:>7.1} us {:>5} B   \
                 Small {:>7.1} us {:>5} B   Single {:>7.1} us {:>5} B",
                format!("{level:?}"),
                a.0 / 1e3,
                a.1,
                b.0 / 1e3,
                b.1,
                c.0 / 1e3,
                c.1,
            );
        }
    }
    println!();
}

/// A body fed `piece` bytes a call into a buffer that is taken away when
/// it fills. The longest call and the mean one.
fn stepped(d: &mut Standard, level: Level, data: &[u8], piece: usize) -> (Duration, Duration) {
    let mut out = vec![0u8; 1 << 16];
    d.reset(level);
    let (mut at, mut calls) = (0, 0u32);
    let (mut worst, mut total) = (Duration::ZERO, Duration::ZERO);
    loop {
        let end = (at + piece).min(data.len());
        let flush = if end == data.len() {
            Flush::Finish
        } else {
            Flush::None
        };
        let t = Instant::now();
        let got = d.deflate(&data[at..end], &mut out, flush);
        let took = t.elapsed();
        at += got.read;
        calls += 1;
        worst = worst.max(took);
        total += took;
        if got.step == Step::Done {
            return (worst, total / calls);
        }
    }
}

fn slice(name: &str, data: &[u8]) {
    let d = &mut *Box::new(Standard::new(Level::Default));
    let mut out = vec![0u8; Standard::bound(data.len(), 0)];
    for level in LEVELS {
        let reps = ((8 << 20) / data.len().max(1)).max(1);
        let mut once = |_| {
            let n = whole(d, level, std::hint::black_box(data), &mut out);
            std::hint::black_box(&out[..n]);
        };
        let best = time(3, || (0..reps).for_each(&mut once));
        let per = (data.len() * reps) as f64 / (best.as_secs_f64() * 1e4);
        // The piece a caller would pick, a power of two under the mean.
        let piece = (per as usize).next_power_of_two() / 2;
        let runs = (0..5).map(|_| stepped(d, level, data, piece.max(64)));
        let (worst, mean) = runs.min().unwrap_or_default();
        println!(
            "{name} {:<8} {per:>8.0} B per 100 us   pieces of {piece:>6} B: \
             mean {:>5.1} us, longest {:>6.1} us",
            format!("{level:?}"),
            mean.as_secs_f64() * 1e6,
            worst.as_secs_f64() * 1e6,
        );
    }
    println!();
}
