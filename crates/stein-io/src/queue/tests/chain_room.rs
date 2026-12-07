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
