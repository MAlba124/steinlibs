//! What decompression costs.
//!
//! ```text
//! cargo run --release -p stein-flate --example speed
//! ```
//!
//! Reported against the **uncompressed** size, because that is the number that
//! matters: a decoder's job is producing bytes, and quoting the compressed
//! rate makes a well compressed input look fast for no reason.

use std::time::{Duration, Instant};

use stein_flate::inflate;

#[path = "../src/inflate/vectors.rs"]
mod vectors;

fn main() {
    println!("stein-flate, best of five\n");
    let mut out = vec![0u8; 1 << 20];
    for (name, plain, deflate, _, _) in vectors::ALL {
        if plain.len() < 1024 {
            continue;
        }
        // Enough repetitions that the timer noise does not show.
        let reps = (8 << 20) / plain.len().max(1);
        // Both ends have to be hidden from the optimiser. Without hiding the
        // input the call is loop invariant and gets hoisted out entirely;
        // without consuming the output the writes are dead and get deleted.
        // Either one alone reports tens of gigabytes a second.
        let best = time(reps, || {
            let src = std::hint::black_box(deflate);
            let n = inflate(src, &mut out).unwrap_or(0);
            std::hint::black_box(&out[..n]);
        });
        // And check it really decoded, so a silent failure cannot read as
        // infinite throughput.
        let n = inflate(deflate, &mut out).unwrap_or(0);
        assert_eq!(n, plain.len(), "{name} did not decode");
        assert_eq!(&out[..n], *plain, "{name} decoded wrong");
        let total = (plain.len() * reps) as f64;
        println!(
            "{name:<14} {:>7.1} MB/s   {:>6.1}% of original   {} KiB",
            total / best.as_secs_f64() / 1e6,
            deflate.len() as f64 / plain.len() as f64 * 100.0,
            plain.len() / 1024,
        );
    }
}

fn time(reps: usize, mut f: impl FnMut()) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for _ in 0..reps {
            f();
        }
        best = best.min(t.elapsed());
    }
    best
}
