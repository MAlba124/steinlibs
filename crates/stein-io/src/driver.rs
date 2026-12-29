//! The driver. Buffers, operation table and owned descriptors over [`crate::queue`].

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::Duration;

use rustix::io::Errno;

use crate::buf::{Buf, BufId, Bufs, Own};
use crate::error::IoError;
use crate::fd_table::{Entry, FdTable};
use crate::net;
use crate::op::{Completion, Kind, Op, OpId};
use crate::pinned::Pinned;
use crate::queue::{self, Cqe, Fd, Mem, Queue, Setup, Want};
pub use crate::queue::{Backend, CWD, RingFlags};
pub use mail::Waker;
use table::{Ended, Held, OpenForStat, Payload, SlotState, Span, Table};

/// Memory a [`Io::send_shared`] reads from. The driver holds a reference until the send's
/// last completion, so the caller may drop its own at once.
pub type Shared = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// Sizes of what the driver reserves once at start. It owns all of that memory, the arena
/// included, so leaking a driver leaks memory the kernel may still use rather than freeing
/// it. Made by [`Storage::new`], its fields public to adjust after.
#[non_exhaustive]
pub struct Storage {
    /// Operations in flight at once.
    pub ops: usize,
    /// Buffers in the arena, each of the size [`Io::new`] takes.
    pub bufs: usize,
    /// See [`Storage::queue_for`].
    pub queue: queue::Owned,
}

impl Storage {
    /// `ops` operations over `bufs` buffers, with [`Storage::queue_for`].
    pub fn new(ops: usize, bufs: usize) -> Storage {
        Storage {
            ops,
            bufs,
            queue: Storage::queue_for(ops, bufs),
        }
    }

    /// Queue sizes for `ops` operations over `bufs` buffers.
    /// Two slots per op since a cancelled one keeps its entry until the kernel lets go.
    pub fn queue_for(ops: usize, bufs: usize) -> queue::Owned {
        let pages = queue::ring_pages(ring_size(bufs) as usize);
        queue::Owned::with_rings(2 * ops + SPARE_SLOTS, FD_ROOM, pages)
    }
}

/// Op counts for a single descriptor number.
#[derive(Clone, Copy, PartialEq)]
struct FdCounts {
    live: u32,
    /// Slots of the live ops, xored. With one live it is that op's slot.
    slots: u32,
    /// Ops that look the number up some time after the submit, members of a chain and what
    /// [`Io::submit_late`] takes. Cancelled ones too.
    chained: u32,
}

// SAFETY: three zero counts.
unsafe impl Entry for FdCounts {
    const EMPTY: FdCounts = FdCounts {
        live: 0,
        slots: 0,
        chained: 0,
    };
}

/// The driver. Owns an arena of equal buffers, an operation table and the descriptors it
/// is given, over a [`Queue`].
///
/// Each slot of the operation table serves 2^31 operations, then retires for good, so an
/// [`OpId`] from 2^31 uses ago never names a new operation. This is deliberate. A table of
/// `n` slots with at most `peak` operations in flight runs about `(n - peak) * 2^31`
/// operations before an [`IoError::OpsFull`] comes from lost slots rather than load. With
/// 1000 slots and 100 in flight that is 61 years at a thousand operations per second and
/// 22 days at a million. [`Io::retired_ops`] counts the lost slots, and only a new driver
/// gets them back.
pub struct Io {
    /// Drained by the drop below before any field goes. The ring's kernel context may
    /// outlive the queue through a dup of its fd, [`Io::mailbox`] hands one out, but once
    /// the drain succeeds nothing is in flight and safe code cannot submit to an orphaned
    /// ring, so nothing below is touched by the kernel again. A drain that times out leaks.
    q: Queue,
    ops: Table,
    bufs: Bufs<'static>,
    /// Provided buffer ring over the first buffers of the arena.
    group: Option<queue::Group>,
    /// Unclaimed buffers in the ring. More than half the goal, unless none is idle.
    ring_free: u16,
    /// Buffers to keep in the ring, the other free ones idle in [`Bufs`]. Only grows, see
    /// [`Io::grow_ring`].
    ring_goal: u16,
    /// The kernel found the ring empty since the last [`Io::grow_ring`].
    ring_dry: bool,
    /// Closes go out as batch entries, see [`Io::close`].
    ring_close: bool,
    /// Adopted mailboxes. A post goes only to one of these, and a ring one, which a ring
    /// close refuses, closes here.
    peers: Vec<Peer>,
    /// Owned descriptors indexed by number.
    owned: Vec<Option<OwnedFd>>,
    done: VecDeque<Completion>,
    /// Per-descriptor live and chained op counts, indexed by fd number.
    fd_counts: FdTable<FdCounts>,
    /// Memory held for the driver's life, by [`Region`].
    regions: Vec<Pinned<u8>>,
    /// Compact index of slots holding `Payload::Region` for O(active_spans) conflict checks.
    span_slots: Vec<u32>,
    /// Epoll mailbox pipe. Read end is polled, write end is duped for senders.
    mail: Option<(OwnedFd, OwnedFd)>,
    /// Mailbox pipe poll needs rearming once a queue slot frees.
    mail_rearm: bool,
    /// Reentrancy guard for [`Io::harvest`].
    harvesting: bool,
    /// The descriptor [`Waker`]s wake, polled under [`WAKE`].
    wake: Option<OwnedFd>,
    /// Wake descriptor poll needs rearming once a queue slot frees.
    wake_rearm: bool,
    /// How long the drop waits for the queue to drain.
    drain: Duration,
    /// Harvest scratch, kept so a harvest writes no fresh array.
    scratch: Box<[Cqe]>,
    /// Closes waiting until no op may look their descriptor up and no entry the kernel has
    /// not taken names it, and whether it is a ring [`Peer`], which the ring refuses to
    /// close, so it drops here when let go.
    parked: Vec<(RawFd, OwnedFd, bool)>,
}

impl Io {
    /// Prefers `io_uring`, falls back to `epoll`.
    /// Decided at runtime since seccomp and containers often disable `io_uring`.
    pub fn new(store: Storage, buf_size: u32) -> Result<Io, IoError> {
        Io::start(
            store,
            buf_size,
            Setup {
                want: Want::Any,
                ..Setup::default()
            },
        )
    }

    /// Start on a named backend, no fallback.
    pub fn with_backend(store: Storage, buf_size: u32, want: Backend) -> Result<Io, IoError> {
        let want = match want {
            Backend::Epoll => Want::Epoll,
            Backend::Uring => Want::Uring,
            Backend::Kqueue => Want::Kqueue,
        };
        Io::start(
            store,
            buf_size,
            Setup {
                want,
                ..Setup::default()
            },
        )
    }

    /// Driver created and driven by one thread. Tries `SINGLE_ISSUER` + `DEFER_TASKRUN`,
    /// degrading per kernel down to `epoll`. See [`Io::ring_flags`].
    /// Every submit and tick must come from the creating thread.
    /// On a ring, [`Io::close`] becomes a batch entry.
    pub fn single_issuer(store: Storage, buf_size: u32) -> Result<Io, IoError> {
        let mut io = Io::start(
            store,
            buf_size,
            Setup {
                want: Want::Any,
                single_issuer: true,
                ..Setup::default()
            },
        )?;
        io.ring_close = io.q.backend() == Backend::Uring;
        Ok(io)
    }

