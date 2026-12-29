//! Queue storage. One [`Slot`] and one [`Side`] per operation in flight.
//!
//! Slots are the queue's own bookkeeping. Sides hold what the kernel reads or writes by
//! address, so they live apart, behind a raw pointer, and must not move while the queue lives.
//! Both are made on first use, so the memory a queue commits follows its peak use.

use std::time::Instant;

#[cfg(uring)]
use io_uring::types::{OpenHow, Timespec};
use rustix::io::Errno;
use rustix::net::addr::SocketAddrStorage;
use stein_arena::{ArenaError, Bump, Grow};

use super::{NONE, Op};
use crate::error::IoError;
use crate::fd_table::{Entry, FdTable};
use crate::pinned::Pinned;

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
    /// Waits for the member before it to end.
    Held,
    /// As `Held`, and a cancel has missed it.
    HeldMissed,
    /// Waits for no member, the first of a chain and an op in none too. Counts the cancels
    /// that missed it.
    Started { misses: u8 },
}

/// Whether earlier members of a ring chain still run beside this one, which only a cut
/// lets happen. A close waits for them, as one may have yet to look its number up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(uring), allow(dead_code))]
pub(super) enum Ahead {
    /// None that the kernel does not wait for itself.
    Clear,
    /// The slot whose `wait_next` names this one, and maybe more before it.
    Runs,
    /// As `Runs`, and the nop of this close landed.
    Landed,
}

impl Member {
    pub(super) const FIRST: Member = Member::Started { misses: 0 };
}

/// Structures the kernel reads by address. Integers and pointers, so all zeros is a value,
/// which is how one starts. An op writes what it uses, as a reused slot has old contents.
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

#[cfg(any(test, kani))]
impl Side {
    pub(super) fn new() -> Side {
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

#[derive(Clone, Copy)]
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
    /// Retry list on readiness. Apart from `next` since a slot may be on both. On the ring
    /// the place of a linked member among all entries queued so far, see `Ring::cuts`.
    pub(super) retry_next: u32,
    /// Per-descriptor wait list on readiness, the next member of its chain on the ring.
    pub(super) wait_next: u32,
    /// Generation of `wait_next` on the ring, so a stale link never touches a reused slot.
    pub(super) wait_next_gen: u32,
    /// Readiness completion result and flags.
    pub(super) res: i32,
    pub(super) flags: u32,
    /// Position in the readiness timer heap, or `NONE`.
    pub(super) heap_pos: u32,
    /// Bytes a readiness [`Op::RecvAll`], or a whole [`Op::Send`] or [`Op::Write`], has moved.
    pub(super) progress: u32,
    /// Linked to the next, so on readiness it keeps the stream until it ends.
    pub(super) whole: bool,
    /// A close behind a ring chain, pushed as a nop. Its fd closes when the nop lands.
    pub(super) after_chain: bool,
    /// Waits for an open chain to close, or a cancel to ask again, ring only.
    pub(super) behind: Behind,
    /// Ring only.
    pub(super) member: Member,
    /// Ring only.
    pub(super) ahead: Ahead,
    /// Told when cancelled, ring only. A worker may leave the op to a poll, see
    /// `Reap::cancel_met_worker`.
    pub(super) polls: bool,
    /// Cancelled before it went out, so a nop goes in its place and it ends with `ECANCELED`.
    pub(super) void: bool,
    /// Submission mode requested by the caller.
    pub(super) mode: PushMode,
}

/// A slot's first generation. Zero, but for a simulation of the last ones.
#[cfg(not(all(test, sim)))]
const fn first_generation() -> u32 {
    0
}
#[cfg(all(test, sim))]
use crate::sim::first_generation;

impl Slot {
    pub(super) fn new() -> Slot {
        Slot {
            op: Op::Nop,
            user: 0,
            generation: first_generation(),
            state: State::Free,
            cancel: false,
            on_retry: false,
            next: NONE,
            retry_next: NONE,
            wait_next: NONE,
            wait_next_gen: 0,
            res: 0,
            flags: 0,
            heap_pos: NONE,
            progress: 0,
            whole: false,
            after_chain: false,
            behind: Behind::None,
            member: Member::FIRST,
            ahead: Ahead::Clear,
            polls: false,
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

/// A [`List`] as a watch keeps it, one past each slot, so all zeros is the empty one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Kept {
    head: u32,
    tail: u32,
}

impl Kept {
    const EMPTY: Kept = Kept { head: 0, tail: 0 };

    /// [`NONE`] wraps to zero.
    pub(super) fn of(list: List) -> Kept {
        Kept {
            head: list.head.wrapping_add(1),
            tail: list.tail.wrapping_add(1),
        }
    }

    pub(super) fn list(self) -> List {
        List {
            head: self.head.wrapping_sub(1),
            tail: self.tail.wrapping_sub(1),
        }
    }
}

/// Whether a descriptor's file description blocks, asked once per watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Blocks {
    Unknown = 0,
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
    pub(super) read: Kept,
    pub(super) write: Kept,
    /// Polls, each tried on any edge.
    pub(super) poll: Kept,
}

/// `Owned::new` promises under 32 bytes a number.
const _: () = assert!(size_of::<Watch>() < 32);

// SAFETY: false, `Blocks::Unknown` and empty lists are all zeros.
unsafe impl Entry for Watch {
    const EMPTY: Watch = Watch {
        added: false,
        blocks: Blocks::Unknown,
        read: Kept::EMPTY,
        write: Kept::EMPTY,
        poll: Kept::EMPTY,
    };
}

/// A pending readiness timeout, ordered by deadline and then slot. The deadline is here and
/// not in the slot, so a sift compares without loading any.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TimerEntry<K> {
    pub(super) at: K,
    pub(super) slot: u32,
}

pub(super) type Timer = TimerEntry<Instant>;

/// Sizes of a queue's tables. [`super::Queue::new`] reserves the memory and the queue owns
/// it, [`super::Queue::into_store`] gives the sizes back.
pub struct Owned {
    pub(super) ops: usize,
    pub(super) fds: usize,
    pub(super) pages: usize,
}

impl Owned {
    /// `ops` operations in flight. The readiness backends watch descriptors below `fds` without
    /// growing their table, higher ones grow it, and the ring has none. Zero `fds` waits on
    /// no descriptor, socket and pipe ops on them end with `EMFILE`.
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
    pub fn with_rings(ops: usize, fds: usize, pages: usize) -> Owned {
        Owned { ops, fds, pages }
    }

