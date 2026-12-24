//! A thread plays the kernel on the memory the queue shares with it, for Miri. It gets to
//! that memory only as the kernel does, by the addresses in an entry or a header.
//!
//! `cargo miri test -p stein-io --all-features --lib kernel_reach`, with and without
//! `MIRIFLAGS=-Zmiri-tree-borrows`. Not under strict provenance, the kernel's structures
//! hold addresses as integers.

use std::sync::atomic::AtomicU16;
use std::sync::mpsc;

use super::*;
#[cfg(uring)]
use crate::queue::uring as ring;

/// A pointer the kernel got.
struct Lent<T>(*mut T);

// SAFETY: what each test shares is ordered as with the kernel, which is what it checks.
unsafe impl<T> Send for Lent<T> {}

impl<T> Lent<T> {
    /// By method, so a closure takes the wrapper and not the pointer in it.
    fn get(&self) -> *mut T {
        self.0
    }
}

const RING: u16 = 4;
const ROOM: usize = 8;
const PROVIDED: u32 = 24;

/// Takes `PROVIDED` buffers from the ring at `head` on and writes each. Only the ring's
/// tail tells it of the entries and of the buffers behind them.
fn take_buffers(ring: &Lent<BufRingEntry>, mut head: u16, landed: &mpsc::Sender<(u16, u32)>) {
    let ring = ring.get();
    for turn in 0..PROVIDED {
        // SAFETY: the tail lies in the first entry of a ring the test keeps.
        let tail = unsafe { AtomicU16::from_ptr(&raw mut (*ring).resv) };
        while tail.load(Ordering::Acquire) == head {
            std::thread::yield_now();
        }
        let (into, bid) = ring_entry(ring, head & (RING - 1));
        head = head.wrapping_add(1);
        for at in 0..into.len() {
            // SAFETY: the entry lends `len` bytes until its buffer is handed back.
            unsafe { into.ptr().add(at).write(turn as u8) };
        }
        landed.send((bid, turn)).expect("a queue that listens");
    }
}

/// Entries reach the kernel whole and buffers change hands both ways without a race. The
/// tail starts just below the wrap of its `u16`.
#[test]
fn a_provided_ring_hands_buffers_over_in_both_directions() {
    let mut bufs = [[0xffu8; ROOM]; RING as usize];
    let lent: Vec<Mem> = bufs.iter_mut().map(|buf| mem(buf)).collect();
    let setup = Setup {
        want: Want::READINESS,
        ..Setup::default()
    };
    let store = Owned::with_rings(4, 0, ring_pages(RING as usize));
    let mut q = Queue::new(store, setup).expect("queue");
    let group = q.add_ring(RING).expect("ring");
    let ring = Lent(q.rings.at(0).cast::<BufRingEntry>());

    let start = u16::MAX - 5;
    q.groups.entry[0].as_mut().expect("the group").tail = start;
    // SAFETY: nothing else reaches the ring yet.
    unsafe { (&raw mut (*ring.get()).resv).write(start) };

    let (landed, takes) = mpsc::channel();
    let kernel = std::thread::spawn(move || take_buffers(&ring, start, &landed));
    let op = Op::RecvMulti {
        fd: Fd::Raw(-1),
        group,
    };
    for (bid, buf) in lent.iter().enumerate() {
        q.provide(group, bid as u16, *buf).expect("room");
    }
    for (turn, (bid, wrote)) in takes.iter().enumerate() {
        assert_eq!(wrote, turn as u32);
        q.groups.handed_back(&op, bid);
        let buf = lent[bid as usize];
        // SAFETY: handed back, so the test holds it until it provides it again.
        let bytes = unsafe { core::slice::from_raw_parts_mut(buf.ptr(), buf.len()) };
        assert!(bytes.iter().all(|byte| *byte == wrote as u8), "{bytes:?}");
        bytes.fill(0xff);
        // The last ones stay out, the kernel takes no more.
        if (turn as u32) < PROVIDED - u32::from(RING) {
            q.provide(group, bid, buf).expect("room");
        }
    }
    kernel.join().expect("kernel");
}

