//! Queue storage. One [`Slot`] and one [`Side`] per operation in flight.
//!
//! Slots are the queue's own bookkeeping. Sides hold what the kernel reads or writes by
//! address, so they live apart, behind a raw pointer, and must not move while the queue lives.

use std::time::Instant;

#[cfg(uring)]
use io_uring::types::{OpenHow, Timespec};
use rustix::net::addr::SocketAddrStorage;

use super::{NONE, Op};
use crate::pinned::PinnedPages;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Free,
    /// With the kernel, or waiting on a descriptor or deadline on a readiness backend.
    Flying,
    /// Readiness multishot with a completion on the done list, still armed.
    Queued,
    /// Readiness op finished, last completion on the done list.
    Done,
}

/// Submission mode for a ring entry, kept while waiting behind a link chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PushMode {
    Normal,
    Punted,
    Nowait,
}

/// A ring entry waiting for a [`super::Queue::link`] chain to close, see
/// [`super::Queue::push_apart`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Behind {
    None,
    /// The op itself has not gone out.
    Op,
    /// The op went out, its cancel has not, or has to again, see [`Member`].
    #[cfg(uring)]
    Cancel,
}

/// Where a member of a ring chain stands. The kernel finds a member to cancel only once it
/// started, so a cancel that missed one still held goes out again when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(uring), allow(dead_code))]
pub(super) enum Member {
    /// In no chain, or the first of one.
    Free,
    /// Waits for the member before it to end.
    Held,
    /// As `Held`, and a cancel has missed it.
    HeldMissed,
    /// The member before it ended. Counts the cancels that missed it since.
    Started { misses: u8 },
}

/// Structures the kernel reads by address.
#[repr(C)]
pub(super) struct Side {
    #[cfg(uring)]
    pub(super) ts: Timespec,
    #[cfg(uring)]
    pub(super) how: OpenHow,
    pub(super) hdr: libc::msghdr,
    pub(super) iov: libc::iovec,
    pub(super) name: SocketAddrStorage,
    pub(super) namelen: libc::socklen_t,
    pub(super) control: ControlRoom,
}

impl Side {
    fn new() -> Side {
        Side {
            #[cfg(uring)]
            ts: Timespec::new(),
            #[cfg(uring)]
            how: OpenHow::new(),
            // SAFETY: integers and pointers, all zeros is valid.
            hdr: unsafe { core::mem::zeroed() },
            iov: libc::iovec {
                iov_base: core::ptr::null_mut(),
                iov_len: 0,
            },
            name: SocketAddrStorage::zeroed(),
            namelen: 0,
            control: ControlRoom([0; super::CONTROL_ROOM]),
        }
    }
}

/// Control message room, aligned for `cmsghdr`.
#[repr(C, align(8))]
pub(super) struct ControlRoom(pub(super) [u8; super::CONTROL_ROOM]);

pub(super) struct Slot {
    pub(super) op: Op,
    pub(super) user: u64,
    pub(super) generation: u32,
    pub(super) state: State,
    /// Cancel requested, op not yet ended.
    pub(super) cancel: bool,
    /// On the retry list, readiness only.
    pub(super) on_retry: bool,
    /// Free list, or done list on readiness.
    pub(super) next: u32,
    /// Retry list, readiness only. Apart from `next` since a slot may be on both.
    pub(super) retry_next: u32,
    /// Per-descriptor wait list on readiness, the next member of its chain on the ring.
    pub(super) wait_next: u32,
    /// Readiness completion result and flags.
    pub(super) res: i32,
    pub(super) flags: u32,
    /// Position in the readiness timer heap, or `NONE`.
    pub(super) heap_pos: u32,
    /// Bytes a readiness [`Op::RecvAll`] or whole [`Op::Send`] has moved so far.
    pub(super) progress: u32,
    /// A send linked to the next, which readiness sends whole.
    pub(super) whole: bool,
    /// A close behind a ring chain, pushed as a nop. Its fd closes when the nop lands.
    pub(super) after_chain: bool,
    /// Waits for an open chain to close, or a cancel to ask again, ring only.
    pub(super) behind: Behind,
    /// Ring only.
    pub(super) member: Member,
    /// Cancelled before it went out, so a nop goes in its place and it ends with `ECANCELED`.
    pub(super) void: bool,
    /// Submission mode requested by the caller.
    pub(super) mode: PushMode,
}

