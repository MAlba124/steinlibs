//! stein-io against raw baselines of the same shape. Blocking syscalls, raw `io-uring` with
//! the ring flags the queue sets, raw epoll, then the stein queue and driver on both backends.
//!
//! `cargo bench -p stein-io --bench overhead -- [filter] [--reps N] [--scale F] [--once]
//! [--coop] [--cpu N] [--peer-cpu N] [--no-pin]`
//!
//! The filter is a substring of `workload/variant`, e.g. `disk-read` or `ping-unix/io-`,
//! or with a trailing `$` its end, so `qd32/io-uring$` leaves out `io-uring-region`.
//! `--once` runs one timed pass with no warmup and no page cache warming, for `strace -c`
//! and `perf`. Run without it first so the files exist and are cached.
//! `--coop` builds every ring with `COOP_TASKRUN` in place of `SINGLE_ISSUER` and
//! `DEFER_TASKRUN`, and the driver with `Io::with_backend` in place of `Io::single_issuer`.
//!
//! It measures `io_uring` and `epoll`, built only where the crate has the ring. Elsewhere it
//! prints that and exits.

#[cfg(uring)]
include!("linux.rs");

#[cfg(not(uring))]
fn main() {
    eprintln!("the overhead bench measures io_uring and epoll, on a target with the ring only");
}