/// A free slot of its own for `op`, taken and encoded as [`Queue::push_with`] does.
#[cfg(uring)]
fn encoded(q: &mut Queue, mut op: Op, control: &[u8]) -> (u32, io_uring::squeue::Entry) {
    let slot = q.take_slot(&op).expect("slot");
    if !control.is_empty() {
        q.copy_control(slot, &mut op, control);
    }
    let key = q.arm(slot, op, 0, PushMode::Normal);
    // SAFETY: slot `slot` was free.
    let side = unsafe { &mut *q.sides.at(slot as usize) };
    let entry = ring::encode(&op, side, key, ring::NO_FLAGS, 0).expect("encode");
    (slot, entry)
}

/// The two addresses of an entry, `addr2` or the offset first.
#[cfg(uring)]
fn addresses(entry: &io_uring::squeue::Entry) -> (usize, usize) {
    const _: () = assert!(size_of::<io_uring::squeue::Entry>() == 64);
    // SAFETY: `struct io_uring_sqe`, 64 bytes of integers.
    let words = unsafe { (&raw const *entry).cast::<[u64; 8]>().read_unaligned() };
    (words[1] as usize, words[2] as usize)
}

/// The bytes a `msghdr` part names, copied out.
///
/// # Safety
///
/// `len` readable bytes at `from`.
#[cfg(uring)]
unsafe fn copied(from: *const libc::c_void, len: usize) -> Vec<u8> {
    // SAFETY: by the contract.
    (0..len)
        .map(|at| unsafe { from.cast::<u8>().add(at).read() })
        .collect()
}

/// What the kernel reads for a `sendmsg`. Its destination, bytes and control.
#[cfg(uring)]
fn read_message(header: usize) -> (Option<SocketAddr>, Vec<u8>, Vec<u8>) {
    let header = core::ptr::with_exposed_provenance::<libc::msghdr>(header);
    // SAFETY: as the kernel, on an entry in flight.
    unsafe {
        let header = header.read();
        assert_eq!(header.msg_iovlen, 1);
        let iov = header.msg_iov.read();
        (
            addr_of(&copied(header.msg_name, header.msg_namelen as usize)),
            copied(iov.iov_base, iov.iov_len),
            copied(header.msg_control, header.msg_controllen as _),
        )
    }
}

/// The message of a send says what the op said, after later pushes. Fails under Stacked
/// Borrows and passes under Tree Borrows as of now. `uring::encode` borrows the whole side
/// again for the name after the header took its pointer to the iovec, and
/// [`Queue::push_with`] does after `copy_control` took the one to the control room.
#[cfg(uring)]
#[test]
fn the_kernel_reads_a_message_from_its_side() {
    let to = SocketAddr::from(([192, 0, 2, 7], 9000));
    let mut bytes = *b"bytes";
    let mut q = queue(Want::READINESS);
    let fd = Fd::Raw(-1);
    let send = Op::SendTo {
        fd,
        mem: mem(&mut bytes),
        to,
    };
    let (_, plain) = encoded(&mut q, send, &[]);
    let send = Op::SendMsg {
        fd,
        mem: Mem::EMPTY,
        control: Mem::EMPTY,
        to: Some(to),
    };
    let (_, controlled) = encoded(&mut q, send, b"control room");
    let (_, _) = encoded(&mut q, Op::Connect { fd, to }, &[]);
    let headers = [&plain, &controlled].map(|entry| addresses(entry).1);

    std::thread::spawn(move || {
        let read = read_message(headers[0]);
        assert_eq!(read, (Some(to), b"bytes".to_vec(), Vec::new()));
        let read = read_message(headers[1]);
        assert_eq!(read, (Some(to), Vec::new(), b"control room".to_vec()));
    })
    .join()
    .expect("kernel");
    for slot in 0..3 {
        q.release(slot);
    }
}