impl Slot {
    pub(super) fn new() -> Slot {
        Slot {
            op: Op::Nop,
            user: 0,
            generation: 0,
            state: State::Free,
            cancel: false,
            on_retry: false,
            next: NONE,
            retry_next: NONE,
            wait_next: NONE,
            res: 0,
            flags: 0,
            heap_pos: NONE,
            progress: 0,
            whole: false,
            after_chain: false,
            behind: Behind::None,
            member: Member::Free,
            void: false,
            mode: PushMode::Normal,
        }
    }
}

/// Datagram source or accepted peer, from the side of a final completion.
pub(super) fn peer(op: &Op, side: &Side, res: i32) -> Option<std::net::SocketAddr> {
    let len = match op {
        Op::RecvFrom { .. } if res >= 0 => side.hdr.msg_namelen,
        Op::Accept { multi: false, .. } if res >= 0 => side.namelen,
        _ => return None,
    };
    if len < 2 || len as usize > size_of::<SocketAddrStorage>() {
        return None;
    }
    // SAFETY: the storage is plain bytes and at least `len` long.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&side.name as *const SocketAddrStorage).cast::<u8>(),
            len as usize,
        )
    };
    super::addr_of(bytes)
}

/// Intrusive FIFO of slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct List {
    pub(super) head: u32,
    pub(super) tail: u32,
}

impl List {
    pub(super) const EMPTY: List = List {
        head: NONE,
        tail: NONE,
    };

    pub(super) fn is_empty(&self) -> bool {
        self.head == NONE
    }
}

/// Whether a descriptor's file description blocks, asked once per watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Blocks {
    Unknown,
    Yes,
    No,
}

/// Readiness state for one descriptor, indexed by fd number. Unused on the ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Watch {
    /// Registered with epoll or kqueue, edge triggered, both directions.
    pub(super) added: bool,
    /// Lacks `O_NONBLOCK`, so an accept on it waits for readable first.
    pub(super) blocks: Blocks,
    pub(super) read: List,
    pub(super) write: List,
    /// Polls, each tried on any edge.
    pub(super) poll: List,
}

/// `Owned::new` promises under 32 bytes a number.
const _: () = assert!(size_of::<Watch>() < 32);

impl Watch {
    pub(super) const EMPTY: Watch = Watch {
        added: false,
        blocks: Blocks::Unknown,
        read: List::EMPTY,
        write: List::EMPTY,
        poll: List::EMPTY,
    };
}

/// A pending readiness timeout, ordered by deadline and then slot. The deadline is here and
/// not in the slot, so a sift compares without loading any.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Timer {
    pub(super) at: Instant,
    pub(super) slot: u32,
}

/// Storage a queue owns, made once here. Returned by [`super::Queue::into_store`].
pub struct Owned {
    pub(super) slots: Box<[Slot]>,
    pub(super) sides: Box<[Side]>,
    pub(super) watches: Box<[Watch]>,
    pub(super) rings: PinnedPages,
    pub(super) timer_heap: Vec<Timer>,
}

impl Owned {
    /// `ops` operations in flight. The readiness backends watch descriptors below `fds` without
    /// growing its table, higher ones grow it. Zero `fds` waits on no descriptor, socket
    /// and pipe ops on them end with `EMFILE`.
    ///
    /// The table is indexed by descriptor number, under 32 bytes a number. One open
    /// descriptor waited on grows it to the next power of two above its number, so it is
    /// bounded by the highest number the process may hold, its `RLIMIT_NOFILE`. The
    /// kernel's own table already costs 8 bytes a number up to there. A growth whose
    /// memory cannot be had ends the op with `ENOMEM`.
    pub fn new(ops: usize, fds: usize) -> Owned {
        Owned::with_rings(ops, fds, 0)
    }

    /// With `pages` runtime OS pages of ring memory aligned to the OS page size,
    /// see [`super::ring_pages`].
    ///
    /// # Panics
    ///
    /// When `pages` take more than `isize::MAX` bytes.
    pub fn with_rings(ops: usize, fds: usize, pages: usize) -> Owned {
        Owned {
            slots: (0..ops).map(|_| Slot::new()).collect(),
            sides: (0..ops).map(|_| Side::new()).collect(),
            watches: vec![Watch::EMPTY; fds].into_boxed_slice(),
            rings: PinnedPages::new(pages, super::page_size()),
            timer_heap: Vec::with_capacity(ops),
        }
    }

    /// Operations it holds.
    pub fn ops(&self) -> usize {
        self.slots.len()
    }

    /// Runtime OS ring pages it holds.
    pub fn ring_pages(&self) -> usize {
        self.rings.pages()
    }
}
