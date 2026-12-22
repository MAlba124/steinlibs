//! A multishot poll must not lose an edge that comes while its last delivery waits.

use super::*;
use std::os::unix::net::UnixStream;

fn check_a_poll_reports_an_edge_behind_a_queued_delivery(want: Want) {
    let mut ring = queue(want);
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("nonblocking");
    let poll = Op::Poll {
        fd: Fd::Raw(near.as_raw_fd()),
        events: (libc::POLLIN | libc::POLLOUT) as u32,
        multi: true,
    };
    ring.push(poll, 1).expect("poll");
    // Writable is delivered and waits, then bytes land before anyone takes it.
    ring.submit().expect("submit");
    far.write_all(b"hello").expect("write");
    ring.tick(Some(Duration::from_millis(10))).expect("tick");
    let mut seen = 0;
    let start = Instant::now();
    while seen & i32::from(libc::POLLIN) == 0 {
        assert!(
            start.elapsed() < LIMIT,
            "{want:?} never readable, {seen:#x}"
        );
        while let Some(done) = ring.pop() {
            assert!(done.more(), "{want:?} the poll ended");
            seen |= done.res;
        }
        ring.tick(Some(Duration::from_millis(5))).expect("tick");
    }
    assert_ne!(seen & i32::from(libc::POLLOUT), 0, "{want:?}");
}

#[test]
fn a_poll_reports_an_edge_behind_a_queued_delivery() {
    for want in WANTS {
        check_a_poll_reports_an_edge_behind_a_queued_delivery(*want);
    }
}
