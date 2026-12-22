//! Adversarial tests probing state-machine edge cases and Uring vs Epoll parity.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::time::Duration;

use rustix::io::Errno;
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

#[test]
fn recv_msg_multi_zero_byte_datagram_matches_between_backends() {
    let mut results = Vec::new();
    for want in [Want::Uring, Want::Epoll] {
        let Some(mut queue) = make_queue(want, 16) else {
            continue;
        };
        let group = queue.add_ring(4).unwrap();
        let mut backing = vec![0u8; 4 * 512];
        for bid in 0..4u16 {
            let start = usize::from(bid) * 512;
            // SAFETY: `backing` outlives `queue` and is untouched while lent.
            let mem = unsafe { Mem::raw(backing.as_mut_ptr().add(start), 512) };
            queue.provide(group, bid, mem).unwrap();
        }
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_nonblocking(true).unwrap();
        let addr = receiver.local_addr().unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();

        let key = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(receiver.as_raw_fd()),
                    group,
                    name: false,
                    control: 64,
                },
                7,
            )
            .unwrap();
        queue.submit().unwrap();

        // Send a 0-byte datagram followed by a 4-byte datagram.
        sender.send_to(b"", addr).unwrap();
        let mut first_more = None;
        for _ in 0..10 {
            queue.tick(Some(Duration::from_millis(10))).unwrap();
            if let Some(cqe) = queue.pop() {
                first_more = Some(cqe.more());
                break;
            }
        }
        sender.send_to(b"ping", addr).unwrap();
        let mut got_second = false;
        for _ in 0..10 {
            queue.tick(Some(Duration::from_millis(10))).unwrap();
            if let Some(cqe) = queue.pop()
                && cqe.res > 0
            {
                got_second = true;
                break;
            }
        }
        let _ = queue.cancel(key);
        let _ = queue.quiesce(Duration::from_millis(50));
        results.push((want, first_more, got_second));
    }
    if results.len() == 2 {
        assert_eq!(
            results[0].1, results[1].1,
            "Uring vs Epoll disagreed on F_MORE for 0-byte UDP datagram: {results:?}"
        );
        assert_eq!(
            results[0].2, results[1].2,
            "Uring vs Epoll disagreed on receiving second datagram after 0-byte one: {results:?}"
        );
    }
}

#[test]
fn driver_stop_halts_short_send_resubmission() {
    for backend in [Backend::Epoll, Backend::Uring] {
        let Ok(mut io) = Io::with_backend(Storage::new(16, 8), 65536, backend) else {
            continue;
        };
        let (rx, tx) = io.pipe().unwrap();
        // Fill the pipe until a non-blocking send/write will go short or block.
        let mut filler = Vec::new();
        for _ in 0..8 {
            let bid = io.alloc().unwrap();
            io.buf_mut(&bid).fill(0xaa);
            let id = io
                .write(tx, bid, 65536, stein_io::driver::POSITION)
                .unwrap();
            filler.push(id);
            let _ = io.tick(Some(Duration::from_millis(1)));
            while let Some(comp) = io.next_completion() {
                assert_eq!(comp.kind, Kind::Write);
                filler.retain(|live| *live != comp.op);
            }
            if !filler.is_empty() {
                break;
            }
        }
        if let Some(&stuck) = filler.first() {
            assert!(io.stop(stuck));
            // Drain enough from rx that any queued write can complete or cancel.
            let read_id = io.read_stream(rx).unwrap();
            let mut got_final = false;
            for _ in 0..20 {
                let _ = io.tick(Some(Duration::from_millis(5)));
                while let Some(comp) = io.next_completion() {
                    if let Some(buf) = comp.buf {
                        io.release(buf);
                    }
                    if comp.op == stuck {
                        got_final = true;
                        assert!(
                            comp.result == Err(Errno::CANCELED) || comp.result.is_ok(),
                            "unexpected result on stop: {:?}",
                            comp.result
                        );
                    }
                }
                if got_final {
                    break;
                }
            }
            io.cancel(read_id);
            assert!(got_final, "stopped write never completed on {backend:?}");
        }
        io.close(rx);
        io.close(tx);
    }
}
