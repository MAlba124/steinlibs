#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use std::os::fd::OwnedFd;
use std::sync::Arc;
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

fn peer(theirs: OwnedFd, generation: u32, records: u32) {
    for seq in 0..records {
        let bytes = record(generation, seq);
        loop {
            match rustix::net::send(&theirs, &bytes, SendFlags::empty()) {
                Ok(_) => break,
                Err(rustix::io::Errno::AGAIN) => thread::sleep(Duration::from_micros(50)),
                Err(_) => return,
            }
        }
    }
    let mut sink = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match rustix::net::recv(&theirs, &mut sink, RecvFlags::empty()) {
            Ok((0, _)) => return,
            Ok((_, _)) => {}
            Err(rustix::io::Errno::AGAIN) => thread::sleep(Duration::from_micros(50)),
            Err(_) => return,
        }
    }
}

struct Tally {
    stale: u64,
    foreign: u64,
    received: u64,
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
    let mut io = Io::with_backend(Storage::new(256, 64), 512, backend).unwrap();
    let mut tally = Tally {
        stale: 0,
        foreign: 0,
        received: 0,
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
        worker.join().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while io.in_flight() > 0 && Instant::now() < deadline {
        let _ = io.tick(Some(Duration::from_millis(5)));
        drain(&mut io, -1, u32::MAX, &mut tally);
    }
    eprintln!(
        "{backend:?}: received {} stale-after-close {} foreign-on-live {} fd reuses {reused} in flight {} available {}",
        tally.received,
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
            let mut io = Io::with_backend(Storage::new(64, 16), 512, backend).unwrap();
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
