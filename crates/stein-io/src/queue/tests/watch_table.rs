//! The readiness watch table is indexed by descriptor number. A number past it grows it to
//! the next power of two above that number, and growth that cannot get its memory fails the
//! op instead of aborting the process.

use rustix::event::{PollFd, PollFlags, poll};

use super::*;

fn small_table() -> Queue {
    Queue::new(Owned::new(8, 64), Setup::new(Want::READINESS)).expect("a queue")
}

#[test]
fn a_descriptor_past_the_watch_table_grows_it_to_its_number() {
    let mut q = small_table();
    let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
    let high = rustix::io::fcntl_dupfd_cloexec(&rx, 100).expect("dup");
    drop(rx);
    rustix::io::write(&tx, b"x").expect("write");
    let mut got = [0u8; 4];
    let read = Op::Read {
        fd: Fd::Raw(high.as_raw_fd()),
        mem: mem(&mut got),
        at: POSITION,
    };
    assert_eq!(one(&mut q, read, 1).result(), Ok(1));
    let number = high.as_raw_fd() as usize;
    assert_eq!(q.watches.len(), (number + 1).next_power_of_two());
}

#[test]
fn a_watch_table_that_cannot_grow_stays_as_it_was() {
    let mut q = small_table();
    assert!(
        !q.cover(usize::MAX / 2),
        "a table past the address space grew"
    );
    assert_eq!(q.watches.len(), 64);
    assert!(q.cover(200));
    assert_eq!(q.watches.len(), 256);
}

/// A dup keeps the file open, so the poller would go on telling of a number forgotten here.
#[test]
fn a_forgotten_descriptor_no_longer_wakes_the_poller() {
    let mut q = small_table();
    let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
    let _dup = rx.try_clone().expect("dup");
    let mut got = [0u8; 4];
    let read = Op::Read {
        fd: Fd::Raw(rx.as_raw_fd()),
        mem: mem(&mut got),
        at: POSITION,
    };
    q.push(read, 1).expect("push");
    assert!(q.watches[rx.as_raw_fd() as usize].added);
    q.forget(rx.as_raw_fd());
    let ended = wait(&mut q, 1, &mut Vec::new());
    assert_eq!(ended.result(), Err(Errno::CANCELED));
    q.tick(Some(Duration::ZERO)).expect("tick");
    rustix::io::write(&tx, b"x").expect("write");
    let fd = q.as_fd();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    let woken = poll(&mut fds, Some(&rustix::time::Timespec::default()));
    assert_eq!(woken, Ok(0), "still watched");
}

/// A wait on a high number takes the page of its entry and no more.
#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn a_new_watch_table_takes_no_memory() {
    use crate::fd_table::page_resident;
    let q = Queue::new(Owned::new(8, 8192), Setup::new(Want::READINESS)).expect("a queue");
    for number in [0, 4096, 8191] {
        let at = (&raw const q.watches[number]).cast();
        assert_eq!(page_resident(at), Some(false), "number {number}");
    }
}
