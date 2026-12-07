#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use std::os::fd::OwnedFd;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType};
use stein_io::{Backend, Io, Kind, Shared, Storage};

const RECORD: usize = 256;
const GENERATIONS: u32 = 400;
const SENDS: usize = 6;

fn pair() -> (OwnedFd, OwnedFd) {
    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, flags, None).unwrap()
}

fn record(generation: u32, seq: u32) -> Vec<u8> {
    let mut bytes = vec![(generation & 0xff) as u8; RECORD];
    bytes[..4].copy_from_slice(&generation.to_le_bytes());
    bytes[4..8].copy_from_slice(&seq.to_le_bytes());
    bytes
}

/// Sends `records` records, then reads what the driver's shared sends delivered until the
/// driver closes its end. Every message must be one whole record of `generation`. Returns
/// how many arrived.
fn peer(theirs: OwnedFd, generation: u32, records: u32) -> u64 {
    for seq in 0..records {
        let bytes = record(generation, seq);
        loop {
            match rustix::net::send(&theirs, &bytes, SendFlags::empty()) {
                Ok(_) => break,
                Err(rustix::io::Errno::AGAIN) => thread::sleep(Duration::from_micros(50)),
                Err(_) => return 0,
            }
        }
    }
    let expected = record(generation, u32::MAX);
    let mut message = [0u8; 4096];
    let mut arrived = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match rustix::net::recv(&theirs, &mut message, RecvFlags::empty()) {
            Ok((0, _)) => break,
            Ok((len, _)) => {
                assert_eq!(
                    &message[..len],
                    &expected[..],
                    "a shared send of generation {generation} arrived torn or foreign"
                );
                arrived += 1;
            }
            Err(rustix::io::Errno::AGAIN) => thread::sleep(Duration::from_micros(50)),
            Err(_) => break,
        }
    }
    arrived
}

struct Tally {
    stale: u64,
    foreign: u64,
    received: u64,
    /// Records the peers read from the driver's shared sends, each checked whole.
    delivered: u64,
}

/// Tick until `done` holds or `limit` passed. Whether it held.
fn settle(io: &mut Io, tally: &mut Tally, limit: Duration, done: impl Fn(&Io) -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !done(io) {
        if Instant::now() >= deadline {
            return false;
        }
        let _ = io.tick(Some(Duration::from_millis(1)));
        drain(io, -1, u32::MAX, tally);
    }
    true
}

/// The driver for `backend`, `None` when this host cannot start it, an `io_uring`-less
/// kernel or seccomp profile say.
fn start(ops: usize, bufs: usize, backend: Backend) -> Option<Io> {
    match Io::with_backend(Storage::new(ops, bufs), 512, backend) {
        Ok(io) => Some(io),
        Err(error) => {
            eprintln!("{backend:?} skipped, it does not start here: {error}");
            None
        }
    }
}

fn drain(io: &mut Io, live_fd: i32, generation: u32, tally: &mut Tally) {
    while let Some(mut completion) = io.next_completion() {
        if completion.kind == Kind::RecvMsg
            && let Some(buf) = completion.buf.as_ref()
            && let Some(message) = io.msg(buf)
            && message.payload.len() >= 8
        {
            let from = u32::from_le_bytes(message.payload[..4].try_into().unwrap());
            let filler = message.payload[8..]
                .iter()
                .all(|b| *b == (from & 0xff) as u8);
            assert!(filler, "payload torn, generation {from}");
            tally.received += 1;
            if completion.fd == live_fd && from != generation {
                tally.foreign += 1;
            }
            if from != generation {
                tally.stale += 1;
            }
        }
        if let Some(buf) = completion.buf.take() {
            io.release(buf);
        }
    }
}

