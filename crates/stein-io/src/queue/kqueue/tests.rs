//! The kqueue edges the shared conformance tests reach only through the queue. `EV_CLEAR`
//! draining, `EVFILT_USER` wakes and timer deadlines, on the poller and on a queue.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use super::super::ready::{EVENTS, Event};
use super::super::{Cqe, Fd, Mem, Op, Owned, Queue, Setup, Want};
use super::{Poll, fds};

fn poll() -> Poll {
    Poll::new().expect("kqueue")
}

/// One wait, the events it gave for `fd` and whether the timer fired.
fn wait(p: &Poll, timeout: Duration) -> (Vec<Event>, bool) {
    let mut out = [Event::EMPTY; EVENTS];
    let (n, timer) = p.wait(Some(timeout), &mut out).expect("kevent");
    (out[..n].to_vec(), timer)
}

fn readable(events: &[Event], fd: i32) -> bool {
    events.iter().any(|e| e.fd == fd && e.read)
}

fn queue() -> Queue {
    let setup = Setup {
        want: Want::Kqueue,
        ..Setup::default()
    };
    Queue::new(Owned::new(16, 64), setup).expect("queue")
}

fn mem(b: &mut [u8]) -> Mem {
    // SAFETY: every test keeps its buffers alive past the completions.
    unsafe { Mem::raw(b.as_mut_ptr(), b.len()) }
}

/// Tick until `n` completions came, or a second passed.
fn take(q: &mut Queue, n: usize, ticks: &mut usize) -> Vec<Cqe> {
    let start = Instant::now();
    let mut got = Vec::new();
    while got.len() < n && start.elapsed() < Duration::from_secs(1) {
        while let Some(c) = q.pop() {
            got.push(c);
        }
        if got.len() < n {
            q.tick(Some(Duration::from_millis(20))).expect("tick");
            *ticks += 1;
        }
    }
    got
}

/// A filter fires once per state change. Data left after the edge stays quiet until more
/// comes, as an `EPOLLET` edge does.
#[test]
fn a_readable_edge_fires_once_until_more_data_comes() {
    let p = poll();
    let (rx, tx) = fds::pipe(true).expect("pipe");
    let fd = rx.as_raw_fd();
    p.add(fd).expect("add");
    let (first, _) = wait(&p, Duration::ZERO);
    assert!(!readable(&first, fd), "an empty pipe read as readable");
    rustix::io::write(&tx, b"two bytes").expect("write");
    let (edge, _) = wait(&p, Duration::from_millis(100));
    assert!(readable(&edge, fd), "the write gave no edge");
    let (again, _) = wait(&p, Duration::ZERO);
    assert!(
        !readable(&again, fd),
        "a taken edge fired again with no new data"
    );
    rustix::io::write(&tx, b"more").expect("write");
    let (next, _) = wait(&p, Duration::from_millis(100));
    assert!(readable(&next, fd), "new data gave no edge");
    // Adding twice is a modify, not an error.
    p.add(fd).expect("add again");
    p.remove(fd);
    p.remove(fd);
}

/// Two receives wait on one descriptor and one write fills both. The single edge must
/// run every waiter until one would block, or the second waits forever under `EV_CLEAR`.
#[test]
fn one_edge_drains_every_waiting_receive() {
    let (a, b) = fds::socketpair(rustix::net::SocketType::STREAM);
    let mut q = queue();
    let (mut one, mut two) = ([0u8; 4], [0u8; 4]);
    let fd = Fd::Raw(a.as_raw_fd());
    q.push(
        Op::Recv {
            fd,
            mem: mem(&mut one),
        },
        1,
    )
    .expect("recv");
    q.push(
        Op::Recv {
            fd,
            mem: mem(&mut two),
        },
        2,
    )
    .expect("recv");
    q.tick(Some(Duration::from_millis(5))).expect("tick");
    assert!(q.pop().is_none(), "nothing written yet");
    rustix::io::write(&b, b"abcdefgh").expect("write");
    let mut ticks = 0;
    let got = take(&mut q, 2, &mut ticks);
    let users: Vec<_> = got.iter().map(|c| (c.user, c.res)).collect();
    assert_eq!(users, [(1, 4), (2, 4)], "the edge stopped short");
    assert_eq!((&one, &two), (b"abcd", b"efgh"));
    // What a receive left behind is taken at once by the next, with no edge to come.
    rustix::io::write(&b, b"0123456789").expect("write");
    let mut small = [0u8; 4];
    q.push(
        Op::Recv {
            fd,
            mem: mem(&mut small),
        },
        3,
    )
    .expect("recv");
    let first = take(&mut q, 1, &mut ticks);
    assert_eq!(first.first().map(|c| c.res), Some(4));
    let mut rest = [0u8; 16];
    q.push(
        Op::Recv {
            fd,
            mem: mem(&mut rest),
        },
        4,
    )
    .expect("recv");
    let mut none = 0;
    let second = take(&mut q, 1, &mut none);
    assert_eq!(
        second.first().map(|c| c.res),
        Some(6),
        "the rest of the edge was lost"
    );
    assert_eq!(none, 0, "the leftover waited for an edge");
    assert_eq!(q.in_flight(), 0);
}

