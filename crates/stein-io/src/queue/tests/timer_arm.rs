//! What the readiness poller's one timer is armed for, seen from another event loop.

use super::*;
use rustix::event::{PollFd, PollFlags, poll};

fn readable_within(queue: &Queue, limit: Duration) -> bool {
    let fd = queue.as_fd();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    let limit = rustix::time::Timespec {
        tv_sec: limit.as_secs() as i64,
        tv_nsec: i64::from(limit.subsec_nanos()),
    };
    poll(&mut fds, Some(&limit)).expect("poll") == 1
}

/// Cancelling the earliest timeout arms the timer for the next one, so a caller asleep on
/// the descriptor is not woken for nothing, and is still woken for that one.
#[test]
fn cancelling_the_earliest_timeout_moves_the_wakeup() {
    let mut queue = queue(Want::READINESS);
    let after = |millis| Op::Timeout {
        after: Duration::from_millis(millis),
    };
    let near = queue.push(after(60), 1).expect("near");
    queue.push(after(400), 2).expect("far");
    assert!(queue.cancel(near));
    queue.tick(Some(Duration::ZERO)).expect("tick");
    let cancelled = queue.pop().expect("the cancelled one");
    assert_eq!(
        (cancelled.user, cancelled.result()),
        (1, Err(Errno::CANCELED))
    );
    let start = Instant::now();
    assert!(readable_within(&queue, Duration::from_secs(5)), "slept on");
    let slept = start.elapsed();
    assert!(slept > Duration::from_millis(200), "woken after {slept:?}");
    queue.tick(Some(Duration::from_secs(1))).expect("tick");
    let fired = queue.pop().expect("the far one");
    assert_eq!((fired.user, fired.result()), (2, Err(Errno::TIME)));
}