    /// How the ring was set up, [`RingFlags::None`] on a readiness backend.
    pub fn ring_flags(&self) -> RingFlags {
        self.q.ring_flags()
    }

    // Tables sized once here, no op grows them.
    fn start(store: Storage, buf_size: u32, setup: Setup) -> Result<Io, IoError> {
        if store.ops >= u32::MAX as usize {
            return Err(IoError::TooManySlots(store.ops));
        }
        let bufs = Bufs::owned(store.bufs, buf_size)?;
        let fd_counts = FdTable::with_len(FD_ROOM).map_err(queue::refused)?;
        let mut q = Queue::new(store.queue, setup).map_err(|r| r.error)?;
        // Cancelled ops keep their queue slot until the kernel lets go, so up to one each.
        let slots = q.room();
        let ops = Table::with_quarantine(store.ops, slots);
        let cap = ops.capacity();
        let mut io = Io {
            q,
            ops,
            bufs,
            group: None,
            ring_free: 0,
            ring_goal: 0,
            ring_dry: false,
            ring_close: false,
            peers: Vec::new(),
            owned: Vec::with_capacity(FD_ROOM),
            done: VecDeque::with_capacity(cap * 2),
            fd_counts,
            regions: Vec::with_capacity(REGIONS),
            span_slots: Vec::with_capacity(slots),
            mail: None,
            mail_rearm: false,
            harvesting: false,
            wake: None,
            wake_rearm: false,
            drain: DRAIN,
            scratch: vec![Cqe::EMPTY; HARVEST].into_boxed_slice(),
            parked: Vec::with_capacity(cap),
        };
        io.start_ring();
        Ok(io)
    }

    /// Best-effort provided buffer ring for receives. Needs kernel 5.19.
    fn start_ring(&mut self) {
        let entries = ring_size(self.bufs.count());
        if entries == 0 || self.bufs.reserve(entries).is_err() {
            return;
        }
        let Ok(g) = self.q.add_ring(entries) else {
            // Unsupported or no room. Buffers go back to the free list.
            let _ = self.bufs.reserve(0);
            return;
        };
        self.group = Some(g);
        self.ring_goal = entries.min(RING_START);
        // The lowest wake first.
        for i in (0..entries).rev() {
            self.bufs.rest(i);
        }
        self.fill_ring();
    }

    /// The backend this driver started on.
    pub fn backend(&self) -> Backend {
        self.q.backend()
    }