/// Wakes before a drain merge into one readable state, a drain quiets it, and a wake from
/// another thread reaches a waiter on the kqueue that polls it.
#[test]
fn user_wakes_merge_and_cross_threads() {
    let fd = fds::waker().expect("waker");
    let polled = |fd: std::os::fd::BorrowedFd<'_>| {
        let mut one = [rustix::event::PollFd::new(
            &fd,
            rustix::event::PollFlags::IN,
        )];
        rustix::event::poll(&mut one, Some(&rustix::event::Timespec::default())).expect("poll")
    };
    assert_eq!(polled(fd.as_fd()), 0, "a fresh waker was readable");
    fds::wake(fd.as_fd());
    fds::wake(fd.as_fd());
    assert_eq!(polled(fd.as_fd()), 1, "two wakes left it quiet");
    fds::drain(fd.as_fd());
    assert_eq!(polled(fd.as_fd()), 0, "one drain took both wakes");

    let p = poll();
    p.add(fd.as_raw_fd()).expect("add");
    let theirs = rustix::io::fcntl_dupfd_cloexec(&fd, 0).expect("dup");
    let start = Instant::now();
    let waker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        fds::wake(theirs.as_fd());
    });
    let (events, _) = wait(&p, Duration::from_secs(2));
    waker.join().expect("waker");
    assert!(
        readable(&events, fd.as_raw_fd()),
        "the wake never reached the waiter"
    );
    assert!(
        start.elapsed() >= Duration::from_millis(25),
        "woke before the wake"
    );
    fds::drain(fd.as_fd());
    let (quiet, _) = wait(&p, Duration::ZERO);
    assert!(quiet.is_empty(), "a drained waker still fired");
}

/// The one-shot timer fires at its deadline and not before, a later arm moves it, and a
/// disarm keeps it quiet.
#[test]
fn the_timer_fires_at_its_deadline() {
    let p = poll();
    let start = Instant::now();
    p.arm(Some(start + Duration::from_millis(40)));
    let (_, early) = wait(&p, Duration::from_millis(10));
    assert!(!early, "fired 30ms early");
    let mut fired = false;
    while !fired && start.elapsed() < Duration::from_secs(1) {
        fired = wait(&p, Duration::from_millis(100)).1;
    }
    assert!(fired, "never fired");
    assert!(
        start.elapsed() >= Duration::from_millis(40),
        "fired before the deadline"
    );
    assert!(p.expired());

    // Moved later, so the first deadline passes quietly.
    let start = Instant::now();
    p.arm(Some(start + Duration::from_millis(20)));
    p.arm(Some(start + Duration::from_millis(80)));
    let (_, moved) = wait(&p, Duration::from_millis(50));
    assert!(!moved, "the earlier deadline still fired");
    p.arm(None);
    let (_, disarmed) = wait(&p, Duration::from_millis(60));
    assert!(!disarmed, "a disarmed timer fired");
    // A deadline already past fires at once.
    p.arm(Some(Instant::now() - Duration::from_millis(5)));
    let (_, past) = wait(&p, Duration::from_millis(100));
    assert!(past, "a past deadline never fired");
}

/// A queue timeout wakes a waiter on the queue's fd at its deadline, and a wait longer
/// than Darwin takes is clamped rather than refused.
#[test]
fn a_queue_deadline_wakes_its_descriptor() {
    let mut q = queue();
    let start = Instant::now();
    q.push(
        Op::Timeout {
            after: Duration::from_millis(30),
        },
        1,
    )
    .expect("timeout");
    let fd = q.as_fd().try_clone_to_owned().expect("dup");
    let mut one = [rustix::event::PollFd::new(
        &fd,
        rustix::event::PollFlags::IN,
    )];
    let limit = rustix::event::Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let n = rustix::event::poll(&mut one, Some(&limit)).expect("poll");
    assert_eq!(n, 1, "the deadline never woke the descriptor");
    assert!(start.elapsed() >= Duration::from_millis(29), "woke early");
    drop(fd);
    q.tick(Some(Duration::MAX)).expect("a long tick is clamped");
    let c = q.pop().expect("the timeout");
    assert_eq!((c.user, c.result()), (1, Err(rustix::io::Errno::TIME)));
}
