//! A send stopped after part of it went out says how much, as the peer has those bytes.

use super::*;
use std::os::unix::net::UnixStream;

const LEN: usize = 1 << 18;

#[derive(Clone, Copy, Debug)]
enum Via {
    Send,
    Shared,
    Write,
}

/// All bytes `peer` holds now.
fn taken(peer: &mut UnixStream) -> usize {
    let mut sink = vec![0u8; LEN];
    let mut total = 0;
    while let Ok(count) = peer.read(&mut sink) {
        assert!(sink[..count].iter().all(|byte| *byte == 0x5a));
        total += count;
    }
    total
}

fn check_a_stopped_short_send_reports_its_bytes(back: Backend, via: Via, resubmitted: bool) {
    let label = format!("{back:?} {via:?} resubmitted {resubmitted}");
    driver!(io, back, ops = 8, bufs = 4, size = LEN);
    let (near, mut far) = UnixStream::pair().expect("pair");
    rustix::net::sockopt::set_socket_send_buffer_size(&near, 4096).expect("sndbuf");
    near.set_nonblocking(true).expect("nonblocking");
    far.set_nonblocking(true).expect("nonblocking");
    let fd = io.own(near.into());
    let id = match via {
        Via::Shared => io.send_shared(fd, Arc::new(vec![0x5au8; LEN]), 0, LEN),
        Via::Send | Via::Write => {
            let buf = io.alloc().expect("buffer");
            io.buf_mut(&buf).fill(0x5a);
            match via {
                Via::Send => io.send(fd, buf, LEN as u32),
                _ => io.write(fd, buf, LEN as u32, POSITION),
            }
        }
    }
    .expect("send");
    io.flush().expect("flush");
    if resubmitted {
        // Takes the short count, so the stop finds the rest waiting for room.
        io.tick(Some(Duration::from_millis(5))).expect("tick");
        assert!(io.next_completion().is_none(), "{label} was not short");
    }
    assert!(io.stop(id), "{label}");
    let done = pump(&mut io).expect("a final completion");
    assert_eq!((done.op, done.more), (id, false), "{label}");
    let sent = done.result.expect("the bytes that went") as usize;
    assert!(sent > 0 && sent < LEN, "{label} sent {sent}");
    assert_eq!(taken(&mut far), sent, "{label}");
    // The room just made lets nothing else out.
    for _ in 0..3 {
        io.tick(Some(Duration::from_millis(2))).expect("tick");
        assert!(io.next_completion().is_none(), "{label} ended twice");
    }
    assert_eq!(taken(&mut far), 0, "{label} went on after the stop");
    assert_eq!((io.in_flight(), io.available()), (0, 4), "{label}");
}

#[test]
fn a_stopped_short_send_reports_its_bytes() {
    for back in backends() {
        for via in [Via::Send, Via::Shared, Via::Write] {
            for resubmitted in [false, true] {
                check_a_stopped_short_send_reports_its_bytes(back, via, resubmitted);
            }
        }
    }
}

/// With no byte out the stop still reads as one.
#[test]
fn a_stopped_send_that_moved_nothing_is_cancelled() {
    for back in backends() {
        driver!(io, back, ops = 8, bufs = 4, size = 64);
        let (near, _far) = UnixStream::pair().expect("pair");
        near.set_nonblocking(true).expect("nonblocking");
        while (&near).write(&[0u8; 4096]).is_ok() {}
        let fd = io.own(near.into());
        let buf = io.alloc().expect("buffer");
        let id = io.send(fd, buf, 64).expect("send");
        io.flush().expect("flush");
        assert!(io.stop(id));
        let done = pump(&mut io).expect("a final completion");
        assert_eq!((done.op, done.result), (id, Err(Errno::CANCELED)));
    }
}
