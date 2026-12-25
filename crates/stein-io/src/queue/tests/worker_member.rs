//! A worker that ran one member of a chain goes on with the next as a blocking call, and a
//! non blocking descriptor gives that `EAGAIN`. An accept or a stream read waits instead, as
//! it does anywhere else.

use super::*;
use std::net::TcpStream;
use std::os::unix::net::UnixStream;

both!(
    an_accept_behind_a_worker_waits,
    a_read_behind_a_worker_waits
);

/// `op` behind an entry a worker runs has nothing yet, then `feed` gives it something.
fn waits_until(want: Want, single_issuer: bool, op: Op, mut feed: impl FnMut()) -> Cqe {
    let mut setup = Setup::new(want);
    setup.single_issuer = single_issuer;
    let mut q = Queue::new(Owned::new(8, 64), setup).expect("queue");
    q.link();
    q.push_punted(Op::Nop, 1).expect("nop");
    q.push(op, 2).expect("member");
    let mut seen = Vec::new();
    assert_eq!(wait(&mut q, 1, &mut seen).result(), Ok(0));
    q.tick(Some(Duration::from_millis(1))).expect("tick");
    let early = seen.pop().or_else(|| q.pop()).map(|cqe| cqe.result());
    assert!(early.is_none(), "{want:?} ended with {early:?}");
    feed();
    wait(&mut q, 2, &mut seen)
}

fn an_accept_behind_a_worker_waits(want: Want) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("non blocking");
    let to = listener.local_addr().expect("address");
    let fd = Fd::Raw(listener.as_raw_fd());
    for round in 0..60 {
        let multi = round % 2 == 0;
        let mut client = None;
        let cqe = waits_until(want, round % 4 < 2, Op::Accept { fd, multi }, || {
            client = Some(TcpStream::connect(to).expect("connect"));
        });
        let taken = cqe.result().expect("a connection");
        // SAFETY: just accepted, nobody else has it.
        drop(unsafe { OwnedFd::from_raw_fd(taken as i32) });
        assert_eq!(cqe.more(), multi, "{want:?}");
    }
}

fn a_read_behind_a_worker_waits(want: Want) {
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("non blocking");
    let fd = Fd::Raw(near.as_raw_fd());
    let mut room = [0u8; 8];
    for round in 0..60 {
        let read = Op::Read {
            fd,
            mem: mem(&mut room),
            at: if round % 4 < 2 { POSITION } else { 0 },
        };
        let cqe = waits_until(want, round % 2 == 0, read, || {
            far.write_all(b"news").expect("write");
        });
        assert_eq!(cqe.result(), Ok(4), "{want:?}");
    }
}
