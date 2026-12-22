//! Every backend runs the same seeded scripts and must complete each step as one model says,
//! down to results, flags and bytes. A step settles before the next, so nothing races and a
//! seed always names the same run.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use stein_io::Storage;
use stein_io::driver::Io;
use stein_io::op::OpId;
use stein_io::queue::{Backend, Fd, Group, Key, Mem, Op, Owned, Queue, Setup, Want};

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

/// What one completion must look like, `payload` being the bytes received.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Seen {
    user: u64,
    result: i32,
    more: bool,
    payload: Vec<u8>,
}

fn seen(user: u64, result: i32) -> Seen {
    Seen {
        user,
        result,
        more: false,
        payload: Vec::new(),
    }
}

/// One step of a script, the same for every backend.
#[derive(Clone, Copy, Debug)]
enum Step {
    Nop {
        apart: bool,
    },
    Timeout {
        millis: u64,
    },
    Send {
        len: usize,
    },
    Recv {
        len: usize,
    },
    /// Completes once all of `len` came.
    RecvAll {
        len: usize,
    },
    RecvMulti,
    /// Cancel the receive that waits.
    Cancel,
    /// Linked nops, headed by a send that fails if `broken`.
    Chain {
        len: u64,
        broken: bool,
    },
}

/// The receive that waits for bytes.
#[derive(Clone, Debug)]
struct Waiting {
    user: u64,
    /// Bytes per delivery.
    room: usize,
    until: Until,
    /// Taken from the stream but not delivered, only while it fills.
    have: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Until {
    /// Any bytes came.
    Any,
    /// `room` bytes came.
    Full,
    /// It is stopped.
    Stopped,
}

/// What a stream socket pair with at most one receive must do.
#[derive(Default)]
struct Model {
    stream: VecDeque<u8>,
    next_byte: u8,
    waiting: Option<Waiting>,
}

impl Model {
    /// The next `len` bytes of an endless pattern.
    fn sent(&mut self, len: usize) -> Vec<u8> {
        let bytes: Vec<u8> = (0..len)
            .map(|at| self.next_byte.wrapping_add(at as u8))
            .collect();
        self.next_byte = self.next_byte.wrapping_add(len as u8);
        self.stream.extend(&bytes);
        bytes
    }

    fn wait(&mut self, user: u64, room: usize, until: Until) {
        let have = Vec::new();
        self.waiting = Some(Waiting {
            user,
            room,
            until,
            have,
        });
    }

    fn deliver(&mut self, expected: &mut Vec<Seen>) {
        while let Some(waiting) = &mut self.waiting
            && !self.stream.is_empty()
        {
            let len = (waiting.room - waiting.have.len()).min(self.stream.len());
            waiting.have.extend(self.stream.drain(..len));
            if waiting.until == Until::Full && waiting.have.len() < waiting.room {
                return;
            }
            let payload = core::mem::take(&mut waiting.have);
            expected.push(Seen {
                user: waiting.user,
                result: payload.len() as i32,
                more: waiting.until == Until::Stopped,
                payload,
            });
            if waiting.until != Until::Stopped {
                self.waiting = None;
            }
        }
    }

    /// End the receive that waits, with what it took if anything.
    fn stop(&mut self) -> Seen {
        let Waiting { user, have, .. } = self.waiting.take().unwrap();
        let result = match have.len() {
            0 => -libc::ECANCELED,
            taken => taken as i32,
        };
        Seen {
            user,
            result,
            more: false,
            payload: have,
        }
    }

    fn pick(&self, rng: &mut Rng) -> Step {
        loop {
            let step = match rng.below(9) {
                0 => Step::Nop {
                    apart: rng.below(2) == 0,
                },
                1 => Step::Timeout {
                    millis: rng.below(3) as u64,
                },
                2 | 3 if self.stream.len() < 512 => Step::Send {
                    len: 1 + rng.below(300),
                },
                4 if self.waiting.is_none() => Step::Recv {
                    len: 1 + rng.below(64),
                },
                5 if self.waiting.is_none() => Step::RecvMulti,
                6 if self.waiting.is_none() => Step::RecvAll {
                    len: 1 + rng.below(400),
                },
                7 if self.waiting.is_some() => Step::Cancel,
                8 => Step::Chain {
                    len: 2 + rng.below(3) as u64,
                    broken: rng.below(2) == 0,
                },
                _ => continue,
            };
            return step;
        }
    }
}

const RING_BUF: usize = 256;
const RING_BUFS: u16 = 4;
/// No descriptor has this number.
const BAD_FD: RawFd = 1_000_000;
const SETTLE: Duration = Duration::from_secs(5);

/// One backend that follows a script.
struct Follower {
    queue: Queue,
    group: Group,
    ring_mem: Vec<u8>,
    recv_mem: Vec<u8>,
    left: OwnedFd,
    right: OwnedFd,
    receiver: Option<(u64, Key)>,
}

impl Follower {
    fn new(want: Want) -> Option<Self> {
        let Ok(mut queue) = Queue::new(Owned::with_rings(16, 128, 2), Setup::new(want)) else {
            eprintln!("skipped {want:?}, not available");
            return None;
        };
        let group = queue.add_ring(RING_BUFS).unwrap();
        let (left, right) = unix_pair();
        let mut follower = Follower {
            queue,
            group,
            ring_mem: vec![0; usize::from(RING_BUFS) * RING_BUF],
            recv_mem: vec![0; 512],
            left,
            right,
            receiver: None,
        };
        (0..RING_BUFS).for_each(|bid| follower.provide(bid));
        Some(follower)
    }