    /// Readable when [`Io::tick`] has work, for embedding in another event loop. Before each
    /// wait on it call [`Io::flush`], then take what [`Io::next_completion`] still has. If a
    /// buffer was released since that flush, do both again, as a receive may wait for one.
    /// On a ring it is the ring fd, so do not hand a dup of it to untrusted code, see
    /// [`Io::mailbox`].
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.q.as_fd()
    }

    /// The arena, to read its size and how many buffers are free.
    pub fn bufs(&self) -> &Bufs<'static> {
        &self.bufs
    }

    /// Take a buffer to fill and hand to [`Io::send`], [`Io::send_to`] or [`Io::write`],
    /// or to receive into with [`Io::recv_into`].
    pub fn alloc(&mut self) -> Result<BufId, IoError> {
        self.bufs.take().map_err(|_| IoError::BuffersFull)
    }

    /// Empty unless `id` is of this driver, from [`Io::alloc`] or a completion.
    pub fn buf_mut(&mut self, id: &BufId) -> &mut [u8] {
        self.bufs.bytes_mut(id)
    }

    /// Empty unless `b` is of this driver.
    pub fn filled(&self, b: &Buf) -> &[u8] {
        self.bufs.filled(b)
    }

    /// Copy a completion's bytes into `dst` at `at`, truncated to fit. Zero unless both
    /// are of this driver.
    pub fn copy_into(&mut self, dst: &BufId, at: usize, src: &Buf) -> usize {
        self.bufs.copy_into(dst, at, src)
    }

    /// Copy a range between buffers, or within one. Zero unless both are of this driver.
    pub fn copy_range(
        &mut self,
        dst: &BufId,
        dst_at: usize,
        src: &BufId,
        src_at: usize,
        len: usize,
    ) -> usize {
        self.bufs.copy_range(dst, dst_at, src, src_at, len)
    }

    /// Return a buffer, a [`Buf`] or a [`BufId`]. Must be called or the arena runs dry.
    /// False for one of another driver, which stays lost to its own.
    pub fn release(&mut self, b: impl Into<BufId>) -> bool {
        let id = b.into();
        let (i, ring) = (id.index(), self.bufs.in_ring(&id));
        if !self.bufs.release(id) {
            return false;
        }
        if ring {
            self.give_back(i);
        }
        true
    }

    /// Offer free ring buffer `i` to the kernel, or keep it while the ring has enough.
    fn give_back(&mut self, i: u16) {
        if self.ring_free >= self.ring_goal || !self.offer(i) {
            self.bufs.rest(i);
        }
    }

    fn offer(&mut self, i: u16) -> bool {
        let Some(g) = self.group else {
            return false;
        };
        let m = self.buffer(i, 0, u32::MAX);
        let offered = self.q.provide(g, i, m).is_ok();
        self.ring_free += u16::from(offered);
        offered
    }

    /// Offer idle buffers up to the goal, the last used first.
    fn fill_ring(&mut self) {
        while self.ring_free < self.ring_goal
            && let Some(i) = self.bufs.wake()
        {
            if !self.offer(i) {
                self.bufs.rest(i);
                return;
            }
        }
    }

    /// A buffer left the ring. Below half the goal it is filled again, so a receive at a time
    /// cycles through few buffers and a burst finds more.
    fn ring_took(&mut self) {
        self.ring_free = self.ring_free.saturating_sub(1);
        if self.ring_free <= self.ring_goal / 2 {
            self.fill_ring();
        }
    }

    /// Double the goal if the kernel found the ring dry since the last call. Once for all the
    /// receives that ended by it.
    fn grow_ring(&mut self) {
        if !self.ring_dry {
            return;
        }
        self.ring_dry = false;
        self.ring_goal = self.ring_goal.saturating_mul(2).min(self.bufs.reserved());
        self.fill_ring();
    }

    /// Buffers set aside for the provided ring, zero if receives pick a buffer at submission.
    pub fn provided_buffers(&self) -> usize {
        self.bufs.reserved() as usize
    }

    /// Buffers not held by the caller, free list plus ring.
    pub fn available(&self) -> usize {
        self.bufs.available() + self.ring_free as usize + self.bufs.idle() as usize
    }

    /// Excludes ops whose completion is queued but not yet taken.
    pub fn in_flight(&self) -> usize {
        self.ops.in_flight()
    }

    /// Operation slots that served their 2^31 operations and are gone for good, see
    /// [`Io`]. An [`IoError::OpsFull`] while this is above zero may be lost capacity
    /// rather than load.
    pub fn retired_ops(&self) -> usize {
        self.ops.retired()
    }

    /// False for completed, cancelled, or unknown ops.
    pub fn is_live(&self, id: OpId) -> bool {
        self.ops.is_live(id)
    }

    /// The descriptor a live op works on, `None` for a timeout or an unknown id.
    pub fn op_fd(&self, id: OpId) -> Option<RawFd> {
        self.ops.op_fd(id)
    }

    /// A [`Kind::Timeout`] that completes with `Ok(0)` once `after` passed. One cancelled
    /// before it ended never completes, see [`Io::cancel`].
    pub fn timeout(&mut self, after: Duration) -> Result<OpId, IoError> {
        self.call(|io| io.timeout_in(after))
    }

    fn timeout_in(&mut self, after: Duration) -> Result<OpId, IoError> {
        let id = self.insert(Op::new(Kind::Timeout, -1))?;
        self.submit(id, queue::Op::Timeout { after })?;
        Ok(id)
    }

    /// Adopt an externally opened descriptor. Returns its number, which names it in every
    /// later call.
    ///
    /// The driver names descriptors by raw number by design, with no generation. Once
    /// [`Io::close`] returns, the kernel may hand the same number to the next open or
    /// accept, so a caller that keeps a number past its close acts on whatever holds it
    /// then. Forget a number when closing it. The close cancels the ops on the number, and
    /// their late completions are dropped rather than delivered. Those already queued for
    /// [`Io::next_completion`] still come and carry the old number.
    pub fn own(&mut self, fd: OwnedFd) -> RawFd {
        let raw = fd.as_raw_fd();
        self.keep(raw, fd);
        raw
    }

    /// Presize per-descriptor tables for `n` descriptors, the readiness watch table too.
    pub fn reserve_fds(&mut self, n: usize) {
        self.q.reserve_fds(n);
        if self.owned.len() < n {
            self.owned.resize_with(n, || None);
        }
        self.grow_fd_counts(n);
    }

    /// Borrow an owned descriptor for synchronous calls like [`crate::dir::list`].
    pub fn fd(&self, fd: RawFd) -> Option<BorrowedFd<'_>> {
        borrow(&self.owned, fd)
    }

    /// The local address of an owned socket, `None` for an unknown number or a socket that
    /// is not an internet one.
    pub fn local_addr(&self, fd: RawFd) -> Option<SocketAddr> {
        net::local_addr(borrow(&self.owned, fd)?).ok()
    }

    /// Frees the slot now, late events hit a stale handle and drop. A completion already
    /// queued for [`Io::next_completion`] still comes, with the buffer or descriptor it hands
    /// over, so take that even for an op you cancelled.
    /// Kernel-referenced payloads, fd-creating ops, and chained fds stay quarantined
    /// in the slot until the final CQE lands.
    pub fn cancel(&mut self, id: OpId) -> bool {
        let Some(state) = self.ops.get(id) else {
            return false;
        };
        match state {
            SlotState::Retired { .. } => self.ops.free_retired(id),
            SlotState::WaitingStat { .. } | SlotState::WaitingRearm { .. } => {
                if let Some(ended) = self.ops.free_active(id) {
                    self.give_up_on(id.slot(), ended);
                }
                true
            }
            SlotState::InFlight { .. } | SlotState::InFlightShared { .. } => {
                let Some(cancelled) = self.ops.cancel_in_flight(id) else {
                    return false;
                };
                self.count_fds(id.slot(), &cancelled.op, false);
                if cancelled.key.0 != NO_KEY {
                    self.q.cancel(cancelled.key);
                }
                if let Some(stat_id) = cancelled.waiting_stat {
                    self.stat_landed(stat_id, Err(Errno::CANCELED));
                }
                true
            }
            SlotState::Free | SlotState::Quarantined { .. } => false,
        }
    }

    /// Cancels all ops on `fd` first since the number gets reused, see [`Io::own`].
    /// On a ring the close goes in the next batch, silently, and is never cancelled, always
    /// on a [`Io::single_issuer`] one and else while pushed entries wait to be submitted, so
    /// those find the file and not the number reused. One behind an [`Io::chain`] runs once
    /// the chain ends, failed or not. While an op that joined a chain names `fd`, or one on a
    /// path or a splice, cancelled or not, the close waits for its last completion, as it may
    /// look the number up only when it starts. A ring [`Peer`] closes here, at once or once
    /// such an op ended, as the ring refuses to close an `io_uring` descriptor. So would one
    /// handed to [`Io::own`], which then leaks, so close those yourself.
    pub fn close(&mut self, fd: RawFd) -> bool {
        let mut closed = false;
        let _ = self.call(|io| {
            closed = io.close_in(fd);
            Ok(())
        });
        closed
    }

    fn close_in(&mut self, fd: RawFd) -> bool {
        self.cancel_ops_on(fd);
        // Readiness backend watches by number, which gets reused.
        self.q.forget(fd);
        let Some(file) = self.owned.get_mut(fd as usize).and_then(Option::take) else {
            return false;
        };
        let peer = self.peers.iter().position(|p| p.fd() == fd);
        let ring_peer = peer.is_some_and(|i| self.peers[i].is_ring());
        if let Some(i) = peer {
            self.peers.swap_remove(i);
        }
        self.close_or_park(fd, file, ring_peer);
        true
    }

    /// Close where no pushed entry can find the number reused, behind them in the batch or
    /// once they are submitted. Parked while the kernel takes none, or an op may still look
    /// the number up.
    fn close_or_park(&mut self, fd: RawFd, mut file: OwnedFd, ring_peer: bool) {
        if self.is_fd_chained(fd) {
            return self.parked.push((fd, file, ring_peer));
        }
        let mut entries = self.q.unsubmitted();
        if !ring_peer && (self.ring_close || entries) {
            match self.close_in_batch(fd, file) {
                Ok(()) => return,
                Err(refused) => file = refused,
            }
            entries = self.q.unsubmitted();
        }
        if entries && self.q.submit().is_err() {
            return self.parked.push((fd, file, ring_peer));
        }
        drop(file);
    }

    /// Whether any parked close has no chained ops left and can run on the next flush or tick.
    pub(super) fn has_ready_parked_close(&self) -> bool {
        self.parked
            .iter()
            .any(|(fd, _, _)| !self.is_fd_chained(*fd))
    }

    /// Run the parked closes that wait no more. True when one waits for a submit.
    #[cold]
    fn close_parked(&mut self) -> bool {
        let mut stuck = false;
        let mut cursor = self.parked.len();
        while cursor > 0 {
            cursor -= 1;
            if self.is_fd_chained(self.parked[cursor].0) {
                continue;
            }
            let (fd, file, ring_peer) = self.parked.swap_remove(cursor);
            let before = self.parked.len();
            // Parks again at the end, which the walk has passed.
            self.close_or_park(fd, file, ring_peer);
            stuck |= self.parked.len() > before;
        }
        stuck
    }

    fn is_fd_chained(&self, fd: RawFd) -> bool {
        usize::try_from(fd)
            .ok()
            .and_then(|index| self.fd_counts.get(index))
            .is_some_and(|counts| counts.chained > 0)
    }

    /// Increment chained-fd counters for an op that joined a chain.
    fn note_chained_fds(&mut self, fds: [RawFd; 2]) {
        for fd in fds {
            if let Some(counts) = usize::try_from(fd)
                .ok()
                .and_then(|index| self.fd_counts.get_mut(index))
            {
                counts.chained += 1;
            }
        }
    }

    /// Decrement chained-fd counters for an ended op and run any parked closes it held up.
    /// Out of line, as most ops have none and end through [`Io::let_go`] (measured).
    #[inline(never)]
    fn release_chained(&mut self, fds: [RawFd; 2]) {
        let mut cleared = false;
        for fd in fds {
            if let Some(counts) = usize::try_from(fd)
                .ok()
                .and_then(|index| self.fd_counts.get_mut(index))
            {
                counts.chained = counts.chained.saturating_sub(1);
                if counts.chained == 0 {
                    cleared = true;
                }
            }
        }
        if cleared && !self.parked.is_empty() {
            self.close_parked();
        }
    }

    /// Cursor walk since cancel removes from the pool being walked. An fd past `fd_counts`
    /// has uncounted ops, so it is walked too, else the walk ends with the last one.
    fn cancel_ops_on(&mut self, fd: RawFd) {
        if fd < 0 || self.has_no_ops(fd) {
            return;
        }
        let mut slot = 0;
        loop {
            if let Some(id) = self.only_op_on(fd) {
                self.cancel(id);
                return;
            }
            let Some(id) = self.ops.next_live(slot) else {
                return;
            };
            slot = id.slot() + 1;
            if self.names(id, fd) {
                self.cancel(id);
                if self.has_no_ops(fd) {
                    return;
                }
            }
        }
    }

    fn names(&self, id: OpId, fd: RawFd) -> bool {
        match self.ops.get(id) {
            Some(
                SlotState::InFlight { op, .. }
                | SlotState::InFlightShared { op, .. }
                | SlotState::WaitingRearm { op, .. },
            ) => fds_of(op).contains(&fd),
            _ => false,
        }
    }

    /// The one live op on `fd`, found without a walk. `None` for more or an uncounted fd.
    fn only_op_on(&self, fd: RawFd) -> Option<OpId> {
        let counts = self.fd_counts.get(fd as usize)?;
        if counts.live != 1 {
            return None;
        }
        let id = self.ops.next_live(counts.slots)?;
        self.names(id, fd).then_some(id)
    }

    /// `fd` is counted and no live op names it.
    fn has_no_ops(&self, fd: RawFd) -> bool {
        self.fd_counts
            .get(fd as usize)
            .is_some_and(|counts| counts.live == 0)
    }

    /// Lend a caller's buffer to an op, refused for one of another driver.
    fn lend(&mut self, buf: BufId) -> Result<u16, IoError> {
        let index = buf.index();
        self.bufs.lend(buf).ok_or(IoError::NotHeld(index))
    }

    /// [`Io::insert_with`] of an op on a caller's buffer, lent here. Freed if no slot, as
    /// the caller handed it over. Returns the op and the buffer's index.
    #[inline(always)]
    fn insert_on(&mut self, op: Op, buf: BufId) -> Result<(OpId, u16), IoError> {
        self.insert_on_extra(op, buf, 0)
    }

    #[inline(always)]
    fn insert_on_extra(&mut self, op: Op, buf: BufId, extra: u64) -> Result<(OpId, u16), IoError> {
        let bid = self.lend(buf)?;
        let id = self
            .insert_with(op, Payload::ArenaBuf { bid, extra })
            .inspect_err(|_| self.free_buf(bid))?;
        Ok((id, bid))
    }

    /// `buf` back if one buffer holds `len` bytes at `at`. Else it is freed as for a
    /// failed call and the error is [`IoError::TooLong`] with the end as its length, saturated
    /// where it passes `usize`.
    fn fits(&mut self, buf: BufId, at: u32, len: u32) -> Result<BufId, IoError> {
        let end = (at as usize).saturating_add(len as usize);
        let max = self.bufs.size() as usize;
        if end <= max {
            return Ok(buf);
        }
        self.drop_handed(buf);
        Err(IoError::TooLong { len: end, max })
    }

    /// Free a caller's buffer handed to a call that failed before lending it. One of
    /// another driver stays where it is.
    fn drop_handed(&mut self, buf: BufId) {
        if self.bufs.owner(&buf) == Some(Own::Caller) {
            self.free_buf(buf.index());
        }
    }

    /// Submit queued work without waiting.
    /// Required before waiting on [`Io::as_fd`] yourself, or the wait hangs on unsubmitted work
    /// or, on a readiness backend, on completions the queue already holds. Arms receives
    /// that waited for a buffer, as [`Io::tick`] does. `EBUSY` means the kernel holds back
    /// completions until some are taken, so go on with a tick that does not wait.
    pub fn flush(&mut self) -> Result<(), IoError> {
        self.retry_rearms();
        // A readiness backend may run the ring dry right here and no edge follows, so go on
        // while idle buffers filled it. Each turn uses some up, and none come back meanwhile.
        while self.ring_dry && self.ring_free > 0 {
            self.retry_rearms();
        }
        let stuck = !self.parked.is_empty() && self.close_parked();
        self.q.submit()?;
        if stuck {
            self.close_parked();
            return self.q.submit();
        }
        Ok(())
    }

    /// The oldest completion not taken yet. A final one frees its [`OpId`] here, so the
    /// id names nothing once its final completion is taken.
    pub fn next_completion(&mut self) -> Option<Completion> {
        // Read in place, popped once straight to the caller.
        let front = self.done.front()?;
        if front.is_final() {
            self.ops.free_retired(front.op);
        }
        self.done.pop_front()
    }

    /// Wait for activity. Returns queued completion count.
    pub fn tick(&mut self, timeout: Option<Duration>) -> Result<usize, IoError> {
        // Undrained completions return at once, so the caller never blocks with work pending.
        if !self.done.is_empty() {
            // The next op must not join a chain from before the turn.
            if self.q.chain_pending() {
                self.q.break_chain();
            }
            return Ok(self.done.len());
        }
        self.retry_rearms();
        let stuck = !self.parked.is_empty() && self.close_parked();
        // A re-armed receive may have finished inline or failed, so it waits for nothing, nor
        // does a close for longer than the submit it needs.
        let timeout = match self.done.is_empty() && !stuck {
            true => timeout,
            false => Some(Duration::ZERO),
        };
        self.q.tick(timeout)?;
        self.harvest();
        Ok(self.done.len())
    }

    /// Completions not taken yet, for the simulation's count of what a cancel leaves.
    #[cfg(all(test, sim))]
    pub(crate) fn queued(&self) -> &VecDeque<Completion> {
        &self.done
    }

    /// Receives that wait for a free list buffer, oldest first, for the simulation. Empty
    /// while one waits for the provided ring, whose turn depends on the kernel.
    #[cfg(all(test, sim))]
    pub(crate) fn waiting(&self) -> Vec<OpId> {
        let mut next = self.ops.first_rearm();
        let mut waiting = Vec::new();
        while let Some(id) = next {
            let ring = match self.ops.get(id) {
                Some(SlotState::WaitingRearm { op, .. }) => {
                    op.multishot && op.kind != Kind::RecvFrom && self.group.is_some()
                }
                _ => true,
            };
            if ring {
                return Vec::new();
            }
            waiting.push(id);
            next = self.ops.next_rearm(id);
        }
        waiting
    }

    /// Whether a receive waits for a buffer or a queue slot, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn unarmed(&self, id: OpId) -> bool {
        matches!(self.ops.get(id), Some(SlotState::WaitingRearm { .. }))
    }

    /// Start with a small count table, as if the numbers were past a full sized one.
    #[cfg(all(test, sim))]
    pub(crate) fn shrink_fd_counts(&mut self, len: usize) {
        self.fd_counts.truncate(len);
    }

    /// Lower the ring's goal, so a small arena keeps buffers idle, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn lower_ring_goal(&mut self, goal: u16) {
        // Those offered already stay, so the goal is met once they were taken.
        self.ring_goal = self.ring_goal.min(goal.max(1));
    }

    /// Counts and lists that are empty once no op is in flight, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn leftovers(&self) -> usize {
        let counted = self.fd_counts.iter();
        let counted: u32 = counted.map(|counts| counts.live + counts.chained).sum();
        self.span_slots.len() + self.parked.len() + counted as usize + self.q.leftovers()
    }

    /// Queue slots free for a push, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn room(&mut self) -> usize {
        self.q.room()
    }

    /// The first count or index that does not agree with the tables, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn unsound(&self) -> Option<String> {
        const CHECKED: usize = 64;
        let mut live = [0; CHECKED];
        let mut chained = [0; CHECKED];
        let mut slots = [0; CHECKED];
        self.ops.visit_fds(|slot, fd, in_chain| {
            let counts = if in_chain { &mut chained } else { &mut live };
            if let Some(count) = counts.get_mut(fd as usize) {
                *count += 1;
                slots[fd as usize] ^= if in_chain { 0 } else { slot };
            }
        });
        for (fd, counts) in self.fd_counts.iter().enumerate().take(CHECKED) {
            if (counts.live, counts.chained) != (live[fd], chained[fd]) {
                let (has, of) = (counts.live, counts.chained);
                return Some(format!(
                    "fd {fd} counts {has} and {of} for {} live and {} chained",
                    live[fd], chained[fd]
                ));
            }
            if counts.slots != slots[fd] {
                return Some(format!("fd {fd} has the wrong slots of its live ops"));
            }
        }
        let ring_bufs = 0..self.bufs.reserved();
        let in_ring = ring_bufs.filter(|bid| self.bufs.offered_at(*bid)).count();
        if self.group.is_some() && usize::from(self.ring_free) != in_ring {
            let free = self.ring_free;
            return Some(format!("{free} ring buffers count as free, {in_ring} are"));
        }
        let idle = self.bufs.idle();
        if idle > 0 && self.ring_free <= self.ring_goal / 2 {
            let (free, goal) = (self.ring_free, self.ring_goal);
            return Some(format!("{free} of {goal} in the ring with {idle} idle"));
        }
        let spans = self.span_slots.iter().enumerate();
        for (pos, slot_index) in spans {
            let span = self.ops.slot_span(*slot_index);
            if span.is_none_or(|span| span.pos() as usize != pos) {
                return Some(format!("span {pos} is not that of slot {slot_index}"));
            }
        }
        self.q.unsound_behind()
    }

    /// States a schedule should reach, for the simulation's count of them.
    #[cfg(all(test, sim))]
    pub(crate) fn odd(&mut self) -> [(&'static str, bool); 18] {
        let waiting = self.ops.first_rearm();
        let quarantined = self.ops.quarantined();
        let peers = self.parked.iter().filter(|(_, _, ring)| *ring).count();
        [
            ("queue full", self.q.room() == 0),
            ("op table full", self.ops.len() == self.ops.capacity()),
            ("op table full of unread", {
                self.ops.len() == self.ops.capacity() && self.ops.in_flight() == 0
            }),
            ("quarantined", quarantined > 0),
            (
                "quarantined past the op table",
                quarantined > self.ops.capacity(),
            ),
            ("receive waits for a buffer", waiting.is_some()),
            ("two receives wait for buffers", {
                waiting.is_some() && waiting != self.ops.last_rearm()
            }),
            ("a waiting receive could be armed", {
                waiting.is_some_and(|id| self.can_rearm(id))
            }),
            ("no buffer free", self.bufs.is_empty()),
            (
                "ring of buffers dry",
                self.group.is_some() && self.ring_free == 0,
            ),
            ("ring buffers idle", self.bufs.idle() > 0),
            ("ring of buffers to grow", self.ring_dry),
            ("mailbox poll deferred", self.mail_rearm),
            ("wake poll deferred", self.wake_rearm),
            ("close parked", !self.parked.is_empty()),
            ("two closes parked", self.parked.len() > 1),
            ("ring peer parked", peers > 0),
            ("two region ranges lent", self.span_slots.len() > 1),
        ]
    }

    fn harvest(&mut self) {
        // Handlers may submit and finish more. This loop takes those in order, no nested harvest.
        if self.harvesting {
            return;
        }
        self.harvesting = true;
        let mut got = core::mem::take(&mut self.scratch);
        loop {
            let n = self.q.reap(&mut got);
            if n == 0 {
                break;
            }
            for c in &got[..n] {
                self.complete(c);
            }
        }
        self.scratch = got;
        self.harvesting = false;
        // Out of the loop, so senders cannot keep it going, and before the program pushes
        // again, or its ops could take the poll's slot.
        if self.mail_rearm {
            self.retry_own_rearms();
        }
    }

    /// Run one caller op. One that fails or pushes no entry, a receive waiting for a buffer
    /// or a call settled inline say, ends a pending [`Io::chain`], so no later op joins it.
    fn call<T>(&mut self, f: impl FnOnce(&mut Io) -> Result<T, IoError>) -> Result<T, IoError> {
        let before = self.q.pushes();
        let r = f(self);
        // With no chain pending there is nothing to break.
        if self.q.chain_pending() && (r.is_err() || self.q.pushes() == before) {
            self.q.break_chain();
        }
        r
    }

    /// Readiness backend may complete file ops inline, harvested at once.
    fn submit(&mut self, id: OpId, op: queue::Op) -> Result<(), IoError> {
        self.push_op(id, op, false)
    }

    /// [`Io::submit`] inlined to a caller that names the op's kind, see [`Queue::push_hot`].
    #[inline(always)]
    fn submit_hot(&mut self, id: OpId, op: queue::Op) -> Result<(), IoError> {
        let late = self.q.in_chain();
        match self.q.push_hot(op, id.to_user_data()) {
            Ok(key) => {
                self.submitted(id, key, late);
                Ok(())
            }
            Err(error) => {
                self.abort_push(id);
                Err(error)
            }
        }
    }

    /// [`Io::submit`] of an op whose descriptors a ring worker looks up, a path's directory
    /// and both ends of a splice. A close of them waits for its last completion.
    fn submit_late(&mut self, id: OpId, op: queue::Op) -> Result<(), IoError> {
        let late = self.q.backend() == Backend::Uring;
        self.push_as(id, op, false, late)
    }

    /// [`Io::submit`] on the driver's own behalf, a re-arm or the rest of a short write,
    /// which never joins a caller's [`Io::chain`], see [`Queue::push_apart`].
    fn resubmit(&mut self, id: OpId, op: queue::Op) -> Result<(), IoError> {
        self.push_op(id, op, true)
    }

    fn push_op(&mut self, id: OpId, op: queue::Op, own: bool) -> Result<(), IoError> {
        let late = !own && self.q.in_chain();
        self.push_as(id, op, own, late)
    }

    /// `late` for an op that may look its descriptors up some time after the submit.
    fn push_as(&mut self, id: OpId, op: queue::Op, own: bool, late: bool) -> Result<(), IoError> {
        let user = id.to_user_data();
        let pushed = if own {
            self.q.push_apart(op, user)
        } else {
            self.q.push(op, user)
        };
        match pushed {
            Ok(key) => {
                self.submitted(id, key, late);
                Ok(())
            }
            Err(err) => {
                // Never reached the kernel. Slot and payload freed, the caller handed it over.
                self.abort_push(id);
                Err(err)
            }
        }
    }

    fn abort_push(&mut self, id: OpId) {
        if let Some(ended) = self.ops.free_active(id) {
            self.give_up_on(id.slot(), ended);
        }
    }

    /// Give back everything an op that ended still held.
    fn give_up_on(&mut self, slot: u32, ended: Ended) {
        self.release_payload(slot, ended.payload);
        self.let_go(slot, ended.fds, ended.chained);
    }

    /// Uncount an ended op's descriptors, last since a parked close may run here.
    fn let_go(&mut self, slot: u32, fds: [RawFd; 2], chained: bool) {
        for fd in fds {
            self.count_on(slot, fd, false);
        }
        if chained {
            self.release_chained(fds);
        }
    }

    fn submitted(&mut self, id: OpId, key: queue::Key, chained: bool) {
        if let Some(fds) = self.ops.mark_submitted(id, key, chained) {
            self.note_chained_fds(fds);
        }
        self.settle_now();
    }

    /// Harvest what the readiness backend finished inline.
    fn settle_now(&mut self) {
        if self.q.backend() == Backend::READINESS && self.q.ready() {
            self.harvest();
        }
    }

    fn complete(&mut self, cqe: &Cqe) {
        if cqe.is_posted() {
            return self.deliver_msg(cqe.user);
        }
        if cqe.user >= CLOSING {
            // Driver's own close or the mailbox poll.
            return self.own_entry(cqe);
        }
        let id = OpId::from_user_data(cqe.user);
        let Some(hit) = self.ops.inspect_in_flight(id, !cqe.more()) else {
            return self.reap_stale(cqe);
        };
        if let Some(fds) = hit.unchained_fds {
            self.release_chained(fds);
        }
        if hit.stopping && cqe.res == -Errno::INTR.raw_os_error() {
            // The stop met a call in a worker.
            let halted = Cqe {
                res: -Errno::CANCELED.raw_os_error(),
                ..*cqe
            };
            return self.apply(id, hit.op, true, &halted);
        }
        self.apply(id, hit.op, hit.stopping, cqe);
    }

    /// Release what a cancelled op's completion still holds.
    fn reap_stale(&mut self, cqe: &Cqe) {
        // A cancelled receive may still have been handed a ring buffer.
        self.offer_again(cqe.flags);
        if cqe.more() {
            return;
        }
        let Some((kind, chained_fds, payload)) = self.ops.reap_quarantined(cqe.user) else {
            return;
        };
        let slot = OpId::from_user_data(cqe.user).slot();
        self.release_payload(slot, payload);
        if chained_fds[0] >= 0 || chained_fds[1] >= 0 {
            self.release_chained(chained_fds);
        }
        if gives_fd(kind) && cqe.res >= 0 {
            // Open or accept beat its cancel. Close the orphan fd or it leaks.
            // SAFETY: fresh from the kernel, nothing else knows its number.
            drop(unsafe { OwnedFd::from_raw_fd(cqe.res) });
        }
    }

    /// Single cleanup funnel for per-slot payloads on retire, abort, or quarantine reap.
    fn release_payload(&mut self, slot: u32, payload: Payload) {
        match payload {
            Payload::None => {}
            Payload::ArenaBuf { bid, .. } => self.free_buf(bid),
            Payload::Shared(held) => drop(held),
            Payload::Region(span) => self.remove_span(slot, span),
        }
    }

    /// O(1) swap-remove of a region span from `span_slots`.
    fn remove_span(&mut self, slot: u32, span: Span) {
        detach_span(&mut self.ops, &mut self.span_slots, slot, span);
    }

    fn apply(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        let res = cqe.res;
        match op.kind {
            Kind::Timeout => self.done_timeout(id, res),
            Kind::Connect => self.done_connect(id, op, res),
            Kind::Recv => self.done_recv(id, op, stopping, cqe),
            Kind::Open | Kind::Open2 => self.done_open(id, res),
            Kind::Read | Kind::Stat => self.done_file(id, op, res),
            Kind::Accept => self.done_accept(id, op, stopping, cqe),
            Kind::RecvFrom => self.done_recvfrom(id, op, stopping, cqe),
            Kind::SendTo | Kind::SendMsg => self.done_plain(id, res),
            Kind::Send | Kind::Write => self.done_send(id, op, stopping, res),
            Kind::SendShared => self.done_send_shared(id, op, stopping, res),
            _ => self.apply_rest(id, op, stopping, cqe),
        }
    }

    /// Cold kinds, out of line so [`Io::apply`] stays small enough to inline (measured).
    #[inline(never)]
    fn apply_rest(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        match op.kind {
            Kind::Fallocate
            | Kind::Sync
            | Kind::Truncate
            | Kind::ReadMem
            | Kind::WriteMem
            | Kind::Splice
            | Kind::Post => self.done_plain(id, cqe.res),
            // Poll result is the event mask, not a count.
            Kind::Ready => self.done_plain(id, cqe.res.min(0)),
            Kind::Rename | Kind::Unlink | Kind::Mkdir | Kind::SetSockOpt => {
                self.done_path(id, op, cqe.res)
            }
            Kind::RecvInto => self.done_recv_into(id, op, cqe.res),
            Kind::RecvMsg => self.done_recvmsg(id, op, stopping, cqe),
            _ => (),
        }
    }

    fn done_plain(&mut self, id: OpId, res: i32) {
        self.retire(id, result_of(res), None);
    }

    /// `-ETIME` is success.
    fn done_timeout(&mut self, id: OpId, res: i32) {
        let r = if res == -Errno::TIME.raw_os_error() || res >= 0 {
            Ok(0)
        } else {
            Err(errno_of_res(res))
        };
        self.retire(id, r, None);
    }

    /// Queue the completion, keep the slot until it is taken.
    fn retire(&mut self, id: OpId, result: Result<u32, Errno>, buf: Option<Buf>) {
        self.retire_with(id, result, buf, None);
    }

    fn retire_with(
        &mut self,
        id: OpId,
        result: Result<u32, Errno>,
        buf: Option<Buf>,
        addr: Option<SocketAddr>,
    ) {
        match self.ops.retire_plain(id) {
            Some(ended) => self.retired(id, ended, result, buf, addr),
            None => self.retire_other(id, result, buf, addr),
        }
    }

    /// [`Io::retire_with`] of a shared send or an op the queue does not hold.
    #[inline(never)]
    fn retire_other(
        &mut self,
        id: OpId,
        result: Result<u32, Errno>,
        buf: Option<Buf>,
        addr: Option<SocketAddr>,
    ) {
        if let Some(ended) = self.ops.retire_other(id) {
            self.retired(id, ended, result, buf, addr);
        }
    }

    #[inline(always)]
    fn retired(
        &mut self,
        id: OpId,
        ended: Ended,
        result: Result<u32, Errno>,
        buf: Option<Buf>,
        addr: Option<SocketAddr>,
    ) {
        // Taken apart, or the descriptors are stored one by one and read back as a pair.
        let Ended {
            kind,
            fds: [fd, aux],
            chained,
            payload,
        } = ended;
        // A buffer handed to the caller is no longer the op's.
        if buf.is_none() {
            self.release_payload(id.slot(), payload);
        }
        self.count_on(id.slot(), fd, false);
        self.count_on(id.slot(), aux, false);
        if chained {
            self.release_chained([fd, aux]);
        }
        self.done.push_back(Completion {
            op: id,
            kind,
            fd,
            result,
            buf,
            addr,
            more: false,
        });
    }

    /// Delivery from a multishot op that stays armed.
    fn deliver_more(
        &mut self,
        id: OpId,
        op: Op,
        result: Result<u32, Errno>,
        buf: Option<Buf>,
        addr: Option<SocketAddr>,
    ) {
        self.done.push_back(Completion {
            op: id,
            kind: op.kind,
            fd: op.fd,
            result,
            buf,
            addr,
            more: true,
        });
    }

    /// Buffer `bid` handed to the caller with `len` bytes filled.
    fn landed(&mut self, bid: u16, len: u32) -> Buf {
        Buf {
            id: self.bufs.land(bid),
            len,
        }
    }

    /// Free a buffer the caller or an op held. One of the provided ring goes back to it.
    pub(super) fn free_buf(&mut self, bid: u16) {
        if self.bufs.free(bid) && self.bufs.ring_at(bid) {
            self.give_back(bid);
        }
    }

    /// A stopped op whose entry ended before the stop's cancel found it, so it is not armed
    /// again and ends with `ECANCELED`, see [`Io::stop`]. False for one not stopped.
    pub(super) fn stopped(&mut self, id: OpId, stopping: bool) -> bool {
        if !stopping {
            return false;
        }
        self.retire(id, Err(Errno::CANCELED), None);
        true
    }

    /// A re-submit of a live op failed, which dropped it. Its caller still gets a final.
    pub(super) fn resubmit_failed(&mut self, id: OpId, op: Op, r: Result<(), IoError>) {
        let Err(e) = r else {
            return;
        };
        let e = match e {
            IoError::Kernel(e) => e,
            _ => Errno::NOBUFS,
        };
        self.done.push_back(Completion {
            op: id,
            kind: op.kind,
            fd: op.fd,
            result: Err(e),
            buf: None,
            addr: None,
            more: false,
        });
    }

    /// Buffer range as a queue `Mem`, clamped to the buffer.
    fn buffer(&self, bid: u16, at: u32, len: u32) -> Mem {
        let Some((base, size)) = self.bufs.raw(bid) else {
            return Mem::EMPTY;
        };
        let at = (at as usize).min(size);
        let len = (len as usize).min(size - at);
        // SAFETY: the driver owns the arena and frees it only after the queue drained, or
        // never. The buffer is the kernel's, lent to the op until its last completion or
        // quarantined after a cancel, or in the provided ring, so the caller cannot reach it.
        // One op holds a buffer at a time, so none in flight writes a path buffer.
        unsafe { Mem::raw(base.wrapping_add(at), len) }
    }

    #[inline(always)]
    fn insert(&mut self, op: Op) -> Result<OpId, IoError> {
        self.insert_with(op, Payload::None)
    }

    #[inline(always)]
    fn insert_with(&mut self, op: Op, payload: Payload) -> Result<OpId, IoError> {
        let id = self
            .ops
            .insert_in_flight(op, payload)
            .ok_or(IoError::OpsFull)?;
        self.count_fds(id.slot(), &op, true);
        Ok(id)
    }

    /// [`Io::count_on`] for every descriptor `op` names.
    #[inline(always)]
    fn count_fds(&mut self, slot: u32, op: &Op, more: bool) {
        for fd in fds_of(op) {
            self.count_on(slot, fd, more);
        }
    }

    /// One more or one less live op on `fd`, the one in `slot`. Every change of an op's fd
    /// goes through here or [`Io::set_fd`], so [`Io::close`] sees each op on the fd it
    /// closes. An fd past `fd_counts` is not counted, so a bogus number allocates nothing,
    /// and is counted once [`Io::grow_fd_counts`] covers it.
    #[inline(always)]
    fn count_on(&mut self, slot: u32, fd: RawFd, more: bool) {
        let Some(counts) = usize::try_from(fd)
            .ok()
            .and_then(|index| self.fd_counts.get_mut(index))
        else {
            return;
        };
        counts.slots ^= slot;
        counts.live = if more {
            counts.live + 1
        } else {
            counts.live.saturating_sub(1)
        };
    }

    /// Cover descriptors below `needed`, counting live and chained ops on the new ones.
    /// Grown only for descriptors the driver owns or was told to expect, so bounded by real ones.
    fn grow_fd_counts(&mut self, needed: usize) {
        let from = self.fd_counts.len();
        if needed <= from {
            return;
        }
        self.fd_counts.cover_or_abort(needed);
        let fd_counts = &mut self.fd_counts;
        self.ops.visit_fds(|slot, fd, is_chained| {
            if let Some(index) = usize::try_from(fd)
                .ok()
                .filter(|index| (from..needed).contains(index))
            {
                if is_chained {
                    fd_counts[index].chained += 1;
                } else {
                    fd_counts[index].live += 1;
                    fd_counts[index].slots ^= slot;
                }
            }
        });
    }

    /// Point a live op at another fd, moving its count.
    fn set_fd(&mut self, id: OpId, fd: RawFd) {
        let old = match self.ops.get(id) {
            Some(
                SlotState::InFlight { op, .. }
                | SlotState::InFlightShared { op, .. }
                | SlotState::WaitingRearm { op, .. },
            ) => op.fd,
            _ => return,
        };
        if old == fd {
            return;
        }
        self.count_on(id.slot(), old, false);
        self.count_on(id.slot(), fd, true);
        if let Some(
            SlotState::InFlight { op, .. }
            | SlotState::InFlightShared { op, .. }
            | SlotState::WaitingRearm { op, .. },
        ) = self.ops.get_mut(id)
        {
            op.fd = fd;
        }
    }

    fn keep(&mut self, raw: RawFd, fd: OwnedFd) {
        let index = raw as usize;
        if self.owned.len() <= index {
            self.owned.resize_with(index + 1, || None);
        }
        self.grow_fd_counts(index + 1);
        self.owned[index] = Some(fd);
    }

    /// Let a receive wait for a buffer, behind those that already do.
    pub(super) fn park_for_rearm(&mut self, id: OpId) {
        self.ops.park_rearm(id);
    }

    /// Arm receives that had no buffer at submission, oldest first, plus deferred own polls.
    fn retry_rearms(&mut self) {
        self.grow_ring();
        self.retry_own_rearms();
        // One that waits again joins the end, so the walk stops at the last one here now.
        let last = self.ops.last_rearm();
        let mut waiting = self.ops.first_rearm();
        while let Some(id) = waiting {
            // Cancelled ops hold their slots a while longer, so it waits for one too.
            if (self.bufs.is_empty() && self.ring_free == 0) || self.q.room() == 0 {
                return;
            }
            waiting = match last == Some(id) {
                true => None,
                false => self.ops.next_rearm(id),
            };
            if self.can_rearm(id)
                && let Some(op) = self.ops.unpark_rearm(id)
            {
                self.retry_one(id, op);
            }
        }
    }

    fn retry_one(&mut self, id: OpId, op: Op) {
        let res = match op.kind {
            Kind::RecvFrom => self.arm_recvfrom(id, op.fd, true),
            Kind::RecvMsg => self.arm_recvmsg(id, op.fd, true),
            _ => self.arm_recv(id, op.fd, true),
        };
        self.resubmit_failed(id, op, res);
    }
}

