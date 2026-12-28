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

/// A receive that found no buffer goes on once one is back, with no tick in between.
#[test]
fn a_receive_that_waited_for_a_buffer_reaches_the_descriptor() {
    use std::io::Write as _;
    for back in backends() {
        for repeating in [false, true] {
            driver!(io, back, ops = 4, bufs = 4, size = 64);
            let (near, mut far) = UnixStream::pair().expect("pair");
            near.set_nonblocking(true).expect("nonblocking");
            let fd = io.own(near.into());
            let mut held = Vec::new();
            if repeating {
                io.recv(fd, true).expect("recv");
                // One message a buffer until all are held.
                let most = match io.provided_buffers() {
                    0 => 4,
                    provided => provided,
                };
                for _ in 0..most {
                    far.write_all(b"x").expect("write");
                    held.push(embedded(&mut io, "bytes").buf.expect("buffer"));
                }
            }
            let taken: Vec<BufId> = core::iter::from_fn(|| io.alloc().ok()).collect();
            if !repeating {
                io.recv(fd, false).expect("recv");
            }
            far.write_all(b"hello").expect("write");
            for _ in 0..3 {
                io.tick(Some(Duration::from_millis(1))).expect("tick");
                assert!(io.next_completion().is_none(), "{back:?} had no buffer");
            }
            for buf in held {
                io.release(buf);
            }
            for buf in taken {
                io.release(buf);
            }
            let done = embedded(&mut io, "a waiting receive");
            assert_eq!((done.kind, done.result), (Kind::Recv, Ok(5)), "{back:?}");
        }
    }
}

/// The order [`Io::as_fd`] asks for. The burst is past all ring buffers, so a flush runs out
/// of them and only a release lets the receive go on.
#[test]
fn a_flush_after_each_release_never_sleeps_through_a_burst() {
    use std::io::Write as _;
    const BYTES: usize = 40 * 64;
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 32, size = 64);
        let (near, mut far) = UnixStream::pair().expect("pair");
        near.set_nonblocking(true).expect("nonblocking");
        let fd = io.own(near.into());
        io.recv(fd, true).expect("recv");
        io.flush().expect("flush");
        far.write_all(&[7; BYTES]).expect("write");
        let mut got = 0;
        while got < BYTES {
            io.flush().expect("flush");
            let mut released = false;
            while let Some(done) = io.next_completion() {
                got += done.result.expect("no error") as usize;
                released |= io.release(done.buf.expect("buffer"));
            }
            if released {
                continue;
            }
            assert!(
                readable(&io, Duration::from_secs(2)),
                "{back:?} slept with {got} bytes"
            );
            io.tick(Some(Duration::ZERO)).expect("tick");
        }
        assert_eq!(got, BYTES, "{back:?}");
    }
}