    fn provide(&mut self, bid: u16) {
        let at = usize::from(bid) * RING_BUF;
        // SAFETY: `ring_mem` outlives the queue's drain, and `bid` is not in the group.
        let mem = unsafe { Mem::raw(self.ring_mem.as_mut_ptr().add(at), RING_BUF) };
        self.queue.provide(self.group, bid, mem).unwrap();
    }

    /// Run `step`, its ops named from `user` up, and take what `expected` says comes.
    fn follow(&mut self, step: Step, user: u64, sent: &mut [u8], expected: &[Seen]) -> Vec<Seen> {
        let right = Fd::Raw(self.right.as_raw_fd());
        // SAFETY: a send ends before `sent` does, in the wait below.
        let mem = unsafe { Mem::raw(sent.as_mut_ptr(), sent.len()) };
        match step {
            Step::Nop { apart: true } => drop(self.queue.push_apart(Op::Nop, user).unwrap()),
            Step::Nop { apart: false } => drop(self.queue.push(Op::Nop, user).unwrap()),
            Step::Timeout { millis } => {
                let after = Duration::from_millis(millis);
                self.queue.push(Op::Timeout { after }, user).unwrap();
            }
            Step::Send { .. } => {
                let fd = Fd::Raw(self.left.as_raw_fd());
                self.queue.push(Op::Send { fd, mem }, user).unwrap();
            }
            Step::Recv { len } | Step::RecvAll { len } => {
                // SAFETY: `recv_mem` outlives the queue's drain, one receive at a time.
                let mem = unsafe { Mem::raw(self.recv_mem.as_mut_ptr(), len) };
                let op = match step {
                    Step::Recv { .. } => Op::Recv { fd: right, mem },
                    _ => Op::RecvAll { fd: right, mem },
                };
                let key = self.queue.push(op, user).unwrap();
                self.receiver = Some((user, key));
            }
            Step::RecvMulti => {
                let group = self.group;
                let op = Op::RecvMulti { fd: right, group };
                self.receiver = Some((user, self.queue.push(op, user).unwrap()));
            }
            Step::Cancel => assert!(self.queue.cancel(self.receiver.unwrap().1)),
            Step::Chain { len, broken } => {
                for member in 0..len {
                    if member + 1 < len {
                        self.queue.link();
                    }
                    let fd = Fd::Raw(BAD_FD);
                    let op = match broken && member == 0 {
                        true => Op::Send { fd, mem },
                        false => Op::Nop,
                    };
                    self.queue.push(op, user + member).unwrap();
                }
            }
        }
        self.take(expected.len())
    }

