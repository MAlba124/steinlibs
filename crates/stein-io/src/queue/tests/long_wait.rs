//! A readiness wait longer than one `epoll_wait` or `kevent` takes, about 24.8 days in
//! milliseconds, runs as a row of bounded waits instead of failing with `EINVAL`.

use super::*;
use std::os::fd::OwnedFd;

const FAR: Duration = Duration::from_secs(30 * 86_400);

/// A one-shot readable poll on the read end of a pipe whose write end another thread
/// writes after a short sleep.
fn readable_soon(q: &mut Queue, user: u64) -> (OwnedFd, std::thread::JoinHandle<()>) {
    let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
    let poll = Op::Poll {
        fd: Fd::Raw(rx.as_raw_fd()),
        events: libc::POLLIN as u32,
        multi: false,
    };
    q.push(poll, user).expect("poll");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        rustix::io::write(&tx, b"x").expect("write");
    });
    (rx, writer)
}

/// Tick with `timeout` until `user` completes.
fn tick_until(q: &mut Queue, user: u64, timeout: Option<Duration>) -> Cqe {
    let start = Instant::now();
    loop {
        q.tick(timeout).expect("a far wait is no error");
        while let Some(c) = q.pop() {
            if c.user == user {
                return c;
            }
        }
        assert!(start.elapsed() < LIMIT, "{user} never completed");
    }
}

#[test]
fn a_tick_far_out_waits_for_the_next_event() {
    let mut q = queue(Want::READINESS);
    let (_rx, writer) = readable_soon(&mut q, 1);
    assert!(tick_until(&mut q, 1, Some(FAR)).result().is_ok());
    writer.join().expect("writer");
}

#[test]
fn a_timeout_far_out_leaves_unbounded_ticks_working() {
    let mut q = queue(Want::READINESS);
    let timer = q.push(Op::Timeout { after: FAR }, 1).expect("timeout");
    let (_rx, writer) = readable_soon(&mut q, 2);
    assert!(tick_until(&mut q, 2, None).result().is_ok());
    writer.join().expect("writer");
    assert!(q.cancel(timer));
    assert_eq!(tick_until(&mut q, 1, None).result(), Err(Errno::CANCELED));
}