impl Drop for Io {
    /// Drain the queue, closes included, before the memory it names goes. If the drain
    /// times out the kernel may still use that memory, so it leaks.
    fn drop(&mut self) {
        if self.q.quiesce(self.drain) {
            return;
        }
        self.q.give_up();
        self.bufs.leak();
        for region in &mut self.regions {
            region.leak();
        }
        self.ops.leak_payloads();
        // An op may still look the number up.
        for (_, file, _) in self.parked.drain(..) {
            core::mem::forget(file);
        }
        for (slot, counts) in self.owned.iter_mut().zip(self.fd_counts.iter()) {
            if counts.chained > 0 {
                core::mem::forget(slot.take());
            }
        }
    }
}

/// Descriptors an op names, a splice's source and a rename's target directory too, -1 for
/// none. A path op names its directory, an open until it lands.
fn fds_of(op: &Op) -> [RawFd; 2] {
    let aux = match op.kind {
        Kind::Splice | Kind::Rename => op.aux as RawFd,
        _ => -1,
    };
    [op.fd, aux]
}

/// Kinds whose result is a new descriptor.
fn gives_fd(kind: Kind) -> bool {
    matches!(kind, Kind::Open | Kind::Open2 | Kind::Accept)
}

/// Convert a negative kernel result to an [`Errno`], clamping invalid values to `EIO`.
pub(super) fn errno_of_res(res: i32) -> Errno {
    res.checked_neg()
        .filter(|code| (1..4096).contains(code))
        .map_or(Errno::IO, Errno::from_raw_os_error)
}

