//! A link chain reaches the ring in one submit. A submission queue that fills between two
//! members submits only what came before the chain, and a chain longer than the queue is
//! refused at the member past it.

use super::*;
use std::os::fd::OwnedFd;

fn ring(slots: usize) -> Option<Queue> {
    let setup = Setup {
        want: Want::Uring,
        ..Setup::default()
    };
    let q = Queue::new(Owned::new(slots, 0), setup).ok()?;
    (q.backend() == Backend::Uring).then_some(q)
}

/// Fill seven of the eight entries of an eight slot ring with five timeouts and two
/// cancels, so the second member of a chain meets a full submission queue.
fn fill_seven(q: &mut Queue) {
    let keys: Vec<Key> = (0..5)
        .map(|i| {
            let wait = Op::Timeout {
                after: Duration::from_secs(60),
            };
            q.push(wait, 100 + i).expect("timeout")
        })
        .collect();
    assert!(q.cancel(keys[0]) && q.cancel(keys[1]), "cancels queued");
}

/// A read on a number nothing has, which fails with `EBADF`.
fn failing(bytes: &mut [u8]) -> Op {
    Op::Read {
        fd: Fd::Raw(-1),
        mem: mem(bytes),
        at: POSITION,
    }
}

#[test]
fn a_chain_that_meets_a_full_submission_queue_still_fails_as_one() {
    let Some(mut q) = ring(8) else {
        return;
    };
    fill_seven(&mut q);
    let mut bytes = [0u8; 4];
    q.link();
    q.push(failing(&mut bytes), 1).expect("head");
    q.push(Op::Nop, 2).expect("tail");
    let mut seen = Vec::new();
    assert_eq!(wait(&mut q, 1, &mut seen).result(), Err(Errno::BADF));
    assert_eq!(
        wait(&mut q, 2, &mut seen).result(),
        Err(Errno::CANCELED),
        "the tail ran on its own, the chain was cut at the full queue"
    );
}

#[test]
fn a_close_behind_a_chain_that_meets_a_full_submission_queue_waits_for_it() {
    let Some(mut q) = ring(8) else {
        return;
    };
    fill_seven(&mut q);
    let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
    let (_keep, victim): (OwnedFd, OwnedFd) = crate::queue::fds::pipe(true).expect("pipe");
    q.link();
    let readable = Op::Poll {
        fd: Fd::Raw(rx.as_raw_fd()),
        events: libc::POLLIN as u32,
        multi: false,
    };
    q.push(readable, 1).expect("poll");
    q.close(victim, 2).expect("close");
    let mut seen = Vec::new();
    for _ in 0..5 {
        q.tick(Some(Duration::from_millis(10))).expect("tick");
        while let Some(c) = q.pop() {
            seen.push(c);
        }
    }
    assert!(
        !seen.iter().any(|c| c.user == 1 || c.user == 2),
        "the close ran before the op it was chained behind"
    );
    rustix::io::write(&tx, b"go").expect("write");
    assert!(wait(&mut q, 1, &mut seen).result().is_ok());
    assert_eq!(wait(&mut q, 2, &mut seen).result(), Ok(0));
}

#[test]
fn a_chain_longer_than_the_submission_queue_is_refused_at_the_member_past_it() {
    // More slots than the ring's 4096 entries.
    let Some(mut q) = ring(4100) else {
        return;
    };
    let mut bytes = [0u8; 4];
    q.link();
    q.push(failing(&mut bytes), 0).expect("head");
    for user in 1..4096u64 {
        q.link();
        q.push(Op::Nop, user).expect("member");
    }
    assert!(
        matches!(q.push(Op::Nop, 4096), Err(IoError::OpsFull)),
        "a member past the submission queue was taken, so the chain was cut"
    );
    let mut seen = Vec::new();
    assert_eq!(wait(&mut q, 0, &mut seen).result(), Err(Errno::BADF));
    for user in 1..4096u64 {
        let c = wait(&mut q, user, &mut seen);
        assert_eq!(c.result(), Err(Errno::CANCELED), "member {user}");
    }
    assert_eq!(q.in_flight(), 0);
    assert!(q.push(Op::Nop, 1).is_ok(), "the queue takes pushes again");
}

#[test]
fn behind_entries_exceeding_sq_room_flush_completely_on_submit() {
    let Some(mut queue) = ring(8) else {
        return;
    };
    let mut keys = Vec::new();
    for idx in 0..7u64 {
        queue.link();
        let key = queue
            .push(
                Op::Timeout {
                    after: Duration::from_secs(30),
                },
                idx,
            )
            .expect("timeout");
        keys.push(key);
    }
    let apart = queue.push_apart(Op::Nop, 99).expect("apart");
    for key in &keys {
        assert!(queue.cancel(*key));
    }
    assert_eq!(queue.behind, 8);
    // Closing the chain adds a nop to fill the 8-entry SQ, then flushes 8 behind entries.
    queue.submit().expect("submit");
    assert_eq!(queue.chain, Chain::Closed);
    assert_eq!(queue.behind, 0);
    assert!(!queue.unsubmitted());

    let mut seen = Vec::new();
    assert_eq!(wait(&mut queue, 99, &mut seen).result(), Ok(0));
    for idx in 0..7u64 {
        let comp = wait(&mut queue, idx, &mut seen);
        assert_eq!(comp.result(), Err(Errno::CANCELED));
    }
    assert_eq!(queue.in_flight(), 0);
    assert!(!queue.cancel(apart));
}

