//! Which ring ops the kernel punts to `iou-wrk` threads, via context switches and worker runtime.
//! Run with `cargo run --release -p stein-io --example punt`.
//!
//! It drives a raw ring, built only where the crate has one. Elsewhere it prints that and exits.

#[cfg(uring)]
include!("linux.rs");

#[cfg(not(uring))]
fn main() {
    eprintln!("the punt example drives io_uring, on a target with the ring only");
}