    /// The next `count` completions.
    fn take(&mut self, count: usize) -> Vec<Seen> {
        let mut got = Vec::new();
        let start = Instant::now();
        let mut settled = false;
        loop {
            while let Some(cqe) = self.queue.pop() {
                let len = cqe.res.max(0) as usize;
                let from_ring = cqe.buffer();
                let payload = match from_ring {
                    Some(bid) => self.ring_mem[usize::from(bid) * RING_BUF..][..len].to_vec(),
                    None if self.receiver.is_some_and(|(user, _)| user == cqe.user) => {
                        self.recv_mem.get(..len).unwrap_or(&[]).to_vec()
                    }
                    None => Vec::new(),
                };
                from_ring.into_iter().for_each(|bid| self.provide(bid));
                if !cqe.more() && self.receiver.is_some_and(|(user, _)| user == cqe.user) {
                    self.receiver = None;
                }
                got.push(Seen {
                    user: cqe.user,
                    result: cqe.res,
                    more: cqe.more(),
                    payload,
                });
            }
            if settled || start.elapsed() > SETTLE {
                return got;
            }
            // Once all came, one more look lets a half filled receive take its bytes.
            settled = got.len() >= count;
            let wait = if settled { 0 } else { 20 };
            self.queue.tick(Some(Duration::from_millis(wait))).unwrap();
        }
    }
}

/// What `step` must complete with. Only the ring chains, so only there does the rest of a
/// broken chain fail.
fn expect(model: &mut Model, step: Step, user: u64, want: Want) -> Vec<Seen> {
    let mut expected = Vec::new();
    match step {
        Step::Nop { .. } => expected.push(seen(user, 0)),
        Step::Timeout { .. } => expected.push(seen(user, -libc::ETIME)),
        Step::Send { len } => expected.push(seen(user, len as i32)),
        Step::Recv { len } => model.wait(user, len, Until::Any),
        Step::RecvAll { len } => model.wait(user, len, Until::Full),
        Step::RecvMulti => model.wait(user, RING_BUF, Until::Stopped),
        Step::Cancel => expected.push(model.stop()),
        Step::Chain { len, broken } => {
            let rest = match broken && want == Want::Uring {
                true => -libc::ECANCELED,
                false => 0,
            };
            let head = if broken { -libc::EBADF } else { 0 };
            expected.push(seen(user, head));
            expected.extend((1..len).map(|member| seen(user + member, rest)));
        }
    }
    model.deliver(&mut expected);
    expected.sort_by_key(|entry| entry.user);
    expected
}

fn follow_a_script(want: Want, seed: u64) {
    let Some(mut follower) = Follower::new(want) else {
        return;
    };
    let mut rng = Rng(seed);
    let mut model = Model::default();
    let mut user = 1;
    for at in 0..300 {
        let step = model.pick(&mut rng);
        let mut sent = match step {
            Step::Send { len } => model.sent(len),
            _ => vec![0; 1],
        };
        let expected = expect(&mut model, step, user, want);
        let mut got = follower.follow(step, user, &mut sent, &expected);
        got.sort_by_key(|entry| entry.user);
        assert_eq!(got, expected, "{want:?} seed {seed} step {at} {step:?}");
        user += 8;
    }
    follower.queue.tick(Some(Duration::from_millis(5))).unwrap();
    assert_eq!(follower.take(0), [], "{want:?} seed {seed} completed twice");
    assert!(follower.queue.quiesce(SETTLE), "{want:?} seed {seed}");
}

/// Every backend runs the same scripts and must complete each step as the model says, down
/// to results, flags and bytes. The one difference allowed is what a broken chain does.
#[test]
fn queues_complete_the_same_script_the_same_way() {
    for want in [Want::Epoll, Want::Uring] {
        for seed in 1..=20 {
            follow_a_script(want, seed);
        }
    }
}

/// One step of a driver script.
#[derive(Clone, Copy, Debug)]
enum IoStep {
    Send { len: usize, via: u8 },
    Recv { repeat: bool },
    RecvInto { len: usize },
    Timeout,
    Stop,
    Cancel,
}

fn pick_io_step(model: &Model, rng: &mut Rng) -> IoStep {
    loop {
        let step = match rng.below(8) {
            0..=2 if model.stream.len() < 512 => IoStep::Send {
                len: 1 + rng.below(300),
                via: rng.below(3) as u8,
            },
            3 if model.waiting.is_none() => IoStep::Recv {
                repeat: rng.below(2) == 0,
            },
            4 if model.waiting.is_none() => IoStep::RecvInto {
                len: 1 + rng.below(400),
            },
            5 => IoStep::Timeout,
            6 if model.waiting.is_some() => IoStep::Stop,
            7 if model.waiting.is_some() => IoStep::Cancel,
            _ => continue,
        };
        return step;
    }
}

const IO_BUF: usize = 512;
const IO_BUFS: usize = 8;

struct IoFollower {
    io: Io,
    left: RawFd,
    right: RawFd,
    region: stein_io::driver::Region,
    /// Script name of each op that has not ended.
    names: Vec<(OpId, u64)>,
}

impl IoFollower {
    fn new(backend: Backend) -> Option<Self> {
        let Ok(mut io) = Io::with_backend(Storage::new(16, IO_BUFS), IO_BUF as u32, backend) else {
            eprintln!("skipped {backend:?}, not available");
            return None;
        };
        let (left, right) = unix_pair();
        let (left, right) = (io.own(left), io.own(right));
        let region = io.add_region(vec![0u8; IO_BUF].into()).unwrap();
        Some(IoFollower {
            io,
            left,
            right,
            region,
            names: Vec::new(),
        })
    }

