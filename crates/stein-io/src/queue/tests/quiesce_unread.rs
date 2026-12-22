//! A drain on a readiness backend must cancel live multishot ops before it reaps, or the
//! reap runs them again and throws away what they take.

use super::*;
use std::net::{TcpListener, TcpStream, UdpSocket};

fn readiness(ring_pages: usize) -> Queue {
    let store = Owned::with_rings(8, 0, ring_pages);
    Queue::new(store, Setup::new(Want::READINESS)).expect("queue")
}

#[test]
fn a_drain_leaves_connections_in_the_backlog() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let _clients: Vec<TcpStream> = (0..3)
        .map(|_| TcpStream::connect(addr).expect("connect"))
        .collect();
    let mut queue = Queue::new(Owned::new(8, 1024), Setup::new(Want::READINESS)).expect("queue");
    let accept = Op::Accept {
        fd: Fd::Raw(listener.as_raw_fd()),
        multi: true,
    };
    queue.push(accept, 1).expect("accept");
    queue.tick(Some(Duration::from_millis(50))).expect("tick");
    let first = queue.pop().expect("first connection");
    // SAFETY: fresh from the accept, nothing else has its number.
    drop(unsafe { std::os::fd::OwnedFd::from_raw_fd(first.res) });
    assert!(queue.quiesce(Duration::from_secs(1)));
    let left = std::iter::from_fn(|| listener.accept().ok()).count();
    assert_eq!(left, 2, "the drain took connections nobody saw");
}

#[test]
fn a_drain_leaves_datagrams_in_the_socket() {
    let rx = UdpSocket::bind("127.0.0.1:0").expect("bind");
    rx.set_nonblocking(true).expect("nonblocking");
    let tx = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let mut bufs = [[0u8; 32]; 4];
    let mut queue = readiness(1);
    queue.reserve_fds(1024);
    let group = queue.add_ring(4).expect("group");
    for (bid, buf) in bufs.iter_mut().enumerate() {
        queue.provide(group, bid as u16, mem(buf)).expect("provide");
    }
    for byte in 0..3u8 {
        tx.send_to(&[byte], rx.local_addr().expect("addr"))
            .expect("send");
    }
    let recv = Op::RecvMulti {
        fd: Fd::Raw(rx.as_raw_fd()),
        group,
    };
    queue.push(recv, 1).expect("recv");
    queue.tick(Some(Duration::from_millis(50))).expect("tick");
    assert_eq!(queue.pop().expect("first datagram").res, 1);
    assert!(queue.quiesce(Duration::from_secs(1)));
    let mut byte = [0u8; 32];
    let left = std::iter::from_fn(|| rx.recv(&mut byte).ok()).count();
    assert_eq!(left, 2, "the drain took datagrams nobody saw");
}
