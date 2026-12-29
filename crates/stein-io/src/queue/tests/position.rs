//! Reads and writes at the position on `epoll`, where `RWF_NOWAIT` moves a part or nothing.

use super::*;
use crate::queue::epoll::sys::NOWAIT_ROOM;
use std::os::unix::net::UnixDatagram;

/// A socket without `RWF_NOWAIT` gets a datagram past `PIPE_BUF` whole.
#[test]
fn a_long_datagram_is_written_in_one() {
    let (near, far) = UnixDatagram::pair().expect("pair");
    far.set_nonblocking(true).expect("nonblocking");
    let mut ring = queue(Want::Epoll);
    let mut bytes = vec![7u8; 6000];
    let fd = Fd::Raw(near.as_raw_fd());
    for room in [usize::MAX, 0] {
        NOWAIT_ROOM.set(room);
        let write = Op::Write {
            fd,
            mem: mem(&mut bytes),
            at: POSITION,
        };
        assert_eq!(one(&mut ring, write, 1).result(), Ok(6000), "room {room}");
        let mut got = vec![0u8; 9000];
        assert_eq!(far.recv(&mut got).expect("datagram"), 6000, "room {room}");
        assert!(
            far.recv(&mut got).is_err(),
            "room {room}, a second datagram"
        );
    }
}

/// A pipe without `RWF_NOWAIT` still takes no more than fits without blocking.
#[test]
fn a_long_pipe_write_is_cut_to_what_fits() {
    let (rx, tx) = crate::queue::fds::pipe(false).expect("pipe");
    let mut ring = queue(Want::Epoll);
    NOWAIT_ROOM.set(0);
    let mut bytes = vec![7u8; 6000];
    let write = Op::Write {
        fd: Fd::Raw(tx.as_raw_fd()),
        mem: mem(&mut bytes),
        at: POSITION,
    };
    assert_eq!(one(&mut ring, write, 1).result(), Ok(libc::PIPE_BUF as u32));
    drop(rx);
}

/// A file only partly in the page cache is read and written whole, as on the ring.
#[test]
fn a_partly_cached_file_is_moved_whole() {
    let path = tmp("partly-cached", Want::Epoll);
    let mut bytes: Vec<u8> = (0..20_000u32).map(|at| at as u8).collect();
    let file = std::fs::File::options()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)
        .expect("open");
    let fd = Fd::Raw(file.as_raw_fd());
    let mut ring = queue(Want::Epoll);
    NOWAIT_ROOM.set(4096);
    let write = Op::Write {
        fd,
        mem: mem(&mut bytes),
        at: POSITION,
    };
    let wrote = one(&mut ring, write, 1).result();
    rustix::fs::seek(&file, rustix::fs::SeekFrom::Start(0)).expect("seek");
    // Room to spare, so the end of the file cuts the read.
    let mut got = vec![0u8; 24_000];
    let read = Op::Read {
        fd,
        mem: mem(&mut got),
        at: POSITION,
    };
    let count = one(&mut ring, read, 2).result();
    let _ = std::fs::remove_file(&path);
    assert_eq!((wrote, count), (Ok(20_000), Ok(20_000)));
    assert_eq!(got[..20_000], bytes);
}

/// A write linked to the next holds the stream until all of it went, also where only
/// `PIPE_BUF` bytes go at a time.
#[test]
fn linked_writes_do_not_mix_on_a_full_pipe() {
    const LEN: usize = 100_000;
    for room in [usize::MAX, 0] {
        NOWAIT_ROOM.set(room);
        let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
        let mut ring = queue(Want::Epoll);
        let mut blocks = [vec![0u8; LEN], vec![1u8; LEN], vec![2u8; LEN]];
        for (user, block) in blocks.iter_mut().enumerate() {
            if user < 2 {
                ring.link();
            }
            let write = Op::Write {
                fd: Fd::Raw(tx.as_raw_fd()),
                mem: mem(block),
                at: POSITION,
            };
            ring.push(write, user as u64).expect("write");
        }
        let (mut got, mut part) = (Vec::new(), vec![0u8; 5000]);
        let mut counts = Vec::new();
        let start = Instant::now();
        while counts.len() < 3 {
            assert!(start.elapsed() < LIMIT, "room {room}, {counts:?}");
            ring.tick(Some(Duration::ZERO)).expect("tick");
            counts.extend(std::iter::from_fn(|| ring.pop()).map(|cqe| (cqe.user, cqe.result())));
            while let Ok(count @ 1..) = rustix::io::read(&rx, &mut part) {
                got.extend_from_slice(&part[..count]);
            }
        }
        assert_eq!(counts[..2], [(0, Ok(LEN as u32)), (1, Ok(LEN as u32))]);
        let last = counts[2].1.expect("last") as usize;
        while let Ok(count @ 1..) = rustix::io::read(&rx, &mut part) {
            got.extend_from_slice(&part[..count]);
        }
        assert_eq!(got.len(), 2 * LEN + last, "room {room}");
        assert!(got.is_sorted(), "room {room}, the writes mixed");
    }
}
