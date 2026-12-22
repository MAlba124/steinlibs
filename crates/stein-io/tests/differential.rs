//! Seeded races on `Queue` and `Io` across `Uring` and `Epoll`. No backend promises how a
//! race ends, so these check what must hold however it does. `parity.rs` compares outcomes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use stein_io::driver::Io;
use stein_io::op::OpId;
use stein_io::queue::{Backend, Cqe, Fd, Group, Key, Mem, Op, Owned, Queue, Setup, Want};
use stein_io::{BufId, Storage};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() % bound) as usize
        }
    }
}

fn unix_pair() -> (OwnedFd, OwnedFd) {
    socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .unwrap()
}

struct QueueRig {
    queue: Queue,
    group: Group,
    ring_mem: Vec<u8>,
    sock_a: OwnedFd,
    sock_b: OwnedFd,
    send_buf: [u8; 64],
    recv_buf: [u8; 64],
    send_user: Option<u64>,
    recv_user: Option<u64>,
    live_ops: Vec<(u64, Key)>,
    next_user: u64,
}

impl QueueRig {
    fn new(want: Want, cap: usize) -> Option<Self> {
        let mut queue = Queue::new(Owned::with_rings(cap, 128, 2), Setup::new(want)).ok()?;
        let group = queue.add_ring(4).unwrap();
        let mut ring_mem = vec![0u8; 4 * 256];
        for bid in 0..4u16 {
            let offset = usize::from(bid) * 256;
            // SAFETY: `ring_mem` outlives `queue` and each buffer is lent only while in the ring.
            let mem = unsafe { Mem::raw(ring_mem.as_mut_ptr().add(offset), 256) };
            queue.provide(group, bid, mem).unwrap();
        }
        let (sock_a, sock_b) = unix_pair();
        Some(QueueRig {
            queue,
            group,
            ring_mem,
            sock_a,
            sock_b,
            send_buf: [0x42u8; 64],
            recv_buf: [0u8; 64],
            send_user: None,
            recv_user: None,
            live_ops: Vec::new(),
            next_user: 1,
        })
    }

    fn push_op(&mut self, op: Op, apart: bool) -> Option<u64> {
        let user = self.next_user;
        let res = if apart {
            self.queue.push_apart(op, user)
        } else {
            self.queue.push(op, user)
        };
        let key = res.ok()?;
        self.next_user += 1;
        self.live_ops.push((user, key));
        Some(user)
    }

    fn tick_and_reap(&mut self, want: Want, seed: u64, step: usize) {
        let _ = self.queue.tick(Some(Duration::from_millis(1)));
        let mut batch = [Cqe::EMPTY; 16];
        let count = self.queue.reap(&mut batch);
        let mut ring_free = Vec::new();
        for cqe in &batch[..count] {
            if let Some(bid) = cqe.buffer() {
                ring_free.push(bid);
            }
            if !cqe.more() {
                let named = self.live_ops.iter().position(|(user, _)| *user == cqe.user);
                let Some(named) = named else {
                    panic!(
                        "{want:?} seed {seed} step {step}: duplicate final cqe {}",
                        cqe.user
                    );
                };
                self.live_ops.swap_remove(named);
                if self.send_user == Some(cqe.user) {
                    self.send_user = None;
                }
                if self.recv_user == Some(cqe.user) {
                    self.recv_user = None;
                }
            }
        }
        for bid in ring_free {
            let offset = usize::from(bid) * 256;
            // SAFETY: `bid` was returned by a CQE and is not held.
            let mem = unsafe { Mem::raw(self.ring_mem.as_mut_ptr().add(offset), 256) };
            let _ = self.queue.provide(self.group, bid, mem);
        }
    }