fn result_of(res: i32) -> Result<u32, Errno> {
    if res < 0 {
        Err(errno_of_res(res))
    } else {
        Ok(res as u32)
    }
}

/// User data at or above this is the driver's own. Handles keep their slot in
/// the high half. A close carries its fd in the low half.
pub(crate) const CLOSING: u64 = (u32::MAX as u64) << 32;
/// User data of the readiness backend mailbox poll.
pub(crate) const MAIL: u64 = u64::MAX;
/// User data of the [`Waker`] descriptor poll. No close carries an fd this high.
pub(crate) const WAKE: u64 = u64::MAX - 1;
/// No queue entry.
pub(crate) const NO_KEY: u64 = u64::MAX;

/// Open `aux`, a stat waits on it with its handle in `Payload::ArenaBuf::extra`.
/// Stat `aux`, it is that stat and has no kernel entry.
const STAT_WAITS: u32 = 1;

const REGIONS: usize = 8;
/// Max wait in drop for the queue to drain.
const DRAIN: Duration = Duration::from_secs(2);
/// Completions reaped per batch.
const HARVEST: usize = 64;
/// Buffers in the provided ring at first. The kernel takes them in turn, so all of them end
/// up in memory.
const RING_START: u16 = 16;
/// Queue slots beyond two per op, for the driver's own entries.
const SPARE_SLOTS: usize = 16;

