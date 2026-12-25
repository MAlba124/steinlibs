//! The kernel cannot find a chain member before it starts, so a cancel of one that still
//! waits misses and must go out again once the member before it ended.

use super::*;
use std::os::unix::net::UnixStream;

/// Rings with and without deferred task work, which start the next member differently.
fn rings() -> Vec<Queue> {
    [false, true]
        .into_iter()
        .filter_map(|single_issuer| {
            let setup = Setup {
                want: Want::Uring,
                single_issuer,
                ..Setup::default()
            };
            Queue::new(Owned::new(8, 0), setup).ok()
        })
        .collect()
}

fn readable(stream: &UnixStream) -> Op {
    Op::Poll {
        fd: Fd::Raw(stream.as_raw_fd()),
        events: libc::POLLIN as u32,
        multi: false,
    }
}

/// Drive with ticks, or with submits alone as an embedder does, until `user` ended.
fn drive(queue: &mut Queue, ticks: bool, user: u64) -> Cqe {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        if ticks {
            queue.tick(Some(Duration::from_millis(5))).expect("tick");
        } else {
            queue.submit().expect("submit");
        }
        while let Some(cqe) = queue.pop() {
            if cqe.user == user {
                return cqe;
            }
        }
    }
    panic!("user {user} never ended, ticks {ticks}");
}

/// Three polls in a chain on sockets of their own. Cancel member `target` while the head
/// holds it, then let the members before it end one by one.
fn cancel_held_member(queue: &mut Queue, target: usize, ticks: bool, submit_first: bool) {
    let mut pairs: Vec<(UnixStream, UnixStream)> =
        (0..3).map(|_| UnixStream::pair().expect("pair")).collect();
    let keys: Vec<Key> = (0..3)
        .map(|at| {
            if at < 2 {
                queue.link();
            }
            queue.push(readable(&pairs[at].0), at as u64).expect("push")
        })
        .collect();
    if submit_first {
        queue.submit().expect("submit");
    }
    assert!(queue.cancel(keys[target]));
    assert!(!queue.cancel(keys[target]), "asked twice");
    // The miss is reaped while the member is still held.
    for _ in 0..3 {
        queue.tick(Some(Duration::from_millis(2))).expect("tick");
        assert!(queue.pop().is_none(), "nothing ended yet");
    }
    assert!(
        !queue.pending() || !queue.unsubmitted(),
        "a held cancel must not spin"
    );
    for (at, pair) in pairs.iter_mut().enumerate().take(target) {
        pair.1.write_all(b"x").expect("write");
        assert!(drive(queue, ticks, at as u64).res > 0);
    }
    let ended = drive(queue, ticks, target as u64);
    assert_eq!(ended.result(), Err(Errno::CANCELED), "member {target}");
    if target == 1 {
        let tail = drive(queue, ticks, 2);
        assert_eq!(tail.result(), Err(Errno::CANCELED), "the chain failed");
    }
    assert_eq!(queue.in_flight(), 0);
}

#[test]
fn a_cancel_of_a_held_chain_member_lands_once_it_starts() {
    for mut queue in rings() {
        for target in [1, 2] {
            for ticks in [true, false] {
                for submit_first in [true, false] {
                    cancel_held_member(&mut queue, target, ticks, submit_first);
                }
            }
        }
    }
}

/// The second cancel must not join a chain the caller has open meanwhile.
#[test]
fn a_repeated_cancel_stays_out_of_an_open_chain() {
    for mut queue in rings() {
        let (gate, mut gate_far) = UnixStream::pair().expect("pair");
        let (idle, _idle_far) = UnixStream::pair().expect("pair");
        queue.link();
        queue.push(readable(&gate), 1).expect("head");
        let tail = queue.push(readable(&idle), 2).expect("tail");
        queue.submit().expect("submit");
        assert!(queue.cancel(tail));
        gate_far.write_all(b"x").expect("write");
        assert!(drive(&mut queue, true, 1).res > 0);
        queue.link();
        queue.push(Op::Nop, 3).expect("head of the next chain");
        queue.push(Op::Nop, 4).expect("its tail");
        let mut seen = Vec::new();
        assert_eq!(wait(&mut queue, 4, &mut seen).result(), Ok(0));
        let ended = match seen.iter().find(|cqe| cqe.user == 2) {
            Some(cqe) => *cqe,
            None => drive(&mut queue, true, 2),
        };
        assert_eq!(ended.result(), Err(Errno::CANCELED));
    }
}