    fn step(&mut self, want: Want, seed: u64, step: usize, rng: &mut Rng) {
        match rng.below(11) {
            0 => self.queue.link(),
            1 => self.queue.break_chain(),
            2 => {
                let _ = self.push_op(Op::Nop, false);
            }
            3 => {
                let ms = rng.below(3) as u64;
                let op = Op::Timeout {
                    after: Duration::from_millis(ms),
                };
                let _ = self.push_op(op, false);
            }
            4 => {
                let _ = self.push_op(Op::Nop, true);
            }
            5 if self.send_user.is_none() => {
                let len = 1 + rng.below(16);
                // SAFETY: `send_buf` stays valid until `send_user` finishes.
                let mem = unsafe { Mem::raw(self.send_buf.as_mut_ptr(), len) };
                let op = Op::Send {
                    fd: Fd::Raw(self.sock_a.as_raw_fd()),
                    mem,
                };
                self.send_user = self.push_op(op, false);
            }
            6 if self.recv_user.is_none() => {
                let len = 1 + rng.below(16);
                // SAFETY: `recv_buf` stays valid until `recv_user` finishes.
                let mem = unsafe { Mem::raw(self.recv_buf.as_mut_ptr(), len) };
                let op = Op::Recv {
                    fd: Fd::Raw(self.sock_b.as_raw_fd()),
                    mem,
                };
                self.recv_user = self.push_op(op, false);
            }
            7 => {
                let op = Op::RecvMulti {
                    fd: Fd::Raw(self.sock_b.as_raw_fd()),
                    group: self.group,
                };
                let _ = self.push_op(op, false);
            }
            8 if !self.live_ops.is_empty() => {
                let (_, key) = self.live_ops[rng.below(self.live_ops.len() as u64)];
                let _ = self.queue.cancel(key);
            }
            9 => {
                self.queue.submit().unwrap();
                assert!(
                    !self.queue.unsubmitted(),
                    "{want:?} seed {seed} step {step}: submit left entries unsubmitted"
                );
            }
            _ => self.tick_and_reap(want, seed, step),
        }
    }
}

fn run_queue_seed(want: Want, seed: u64) {
    let cap = 8usize;
    let Some(mut rig) = QueueRig::new(want, cap) else {
        eprintln!("skipped {want:?}, not available");
        return;
    };
    let mut rng = Rng(seed);
    for step in 0..250usize {
        assert_eq!(
            rig.queue.in_flight() + rig.queue.room() + rig.queue.retired_slots(),
            cap,
            "{want:?} seed {seed} step {step}: slot accounting mismatch"
        );
        rig.step(want, seed, step, &mut rng);
    }
    assert!(
        rig.queue.quiesce(Duration::from_millis(500)),
        "{want:?} seed {seed}: quiesce timed out with {} in flight",
        rig.queue.in_flight()
    );
    assert_eq!(rig.queue.in_flight(), 0);
}

#[test]
fn queue_state_machine_invariants_hold_on_uring_and_epoll() {
    for want in [Want::Epoll, Want::Uring] {
        for seed in 1..=25u64 {
            run_queue_seed(want, seed);
        }
    }
}

