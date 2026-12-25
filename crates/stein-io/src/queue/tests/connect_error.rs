//! A pending error of a socket is told once, see socket(7), so a receive or send can take
//! the one a connect waits for. No connect may call that a success, nor an event that is not
//! its own.

use super::*;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

both!(
    a_refused_connect_says_so_beside_a_receive,
    a_connect_is_not_ended_by_the_last_file_of_its_number,
);

fn socket() -> OwnedFd {
    crate::queue::fds::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::STREAM,
    )
}

fn a_refused_connect_says_so_beside_a_receive(want: Want) {
    let mut q = queue(want);
    let gone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let to = gone.local_addr().expect("address");
    drop(gone);
    let sock = socket();
    let fd = Fd::Raw(sock.as_raw_fd());
    let mut room = [0u8; 8];
    q.push(Op::Connect { fd, to }, 1).expect("connect");
    let mem = mem(&mut room);
    q.push(Op::Recv { fd, mem }, 2).expect("recv");
    let mut seen = Vec::new();
    let connect = wait(&mut q, 1, &mut seen).result();
    let recv = wait(&mut q, 2, &mut seen).result();
    assert!(
        connect.is_err(),
        "{want:?} connected, the receive got {recv:?}"
    );
}

/// A listener with no room for one more connection, so a connect stays under way until its
/// next SYN about a second on.
fn full_listener() -> (OwnedFd, SocketAddr, Vec<TcpStream>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    rustix::net::listen(&listener, 0).expect("a shorter queue");
    let to = listener.local_addr().expect("address");
    let mut clients = Vec::new();
    while let Ok(client) = TcpStream::connect_timeout(&to, Duration::from_millis(100)) {
        clients.push(client);
        assert!(clients.len() < 16, "the listener never fills");
    }
    (listener.into(), to, clients)
}

/// A clone keeps the file that had the number before open and in the epoll set.
fn a_connect_is_not_ended_by_the_last_file_of_its_number(want: Want) {
    let mut q = queue(want);
    let (_listener, to, _clients) = full_listener();
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("non blocking");
    let mut room = [0u8; 8];
    let fd = Fd::Raw(near.as_raw_fd());
    let mem = mem(&mut room);
    let recv = q.push(Op::Recv { fd, mem }, 1).expect("recv");
    q.tick(Some(Duration::ZERO)).expect("tick");
    assert!(q.cancel(recv));
    wait(&mut q, 1, &mut Vec::new());
    let _clone = near.try_clone().expect("clone");
    let sock = socket();
    // Takes the number over, as an open right after the close does.
    // SAFETY: both are open, and `near` names the socket from here.
    assert!(unsafe { libc::dup2(sock.as_raw_fd(), near.as_raw_fd()) } >= 0);
    drop(sock);
    q.forget(near.as_raw_fd());
    q.push(Op::Connect { fd, to }, 2).expect("connect");
    far.write_all(b"news for the clone").expect("write");
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(100) {
        q.tick(Some(Duration::from_millis(10))).expect("tick");
        let early = q.pop().map(|cqe| cqe.result());
        assert!(early.is_none(), "{want:?} still under way and {early:?}");
    }
}