/// Offset meaning the descriptor's own position.
pub const POSITION: u64 = queue::POSITION;

/// Initial per-descriptor table size.
const FD_ROOM: usize = 8192;

/// O(1) swap-remove of a region span from `span_slots`, keeping moved slot positions in sync.
fn detach_span(ops: &mut Table, span_slots: &mut Vec<u32>, expected_slot: u32, span: Span) {
    let pos = span.pos() as usize;
    if span_slots.get(pos) != Some(&expected_slot) {
        return;
    }
    let slot_index = span_slots.swap_remove(pos);
    debug_assert!(
        ops.slot_span(slot_index).is_none(),
        "slot {slot_index} still holds the span dropped at {pos}"
    );
    if let Some(&moved_slot) = span_slots.get(pos) {
        ops.set_span_pos(moved_slot, pos as u32);
    }
}

/// Whether any active or quarantined region span conflicts with `[at, end)` in `region`.
fn range_conflicts(
    ops: &Table,
    span_slots: &[u32],
    region: u16,
    at: usize,
    end: usize,
    write: bool,
) -> bool {
    if at >= end {
        return false;
    }
    span_slots.iter().any(|&slot_index| {
        let Some(span) = ops.slot_span(slot_index) else {
            return false;
        };
        span.region() == region
            && span.len > 0
            && span.at < end
            && at < span.end()
            && (write || span.writes())
    })
}

/// Half the arena rounded down to a power of two, max `1 << 15`.
/// Zero below 8 buffers. The rest stays for sends.
fn ring_size(count: usize) -> u16 {
    if count < 8 {
        return 0;
    }
    let half = count / 2;
    let n = 1usize << (usize::BITS - 1 - half.leading_zeros());
    n.min(1 << 15) as u16
}

/// None for closed fds, so a stale number is never reused.
fn borrow(owned: &[Option<OwnedFd>], fd: RawFd) -> Option<BorrowedFd<'_>> {
    match owned.get(fd as usize) {
        Some(Some(f)) => Some(f.as_fd()),
        _ => None,
    }
}

fn raw(fd: RawFd) -> Fd {
    Fd::Raw(fd)
}

mod disk;
mod mail;
mod sock;
mod table;
mod turn;

pub use disk::Region;
pub use mail::{Mailbox, Peer};

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