fn drain_driver(
    io: &mut Io,
    held_bufs: &mut Vec<BufId>,
    fds: &mut Vec<RawFd>,
    live_ops: &mut Vec<OpId>,
    total_bufs: usize,
    label: &str,
) {
    for buf in held_bufs.drain(..) {
        assert!(io.release(buf), "{label}: release failed");
    }
    for fd in fds.drain(..) {
        assert!(io.close(fd), "{label}: close {fd} failed");
    }
    for id in live_ops.drain(..) {
        let _ = io.cancel(id);
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while (io.in_flight() > 0 || io.available() < total_bufs)
        && std::time::Instant::now() < deadline
    {
        let _ = io.tick(Some(Duration::from_millis(5)));
        while let Some(comp) = io.next_completion() {
            if let Some(buf) = comp.buf {
                assert!(io.release(buf));
            }
        }
    }
    assert_eq!(io.in_flight(), 0, "{label}: leaked in-flight ops");
    assert_eq!(
        io.available(),
        total_bufs,
        "{label}: leaked buffers ({}/{total_bufs})",
        io.available()
    );
}

/// A stopped op ends exactly once, unless it is cancelled or its descriptor closed.
#[derive(Default)]
struct Stops {
    pending: HashSet<OpId>,
    ended: HashSet<OpId>,
}

fn harvest_driver(
    io: &mut Io,
    held_bufs: &mut Vec<BufId>,
    live_ops: &mut Vec<OpId>,
    stops: &mut Stops,
    rng: &mut Rng,
) {
    let _ = io.tick(Some(Duration::from_millis(1)));
    while let Some(comp) = io.next_completion() {
        let is_final = comp.is_final();
        let op_id = comp.op;
        if let Some(buf) = comp.buf {
            if rng.below(3) == 0 {
                held_bufs.push(buf.id);
            } else {
                assert!(io.release(buf));
            }
        }
        if is_final {
            live_ops.retain(|op| *op != op_id);
            assert!(stops.ended.insert(op_id), "{op_id:?} ended twice");
            stops.pending.remove(&op_id);
        }
    }
}

/// Stop every live op and wait for each to say so. One stopped inside a chain ends after
/// what is before it, so all are.
fn end_by_stop(
    io: &mut Io,
    held_bufs: &mut Vec<BufId>,
    live_ops: &mut Vec<OpId>,
    stops: &mut Stops,
    label: &str,
) {
    for &id in live_ops.iter() {
        if io.stop(id) {
            stops.pending.insert(id);
        }
    }
    let mut rng = Rng(1);
    let start = Instant::now();
    while !stops.pending.is_empty() && start.elapsed() < Duration::from_secs(5) {
        for buf in held_bufs.drain(..) {
            assert!(io.release(buf));
        }
        harvest_driver(io, held_bufs, live_ops, stops, &mut rng);
    }
    assert!(
        stops.pending.is_empty(),
        "{label}: stopped ops never ended {:?}",
        stops.pending
    );
}

fn run_driver_seed(backend: Backend, seed: u64) {
    let total_bufs = 12usize;
    let Ok(mut io) = Io::with_backend(Storage::new(16, total_bufs), 512, backend) else {
        eprintln!("skipped {backend:?}, not available");
        return;
    };
    let (sock_a_raw, sock_b_raw) = unix_pair();
    let fd_a = io.own(sock_a_raw);
    let fd_b = io.own(sock_b_raw);
    let region = io.add_region(vec![0u8; 256].into_boxed_slice()).unwrap();

    let mut live_ops: Vec<OpId> = Vec::new();
    let mut stops = Stops::default();
    let mut held_bufs: Vec<BufId> = Vec::new();
    let mut rng = Rng(seed);

    for step in 0..250usize {
        match rng.below(13) {
            0 => io.chain(),
            1 => {
                if let Ok(bid) = io.alloc() {
                    io.buf_mut(&bid).fill(0x55);
                    let len = 1 + rng.below(64) as u32;
                    if let Ok(id) = io.send(fd_a, bid, len) {
                        live_ops.push(id);
                    }
                }
            }
            2 => {
                let payload: stein_io::Shared = Arc::new(vec![0x33u8; 32]);
                if let Ok(id) = io.send_shared(fd_a, payload, 0, 32) {
                    live_ops.push(id);
                }
            }
            3 => {
                if let Ok(id) = io.recv(fd_b, rng.below(2) == 1) {
                    live_ops.push(id);
                }
            }
            4 => {
                if let Ok(bid) = io.alloc() {
                    let len = 1 + rng.below(16) as u32;
                    if let Ok(id) = io.recv_into(fd_b, bid, 0, len) {
                        live_ops.push(id);
                    }
                }
            }
            5 => {
                if let Ok(id) = io.recv_msg(fd_b) {
                    live_ops.push(id);
                }
            }
            6 => {
                let ms = rng.below(3) as u64;
                if let Ok(id) = io.timeout(Duration::from_millis(ms)) {
                    live_ops.push(id);
                }
            }
            7 => {
                let at = rng.below(128);
                let len = 1 + rng.below(64) as u32;
                if let Ok(id) = io.write_mem(fd_a, stein_io::driver::POSITION, region, at, len) {
                    live_ops.push(id);
                }
            }
            8 if !live_ops.is_empty() => {
                let idx = rng.below(live_ops.len() as u64);
                let id = live_ops.swap_remove(idx);
                let _ = io.cancel(id);
                stops.pending.remove(&id);
            }
            9 if !live_ops.is_empty() => {
                let idx = rng.below(live_ops.len() as u64);
                let id = live_ops[idx];
                if io.stop(id) {
                    stops.pending.insert(id);
                }
            }
            10 => {
                if let Some(buf) = held_bufs.pop() {
                    assert!(io.release(buf), "{backend:?} seed {seed} step {step}");
                }
            }
            11 => io.flush().unwrap(),
            _ => harvest_driver(&mut io, &mut held_bufs, &mut live_ops, &mut stops, &mut rng),
        }
        assert!(io.available() <= total_bufs);
    }
    let label = format!("{backend:?} seed {seed}");
    end_by_stop(&mut io, &mut held_bufs, &mut live_ops, &mut stops, &label);

    let mut fds = vec![fd_a, fd_b];
    drain_driver(
        &mut io,
        &mut held_bufs,
        &mut fds,
        &mut live_ops,
        total_bufs,
        &label,
    );
}

#[test]
fn driver_state_machine_invariants_hold_on_uring_and_epoll() {
    for backend in [Backend::Epoll, Backend::Uring] {
        for seed in 1..=25u64 {
            run_driver_seed(backend, seed);
        }
    }
}

fn run_driver_close_and_chain_seed(single_issuer: bool, backend: Backend, seed: u64) {
    let total_bufs = 12usize;
    let Ok(mut io) = (if single_issuer {
        Io::single_issuer(Storage::new(16, total_bufs), 512)
    } else {
        Io::with_backend(Storage::new(16, total_bufs), 512, backend)
    }) else {
        return;
    };
    let mut fds: Vec<RawFd> = Vec::new();
    let mut live_ops: Vec<OpId> = Vec::new();
    let mut stops = Stops::default();
    let mut held_bufs: Vec<BufId> = Vec::new();
    let mut rng = Rng(seed);

    for step in 0..200usize {
        if fds.len() < 2 {
            let (sock_a, sock_b) = unix_pair();
            fds.push(io.own(sock_a));
            fds.push(io.own(sock_b));
        }
        match rng.below(10) {
            0 => io.chain(),
            1 => {
                let fd = fds[rng.below(fds.len() as u64)];
                if let Ok(bid) = io.alloc() {
                    io.buf_mut(&bid).fill(0x21);
                    if let Ok(id) = io.send(fd, bid, 16) {
                        live_ops.push(id);
                    }
                }
            }
            2 => {
                let fd = fds[rng.below(fds.len() as u64)];
                if let Ok(id) = io.recv(fd, rng.below(2) == 1) {
                    live_ops.push(id);
                }
            }
            3 => {
                let fd = fds[rng.below(fds.len() as u64)];
                if let Ok(id) = io.recv_msg(fd) {
                    live_ops.push(id);
                }
            }
            4 => {
                let idx = rng.below(fds.len() as u64);
                let fd = fds.swap_remove(idx);
                assert!(
                    io.close(fd),
                    "single={single_issuer} {backend:?} seed {seed} step {step}: close {fd}"
                );
            }
            5 if !live_ops.is_empty() => {
                let idx = rng.below(live_ops.len() as u64);
                let id = live_ops.swap_remove(idx);
                let _ = io.cancel(id);
            }
            6 if !live_ops.is_empty() => {
                let idx = rng.below(live_ops.len() as u64);
                let _ = io.stop(live_ops[idx]);
            }
            7 => {
                if let Some(buf) = held_bufs.pop() {
                    assert!(io.release(buf));
                }
            }
            8 => {
                let _ = io.flush();
            }
            _ => harvest_driver(&mut io, &mut held_bufs, &mut live_ops, &mut stops, &mut rng),
        }
    }

    drain_driver(
        &mut io,
        &mut held_bufs,
        &mut fds,
        &mut live_ops,
        total_bufs,
        &format!("single={single_issuer} {backend:?} seed {seed}"),
    );
}

#[test]
fn driver_close_reuse_and_chain_stress() {
    for seed in 1..=25u64 {
        run_driver_close_and_chain_seed(false, Backend::Epoll, seed);
        run_driver_close_and_chain_seed(false, Backend::Uring, seed);
        run_driver_close_and_chain_seed(true, Backend::Uring, seed);
    }
}

#[test]
fn queue_group_remove_and_readd_under_load() {
    for want in [Want::Epoll, Want::Uring] {
        for seed in 1..=15u64 {
            let Ok(mut queue) = Queue::new(Owned::with_rings(16, 128, 8), Setup::new(want)) else {
                continue;
            };
            let (sock_a, sock_b) = unix_pair();
            let mut rng = Rng(seed);
            let mut backing = vec![0u8; 4 * 256];
            let mut active_group = queue.add_ring(4).ok();
            if let Some(group) = active_group {
                for bid in 0..4u16 {
                    // SAFETY: `backing` outlives `queue`.
                    let mem =
                        unsafe { Mem::raw(backing.as_mut_ptr().add(usize::from(bid) * 256), 256) };
                    queue.provide(group, bid, mem).unwrap();
                }
            }
            let mut send_bytes = [0x99u8; 32];
            let mut send_live = false;
            let mut send_tag = 0u64;
            let mut next_tag = 1u64;
            let mut live: Vec<(u64, Key)> = Vec::new();

            for _ in 0..120 {
                match rng.below(7) {
                    0 => {
                        if let Some(group) = active_group {
                            let tag = next_tag;
                            let op = Op::RecvMulti {
                                fd: Fd::Raw(sock_b.as_raw_fd()),
                                group,
                            };
                            if let Ok(key) = queue.push(op, tag) {
                                next_tag += 1;
                                live.push((tag, key));
                            }
                        }
                    }
                    1 if !send_live => {
                        let tag = next_tag;
                        // SAFETY: `send_bytes` stays alive until `send_tag` finishes.
                        let mem = unsafe { Mem::raw(send_bytes.as_mut_ptr(), 16) };
                        if let Ok(key) = queue.push(
                            Op::Send {
                                fd: Fd::Raw(sock_a.as_raw_fd()),
                                mem,
                            },
                            tag,
                        ) {
                            next_tag += 1;
                            send_live = true;
                            send_tag = tag;
                            live.push((tag, key));
                        }
                    }
                    2 => {
                        if let Some(group) = active_group.take() {
                            let _ = queue.remove_group(group);
                        } else if let Ok(group) = queue.add_ring(4) {
                            for bid in 0..4u16 {
                                // SAFETY: `backing` outlives `queue`.
                                let mem = unsafe {
                                    Mem::raw(backing.as_mut_ptr().add(usize::from(bid) * 256), 256)
                                };
                                let _ = queue.provide(group, bid, mem);
                            }
                            active_group = Some(group);
                        }
                    }
                    3 => {
                        if !live.is_empty() {
                            let _ = queue.cancel(live[rng.below(live.len() as u64)].1);
                        }
                    }
                    _ => {
                        let _ = queue.tick(Some(Duration::from_millis(1)));
                        let mut batch = [Cqe::EMPTY; 16];
                        let got = queue.reap(&mut batch);
                        for cqe in &batch[..got] {
                            if let (Some(group), Some(bid)) = (active_group, cqe.buffer()) {
                                // SAFETY: `backing` outlives `queue`.
                                let mem = unsafe {
                                    Mem::raw(backing.as_mut_ptr().add(usize::from(bid) * 256), 256)
                                };
                                let _ = queue.provide(group, bid, mem);
                            }
                            if !cqe.more() {
                                live.retain(|(tag, _)| *tag != cqe.user);
                                if cqe.user == send_tag {
                                    send_live = false;
                                }
                            }
                        }
                    }
                }
            }
            assert!(
                queue.quiesce(Duration::from_millis(500)),
                "{want:?} seed {seed}: quiesce timed out"
            );
            assert_eq!(queue.in_flight(), 0);
        }
    }
}
