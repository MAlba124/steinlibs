//! A read or write at an offset on a descriptor that cannot seek behaves the same on every
//! backend. A pipe ignores the offset, a socket takes zero and refuses any other.

use super::*;
use rustix::net::SocketType;

fn at(op: fn(Fd, Mem, u64) -> Op, fd: RawFd, bytes: &mut [u8], offset: u64) -> Op {
    op(Fd::Raw(fd), mem(bytes), offset)
}

fn read(fd: Fd, mem: Mem, at: u64) -> Op {
    Op::Read { fd, mem, at }
}

fn write(fd: Fd, mem: Mem, at: u64) -> Op {
    Op::Write { fd, mem, at }
}

fn a_pipe_ignores_the_offset(want: Want) {
    let mut q = queue(want);
    let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
    let mut out = *b"hello";
    let wrote = one(&mut q, at(write, tx.as_raw_fd(), &mut out, 3), 1);
    assert_eq!(wrote.result(), Ok(5), "{want:?} write");
    let mut got = [0u8; 8];
    let read = one(&mut q, at(read, rx.as_raw_fd(), &mut got, 7), 2);
    assert_eq!(read.result(), Ok(5), "{want:?} read");
    assert_eq!(&got[..5], b"hello", "{want:?}");
}

fn a_socket_takes_offset_zero_and_refuses_others(want: Want) {
    let mut q = queue(want);
    let (a, b) = crate::queue::fds::socketpair(SocketType::STREAM);
    let mut out = *b"ping";
    let past = one(&mut q, at(write, a.as_raw_fd(), &mut out, 1), 1);
    assert_eq!(past.result(), Err(Errno::SPIPE), "{want:?} write past zero");
    let sent = one(&mut q, at(write, a.as_raw_fd(), &mut out, 0), 2);
    assert_eq!(sent.result(), Ok(4), "{want:?} write at zero");
    let mut got = [0u8; 8];
    let past = one(&mut q, at(read, b.as_raw_fd(), &mut got, 1), 3);
    assert_eq!(past.result(), Err(Errno::SPIPE), "{want:?} read past zero");
    let read = one(&mut q, at(read, b.as_raw_fd(), &mut got, 0), 4);
    assert_eq!(read.result(), Ok(4), "{want:?} read at zero");
    assert_eq!(&got[..4], b"ping", "{want:?}");
}

both!(
    a_pipe_ignores_the_offset,
    a_socket_takes_offset_zero_and_refuses_others,
);
