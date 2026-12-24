//! A zero tick on a ring asks the kernel once and never sleeps, yet still lands what is due.

use super::*;
use std::os::unix::net::UnixStream;

/// On every ring kind, as only an enter runs the deferred task work that completes a poll.
#[test]
fn zero_ticks_alone_submit_and_land_a_completion() {
    for single_issuer in [false, true] {
        let setup = Setup {
            want: Want::Uring,
            single_issuer,
            ..Setup::default()
        };
        let mut queue = Queue::new(Owned::new(8, 0), setup).expect("queue");
        let (near, mut far) = UnixStream::pair().expect("pair");
        let readable = Op::Poll {
            fd: Fd::Raw(near.as_raw_fd()),
            events: libc::POLLIN as u32,
            multi: false,
        };
        queue.push(readable, 7).expect("poll");
        queue.tick(Some(Duration::ZERO)).expect("tick");
        assert!(queue.pop().is_none(), "ended before there was a byte");
        far.write_all(b"x").expect("write");
        let start = Instant::now();
        let landed = loop {
            queue.tick(Some(Duration::ZERO)).expect("tick");
            if let Some(cqe) = queue.pop() {
                break cqe;
            }
            assert!(start.elapsed() < LIMIT, "never landed, {single_issuer}");
        };
        assert_eq!(landed.user, 7);
        assert!(landed.result().is_ok());
    }
}
