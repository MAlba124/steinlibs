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
