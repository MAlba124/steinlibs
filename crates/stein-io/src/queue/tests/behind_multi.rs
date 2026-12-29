//! A receive pushed behind a multishot one gets the bytes that are there once that ends. Its
//! edge is spent by then, so nothing else wakes it.

use super::*;
use std::os::unix::net::UnixStream;

/// How the multishot in front ends.
#[derive(Clone, Copy, Debug)]
enum End {
    /// Its group has no buffer left for the second eight bytes.
    NoBuffer,
    /// It is cancelled while its delivery waits to be taken.
    Cancelled,
}

fn check_a_receive_behind_an_ended_multishot(want: Want, end: End) {
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("nonblocking");
    let fd = Fd::Raw(near.as_raw_fd());
    let page = ring_mem(1);
    let (mut first, mut spare, mut rest) = ([0u8; 8], [0u8; 8], [0u8; 8]);
    let mut ring = queue(want);
    // SAFETY: the page outlives the queue, which is dropped first below.
    let group = unsafe { ring.add_group(page.rings.at(0).cast(), 4) }.expect("group");
    ring.provide(group, 0, mem(&mut first)).expect("provide");
    if matches!(end, End::Cancelled) {
        ring.provide(group, 1, mem(&mut spare)).expect("provide");
    }
    let multi = ring.push(Op::RecvMulti { fd, group }, 1).expect("multi");
    // Arms it, and on readiness takes the edge a fresh descriptor starts with.
    ring.tick(Some(Duration::from_millis(5))).expect("tick");

    far.write_all(b"firstone").expect("write");
    far.write_all(b"the rest").expect("write");
    far.write_all(b"and more").expect("write");
    ring.tick(Some(Duration::from_millis(50))).expect("tick");
    if matches!(end, End::Cancelled) {
        assert!(ring.cancel(multi));
    }
    let mem = mem(&mut rest);
    ring.push(Op::Recv { fd, mem }, 2).expect("recv");
    let mut seen = Vec::new();
    let done = wait(&mut ring, 2, &mut seen);
    assert_eq!(done.result(), Ok(8), "{want:?} {end:?}");
    drop(ring);
    drop(page);
}

fn out_of_buffers(want: Want) {
    check_a_receive_behind_an_ended_multishot(want, End::NoBuffer);
}

fn cancelled(want: Want) {
    check_a_receive_behind_an_ended_multishot(want, End::Cancelled);
}

both!(out_of_buffers, cancelled);

/// A repeating receive linked to the next keeps the stream until it ends, on readiness by
/// its place in line, on the ring as the next is not started.
#[test]
fn a_linked_multishot_is_not_cut_into() {
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("nonblocking");
    let fd = Fd::Raw(near.as_raw_fd());
    let mut ring = Queue::new(Owned::with_rings(8, 64, 1), Setup::new(Want::Epoll)).expect("queue");
    let group = ring.add_ring(4).expect("group");
    let mut room = [[0u8; 8]; 4];
    for (index, part) in room.iter_mut().enumerate() {
        ring.provide(group, index as u16, mem(part))
            .expect("provide");
    }
    ring.link();
    ring.push(Op::RecvMulti { fd, group }, 1).expect("multi");
    let mut last = [0u8; 8];
    let recv = Op::Recv {
        fd,
        mem: mem(&mut last),
    };
    ring.push(recv, 2).expect("recv");
    // The second comes while the first is not taken yet.
    for block in [b"aaaaaaaa", b"bbbbbbbb"] {
        far.write_all(block).expect("write");
        ring.tick(Some(Duration::from_millis(5))).expect("tick");
    }
    let mut order = Vec::new();
    let mut turns = |ring: &mut Queue| {
        for _ in 0..10 {
            ring.tick(Some(Duration::from_millis(1))).expect("tick");
            order.extend(std::iter::from_fn(|| ring.pop()).map(|cqe| (cqe.user, cqe.res)));
        }
        order.clone()
    };
    assert_eq!(turns(&mut ring), [(1, 8), (1, 8)]);
    far.write_all(b"ccccccccddddddddeeeeeeee").expect("write");
    let ended = (1, -libc::ENOBUFS);
    let all = [(1, 8), (1, 8), (1, 8), (1, 8), ended, (2, 8)];
    assert_eq!(turns(&mut ring), all);
    assert_eq!(&last, b"eeeeeeee");
}