    /// Operations it asks room for.
    pub fn ops(&self) -> usize {
        self.ops
    }

    /// Runtime OS ring pages it asks for.
    pub fn ring_pages(&self) -> usize {
        self.pages
    }
}

/// What a queue reserves for its store.
pub(super) struct Tables {
    pub(super) kernel: KernelTables,
    pub(super) slots: Grow<Slot>,
    pub(super) watches: FdTable<Watch>,
    pub(super) timer_heap: Vec<Timer>,
}

/// One mapping for all the kernel reads or writes by address, and the views into it.
pub(super) struct KernelTables {
    pub(super) map: Bump,
    pub(super) rings: Pinned<u8>,
    pub(super) sides: Pinned<Side>,
}

/// Reserve the tables of `store`, the watches and timers for a readiness backend only.
/// A size past the address space is `ENOMEM`, a mapping the kernel refuses its own error.
pub(super) fn reserve(store: &Owned, ready: bool) -> Result<Tables, IoError> {
    let kernel = reserve_kernel(store.ops, store.pages, super::page_size())?;
    let slots = Grow::reserve(store.ops).map_err(refused)?;
    let (mut watches, mut timer_heap) = (FdTable::new(), Vec::new());
    if ready {
        watches = FdTable::with_len(store.fds).map_err(refused)?;
        timer_heap
            .try_reserve_exact(store.ops)
            .map_err(|_| NO_MEMORY)?;
    }
    Ok(Tables {
        kernel,
        slots,
        watches,
        timer_heap,
    })
}

/// `pages` ring pages of `page_bytes`, aligned to that, and then `ops` zero sides, not written.
pub(super) fn reserve_kernel(
    ops: usize,
    pages: usize,
    page_bytes: usize,
) -> Result<KernelTables, IoError> {
    let ring_bytes = pages.checked_mul(page_bytes).ok_or(NO_MEMORY)?;
    let side_bytes = ops.checked_mul(size_of::<Side>()).ok_or(NO_MEMORY)?;
    // A page of slack aligns the rings wherever the mapping starts.
    let bytes = ring_bytes
        .checked_add(side_bytes)
        .and_then(|sum| sum.checked_add(page_bytes))
        .ok_or(NO_MEMORY)?;
    let map = Bump::reserve(bytes).map_err(refused)?;
    let ring_base = map.alloc_raw(ring_bytes, page_bytes).map_err(refused)?;
    let side_base = map
        .alloc_raw_zeroed(side_bytes, align_of::<Side>())
        .map_err(refused)?;
    Ok(KernelTables {
        // SAFETY: `ring_bytes` bytes of `map`, which is held as long as the view.
        rings: unsafe { Pinned::view(ring_base, ring_bytes) },
        // SAFETY: as above, room for `ops` sides at their alignment, valid as they are zero.
        sides: unsafe { Pinned::view(side_base.cast(), ops) },
        map,
    })
}

const NO_MEMORY: IoError = IoError::Kernel(Errno::NOMEM);

#[cold]
pub(crate) fn refused(error: ArenaError) -> IoError {
    match error {
        ArenaError::Map(code) => {
            let errno = if (1..4096).contains(&code) {
                Errno::from_raw_os_error(code)
            } else {
                Errno::IO
            };
            IoError::Kernel(errno)
        }
        _ => NO_MEMORY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The watch table never writes an empty entry, so one must read as such from zeros.
    #[test]
    fn a_zero_watch_is_the_empty_one() {
        // SAFETY: what `Entry` promises, checked here.
        let zeros: Watch = unsafe { core::mem::zeroed() };
        assert_eq!(zeros, Watch::EMPTY);
        for list in [zeros.read, zeros.write, zeros.poll] {
            assert_eq!(list.list(), List::EMPTY);
        }
        assert_eq!(Kept::of(List::EMPTY), Kept::EMPTY);
    }

    #[test]
    fn a_kept_list_reads_back() {
        for (head, tail) in [(0, 0), (3, 1), (super::super::MAX_SLOTS - 1, 0)] {
            let list = List { head, tail };
            assert_eq!(Kept::of(list).list(), list);
            assert_ne!(Kept::of(list), Kept::EMPTY);
        }
    }

    #[test]
    fn a_mapping_the_kernel_refuses_keeps_its_errno() {
        let error = refused(ArenaError::Map(Errno::AGAIN.raw_os_error()));
        assert!(matches!(error, IoError::Kernel(Errno::AGAIN)));
    }
}

#[cfg(kani)]
mod kani_proofs;