/// What the lost cancel did to a drain, it waited out its limit and leaked the store.
#[test]
fn a_drain_ends_after_a_held_member_was_cancelled() {
    for mut queue in rings() {
        let (gate, mut gate_far) = UnixStream::pair().expect("pair");
        let (idle, _idle_far) = UnixStream::pair().expect("pair");
        queue.link();
        queue.push(readable(&gate), 1).expect("head");
        let tail = queue.push(readable(&idle), 2).expect("tail");
        queue.submit().expect("submit");
        assert!(queue.cancel(tail));
        queue.tick(Some(Duration::from_millis(5))).expect("tick");
        gate_far.write_all(b"x").expect("write");
        assert!(queue.quiesce(Duration::from_secs(1)));
    }
}

/// An error queue keeps `POLLERR` up while a receive finds nothing, so the kernel leaves the
/// receive to task work, where a cancel does not find it.
#[test]
fn a_cancel_finds_a_receive_that_stood_in_task_work() {
    use std::net::{Ipv4Addr, UdpSocket};
    for mut queue in rings() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        socket.set_nonblocking(true).expect("non blocking");
        let on: libc::c_int = 1;
        // SAFETY: an int option read from `on`.
        let set = unsafe {
            let at = (&raw const on).cast();
            libc::setsockopt(socket.as_raw_fd(), libc::SOL_IP, libc::IP_RECVERR, at, 4)
        };
        assert_eq!(set, 0, "an error queue");
        let gone = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let nobody = gone.local_addr().expect("an address");
        drop(gone);
        socket.send_to(b"x", nobody).expect("send");
        let start = Instant::now();
        let mut buf = [0u8; 8];
        while socket
            .recv(&mut buf)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        {
            assert!(start.elapsed() < Duration::from_secs(2), "no refusal came");
        }
        let recv = Op::Recv {
            fd: Fd::Raw(socket.as_raw_fd()),
            mem: mem(&mut buf),
        };
        let key = queue.push(recv, 7).expect("push");
        assert!(queue.cancel(key));
        // The kernel may have moved it to a worker, which the cancel interrupts.
        let ended = drive(&mut queue, true, 7).result();
        assert!(
            matches!(ended, Err(Errno::CANCELED | Errno::INTR)),
            "{ended:?}"
        );
    }
}

/// The kernel runs deferred task work in portions, so a member that started stands behind
/// all that was ready before it for many ticks.
#[test]
fn a_cancel_of_a_member_behind_a_crowd_lands() {
    const CROWD: usize = 300;
    let setup = Setup {
        want: Want::Uring,
        single_issuer: true,
        ..Setup::default()
    };
    let Ok(mut queue) = Queue::new(Owned::new(512, 0), setup) else {
        return;
    };
    let pairs: Vec<_> = (0..CROWD + 2)
        .map(|_| UnixStream::pair().expect("pair"))
        .collect();
    let mut bytes = vec![[0u8; 8]; CROWD + 2];
    let recvs: Vec<Op> = bytes
        .iter_mut()
        .zip(&pairs)
        .map(|(buf, (near, _))| Op::Recv {
            fd: Fd::Raw(near.as_raw_fd()),
            mem: mem(buf),
        })
        .collect();
    queue.link();
    queue.push(recvs[0], 0).expect("head");
    let member = queue.push(recvs[1], 1).expect("member");
    for (at, recv) in recvs.iter().enumerate().skip(2) {
        queue.push(*recv, at as u64).expect("crowd");
    }
    queue.submit().expect("submit");
    assert!(queue.cancel(member));
    queue.submit().expect("submit");
    assert!(queue.pop().is_none());
    for (_, far) in pairs
        .iter()
        .enumerate()
        .filter(|(at, _)| *at != 1)
        .map(|(_, pair)| pair)
    {
        (&*far).write_all(b"x").expect("write");
    }
    let ended = drive(&mut queue, true, 1);
    assert_eq!(ended.result(), Err(Errno::CANCELED));
}