/// So do the address of a connect, the time of a timeout and the rules of an open.
#[cfg(uring)]
#[test]
fn the_kernel_reads_what_each_side_holds() {
    let to = SocketAddr::from(([192, 0, 2, 7], 9000));
    let mut q = queue(Want::READINESS);
    let (_, connect) = encoded(
        &mut q,
        Op::Connect {
            fd: Fd::Raw(-1),
            to,
        },
        &[],
    );
    let after = Duration::new(3, 4);
    let (_, timeout) = encoded(&mut q, Op::Timeout { after }, &[]);
    let open = Op::Open2 {
        dir: CWD,
        path: Mem::EMPTY,
        flags: OFlags::RDONLY,
        mode: Mode::empty(),
        resolve: ResolveFlags::BENEATH,
    };
    let (_, open) = encoded(&mut q, open, &[]);
    let entries = [&connect, &timeout, &open].map(addresses);

    std::thread::spawn(move || {
        let [connect, timeout, open] = entries;
        // SAFETY: as the kernel, on entries in flight.
        unsafe {
            let name = core::ptr::with_exposed_provenance(connect.1);
            assert_eq!(addr_of(&copied(name, connect.0)), Some(to));
            let time = core::ptr::with_exposed_provenance::<[i64; 2]>(timeout.1);
            assert_eq!(time.read(), [3, 4]);
            let how = core::ptr::with_exposed_provenance::<[u64; 3]>(open.0);
            assert_eq!(how.read()[2], ResolveFlags::BENEATH.bits());
        }
    })
    .join()
    .expect("kernel");
    for slot in 0..entries.len() as u32 {
        q.release(slot);
    }
}

/// `sockaddr_in` or `sockaddr_in6` of `from` at `name`, as the kernel writes it. Its length.
///
/// # Safety
///
/// Room for a `sockaddr_storage` at `name`.
#[cfg(uring)]
unsafe fn write_name(name: *mut u8, from: SocketAddr) -> libc::socklen_t {
    let any = rustix::net::SocketAddrAny::from(from);
    let len = any.addr_len();
    // SAFETY: by the contract.
    unsafe { core::ptr::copy_nonoverlapping(any.as_ptr().cast::<u8>(), name, len as usize) };
    len
}

/// The kernel fills the peers of a receive and an accept while the queue makes another
/// slot, and [`slot::peer`] reads them once the kernel is done.
#[cfg(uring)]
#[test]
fn peers_the_kernel_wrote_are_read_back_beside_a_live_neighbour() {
    let sender = SocketAddr::from(([192, 0, 2, 1], 53));
    let guest = SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 443));
    let mut room = [0u8; 4];
    let mut q = queue(Want::READINESS);
    let fd = Fd::Raw(-1);
    let receive = Op::RecvFrom {
        fd,
        mem: mem(&mut room),
    };
    let (received, receive) = encoded(&mut q, receive, &[]);
    let accept = Op::Accept { fd, multi: false };
    let (accepted, accept) = encoded(&mut q, accept, &[]);
    let (header, accept) = (addresses(&receive).1, addresses(&accept));

    let kernel = std::thread::spawn(move || {
        let header = core::ptr::with_exposed_provenance_mut::<libc::msghdr>(header);
        let (len, name) = accept;
        // SAFETY: as the kernel, on entries in flight.
        unsafe {
            let named = write_name((*header).msg_name.cast(), sender);
            (&raw mut (*header).msg_namelen).write(named);
            let iov = (*header).msg_iov.read();
            iov.iov_base.cast::<[u8; 4]>().write(*b"data");
            let named = write_name(core::ptr::with_exposed_provenance_mut(name), guest);
            core::ptr::with_exposed_provenance_mut::<libc::socklen_t>(len).write(named);
        }
    });
    let (neighbour, _) = encoded(&mut q, Op::Connect { fd, to: guest }, &[]);
    kernel.join().expect("kernel");

    for (slot, res, from) in [(received, 4, sender), (accepted, 9, guest)] {
        // SAFETY: the kernel is done with both.
        let side = unsafe { &*q.sides.at(slot as usize) };
        let op = q.slots[slot as usize].op;
        assert_eq!(slot::peer(&op, side, res), Some(from));
        assert_eq!(slot::peer(&op, side, -libc::EIO), None);
    }
    assert_eq!(&room, b"data");
    for slot in [received, accepted, neighbour] {
        q.release(slot);
    }
}
