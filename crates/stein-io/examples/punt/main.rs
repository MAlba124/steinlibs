//! Which ring ops the kernel punts to `iou-wrk` threads, via context switches and worker runtime.
//! Run with `cargo run --release -p stein-io --example punt`.
//!
//! Linux only, it drives a raw ring. Elsewhere it prints that and exits.

#[cfg(target_os = "linux")]
include!("linux.rs");

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the punt example drives io_uring, Linux only");
}
