//! [`Io::as_fd`] in another event loop. Flush, take what is done, wait. Nothing that
//! happened in between may leave the descriptor quiet.

use super::review3::{empty_queue, fill_queue, intercept};
use super::*;
use rustix::event::{PollFd, PollFlags, poll};
use std::os::unix::net::UnixStream;

fn readable(io: &Io, limit: Duration) -> bool {
    let fd = io.as_fd();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    poll(&mut fds, Some(&span(limit))).expect("poll") == 1
}

/// Wait on the descriptor alone, then tick without waiting.
fn embedded(io: &mut Io, what: &str) -> Completion {
    let back = io.backend();
    for _ in 0..8 {
        io.flush().expect("flush");
        if let Some(done) = io.next_completion() {
            return done;
        }
        assert!(
            readable(io, Duration::from_secs(2)),
            "{back:?} slept through {what}"
        );
        io.tick(Some(Duration::ZERO)).expect("tick");
    }
    panic!("{back:?} never saw {what}");
}

#[test]
fn a_wake_before_the_flush_reaches_the_descriptor() {
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 4, size = 64);
        let waker = io.waker().expect("waker");
        io.tick(Some(Duration::ZERO)).expect("tick");
        waker.wake();
        assert_eq!(embedded(&mut io, "a wake").kind, Kind::Wake, "{back:?}");
    }
}

#[test]
fn bytes_before_the_flush_reach_the_descriptor() {
    use std::io::Write as _;
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 4, size = 64);
        let (near, mut far) = UnixStream::pair().expect("pair");
        near.set_nonblocking(true).expect("nonblocking");
        let fd = io.own(near.into());
        io.recv(fd, false).expect("recv");
        io.tick(Some(Duration::ZERO)).expect("tick");
        far.write_all(b"hello").expect("write");
        let done = embedded(&mut io, "bytes");
        assert_eq!((done.kind, done.result), (Kind::Recv, Ok(5)), "{back:?}");
        io.release(done.buf.expect("buffer"));
    }
}

/// A wake while its poll was deferred, which the flush arms and finishes at once.
#[test]
fn a_wake_while_unarmed_reaches_the_descriptor() {
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 4, size = 64);
        let waker = io.waker().expect("waker");
        waker.wake();
        let entry = intercept(&mut io, WAKE);
        let fillers = fill_queue(&mut io);
        io.complete(&entry);
        while io.next_completion().is_some() {}
        waker.wake();
        empty_queue(&mut io, fillers);
        let done = embedded(&mut io, "a deferred wake");
        assert_eq!((done.kind, done.result), (Kind::Wake, Ok(0)), "{back:?}");
    }
}

/// The signal borrows the poller's timer, whose real deadline must come back.
#[test]
fn a_signalled_flush_keeps_the_timer_and_goes_quiet_again() {
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 4, size = 64);
        let waker = io.waker().expect("waker");
        let timer = io.timeout(Duration::from_millis(150)).expect("timeout");
        waker.wake();
        assert_eq!(embedded(&mut io, "a wake").kind, Kind::Wake, "{back:?}");
        io.tick(Some(Duration::ZERO)).expect("tick");
        io.flush().expect("flush");
        assert!(io.next_completion().is_none(), "{back:?}");
        assert!(
            !readable(&io, Duration::from_millis(20)),
            "{back:?} the descriptor spins with nothing to do"
        );
        assert_eq!(embedded(&mut io, "a timer").op, timer, "{back:?}");
    }
}
