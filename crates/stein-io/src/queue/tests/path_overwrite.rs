//! A region path waits with its op, and the kernel reads it only once that goes out. No later
//! op may write it before, or the path loses its end.

use super::*;

#[test]
fn a_waiting_path_is_not_written() {
    let target = tmp("waiting-path", Want::Uring);
    let mut memory = path(&target);
    let len = memory.len();
    let mut ring = queue(Want::Uring);
    let page = ring_mem(1);
    // SAFETY: the page and `memory` outlive the queue, dropped before both below.
    let (group, region) = unsafe {
        (
            ring.add_group(page.rings.at(0).cast(), 2).expect("group"),
            ring.register(memory.as_mut_ptr(), len, false)
                .expect("region"),
        )
    };
    let named = ring.mem(region, 0, len).expect("range");
    let source = std::fs::File::open("/dev/zero").expect("open");
    let read = Op::Read {
        fd: Fd::Raw(source.as_raw_fd()),
        mem: ring.mem(region, len - 1, 1).expect("range"),
        at: POSITION,
    };
    let refused = |result: Result<(), IoError>| matches!(result, Err(IoError::RegionBusy { at: 0, len: busy }) if busy == len);

    ring.link();
    ring.push(Op::Nop, 1).expect("chain");
    let open = Op::Open {
        dir: crate::queue::CWD,
        path: named,
        flags: OFlags::CREATE | OFlags::WRONLY,
        mode: Mode::from_raw_mode(0o600),
    };
    ring.push_apart(open, 2).expect("open");
    assert!(refused(ring.push(read, 3).map(drop)), "a read over a path");
    assert!(
        refused(ring.provide(group, 0, named)),
        "a buffer over a path"
    );

    let opened = wait(&mut ring, 2, &mut Vec::new()).result();
    let fd = opened.expect("opened") as RawFd;
    assert_eq!(close(&mut ring, fd, 4).result(), Ok(0));
    assert!(target.exists());
    std::fs::remove_file(&target).expect("remove");
    // Nothing waits any more, so the memory is free again.
    assert_eq!(one(&mut ring, read, 5).result(), Ok(1));
    ring.provide(group, 0, named).expect("provide");
    drop(ring);
}