#[test]
fn overflowed_cq_with_full_chain_and_behind_cancel_drains_without_livelock() {
    let Some(mut target) = ring(8) else {
        return;
    };
    let Some(mut sender) = ring(64) else {
        return;
    };
    let target_fd = target.as_fd().as_raw_fd();
    let posted_total = 48u64;
    for value in 0..posted_total {
        sender
            .push(
                Op::Post {
                    ring: ring_fd(target_fd),
                    value,
                },
                value,
            )
            .expect("post");
    }
    sender.submit().expect("submit posts");
    let mut sender_seen = Vec::new();
    for value in 0..posted_total {
        assert_eq!(wait(&mut sender, value, &mut sender_seen).result(), Ok(0));
    }

    // Fill all 8 SQ entries with an open chain and queue a cancel behind it.
    let mut keys = Vec::new();
    for idx in 0..8u64 {
        target.link();
        let key = target
            .push(
                Op::Timeout {
                    after: Duration::from_secs(30),
                },
                100 + idx,
            )
            .expect("timeout");
        keys.push(key);
    }
    assert!(target.cancel(keys[0]));

    match target.submit() {
        Ok(()) => {
            assert_eq!(target.chain, Chain::Closed);
            assert_eq!(target.behind, 0);
            assert!(!target.unsubmitted());
        }
        Err(IoError::Kernel(Errno::BUSY | Errno::AGAIN)) => {
            assert!(target.unsubmitted());
            assert!(target.chain == Chain::Broken || target.behind > 0);
        }
        Err(other) => panic!("unexpected submit error {other:?}"),
    }

    // tick must let the caller reap ready CQEs rather than spinning or failing.
    let mut posted_seen = 0u64;
    let mut timeouts_seen = 0u64;
    let deadline = Instant::now() + Duration::from_secs(2);
    while (posted_seen < posted_total || timeouts_seen < 8) && Instant::now() < deadline {
        target.tick(Some(Duration::from_millis(20))).expect("tick");
        while let Some(cqe) = target.pop() {
            if cqe.is_posted() {
                posted_seen += 1;
            } else {
                timeouts_seen += 1;
            }
        }
    }
    assert_eq!(posted_seen, posted_total);
    assert_eq!(timeouts_seen, 8);
    assert_eq!(target.in_flight(), 0);
}

#[test]
fn quiesce_drains_overflowed_cq_with_full_chain_and_behind_cancel() {
    let Some(mut target) = ring(8) else {
        return;
    };
    let Some(mut sender) = ring(64) else {
        return;
    };
    let target_fd = target.as_fd().as_raw_fd();
    for value in 0..48u64 {
        sender
            .push(
                Op::Post {
                    ring: ring_fd(target_fd),
                    value,
                },
                value,
            )
            .expect("post");
    }
    sender.submit().expect("submit posts");
    let mut sender_seen = Vec::new();
    for value in 0..48u64 {
        assert_eq!(wait(&mut sender, value, &mut sender_seen).result(), Ok(0));
    }

    let mut keys = Vec::new();
    for idx in 0..8u64 {
        target.link();
        let key = target
            .push(
                Op::Timeout {
                    after: Duration::from_secs(30),
                },
                idx,
            )
            .expect("timeout");
        keys.push(key);
    }
    assert!(target.cancel(keys[0]));
    assert!(target.quiesce(Duration::from_secs(1)));
    assert_eq!(target.in_flight(), 0);
}

/// A chain that fills the submission queue with its last member linked too ends there. Were
/// it left open, the kernel would hand its first member to a worker, where a read of a non
/// blocking pipe fails.
#[test]
fn a_chain_that_fills_the_queue_waits_as_any_other() {
    for refused in [false, true] {
        let Some(mut q) = ring(8) else {
            return;
        };
        let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
        let mut bytes = [0u8; 4];
        q.link();
        let read = Op::Read {
            fd: Fd::Raw(rx.as_raw_fd()),
            mem: mem(&mut bytes),
            at: POSITION,
        };
        q.push(read, 0).expect("head");
        for user in 1..8 {
            q.link();
            q.push(Op::Nop, user).expect("member");
        }
        if refused {
            assert!(matches!(q.push(Op::Nop, 8), Err(IoError::OpsFull)));
        }
        q.tick(Some(Duration::from_millis(5))).expect("tick");
        assert!(
            q.pop().is_none(),
            "refused {refused}, the read did not wait"
        );
        assert_eq!(rustix::io::write(&tx, b"news"), Ok(4));
        let mut seen = Vec::new();
        assert_eq!(wait(&mut q, 0, &mut seen).result(), Ok(4));
        for user in 1..8 {
            assert_eq!(wait(&mut q, user, &mut seen).result(), Ok(0));
        }
    }
}
