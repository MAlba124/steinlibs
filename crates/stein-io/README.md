# stein-io

Completion-based I/O for Linux, Android and Apple targets. On Linux it runs on `io_uring`
when the kernel allows it, picked at runtime since seccomp and containers often turn it off.
Elsewhere, or when asked, a readiness backend emulates the ring over `epoll` (Linux,
Android) or `kqueue` (Apple). The ring is built on the Linux arches the `io-uring` crate has
bindings for, x86_64, aarch64, riscv64, loongarch64 and powerpc64. Other Linux arches, 32-bit
x86 and ARM among them, build on `epoll` alone, unless built with
`RUSTFLAGS=--cfg=io_uring_skip_arch_check` to take that crate's bindings as they are. The
operation tables are reserved at start and take memory as they are first used. Pushing and
reaping an operation allocates nothing.

The ring needs kernel 5.11, an older kernel gets `epoll`. Its waits use only `epoll_wait`
and `epoll_pwait`, which every kernel with `epoll` has, cutting a wait past about 24.8 days
into several. An operation that needs a newer call, `openat2` or `statx` say, fails there
with `ENOSYS`.

Two layers:

- `queue::Queue`, always built: a slot queue that owns no buffers. The caller pushes a
  `queue::Op` naming memory through `queue::Mem` and gets back one `queue::Cqe` per
  operation, more for a multishot one. A consumer of the queue alone sets
  `default-features = false` and skips the driver and its `stein-core` dependency.
- `Io`, the driver, behind the default `driver` feature: owns an arena of equal buffers, an
  operation table and the descriptors it is given. Operations name buffers by id, so the
  caller never holds `&mut` to memory the kernel may write. Completions come back as
  `Completion`, named by `OpId` and `Kind`. The feature adds the `buf`, `op`, `file`, `dir`,
  `net` and `whole` modules.

```rust
use std::time::Duration;
use stein_io::queue::{Op, Owned, Queue, Setup, Want};

let mut queue = Queue::new(Owned::new(8, 0), Setup::new(Want::Any)).expect("a backend");
queue.push(Op::Nop, 7).expect("a free slot");
let done = loop {
    if let Some(done) = queue.pop() {
        break done;
    }
    queue.tick(Some(Duration::from_millis(10))).expect("tick");
};
assert_eq!((done.user, done.result()), (7, Ok(0)));
```

## Safety

The queue is sound as long as the callers of its three `unsafe` functions keep their
contracts. Each one lends memory to the kernel by address:

- `queue::Mem::raw`: the bytes stay valid, and nobody else touches them, until every
  operation naming them has had its final completion taken. Forever, if the queue drops
  first.
- `Queue::register`: the region stays valid until it is unregistered or the queue drops,
  and past the drop while an operation on it is in flight.
- `Queue::add_group`: the provided buffer ring stays valid until the queue drops.

The driver keeps these contracts for its own memory, so its safe API needs none of them.

On the ring, `Queue::as_fd`, `Io::as_fd` and `Io::mailbox` expose the ring descriptor.
Whoever holds a duplicate of it can post a forged completion from raw `io_uring` code and
make the queue free memory the kernel still uses. Hand those descriptors only to code you
trust as much as this crate.

Dropping a `Queue` or an `Io` with operations in flight cancels them and waits up to two
seconds for the kernel to let go. If it does not, the memory it may still touch is leaked
on purpose rather than freed.

## Proofs

The buffer pool, the message layout, the group holds and the driver's op table have Kani
proofs, in the `kani_proofs.rs` next to each. With `cargo install --locked kani-verifier`
and `cargo kani setup` done once, `cargo kani -p stein-io --all-features` runs them, and so
does `cargo xtask check` when Kani is there. Written with Kani 0.68, they take about five
minutes on four cores and up to a few gigabytes each. No other build compiles them.

## Design choices

These are deliberate, and each has a cost the user should know about.

- Operation slots retire. A driver slot serves 2^31 operations and a queue slot 2^32,
  then each retires for good, so an id or key that old never names a new operation. A
  long running process loses capacity slowly. `Io::retired_ops` and
  `Queue::retired_slots` count what is lost, and only a new driver or queue gets it back.
- `OpId` is `stein_core::handle::Handle`, so `stein-core` is a public dependency of the
  driver. A breaking release of it is a breaking release of this crate. The queue alone
  does not depend on it.
- `rustix` is a public dependency. `Errno` is the error of every operation result and of
  `IoError::Kernel`, and `Mode`, `OFlags`, `ResolveFlags`, `Statx` and `StatxTimestamp`
  appear in the queue's operations. A breaking release of `rustix` is a breaking release
  of this crate. Name these types through this crate, as `stein_io::Errno` or
  `stein_io::queue::Statx`, since on Apple targets `ResolveFlags`, `Statx` and
  `StatxTimestamp` are this crate's own types of the same shape, not `rustix`'s.
- The driver names descriptors by raw number. `Io::own` and an accept hand one out, and
  every later call takes it, with no generation to tell a closed descriptor's number from
  the one the kernel reuses it for. A number kept past `Io::close` names whatever holds it
  next. This is not memory unsafety, but the caller has to forget a number when closing
  it.

The minimum supported Rust version is 1.100.

Licensed under the MIT license, see `LICENSE`.