    fn start(&mut self, step: IoStep, user: u64, sent: Vec<u8>) {
        let io = &mut self.io;
        let id = match step {
            IoStep::Send { len, via: 0 } => {
                let buf = io.alloc().unwrap();
                io.buf_mut(&buf)[..len].copy_from_slice(&sent);
                io.send(self.left, buf, len as u32)
            }
            IoStep::Send { len, via: 1 } => {
                let payload: stein_io::Shared = Arc::new(sent);
                io.send_shared(self.left, payload, 0, len)
            }
            IoStep::Send { len, .. } => {
                io.region_mut(self.region)[..len].copy_from_slice(&sent);
                io.write_mem(
                    self.left,
                    stein_io::driver::POSITION,
                    self.region,
                    0,
                    len as u32,
                )
            }
            IoStep::Recv { repeat } => io.recv(self.right, repeat),
            IoStep::RecvInto { len } => {
                let buf = io.alloc().unwrap();
                io.recv_into(self.right, buf, 0, len as u32)
            }
            IoStep::Timeout => io.timeout(Duration::from_millis(1)),
            IoStep::Stop => {
                let (id, _) = self.names[0];
                assert!(io.stop(id));
                return;
            }
            IoStep::Cancel => {
                let (id, _) = self.names.remove(0);
                assert!(io.cancel(id));
                return;
            }
        };
        self.names.push((id.unwrap(), user));
    }

    fn take(&mut self, count: usize) -> Vec<Seen> {
        let mut got = Vec::new();
        let start = Instant::now();
        let mut settled = false;
        loop {
            while let Some(done) = self.io.next_completion() {
                let named = self.names.iter().position(|(id, _)| *id == done.op);
                let named = named.expect("a completion of an op that ended");
                let (_, user) = self.names[named];
                if done.is_final() {
                    self.names.remove(named);
                }
                let mut payload = Vec::new();
                if let Some(buf) = done.buf {
                    payload.extend_from_slice(self.io.filled(&buf));
                    self.io.release(buf);
                }
                got.push(Seen {
                    user,
                    result: done
                        .result
                        .map_or_else(|errno| -errno.raw_os_error(), |len| len as i32),
                    more: done.more,
                    payload,
                });
            }
            if settled || start.elapsed() > SETTLE {
                return got;
            }
            // Once all came, one more look lets a half filled receive take its bytes.
            settled = got.len() >= count;
            let wait = if settled { 0 } else { 20 };
            self.io.tick(Some(Duration::from_millis(wait))).unwrap();
        }
    }
}

fn expect_io(model: &mut Model, step: IoStep, user: u64) -> Vec<Seen> {
    let mut expected = Vec::new();
    match step {
        IoStep::Send { len, .. } => expected.push(seen(user, len as i32)),
        IoStep::Timeout => expected.push(seen(user, 0)),
        IoStep::Recv { repeat: true } => model.wait(user, IO_BUF, Until::Stopped),
        IoStep::Recv { repeat: false } => model.wait(user, IO_BUF, Until::Any),
        IoStep::RecvInto { len } => model.wait(user, len, Until::Full),
        IoStep::Stop => expected.push(model.stop()),
        // Says nothing.
        IoStep::Cancel => model.waiting = None,
    }
    model.deliver(&mut expected);
    expected.sort_by_key(|entry| entry.user);
    expected
}

fn follow_an_io_script(backend: Backend, seed: u64) {
    let Some(mut follower) = IoFollower::new(backend) else {
        return;
    };
    let mut rng = Rng(seed);
    let mut model = Model::default();
    for at in 0..300 {
        let step = pick_io_step(&model, &mut rng);
        let sent = match step {
            IoStep::Send { len, .. } => model.sent(len),
            _ => Vec::new(),
        };
        let expected = expect_io(&mut model, step, at);
        follower.start(step, at, sent);
        let mut got = follower.take(expected.len());
        got.sort_by_key(|entry| entry.user);
        assert_eq!(got, expected, "{backend:?} seed {seed} step {at} {step:?}");
    }
    follower.io.tick(Some(Duration::from_millis(5))).unwrap();
    assert_eq!(follower.take(0), [], "{backend:?} seed {seed}");
    let waiting = usize::from(model.waiting.is_some());
    assert_eq!(follower.names.len(), waiting, "{backend:?} seed {seed}");
}

/// [`queues_complete_the_same_script_the_same_way`] for the driver.
#[test]
fn drivers_complete_the_same_script_the_same_way() {
    for backend in [Backend::Epoll, Backend::Uring] {
        for seed in 1..=20 {
            follow_an_io_script(backend, seed);
        }
    }
}