fn churn(backend: Backend) {
    let Some(mut io) = start(256, 64, backend) else {
        return;
    };
    let whole = io.bufs().count();
    assert_eq!(
        io.available(),
        whole,
        "{backend:?} a fresh arena is all free"
    );
    let mut tally = Tally {
        stale: 0,
        foreign: 0,
        received: 0,
        delivered: 0,
    };
    let mut previous: Option<i32> = None;
    let mut reused = 0u32;
    for generation in 0..GENERATIONS {
        let (ours, theirs) = pair();
        let fd = io.own(ours);
        if previous == Some(fd) {
            reused += 1;
        }
        previous = Some(fd);
        if io.recv_msg(fd).is_err() {
            io.close(fd);
            continue;
        }
        let records = 5 + generation % 20;
        let worker = thread::spawn(move || peer(theirs, generation, records));
        let shared: Shared = Arc::new(record(generation, u32::MAX).repeat(SENDS));
        for index in 0..SENDS {
            if index + 1 < SENDS {
                io.chain();
            }
            let _ = io.send_shared(fd, Arc::clone(&shared), index * RECORD, RECORD);
        }
        let sent: Weak<dyn AsRef<[u8]> + Send + Sync> = Arc::downgrade(&shared);
        drop(shared);
        let turns = generation % 7;
        for _ in 0..turns {
            let _ = io.tick(Some(Duration::from_micros(200)));
            drain(&mut io, fd, generation, &mut tally);
        }
        io.close(fd);
        drain(&mut io, -1, generation, &mut tally);
        while !worker.is_finished() {
            let _ = io.tick(Some(Duration::from_micros(500)));
            drain(&mut io, -1, generation, &mut tally);
        }
        tally.delivered += worker.join().unwrap();
        let released = settle(&mut io, &mut tally, Duration::from_secs(2), |_| {
            sent.strong_count() == 0
        });
        assert!(
            released,
            "{backend:?} generation {generation} kept the shared sends' memory after the close"
        );
    }
    let settled = settle(&mut io, &mut tally, Duration::from_secs(2), |io| {
        io.in_flight() == 0 && io.available() == whole
    });
    eprintln!(
        "{backend:?}: received {} delivered {} stale-after-close {} foreign-on-live {} fd reuses {reused} in flight {} available {} of {whole} settled {settled}",
        tally.received,
        tally.delivered,
        tally.stale,
        tally.foreign,
        io.in_flight(),
        io.available()
    );
    assert_eq!(
        tally.foreign, 0,
        "a completion of a closed link reached the new one on its number"
    );
    assert_eq!(io.in_flight(), 0, "ops left in flight");
    assert_eq!(
        io.available(),
        whole,
        "{backend:?} a buffer never came back after every link closed"
    );
    assert!(
        tally.delivered > 0,
        "{backend:?} no shared send reached a peer, the byte check never ran"
    );
    drop(io);
}

#[test]
fn closing_links_with_multishot_receives_and_chained_shared_sends_in_flight_uring() {
    churn(Backend::Uring);
}

#[test]
fn closing_links_with_multishot_receives_and_chained_shared_sends_in_flight_epoll() {
    churn(Backend::Epoll);
}

#[test]
fn dropping_the_driver_with_shared_sends_in_flight_frees_nothing_the_kernel_reads() {
    for backend in [Backend::Uring, Backend::Epoll] {
        for _ in 0..50 {
            let Some(mut io) = start(64, 16, backend) else {
                break;
            };
            let (ours, theirs) = pair();
            let fd = io.own(ours);
            let _ = io.recv_msg(fd);
            let shared: Shared = Arc::new(vec![7u8; RECORD * SENDS]);
            for index in 0..SENDS {
                io.chain();
                let _ = io.send_shared(fd, Arc::clone(&shared), index * RECORD, RECORD);
            }
            let weak = Arc::downgrade(&shared);
            drop(shared);
            let _ = io.flush();
            drop(io);
            assert!(
                weak.upgrade().is_none(),
                "the driver kept the send's memory past its drop"
            );
            drop(theirs);
        }
    }
}
