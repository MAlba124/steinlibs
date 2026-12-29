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

/// A cancel a worker answered is asked again only for what may wait on a poll. A file on disk
/// ends by itself, and asking until then would spin.
#[cfg(uring)]
#[test]
fn a_worker_leaves_all_but_disk_reads_to_a_poll() {
    use crate::queue::uring::polls;
    let (rx, _tx) = crate::queue::fds::pipe(true).expect("pipe");
    let file = std::fs::File::open("/proc/self/exe").expect("open");
    let read = |fd: RawFd| Op::Read {
        fd: Fd::Raw(fd),
        mem: Mem::EMPTY,
        at: POSITION,
    };
    assert!(polls(&read(rx.as_raw_fd())));
    assert!(!polls(&read(file.as_raw_fd())));
    assert!(polls(&read(-1)));
    let sync = Op::Fsync {
        fd: Fd::Raw(rx.as_raw_fd()),
        data_only: false,
    };
    assert!(!polls(&sync));
}

/// A connect a worker takes over from the member before it waits for the peer, though the
/// socket does not block.
#[cfg(uring)]
#[test]
fn a_connect_behind_a_worker_member_connects() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let to = listener.local_addr().expect("address");
    let mut ring = queue(Want::Uring);
    let mut meta = vec![0u8; crate::queue::STATX_LEN];
    for turn in 0..50 {
        let sock = nonblocking_tcp();
        ring.link();
        let stat = Op::Statx {
            dir: crate::queue::CWD,
            path: Mem::EMPTY,
            out: mem(&mut meta),
            follow: true,
        };
        ring.push(stat, 1).expect("stat");
        let connect = Op::Connect {
            fd: Fd::Raw(sock),
            to,
        };
        let done = one(&mut ring, connect, 2);
        assert_eq!(done.result(), Ok(0), "turn {turn}");
        assert_eq!(close(&mut ring, sock, 3).result(), Ok(0));
        drop(listener.accept().expect("accept"));
    }
}
