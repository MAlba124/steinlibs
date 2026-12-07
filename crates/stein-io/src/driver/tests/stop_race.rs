//! A stop that reports success ends the op with exactly one final completion, also when its
//! kernel entry already completed and the driver would arm the next one.

use super::*;
use std::net::{TcpStream, UdpSocket};

/// Deliveries and finals of `id` within a while after the stop, its buffers released and
/// accepted descriptors closed.
fn after_stop(io: &mut Io, id: OpId) -> (u32, Vec<Result<u32, Errno>>) {
    let (mut more, mut finals) = (0, Vec::new());
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(300) {
        io.tick(Some(Duration::from_millis(20))).expect("tick");
        while let Some(mut c) = io.next_completion() {
            if let Some(b) = c.buf.take() {
                io.release(b);
            }
            if c.op != id {
                continue;
            }
            if c.kind == Kind::Accept
                && let Ok(fd) = c.result
            {
                io.close(fd as RawFd);
            }
            match c.more {
                true => more += 1,
                false => finals.push(c.result),
            }
        }
    }
    (more, finals)
}

fn assert_one_final(io: &mut Io, id: OpId, what: &str, back: Backend) {
    let (more, finals) = after_stop(io, id);
    assert_eq!(
        finals.len(),
        1,
        "{back:?} {what}: {more} deliveries and finals {finals:?}"
    );
    assert!(!io.is_live(id), "{back:?} {what} still live");
}

fn check_a_stop_after_a_datagram_landed_ends_once(back: Backend) {
    driver!(io, back, ops = 8, bufs = 4, size = 2048);
    let fd = io
        .bind_udp("127.0.0.1:0".parse().expect("addr"))
        .expect("bind");
    let to = io.local_addr(fd).expect("local");
    let id = io.recv_from(fd, true).expect("recv_from");
    io.flush().expect("flush");
    let tx = UdpSocket::bind("127.0.0.1:0").expect("sender");
    tx.send_to(b"one", to).expect("send");
    std::thread::sleep(Duration::from_millis(50));
    assert!(io.stop(id));
    assert_one_final(&mut io, id, "recv_from", back);
    assert!(io.close(fd));
}

fn check_a_stop_after_a_connection_landed_ends_once(back: Backend) {
    driver!(io, back, ops = 8, bufs = 4, size = 64);
    let lfd = io
        .listen("127.0.0.1:0".parse().expect("addr"))
        .expect("listen");
    let to = io.local_addr(lfd).expect("local");
    let id = io.accept(lfd, true).expect("accept");
    io.flush().expect("flush");
    let _peer = TcpStream::connect(to).expect("connect");
    std::thread::sleep(Duration::from_millis(50));
    assert!(io.stop(id));
    assert_one_final(&mut io, id, "accept", back);
    assert!(io.close(lfd));
}

/// Four buffers give no provided ring, so a repeating receive is a single-shot one the
/// driver arms again after each delivery.
fn check_a_stop_after_bytes_landed_ends_once(back: Backend) {
    driver!(io, back, ops = 8, bufs = 4, size = 64);
    let (l, to) = listener();
    io.connect(to).expect("connect");
    let fd = pump(&mut io).expect("connect completion").fd;
    let mut peer = l.accept().expect("accept").0;
    let id = io.recv(fd, true).expect("recv");
    io.flush().expect("flush");
    peer.write_all(b"bytes").expect("write");
    std::thread::sleep(Duration::from_millis(50));
    assert!(io.stop(id));
    assert_one_final(&mut io, id, "recv", back);
    assert!(io.close(fd));
}

#[test]
fn a_stop_after_a_datagram_landed_ends_once() {
    for back in backends() {
        check_a_stop_after_a_datagram_landed_ends_once(back);
    }
}

#[test]
fn a_stop_after_a_connection_landed_ends_once() {
    for back in backends() {
        check_a_stop_after_a_connection_landed_ends_once(back);
    }
}

#[test]
fn a_stop_after_bytes_landed_ends_once() {
    for back in backends() {
        check_a_stop_after_bytes_landed_ends_once(back);
    }
}
