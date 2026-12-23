//! Adversarial tests probing state-machine edge cases and Uring vs Epoll parity.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::time::Duration;

use stein_io::driver::Io;
use stein_io::op::Kind;
use stein_io::queue::{Backend, Cqe, Fd, Mem, Op, Owned, Queue, Setup, Want};
use stein_io::{IoError, Storage};

fn make_queue(want: Want, ops: usize) -> Option<Queue> {
    let store = Owned::with_rings(ops, 128, 2);
    Queue::new(store, Setup::new(want)).ok()
}

#[test]
fn epoll_multishot_poll_on_regular_file_does_not_wedge() {
    let mut queue = make_queue(Want::Epoll, 8).unwrap();
    let path = std::env::temp_dir().join(format!("stein-io-adv-poll-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let _ = std::fs::remove_file(&path);

    let key = queue
        .push(
            Op::Poll {
                fd: Fd::Raw(file.as_raw_fd()),
                events: libc::POLLIN as u32,
                multi: true,
            },
            42,
        )
        .unwrap();

    // Drain completions; an un-watchable fd must reach a final completion rather than wedge.
    let mut got_final = false;
    for _ in 0..8 {
        let _ = queue.tick(Some(Duration::from_millis(5)));
        while let Some(cqe) = queue.pop() {
            assert_eq!(cqe.user, 42);
            if !cqe.more() {
                got_final = true;
            }
        }
        if got_final {
            break;
        }
    }
    let _ = queue.cancel(key);
    assert!(
        got_final,
        "multishot poll on regular file wedged with {} in flight",
        queue.in_flight()
    );
    assert_eq!(queue.in_flight(), 0);
}

#[test]
fn uring_full_sq_chain_with_behind_cancel_submits_cancel() {
    let Some(mut queue) = make_queue(Want::Uring, 8) else {
        return;
    };
    // Fill all 8 SQ entries with one open chain of long timeouts.
    let mut keys = Vec::new();
    for idx in 0..8u64 {
        queue.link();
        let key = queue
            .push(
                Op::Timeout {
                    after: Duration::from_secs(30),
                },
                idx,
            )
            .unwrap();
        keys.push(key);
    }
    // Cancel the chain head while the chain is open and the SQ is full.
    assert!(queue.cancel(keys[0]));
    // submit() must close the chain AND flush the queued cancel so it actually runs.
    queue.submit().unwrap();
    assert!(
        !queue.unsubmitted(),
        "submit left queued cancel stuck behind full chain"
    );

    let mut done = 0;
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while done < 8 && std::time::Instant::now() < deadline {
        queue.tick(Some(Duration::from_millis(20))).unwrap();
        let mut batch = [Cqe::EMPTY; 16];
        done += queue.reap(&mut batch);
    }
    assert_eq!(
        done, 8,
        "chained timeouts were not cancelled when SQ was full ({done}/8 done)"
    );
    assert_eq!(queue.in_flight(), 0);
}

#[test]
fn stat_fd_with_small_buffers_returns_too_long() {
    let mut io = Io::with_backend(Storage::new(8, 4), 64, Backend::Epoll).unwrap();
    let path = std::env::temp_dir().join(format!("stein-io-adv-stat-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let fd = io.own(file.into());
    let err = io.stat_fd(fd).unwrap_err();
    assert!(
        matches!(err, IoError::TooLong { len: 256, max: 64 }),
        "expected TooLong, got {err:?}"
    );
    io.close(fd);
}

/// Wait for the next completion of `queue`.
fn next_entry(queue: &mut Queue) -> Cqe {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(entry) = queue.pop() {
            return entry;
        }
        assert!(std::time::Instant::now() < deadline, "nothing completed");
        queue.tick(Some(Duration::from_millis(10))).unwrap();
    }
}

#[test]
fn recv_msg_multi_delivers_an_empty_datagram_and_ends() {
    const ROOM: usize = 512;
    const CONTROL: usize = 64;
    // One for each datagram, none is handed back.
    const BUFS: u16 = 8;
    // `struct io_uring_recvmsg_out` before the control room.
    const HEAD: usize = 16;
    let mut ran = 0;
    for want in [Want::Uring, Want::Epoll] {
        // Before the queue, so it drops after it.
        let mut backing = vec![0u8; usize::from(BUFS) * ROOM];
        let Some(mut queue) = make_queue(want, 16) else {
            continue;
        };
        ran += 1;
        let group = queue.add_ring(BUFS).unwrap();
        for bid in 0..BUFS {
            let start = usize::from(bid) * ROOM;
            // SAFETY: `backing` outlives `queue` and is read only once handed back.
            let mem = unsafe { Mem::raw(backing.as_mut_ptr().add(start), ROOM) };
            queue.provide(group, bid, mem).unwrap();
        }
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_nonblocking(true).unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.connect(receiver.local_addr().unwrap()).unwrap();
        let recv = Op::RecvMsgMulti {
            fd: Fd::Raw(receiver.as_raw_fd()),
            group,
            name: false,
            control: CONTROL as u32,
        };
        let mut key = queue.push(recv, 7).unwrap();
        queue.submit().unwrap();

        for payload in [&b""[..], b"ping", b"pong!", b"", b"x"] {
            sender.send(payload).unwrap();
            let entry = next_entry(&mut queue);
            assert_eq!(entry.user, 7);
            let label = format!("{want:?} {payload:?} {entry:?}");
            assert_eq!(entry.more(), !payload.is_empty(), "{label}");
            let start = usize::from(entry.buffer().expect("a buffer")) * ROOM;
            let message = &backing[start..start + ROOM];
            let stated = u32::from_ne_bytes(message[8..12].try_into().unwrap());
            assert_eq!(stated as usize, payload.len(), "{label}");
            assert_eq!(&message[HEAD + CONTROL..][..payload.len()], payload);
            if !entry.more() {
                key = queue.push(recv, 7).unwrap();
                queue.submit().unwrap();
            }
        }
        assert!(queue.cancel(key));
        let ended = next_entry(&mut queue);
        assert!(!ended.more(), "{want:?} {ended:?}");
        assert!(
            queue.quiesce(Duration::from_secs(2)),
            "{want:?} not drained"
        );
    }
    assert!(ran > 0, "no backend started");
}

fn wait_for_op(io: &mut Io, target: stein_io::OpId, backend: Backend) -> stein_io::Completion {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(comp) = io.next_completion() {
            if comp.op == target {
                return comp;
            }
            if let Some(buf) = comp.buf {
                io.release(buf);
            }
            continue;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {target:?} on {backend:?}"
        );
        io.tick(Some(Duration::from_millis(10))).unwrap();
    }
}

#[test]
fn recv_multi_zero_byte_udp_datagram_does_not_leak_slots() {
    for backend in [Backend::READINESS, Backend::Uring] {
        let Ok(mut io) = Io::with_backend(Storage::new(4, 16), 256, backend) else {
            continue;
        };
        let initial_avail = io.available();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_fd = io.connect_udp(peer.local_addr().unwrap()).unwrap();
        peer.connect(io.local_addr(rx_fd).unwrap()).unwrap();

        // 32 rounds exceeds the 24 queue slots allocated for ops = 4.
        for round in 0..32u32 {
            let recv_id = io.recv(rx_fd, true).unwrap();
            io.flush().unwrap();
            peer.send(b"").unwrap();

            let empty = wait_for_op(&mut io, recv_id, backend);
            assert_eq!(empty.kind, Kind::Recv);
            assert_eq!(empty.result, Ok(0), "round {round} on {backend:?}");
            assert!(empty.more && !empty.is_eof());
            assert!(io.is_live(recv_id));
            if let Some(buf) = empty.buf {
                io.release(buf);
            }

            // The same receive takes the next datagram.
            let payload = format!("msg-{round}");
            peer.send(payload.as_bytes()).unwrap();
            let got = wait_for_op(&mut io, recv_id, backend);
            assert_eq!(
                got.result,
                Ok(payload.len() as u32),
                "round {round} on {backend:?}"
            );
            let buf = got.buf.unwrap();
            assert_eq!(
                io.filled(&buf),
                payload.as_bytes(),
                "round {round} on {backend:?}"
            );
            io.release(buf);

            // A receive the cancel misses would exhaust the queue slots.
            assert!(io.cancel(recv_id));
            io.tick(Some(Duration::from_millis(1))).unwrap();
            assert!(io.next_completion().is_none());
        }

        io.close(rx_fd);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while io.available() < initial_avail && std::time::Instant::now() < deadline {
            io.tick(Some(Duration::from_millis(5))).unwrap();
            while io.next_completion().is_some() {}
        }
        assert_eq!(io.available(), initial_avail, "buffer leak on {backend:?}");
        assert_eq!(io.in_flight(), 0, "op leak on {backend:?}");
    }
}

#[test]
fn uring_driver_tick_harvests_when_cq_is_overflowed() {
    let Ok(mut target) = Io::with_backend(Storage::new(8, 8), 256, Backend::Uring) else {
        return;
    };
    let Ok(mut sender) = Io::with_backend(Storage::new(64, 8), 256, Backend::Uring) else {
        return;
    };
    let mailbox = target.mailbox().unwrap();
    let peer = sender.peer(mailbox);
    let posted_total = 160u64;
    let mut posted = 0u64;
    while posted < posted_total {
        let batch_end = (posted + 32).min(posted_total);
        for value in posted..batch_end {
            sender.post(peer, value).unwrap();
        }
        sender.flush().unwrap();
        let mut sent_in_batch = 0u64;
        let target_batch = batch_end - posted;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while sent_in_batch < target_batch && std::time::Instant::now() < deadline {
            sender.tick(Some(Duration::from_millis(20))).unwrap();
            while sender.next_completion().is_some() {
                sent_in_batch += 1;
            }
        }
        assert_eq!(sent_in_batch, target_batch);
        posted = batch_end;
    }

    let timeout_id = target.timeout(Duration::from_millis(1)).unwrap();
    let mut msgs = 0u64;
    let mut saw_timeout = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while (msgs < posted_total || !saw_timeout) && std::time::Instant::now() < deadline {
        target.tick(Some(Duration::from_millis(20))).unwrap();
        while let Some(comp) = target.next_completion() {
            if comp.kind == Kind::Msg {
                msgs += 1;
            } else if comp.op == timeout_id {
                saw_timeout = true;
            }
        }
    }
    assert_eq!(msgs, posted_total);
    assert!(saw_timeout);
    sender.close(peer.fd());
}
