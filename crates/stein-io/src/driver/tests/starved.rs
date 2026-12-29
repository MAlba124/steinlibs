//! A receive waits for a buffer and gets one while ops cancelled since fill the queue. They
//! leave soon, so it waits on and does not end.

use super::*;
use std::os::unix::net::UnixStream;

#[test]
fn a_waiting_receive_outlives_a_full_queue() {
    for back in backends() {
        driver!(io, back, ops = 2, bufs = 1, size = 64);
        let (near, mut far) = UnixStream::pair().expect("pair");
        near.set_nonblocking(true).expect("nonblocking");
        let fd = io.own(near.into());
        let only = io.alloc().expect("alloc");
        let recv = io.recv(fd, true).expect("recv");
        while io.q.room() > 0 {
            let timer = io.timeout(Duration::from_secs(60)).expect("timeout");
            assert!(io.cancel(timer));
            if back == Backend::READINESS {
                break;
            }
        }
        far.write_all(b"hello").expect("write");
        assert!(io.release(only));
        let done = pump(&mut io).expect("a completion");
        assert_eq!((done.op, done.result), (recv, Ok(5)), "{back:?}");
    }
}

/// A full queue takes no re-arm, so `pending` does not send the program into a tick for one.
#[test]
fn a_full_queue_leaves_no_rearm_pending() {
    let mut store = Storage::new(3, 1);
    store.queue = queue::Owned::new(2, 64);
    let mut io = Io::single_issuer(store, 64).expect("driver");
    if io.ring_flags() != RingFlags::Deferred {
        return;
    }
    let (near, _far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("nonblocking");
    let fd = io.own(near.into());
    let only = io.alloc().expect("alloc");
    io.recv(fd, false).expect("recv");
    for _ in 0..2 {
        io.timeout(Duration::from_secs(60)).expect("timeout");
    }
    assert_eq!(io.q.room(), 0);
    assert!(io.release(only));
    io.flush().expect("flush");
    assert!(!io.pending(), "a tick can do nothing");
}
