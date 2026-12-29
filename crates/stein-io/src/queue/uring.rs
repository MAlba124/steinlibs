//! `io_uring` backend. One SQE per operation.

use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::time::Duration;

#[cfg(all(test, sim))]
use crate::sim::shim::IoUring;
#[cfg(not(all(test, sim)))]
use io_uring::IoUring;
use io_uring::types::{Fixed, SubmitArgs, Timespec};
use io_uring::{opcode, squeue, types};
use rustix::fs::{Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use rustix::net::SocketAddrAny;

use super::slot::{Ahead, Behind, Member, PushMode, Side, Slot, State};
use super::{
    BufRingEntry, Cqe, F_BUFFER, F_POSTED, FOREVER, Fd, Groups, Key, MAX_SLOTS, Mem, NONE, Op,
    RingFlags, Setup,
};
use crate::error::IoError;

/// User word of the nops that end a chain.
const OWN: u64 = u64::MAX;
/// Set on the target's key in the user word of a cancel entry. No slot index has it.
const CANCEL: u64 = MAX_SLOTS as u64;
/// Cancels that may miss a read or write in a row with no task work left, see
/// [`Ring::cancel_again`].
const MAX_MISSES: u8 = 3;
/// Result marking a posted value.
const POSTED: i32 = i32::MIN;
/// CQ entries per SQ entry. Multishot posts many.
const CQ_FACTOR: u32 = 4;
/// `FUTEX2_SIZE_U32 | FUTEX2_PRIVATE`.
const FUTEX2_U32_PRIVATE: u32 = 0x02 | 128;
const NOSIGNAL: u32 = libc::MSG_NOSIGNAL as u32;
/// No submission flags.
pub(super) const NO_FLAGS: squeue::Flags = squeue::Flags::empty();
const ACCEPT_FLAGS: i32 = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;

/// What a reap reads and frees, borrowed from the queue.
pub(super) struct Reap<'q> {
    pub(super) slots: &'q mut [Slot],
    pub(super) sides: &'q crate::pinned::Pinned<Side>,
    pub(super) groups: &'q mut Groups,
    pub(super) free: &'q mut u32,
    pub(super) retired: &'q mut u32,
    /// See [`super::Queue`], cancels to ask again join it.
    pub(super) behind: &'q mut u32,
    pub(super) draining: bool,
}

impl Reap<'_> {
    /// A cancel found nothing to stop. Its target waits in a chain or stands in task work,
    /// where no cancel finds it, so ask again.
    #[cold]
    fn cancel_missed(&mut self, key: Key) {
        let Some(slot) = self.slots.get_mut(key.slot() as usize) else {
            return;
        };
        if slot.generation != key.generation() || slot.state != State::Flying {
            return;
        }
        match slot.member {
            Member::Held => slot.member = Member::HeldMissed,
            Member::HeldMissed => {}
            Member::Started { misses } => {
                slot.member = Member::Started {
                    misses: misses.saturating_add(1),
                };
                if slot.behind != Behind::Cancel {
                    slot.behind = Behind::Cancel;
                    *self.behind += 1;
                }
            }
        }
    }

    /// A cancel told a worker to stop. Before Linux 7.3.3 one about to leave its op to a poll
    /// does so all the same, where the next cancel finds it. No limit, as nothing tells how
    /// late the worker is. An op that never polls is left to end, asking until then spins.
    #[cold]
    fn cancel_met_worker(&mut self, key: Key) {
        let Some(slot) = self.flying(key) else {
            return;
        };
        if slot.polls && slot.behind != Behind::Cancel {
            slot.behind = Behind::Cancel;
            *self.behind += 1;
        }
    }

    /// The member before `next` ended, so the kernel starts `next` or fails it.
    #[cold]
    fn start_member(&mut self, next: Key) {
        let Some(slot) = self.slots.get_mut(next.slot() as usize) else {
            return;
        };
        if slot.generation != next.generation() || slot.state != State::Flying {
            return;
        }
        match slot.member {
            Member::Held => slot.member = Member::FIRST,
            Member::HeldMissed => {
                if slot.behind != Behind::Cancel {
                    slot.behind = Behind::Cancel;
                    *self.behind += 1;
                }
                slot.member = Member::FIRST;
            }
            Member::Started { .. } => {}
        }
    }

    /// The kernel started `next` beside members before it that still run.
    fn start_beside(&mut self, next: Key) {
        self.start_member(next);
        if let Some(slot) = self.flying(next)
            && slot.ahead == Ahead::Clear
        {
            slot.ahead = Ahead::Runs;
        }
    }

    fn flying(&mut self, key: Key) -> Option<&mut Slot> {
        let slot = self.slots.get_mut(key.slot() as usize)?;
        (slot.generation == key.generation() && slot.state == State::Flying).then_some(slot)
    }

    /// Member `ended` is freed. `next` follows it, and starts if the kernel held it. With
    /// members before `ended` still running, `next` takes its place behind them.
    #[cold]
    fn member_ended(&mut self, ended: Key, ahead: Ahead, next: Key) {
        if ahead == Ahead::Runs && self.relink(ended, next) {
            return self.start_beside(next);
        }
        self.start_member(next);
        let Some(slot) = self.flying(next) else {
            return;
        };
        let landed = slot.ahead == Ahead::Landed;
        slot.ahead = Ahead::Clear;
        if landed {
            // Its nop goes out again, and the close runs when that one lands.
            slot.behind = Behind::Op;
            *self.behind += 1;
        }
    }

    /// Point the member before `ended` at `next`. False if there is none.
    fn relink(&mut self, ended: Key, next: Key) -> bool {
        let before = self.slots.iter_mut().find(|slot| {
            slot.state == State::Flying
                && slot.wait_next == ended.slot()
                && slot.wait_next_gen == ended.generation()
        });
        let Some(before) = before else { return false };
        (before.wait_next, before.wait_next_gen) = (next.slot(), next.generation());
        true
    }

    /// Submits stopped short of the entries at these places. The kernel ends a chain at the
    /// end of a submit, so a member there starts without waiting for the one before it.
    #[cold]
    fn start_cut(&mut self, cuts: &[u32]) {
        for slot_index in 0..self.slots.len() {
            let slot = &self.slots[slot_index];
            let held = matches!(slot.member, Member::Held | Member::HeldMissed);
            if held && cuts.contains(&slot.retry_next) {
                self.start_beside(Key::new(slot_index as u32, slot.generation));
            }
        }
    }
}

/// Build an entry for a raw or fixed fd, bound to `$f`.
macro_rules! on {
    ($fd:expr, $f:ident => $build:expr) => {
        match $fd {
            Fd::Raw(raw) => {
                let $f = types::Fd(raw);
                $build
            }
            Fd::Fixed(i) => {
                let $f = Fixed(i);
                $build
            }
        }
    };
}

pub(super) struct Ring {
    ring: IoUring,
    pub(super) flags: RingFlags,
    /// Registered buffer slots. `fixed_used` is the taken bitmap.
    fixed: u16,
    fixed_used: u64,
    /// See [`Setup::punt_reads`].
    punt_reads: bool,
    /// A timeout that ran out can keep its chain whole, see [`encode_linked`]. Kernel 5.16,
    /// told by a feature of 5.17.
    pauses: bool,
    /// Entries of the open chain still in the SQ, its tail. A full SQ submits only what
    /// lies before them, so a chain reaches the kernel in one submit.
    chained: u32,
    /// Places in the SQ, all a chain can have.
    entries: u32,
    /// Entries the kernel took so far, wrapping.
    taken: u32,
    /// Places a submit stopped short at, until the next reap looks for a member cut off
    /// there. Empty but under memory pressure or a full SQ.
    cuts: Vec<u32>,
    /// The entry queued last.
    #[cfg(test)]
    last: [u64; 8],
}

impl Ring {
    pub(super) fn new(setup: &Setup, slots: u32) -> Result<Ring, IoError> {
        // Miri stops the program at `io_uring_setup`, so it sees a kernel without the ring.
        if cfg!(miri) {
            return Err(IoError::Kernel(Errno::NOSYS));
        }
        let entries = slots.clamp(8, 4096).next_power_of_two();
        let (ring, flags) = build(setup, entries).map_err(errno_of)?;
        // Requires EXT_ARG (5.11) and RW_CUR_POS (5.6).
        if !ring.params().is_feature_ext_arg() || !ring.params().is_feature_rw_cur_pos() {
            return Err(IoError::Kernel(Errno::NOSYS));
        }
        let pauses = ring.params().is_feature_skip_cqe_on_success();
        let entries = ring.params().sq_entries();
        let mut r = Ring {
            ring,
            pauses,
            flags,
            fixed: 0,
            fixed_used: 0,
            punt_reads: setup.punt_reads,
            chained: 0,
            entries,
            taken: 0,
            cuts: Vec::new(),
            #[cfg(test)]
            last: [0; 8],
        };
        let want = setup.fixed_buffers.min(64);
        if want > 0
            && r.ring
                .submitter()
                .register_buffers_sparse(want as u32)
                .is_ok()
        {
            r.fixed = want;
        }
        Ok(r)
    }

    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: the ring's descriptor lives as long as `self`.
        unsafe { BorrowedFd::borrow_raw(self.ring.as_raw_fd()) }
    }

    /// `side` belongs to a free slot, so nothing else touches it until the completion.
    /// The entry is built once, flags and user data included, and written to the ring.
    /// `mode` picks normal, punted (`IOSQE_ASYNC`), or non-blocking (`RWF_NOWAIT`).
    #[inline(always)]
    pub(super) fn push(
        &mut self,
        op: &Op,
        side: &mut Side,
        key: Key,
        link: bool,
        mode: PushMode,
    ) -> Result<(), IoError> {
        if link {
            return self.push_linked(op, side, key, mode);
        }
        let flags = match mode {
            PushMode::Punted => squeue::Flags::ASYNC,
            PushMode::Nowait => squeue::Flags::empty(),
            PushMode::Normal if self.punt_reads && punted(op) => squeue::Flags::ASYNC,
            PushMode::Normal => squeue::Flags::empty(),
        };
        let rw_flags = if mode == PushMode::Nowait {
            libc::RWF_NOWAIT
        } else {
            0
        };
        // Each hot kind builds its entry in registers and stores it once. One that several
        // kinds share goes through memory, and the ring copy stalls on its narrow stores.
        let tag = |entry: squeue::Entry| entry.user_data(key.0).flags(flags);
        match *op {
            Op::Nop => self.queue(&tag(opcode::Nop::new().build())),
            Op::Read { fd, mem, at } => self.queue(&tag(read(fd, mem, at, rw_flags))),
            Op::Write { fd, mem, at } => self.queue(&tag(write(fd, mem, at))),
            Op::Recv { fd, mem } => self.queue(&tag(
                on!(fd, f => opcode::Recv::new(f, mem.ptr, mem.len).build()),
            )),
            Op::Send { fd, mem } => self.queue(&tag(on!(fd, f => {
                opcode::Send::new(f, mem.ptr, mem.len).flags(NOSIGNAL as i32).build()
            }))),
            _ => self.push_rest(op, side, key, flags, rw_flags),
        }
    }

    /// [`Ring::push`] of the other kinds.
    #[inline(never)]
    fn push_rest(
        &mut self,
        op: &Op,
        side: &mut Side,
        key: Key,
        flags: squeue::Flags,
        rw_flags: i32,
    ) -> Result<(), IoError> {
        let entry = encode(op, side, key, flags, rw_flags)?;
        self.queue(&entry)
    }

    /// [`Ring::push`] of a member linked to the next, see [`encode_linked`].
    #[inline(never)]
    fn push_linked(
        &mut self,
        op: &Op,
        side: &mut Side,
        key: Key,
        mode: PushMode,
    ) -> Result<(), IoError> {
        // None can follow in the last place, see `submit_before_chain`. A submit that ends on
        // `IO_LINK` has a worker start the chain, whose calls fail where a poll would wait.
        let mut flags = match self.chained + 1 < self.entries {
            true => squeue::Flags::IO_LINK,
            false => squeue::Flags::empty(),
        };
        if mode == PushMode::Punted || (mode == PushMode::Normal && self.punt_reads && punted(op)) {
            flags |= squeue::Flags::ASYNC;
        }
        let rw_flags = if mode == PushMode::Nowait {
            libc::RWF_NOWAIT
        } else {
            0
        };
        let entry = encode_linked(op, side, key, flags, rw_flags, self.pauses)?;
        self.queue(&entry)?;
        self.chained += 1;
        Ok(())
    }

    /// The last member of the open chain went in without `IO_LINK`.
    pub(super) fn chain_closed(&mut self) {
        self.chained = 0;
    }

    /// The place of the entry queued last among all so far, wrapping.
    pub(super) fn last_place(&mut self) -> u32 {
        let queued = self.ring.submission().len() as u32;
        self.taken.wrapping_add(queued).wrapping_sub(1)
    }

    /// Count what an enter took and note where it stopped short. Every enter that submits
    /// goes through here.
    fn entered(&mut self, result: std::io::Result<usize>) -> std::io::Result<usize> {
        if let Ok(count @ 1..) = result {
            self.taken = self.taken.wrapping_add(count as u32);
            if !self.ring.submission().is_empty() {
                self.cuts.push(self.taken);
            }
        }
        result
    }

    /// Check ring bookkeeping invariants, for the simulation.
    #[cfg(all(test, sim))]
    pub(super) fn unsound(&mut self) -> Option<String> {
        let queued = self.ring.submission().len();
        if self.chained as usize > queued {
            return Some(format!(
                "ring chained {} exceeds {} queued SQ entries",
                self.chained, queued
            ));
        }
        None
    }

    pub(super) fn cancel(&mut self, key: Key) -> Result<(), IoError> {
        let e = opcode::AsyncCancel::new(key.0)
            .build()
            .user_data(key.0 | CANCEL);
        self.queue(&e)
    }

    /// Ask again after a miss. Not for a read or write no cancel finds, which is at the
    /// device and ends on its own. All else waits in task work, which every enter runs some
    /// of, so misses count only once none is left.
    pub(super) fn cancel_again(&mut self, slot: &mut Slot, key: Key) -> Result<(), IoError> {
        if let Member::Started { misses } = &mut slot.member {
            if self.ring.submission().taskrun() {
                *misses = 0;
            }
            if *misses > MAX_MISSES && matches!(slot.op, Op::Read { .. } | Op::Write { .. }) {
                return Ok(());
            }
        }
        self.cancel(key)
    }

    /// A nop of the queue's own without `IO_LINK`, which ends an open chain. One that fills
    /// the SQ ended with its last member.
    pub(super) fn end_chain(&mut self) -> Result<(), IoError> {
        if self.chained == self.entries {
            self.chained = 0;
            return Ok(());
        }
        let e = opcode::Nop::new().build().user_data(OWN);
        self.queue(&e)?;
        self.chained = 0;
        Ok(())
    }

    /// Forced, as out of line the entry goes through the stack and its reload stalls.
    #[inline(always)]
    fn queue(&mut self, e: &squeue::Entry) -> Result<(), IoError> {
        #[cfg(test)]
        {
            self.last = tests::words(e);
        }
        // SAFETY: entries point at pinned slot headers or `Mem`-vouched memory,
        // both outliving the completion.
        if unsafe { self.ring.submission().push(e) }.is_ok() {
            return Ok(());
        }
        // A copy, as lending the entry itself would keep it on the stack above too.
        self.queue_full(&e.clone())
    }

    /// SQ full, submit to make room and push again. With a chain open only the entries
    /// before it go, since the kernel ends a chain at the end of a submit.
    #[inline(never)]
    fn queue_full(&mut self, entry: &squeue::Entry) -> Result<(), IoError> {
        if self.chained == 0 {
            self.submit_once()?;
        } else {
            self.submit_before_chain()?;
        }
        // SAFETY: as in `queue`.
        unsafe { self.ring.submission().push(entry) }.map_err(|_| IoError::OpsFull)
    }

    /// Submit the entries ahead of the open chain. [`IoError::OpsFull`] when the chain alone
    /// fills the SQ, so its next member is refused rather than cut off.
    fn submit_before_chain(&mut self) -> Result<(), IoError> {
        loop {
            let queued = self.ring.submission().len();
            // The kernel takes from the head and the chain is the tail.
            let ahead = queued.saturating_sub(self.chained as usize);
            if ahead == 0 {
                if self.ring.submission().is_full() {
                    return Err(IoError::OpsFull);
                }
                return Ok(());
            }
            // SAFETY: a submit of `ahead` queued entries, no wait, no flags and no argument.
            let res = unsafe {
                self.ring
                    .submitter()
                    .enter::<libc::sigset_t>(ahead as u32, 0, 0, None)
            };
            match self.entered(res) {
                Ok(_) => return Ok(()),
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => continue,
                Err(err) => return Err(errno_of(err)),
            }
        }
    }

    /// Single non-waiting submit, retrying on `EINTR`.
    fn submit_once(&mut self) -> Result<usize, IoError> {
        retry_submit_intr(self, Ring::submit_entered)
    }

    fn submit_entered(&mut self) -> std::io::Result<usize> {
        let result = self.ring.submit();
        self.entered(result)
    }

    /// Submit all queued entries, retrying on `EINTR`, and again if deferred task work is pending.
    pub(super) fn submit(&mut self) -> Result<(), IoError> {
        drain_sq(
            self,
            Ring::submit_entered,
            |ring| ring.ring.submission().is_empty(),
            |ring| ring.ring.submission().taskrun(),
        )
    }

    /// Submit queued entries, allowing `EBUSY` or `EAGAIN` when completions are ready to reap.
    fn submit_or_reap(&mut self) -> Result<(), IoError> {
        match self.submit() {
            Ok(()) => Ok(()),
            Err(IoError::Kernel(Errno::BUSY | Errno::AGAIN))
                if !self.ring.completion().is_empty() =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn unsubmitted(&mut self) -> bool {
        !self.ring.submission().is_empty()
    }

    pub(super) fn overflow(&mut self) -> u32 {
        self.ring.completion().overflow()
    }

    pub(super) fn backlog(&mut self) -> bool {
        self.ring.submission().cq_overflow()
    }

    pub(super) fn wait(&mut self, timeout: Option<Duration>) -> Result<(), IoError> {
        // A wait for one with no time left would still arm a timer and sleep until it fires.
        if !self.ring.completion().is_empty() || timeout == Some(Duration::ZERO) {
            return self.submit_or_reap();
        }
        let waited = match timeout {
            Some(duration) => {
                let timespec = Timespec::from(duration.min(FOREVER));
                let args = SubmitArgs::new().timespec(&timespec);
                self.ring.submitter().submit_with_args(1, &args)
            }
            None => self.ring.submit_and_wait(1),
        };
        let waited = self.entered(waited);
        finish_wait(
            self,
            waited,
            |ring| ring.ring.submission().is_empty(),
            |ring| ring.ring.completion().is_empty(),
            |ring| ring.submit_or_reap(),
        )
    }

    pub(super) fn pending(&mut self) -> bool {
        if !matches!(self.flags, RingFlags::Deferred | RingFlags::Coop) {
            return true;
        }
        let sq = self.ring.submission();
        if !sq.is_empty() || sq.taskrun() || sq.cq_overflow() {
            return true;
        }
        drop(sq);
        !self.ring.completion().is_empty()
    }

    pub(super) fn ready(&mut self) -> bool {
        !self.ring.completion().is_empty()
    }

    /// Fill `out`, freeing slots on final completions. Returns (written, freed).
    pub(super) fn reap(&mut self, at: &mut Reap<'_>, out: &mut [Cqe]) -> (usize, u32) {
        let (mut n, mut freed) = (0, 0);
        // Before any completion, so a cancel that missed finds its target started.
        if !self.cuts.is_empty() {
            at.start_cut(&self.cuts);
            self.cuts.clear();
        }
        let mut cq = self.ring.completion();
        while n < out.len() {
            let Some(e) = cq.next() else { break };
            let (ud, res, flags) = (e.user_data(), e.result(), e.flags());
            if res == POSTED {
                out[n] = Cqe {
                    user: ud,
                    res: 0,
                    flags: F_POSTED,
                    addr: None,
                };
                n += 1;
                continue;
            }
            if ud & CANCEL != 0 {
                let key = Key(ud & !CANCEL);
                match -res {
                    _ if ud == OWN => {}
                    libc::ENOENT => at.cancel_missed(key),
                    libc::EALREADY => at.cancel_met_worker(key),
                    _ => {}
                }
                continue;
            }
            let key = Key(ud);
            let i = key.slot() as usize;
            let Some(s) = at.slots.get_mut(i) else {
                continue;
            };
            if s.generation != key.generation() || s.state != State::Flying {
                continue;
            }
            if s.after_chain && s.ahead != Ahead::Clear {
                s.ahead = Ahead::Landed;
                let (next, next_gen) = (s.wait_next, s.wait_next_gen);
                if next != NONE {
                    at.start_beside(Key::new(next, next_gen));
                }
                continue;
            }
            let more = io_uring::cqueue::more(flags);
            let res = if s.after_chain {
                // The chain ended, so the close the nop stood for runs now.
                super::close_after(&s.op);
                0
            } else if s.void {
                -libc::ECANCELED
            } else {
                res
            };
            if flags & F_BUFFER != 0 {
                at.groups.handed_back(&s.op, (flags >> 16) as u16);
            }
            let addr = if more {
                None
            } else {
                // SAFETY: a final completion, so the kernel is done with the side.
                super::slot::peer(&s.op, unsafe { &*at.sides.at(i) }, res)
            };
            out[n] = Cqe {
                user: s.user,
                res,
                flags,
                addr,
            };
            n += 1;
            if at.draining {
                super::orphan(&s.op, res);
            }
            if more {
                continue;
            }
            // A close is done with its fd whatever `res` says, see `Queue::close`.
            at.groups.ended(&s.op);
            let next = s.wait_next;
            let next_gen = s.wait_next_gen;
            let ahead = s.ahead;
            super::free_slot(at.slots, at.free, at.retired, at.behind, key.slot());
            freed += 1;
            if next != NONE {
                at.member_ended(key, ahead, Key::new(next, next_gen));
            }
        }
        (n, freed)
    }

    /// Register `len` bytes at `base` as a fixed buffer, or `u16::MAX`. Max 1 GiB.
    pub(super) fn fix(&mut self, base: *mut u8, len: usize) -> u16 {
        let Some(at) = (0..self.fixed).find(|i| self.fixed_used & (1 << i) == 0) else {
            return u16::MAX;
        };
        if len > 1 << 30 {
            return u16::MAX;
        }
        let iov = libc::iovec {
            iov_base: base.cast(),
            iov_len: len,
        };
        // SAFETY: the region is valid until unregistered or the ring closes.
        match unsafe {
            self.ring
                .submitter()
                .register_buffers_update(at as u32, &[iov], None)
        } {
            Ok(_) => {
                self.fixed_used |= 1 << at;
                at
            }
            Err(_) => u16::MAX,
        }
    }

    pub(super) fn unfix(&mut self, at: u16) {
        if at >= self.fixed {
            return;
        }
        let none = libc::iovec {
            iov_base: core::ptr::null_mut(),
            iov_len: 0,
        };
        // SAFETY: an empty entry clears the slot.
        let _ = unsafe {
            self.ring
                .submitter()
                .register_buffers_update(at as u32, &[none], None)
        };
        self.fixed_used &= !(1 << at);
    }

    pub(super) fn add_group(
        &mut self,
        ring: *mut BufRingEntry,
        entries: u16,
        bgid: u16,
    ) -> Result<(), IoError> {
        // SAFETY: runtime page aligned and `entries` zeroed records, checked by
        // `Queue::add_group` or vouched for by its caller. It stays valid while an op can
        // take from it, by queue ownership for its ring pages or by `add_group`'s contract.
        unsafe {
            self.ring
                .submitter()
                .register_buf_ring_with_flags(ring as u64, entries, bgid, 0)
        }
        .map_err(errno_of)
    }

    pub(super) fn remove_group(&mut self, bgid: u16) -> Result<(), IoError> {
        self.ring
            .submitter()
            .unregister_buf_ring(bgid)
            .map_err(errno_of)
    }

    pub(super) fn register_files(&mut self, n: u32) -> Result<(), IoError> {
        self.ring
            .submitter()
            .register_files_sparse(n)
            .map_err(errno_of)
    }

    pub(super) fn set_file(&mut self, index: u32, fd: RawFd) -> Result<(), IoError> {
        self.ring
            .submitter()
            .register_files_update(index, &[fd])
            .map(drop)
            .map_err(errno_of)
    }
}

/// Build the best ring the kernel accepts, falling back from deferred to coop to plain.
fn build(setup: &Setup, entries: u32) -> std::io::Result<(IoUring, RingFlags)> {
    let cq = entries.saturating_mul(CQ_FACTOR);
    if setup.single_issuer {
        let mut b = IoUring::builder();
        b.setup_single_issuer()
            .setup_defer_taskrun()
            .setup_taskrun_flag()
            .setup_cqsize(cq)
            .setup_submit_all();
        if let Ok(r) = b.build(entries) {
            return Ok((r, RingFlags::Deferred));
        }
    }
    let mut b = IoUring::builder();
    b.setup_coop_taskrun()
        .setup_taskrun_flag()
        .setup_cqsize(cq)
        .setup_submit_all();
    if let Ok(r) = b.build(entries) {
        return Ok((r, RingFlags::Coop));
    }
    let mut b = IoUring::builder();
    b.setup_cqsize(cq);
    b.build(entries).map(|r| (r, RingFlags::Plain))
}

/// Whether a read gets `IOSQE_ASYNC` under [`Setup::punt_reads`], a positioned one.
#[inline]
fn punted(op: &Op) -> bool {
    matches!(*op, Op::Read { at, .. } if at != super::POSITION)
}

/// Whether a worker may leave `op` to a poll, a poll itself or by `pollin` and `pollout` of the
/// kernel's `io_issue_defs`. A regular file or block device has no poll.
pub(super) fn polls(op: &Op) -> bool {
    if let Op::Read { fd, .. } | Op::Write { fd, .. } = op {
        return match fd {
            Fd::Raw(raw) => !on_disk(*raw),
            Fd::Fixed(_) => true,
        };
    }
    matches!(
        op,
        Op::Recv { .. }
            | Op::RecvAll { .. }
            | Op::RecvFrom { .. }
            | Op::RecvMulti { .. }
            | Op::RecvMsgMulti { .. }
            | Op::Send { .. }
            | Op::SendTo { .. }
            | Op::SendMsg { .. }
            | Op::Accept { .. }
            | Op::Connect { .. }
            | Op::Poll { .. }
    )
}

/// A regular file or block device, by what is known of it without asking a file server.
fn on_disk(fd: RawFd) -> bool {
    #[cfg(all(test, sim))]
    use crate::sim::shim::rx as rustix;
    use rustix::fs::{AtFlags, FileType, StatxFlags, statx};
    if fd < 0 {
        return false;
    }
    // SAFETY: only for this call, which fails on a number that is closed.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let flags = AtFlags::EMPTY_PATH | AtFlags::STATX_DONT_SYNC;
    statx(fd, c"", flags, StatxFlags::TYPE).is_ok_and(|stat| {
        let kind = FileType::from_raw_mode(stat.stx_mode.into());
        matches!(kind, FileType::RegularFile | FileType::BlockDevice)
    })
}

/// Whether a worker that takes `op` over from the member before it calls it as a blocking
/// one, which a non blocking descriptor answers with `EAGAIN` or `EINPROGRESS`. With
/// `IOSQE_ASYNC` of its own it polls first, see `io_wq_submit_work`. A stream reads at zero
/// as at its position.
#[inline]
pub(super) fn polls_if_punted(op: &Op) -> bool {
    matches!(
        *op,
        Op::Accept { .. }
            | Op::Connect { .. }
            | Op::Read {
                at: 0 | super::POSITION,
                ..
            }
    )
}

/// The entry for `op` tagged `key`, with `flags` and read `rw_flags`. Headers the kernel reads
/// go into the slot's side. Inlined so the entry is built in place once and written to the ring.
#[inline]
pub(super) fn encode(
    op: &Op,
    side: &mut Side,
    key: Key,
    flags: squeue::Flags,
    rw_flags: i32,
) -> Result<squeue::Entry, IoError> {
    let e = match *op {
        Op::Nop => opcode::Nop::new().build(),
        Op::Read { fd, mem, at } => read(fd, mem, at, rw_flags),
        Op::Write { fd, mem, at } => write(fd, mem, at),
        Op::Recv { fd, mem } => on!(fd, f => opcode::Recv::new(f, mem.ptr, mem.len).build()),
        Op::RecvMulti { fd, group } => on!(fd, f => opcode::RecvMulti::new(f, group.0).build()),
        Op::Send { fd, mem } => {
            on!(fd, f => opcode::Send::new(f, mem.ptr, mem.len).flags(NOSIGNAL as i32).build())
        }
        Op::SendTo { fd, mem, to } => {
            // First, as it borrows the side whole and `message` points into it.
            side.namelen = name(side, to);
            message(side, mem, Mem::EMPTY);
            side.hdr.msg_name =
                (&mut side.name as *mut rustix::net::addr::SocketAddrStorage).cast();
            side.hdr.msg_namelen = side.namelen;
            let hdr: *const libc::msghdr = &side.hdr;
            on!(fd, f => opcode::SendMsg::new(f, hdr).flags(NOSIGNAL).build())
        }
        Op::RecvFrom { fd, mem } => {
            message(side, mem, Mem::EMPTY);
            side.hdr.msg_name =
                (&mut side.name as *mut rustix::net::addr::SocketAddrStorage).cast();
            side.hdr.msg_namelen = super::ADDR_LEN as libc::socklen_t;
            let hdr: *mut libc::msghdr = &mut side.hdr;
            on!(fd, f => opcode::RecvMsg::new(f, hdr).build())
        }
        Op::RecvAll { fd, mem } => {
            on!(fd, f => opcode::Recv::new(f, mem.ptr, mem.len).flags(libc::MSG_WAITALL).build())
        }
        Op::RecvMsgMulti {
            fd,
            group,
            name,
            control,
        } => {
            message(side, Mem::EMPTY, Mem::EMPTY);
            (side.hdr.msg_iov, side.hdr.msg_iovlen) = (core::ptr::null_mut(), 0);
            side.hdr.msg_namelen = if name {
                super::ADDR_LEN as libc::socklen_t
            } else {
                0
            };
            side.hdr.msg_controllen = control as _;
            let hdr: *const libc::msghdr = &side.hdr;
            on!(fd, f => opcode::RecvMsgMulti::new(f, hdr, group.0).build())
        }
        Op::SendMsg {
            fd,
            mem,
            control,
            to,
        } => {
            // First, as in `SendTo`.
            if let Some(to) = to {
                side.namelen = name(side, to);
            }
            message(side, mem, Mem::EMPTY);
            if to.is_some() {
                side.hdr.msg_name =
                    (&mut side.name as *mut rustix::net::addr::SocketAddrStorage).cast();
                side.hdr.msg_namelen = side.namelen;
            }
            side.hdr.msg_control = control.ptr.cast();
            side.hdr.msg_controllen = control.len as _;
            let hdr: *const libc::msghdr = &side.hdr;
            on!(fd, f => opcode::SendMsg::new(f, hdr).flags(NOSIGNAL).build())
        }
        Op::Accept { fd, multi: false } => {
            side.namelen = super::ADDR_LEN as libc::socklen_t;
            let addr: *mut libc::sockaddr =
                (&mut side.name as *mut rustix::net::addr::SocketAddrStorage).cast();
            let len: *mut libc::socklen_t = &mut side.namelen;
            on!(fd, f => opcode::Accept::new(f, addr, len).flags(ACCEPT_FLAGS).build())
        }
        Op::Accept { fd, multi: true } => {
            on!(fd, f => opcode::AcceptMulti::new(f).flags(ACCEPT_FLAGS).build())
        }
        Op::Connect { fd, to } => {
            let len = name(side, to);
            let addr: *const libc::sockaddr =
                (&side.name as *const rustix::net::addr::SocketAddrStorage).cast();
            on!(fd, f => opcode::Connect::new(f, addr, len).build())
        }
        Op::Poll { fd, events, multi } => {
            on!(fd, f => opcode::PollAdd::new(f, events).multi(multi).build())
        }
        _ => return encode_file(op, side, key, flags),
    };
    Ok(e.user_data(key.0).flags(flags))
}

/// [`encode`] of an entry that carries `IO_LINK`. A send waits for all its bytes, so a
/// short one on a stream fails the link and the next send cannot start before the rest.
/// A datagram or `SEQPACKET` send is whole or fails, so the flag changes nothing there. A
/// timeout that ran out fails the link too, unless the kernel `pauses`.
fn encode_linked(
    op: &Op,
    side: &mut Side,
    key: Key,
    flags: squeue::Flags,
    rw_flags: i32,
    pauses: bool,
) -> Result<squeue::Entry, IoError> {
    let e = match *op {
        Op::Send { fd, mem } => {
            let send = NOSIGNAL as i32 | libc::MSG_WAITALL;
            on!(fd, f => opcode::Send::new(f, mem.ptr, mem.len).flags(send).build())
        }
        Op::Timeout { after } if pauses => timeout(side, after)
            .flags(types::TimeoutFlags::ETIME_SUCCESS)
            .build(),
        _ => return encode(op, side, key, flags, rw_flags),
    };
    Ok(e.user_data(key.0).flags(flags))
}

/// The colder kinds of [`encode`], out of line.
#[inline(never)]
fn encode_file(
    op: &Op,
    side: &mut Side,
    key: Key,
    flags: squeue::Flags,
) -> Result<squeue::Entry, IoError> {
    let e = match *op {
        Op::Close { fd } => opcode::Close::new(types::Fd(fd.raw())).build(),
        Op::Fallocate { fd, at, len } => {
            on!(fd, f => opcode::Fallocate::new(f, len).offset(at).build())
        }
        Op::Truncate { fd, len } => on!(fd, f => opcode::Ftruncate::new(f, len).build()),
        Op::Splice { from, at, to, len } => {
            let off = if at == super::POSITION { -1 } else { at as i64 };
            match (from, to) {
                (Fd::Raw(a), Fd::Raw(b)) => {
                    opcode::Splice::new(types::Fd(a), off, types::Fd(b), -1, len).build()
                }
                _ => return Err(IoError::Unsupported),
            }
        }
        Op::SetSockOpt { fd, opt } => on!(fd, f => {
            let (value, len) = (opt.value.ptr.cast(), opt.value.len);
            opcode::SetSockOpt::new(f, opt.level, opt.name, value, len).build()
        }),
        Op::Fsync { fd, data_only } => {
            let how = if data_only {
                types::FsyncFlags::DATASYNC
            } else {
                types::FsyncFlags::empty()
            };
            on!(fd, f => opcode::Fsync::new(f).flags(how).build())
        }
        Op::SyncFileRange {
            fd,
            at,
            len,
            flags: how,
        } => on!(fd, f => opcode::SyncFileRange::new(f, len).offset(at).flags(how).build()),
        Op::Fadvise {
            fd,
            at,
            len,
            advice,
        } => on!(fd, f => {
            opcode::Fadvise::new(f, len as libc::off_t, advice).offset(at).build()
        }),
        Op::Timeout { after } => timeout(side, after).build(),
        Op::FutexWait { word, value } => opcode::FutexWait::new(
            word.ptr.cast::<u32>(),
            value as u64,
            libc::FUTEX_BITSET_MATCH_ANY as u32 as u64,
            FUTEX2_U32_PRIVATE,
        )
        .build(),
        Op::Post { ring, value } => {
            opcode::MsgRingData::new(types::Fd(ring.0), POSTED, value, None).build()
        }
        _ => return encode_path(op, side, key, flags),
    };
    Ok(e.user_data(key.0).flags(flags))
}

fn timeout(side: &mut Side, after: core::time::Duration) -> opcode::Timeout {
    // Clamped as on `epoll`, past it the kernel reads a negative second.
    side.ts = Timespec::from(after.min(FOREVER));
    let ts: *const Timespec = &side.ts;
    opcode::Timeout::new(ts)
}

/// Ops naming paths, read by the kernel as C strings.
fn encode_path(
    op: &Op,
    side: &mut Side,
    key: Key,
    flags: squeue::Flags,
) -> Result<squeue::Entry, IoError> {
    let cstr = |m: Mem| -> *const libc::c_char {
        if m.len == 0 {
            c"".as_ptr()
        } else {
            m.ptr.cast()
        }
    };
    let e = match *op {
        Op::Open {
            dir,
            path,
            flags: open,
            mode,
        } => opcode::OpenAt::new(types::Fd(dir), cstr(path))
            .flags(super::wide_open(open).bits() as i32)
            .mode(mode.bits())
            .build(),
        Op::Open2 {
            dir,
            path,
            flags: open,
            mode,
            resolve,
        } => {
            // The kernel copies it at submission, the side outlives that.
            side.how = open_how(super::wide_open(open), mode, resolve);
            let how: *const types::OpenHow = &side.how;
            opcode::OpenAt2::new(types::Fd(dir), cstr(path), how).build()
        }
        Op::Statx {
            dir,
            path,
            out,
            follow,
        } => {
            let at = super::statx_flags(path.len == 0, follow);
            opcode::Statx::new(types::Fd(dir), cstr(path), out.ptr.cast())
                .flags(at)
                .mask(super::STATX_MASK)
                .build()
        }
        Op::Rename {
            from_dir,
            from,
            to_dir,
            to,
        } => opcode::RenameAt::new(types::Fd(from_dir), cstr(from), types::Fd(to_dir), cstr(to))
            .build(),
        Op::Unlink { dir, path, rmdir } => {
            let at = if rmdir { libc::AT_REMOVEDIR } else { 0 };
            opcode::UnlinkAt::new(types::Fd(dir), cstr(path))
                .flags(at)
                .build()
        }
        Op::Mkdir { dir, path, mode } => opcode::MkDirAt::new(types::Fd(dir), cstr(path))
            .mode(mode.bits() as libc::mode_t)
            .build(),
        _ => return Err(IoError::Unsupported),
    };
    Ok(e.user_data(key.0).flags(flags))
}

fn open_how(flags: OFlags, mode: Mode, resolve: ResolveFlags) -> types::OpenHow {
    types::OpenHow::new()
        .flags(flags.bits() as u64)
        .mode(mode.bits() as u64)
        .resolve(resolve.bits())
}

fn read(fd: Fd, mem: Mem, at: u64, rw_flags: i32) -> squeue::Entry {
    match mem.fixed() {
        Some(index) => on!(fd, target => {
            opcode::ReadFixed::new(target, mem.ptr, mem.len, index)
                .offset(at)
                .rw_flags(rw_flags)
                .build()
        }),
        None => on!(fd, target => {
            opcode::Read::new(target, mem.ptr, mem.len)
                .offset(at)
                .rw_flags(rw_flags)
                .build()
        }),
    }
}

fn write(fd: Fd, mem: Mem, at: u64) -> squeue::Entry {
    match mem.fixed() {
        Some(i) => on!(fd, f => opcode::WriteFixed::new(f, mem.ptr, mem.len, i).offset(at).build()),
        None => on!(fd, f => opcode::Write::new(f, mem.ptr, mem.len).offset(at).build()),
    }
}

/// A msghdr over one buffer, with `name` as the address room.
fn message(side: &mut super::slot::Side, mem: Mem, name: Mem) {
    // SAFETY: a header of integers and pointers, all zeros is a value.
    side.hdr = unsafe { core::mem::zeroed() };
    side.iov = libc::iovec {
        iov_base: mem.ptr.cast(),
        iov_len: mem.len as usize,
    };
    side.hdr.msg_iov = &mut side.iov;
    side.hdr.msg_iovlen = 1;
    side.hdr.msg_name = name.ptr.cast();
    side.hdr.msg_namelen = name.len as libc::socklen_t;
}

/// Write `to` into the slot's address room. Returns its length.
fn name(side: &mut super::slot::Side, to: std::net::SocketAddr) -> libc::socklen_t {
    let any = SocketAddrAny::from(to);
    let len = any.addr_len() as usize;
    // SAFETY: `len` bytes of `any` are initialised and fit the storage.
    unsafe {
        core::ptr::copy_nonoverlapping(
            any.as_ptr().cast::<u8>(),
            &mut side.name as *mut _ as *mut u8,
            len,
        );
    }
    len as libc::socklen_t
}

fn errno_of(err: std::io::Error) -> IoError {
    let code = err
        .raw_os_error()
        .filter(|code| (1..4096).contains(code))
        .unwrap_or(libc::EIO);
    IoError::Kernel(Errno::from_raw_os_error(code))
}

/// Retry a non-waiting submit on `EINTR`, propagating all other errors.
#[inline]
fn retry_submit_intr<Context>(
    context: &mut Context,
    mut submit_fn: impl FnMut(&mut Context) -> std::io::Result<usize>,
) -> Result<usize, IoError> {
    loop {
        match submit_fn(context) {
            Ok(submitted) => return Ok(submitted),
            Err(err) if err.raw_os_error() == Some(libc::EINTR) => continue,
            Err(err) => return Err(errno_of(err)),
        }
    }
}

/// Submit until the SQ drains, returning `EAGAIN` on zero progress,
/// then flush deferred task work once if pending.
#[inline]
fn drain_sq<Context>(
    context: &mut Context,
    mut submit_fn: impl FnMut(&mut Context) -> std::io::Result<usize>,
    mut sq_empty: impl FnMut(&mut Context) -> bool,
    mut taskrun: impl FnMut(&mut Context) -> bool,
) -> Result<(), IoError> {
    loop {
        let submitted = retry_submit_intr(context, &mut submit_fn)?;
        if sq_empty(context) {
            break;
        }
        if submitted == 0 {
            return Err(IoError::Kernel(Errno::AGAIN));
        }
    }
    if taskrun(context) {
        retry_submit_intr(context, &mut submit_fn)?;
    }
    Ok(())
}

/// Handle a blocking `io_uring_enter` result without leaving unsubmitted SQEs
/// or spinning when the CQ is empty.
#[inline]
fn finish_wait<Context>(
    context: &mut Context,
    waited: std::io::Result<usize>,
    mut sq_empty: impl FnMut(&mut Context) -> bool,
    mut cq_empty: impl FnMut(&mut Context) -> bool,
    mut submit_or_reap: impl FnMut(&mut Context) -> Result<(), IoError>,
) -> Result<(), IoError> {
    match waited {
        Ok(_) => {
            if !sq_empty(context) {
                return submit_or_reap(context);
            }
            Ok(())
        }
        Err(err) if matches!(err.raw_os_error(), Some(libc::ETIME | libc::EINTR)) => {
            if !sq_empty(context) {
                return submit_or_reap(context);
            }
            Ok(())
        }
        Err(err)
            if matches!(err.raw_os_error(), Some(libc::EBUSY | libc::EAGAIN))
                && !cq_empty(context) =>
        {
            Ok(())
        }
        Err(err) => Err(errno_of(err)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// `struct io_uring_sqe` as integers.
    pub(super) fn words(entry: &squeue::Entry) -> [u64; 8] {
        const _: () = assert!(size_of::<squeue::Entry>() == 64);
        // SAFETY: 64 bytes of integers.
        unsafe { (&raw const *entry).cast::<[u64; 8]>().read_unaligned() }
    }

    /// `Ring::push` builds the hot kinds itself, `encode` builds them for a chain.
    #[test]
    fn a_hot_push_queues_what_encode_builds() {
        let at_byte = |addr: usize, fixed: u16| Mem {
            ptr: core::ptr::without_provenance_mut(addr),
            len: 77,
            fixed,
            tag: 0,
        };
        let mut ops = vec![Op::Nop];
        for fd in [Fd::Raw(5), Fd::Fixed(3)] {
            for mem in [at_byte(0x1000, u16::MAX), at_byte(0x2000, 2)] {
                for at in [0, 9, crate::queue::POSITION] {
                    ops.push(Op::Read { fd, mem, at });
                    ops.push(Op::Write { fd, mem, at });
                }
                ops.push(Op::Recv { fd, mem });
                ops.push(Op::Send { fd, mem });
            }
        }
        let key = Key(0x1234_5678_9abc);
        for punt_reads in [false, true] {
            let setup = Setup {
                punt_reads,
                ..Setup::new(crate::queue::Want::Uring)
            };
            // Never submitted, the addresses are made up.
            let mut ring = Ring::new(&setup, 256).expect("a ring");
            for op in &ops {
                let positioned = matches!(op, Op::Read { at: 0 | 9, .. });
                for (mode, punt, rw_flags) in [
                    (PushMode::Normal, punt_reads && positioned, 0),
                    (PushMode::Punted, true, 0),
                    (PushMode::Nowait, false, libc::RWF_NOWAIT),
                ] {
                    let flags = if punt {
                        squeue::Flags::ASYNC
                    } else {
                        squeue::Flags::empty()
                    };
                    let mut side = Side::new();
                    ring.push(op, &mut side, key, false, mode).expect("push");
                    let want = encode(op, &mut side, key, flags, rw_flags).expect("encode");
                    assert_eq!(ring.last, words(&want), "{op:?} {mode:?} {punt_reads}");
                }
            }
        }
    }

    struct FakeSubmit {
        queued: usize,
        taskrun: bool,
        calls: usize,
        outcomes: std::collections::VecDeque<std::io::Result<usize>>,
    }

    impl FakeSubmit {
        fn new(queued: usize, taskrun: bool, outcomes: Vec<std::io::Result<usize>>) -> Self {
            Self {
                queued,
                taskrun,
                calls: 0,
                outcomes: outcomes.into(),
            }
        }

        fn step(&mut self) -> std::io::Result<usize> {
            self.calls += 1;
            let outcome = self.outcomes.pop_front().unwrap_or(Ok(0));
            if let Ok(submitted) = outcome {
                if self.queued == 0 {
                    self.taskrun = false;
                }
                self.queued = self.queued.saturating_sub(submitted);
            }
            outcome
        }
    }

    #[test]
    fn submit_retries_eintr_until_sq_drains() {
        let mut fake = FakeSubmit::new(
            3,
            false,
            vec![
                Err(std::io::Error::from_raw_os_error(libc::EINTR)),
                Err(std::io::Error::from_raw_os_error(libc::EINTR)),
                Ok(3),
            ],
        );
        let result = drain_sq(
            &mut fake,
            FakeSubmit::step,
            |state| state.queued == 0,
            |state| state.taskrun,
        );
        assert!(result.is_ok());
        assert_eq!(fake.calls, 3);
        assert_eq!(fake.queued, 0);
    }

    #[test]
    fn submit_propagates_ebusy_and_eagain_without_swallowing() {
        for (raw_err, expected) in [(libc::EBUSY, Errno::BUSY), (libc::EAGAIN, Errno::AGAIN)] {
            let mut fake = FakeSubmit::new(
                2,
                false,
                vec![Err(std::io::Error::from_raw_os_error(raw_err))],
            );
            let result = drain_sq(
                &mut fake,
                FakeSubmit::step,
                |state| state.queued == 0,
                |state| state.taskrun,
            );
            assert!(matches!(result, Err(IoError::Kernel(errno)) if errno == expected));
            assert_eq!(fake.calls, 1);
            assert_eq!(fake.queued, 2);
        }
    }

    #[test]
    fn submit_zero_progress_returns_eagain_instead_of_spinning() {
        let mut fake = FakeSubmit::new(2, false, vec![Ok(0), Ok(0)]);
        let result = drain_sq(
            &mut fake,
            FakeSubmit::step,
            |state| state.queued == 0,
            |state| state.taskrun,
        );
        assert!(matches!(result, Err(IoError::Kernel(Errno::AGAIN))));
        assert_eq!(fake.calls, 1);
        assert_eq!(fake.queued, 2);
    }

    #[test]
    fn submit_partial_drain_and_taskrun_retry_eintr() {
        let mut fake = FakeSubmit::new(
            5,
            true,
            vec![
                Ok(2),
                Err(std::io::Error::from_raw_os_error(libc::EINTR)),
                Ok(3),
                Err(std::io::Error::from_raw_os_error(libc::EINTR)),
                Ok(0),
            ],
        );
        let result = drain_sq(
            &mut fake,
            FakeSubmit::step,
            |state| state.queued == 0,
            |state| state.taskrun,
        );
        assert!(result.is_ok());
        assert_eq!(fake.calls, 5);
        assert_eq!(fake.queued, 0);
        assert!(!fake.taskrun);
    }

    #[test]
    fn wait_eintr_flushes_only_when_sq_still_has_entries() {
        struct WaitState {
            sq_empty: bool,
            cq_empty: bool,
            flushed: usize,
        }

        let mut pending = WaitState {
            sq_empty: false,
            cq_empty: true,
            flushed: 0,
        };
        let result = finish_wait(
            &mut pending,
            Err(std::io::Error::from_raw_os_error(libc::EINTR)),
            |state| state.sq_empty,
            |state| state.cq_empty,
            |state| {
                state.flushed += 1;
                state.sq_empty = true;
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(pending.flushed, 1);
        assert!(pending.sq_empty);

        let mut submitted = WaitState {
            sq_empty: true,
            cq_empty: true,
            flushed: 0,
        };
        let result = finish_wait(
            &mut submitted,
            Err(std::io::Error::from_raw_os_error(libc::EINTR)),
            |state| state.sq_empty,
            |state| state.cq_empty,
            |state| {
                state.flushed += 1;
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(submitted.flushed, 0);
    }

    #[test]
    fn wait_backpressure_allows_reap_only_when_cq_non_empty() {
        for (raw_err, expected) in [(libc::EBUSY, Errno::BUSY), (libc::EAGAIN, Errno::AGAIN)] {
            let mut ready = false;
            let ok_result = finish_wait(
                &mut ready,
                Err(std::io::Error::from_raw_os_error(raw_err)),
                |_| true,
                |cq_empty| *cq_empty,
                |_| Ok(()),
            );
            assert!(ok_result.is_ok());

            let mut empty = true;
            let err_result = finish_wait(
                &mut empty,
                Err(std::io::Error::from_raw_os_error(raw_err)),
                |_| true,
                |cq_empty| *cq_empty,
                |_| Ok(()),
            );
            assert!(matches!(err_result, Err(IoError::Kernel(errno)) if errno == expected));
        }
    }

    #[test]
    fn wait_propagates_fatal_errors_and_accepts_etime() {
        let mut ignored = ();
        let etime_result = finish_wait(
            &mut ignored,
            Err(std::io::Error::from_raw_os_error(libc::ETIME)),
            |_| true,
            |_| true,
            |_| Ok(()),
        );
        assert!(etime_result.is_ok());

        let fatal_result = finish_wait(
            &mut ignored,
            Err(std::io::Error::from_raw_os_error(libc::EBADF)),
            |_| true,
            |_| false,
            |_| Ok(()),
        );
        assert!(matches!(fatal_result, Err(IoError::Kernel(Errno::BADF))));
    }

    #[test]
    fn start_member_ignores_stale_generation_on_reused_slot() {
        let mut slots = [Slot::new(), Slot::new()];
        slots[1].state = State::Flying;
        slots[1].generation = 2;
        slots[1].member = Member::HeldMissed;
        slots[1].behind = Behind::None;

        // SAFETY: zero-length view is never dereferenced by `start_member`.
        let sides = unsafe { crate::pinned::Pinned::view(core::ptr::NonNull::dangling(), 0) };
        let mut groups = super::super::Groups::empty();
        let mut free = NONE;
        let mut retired = 0u32;
        let mut behind = 0u32;

        let mut reap = Reap {
            slots: &mut slots,
            sides: &sides,
            groups: &mut groups,
            free: &mut free,
            retired: &mut retired,
            behind: &mut behind,
            draining: false,
        };

        // Stale link from a split chain must not promote or queue cancel on the reused slot.
        reap.start_member(Key::new(1, 1));
        assert_eq!(reap.slots[1].member, Member::HeldMissed);
        assert_eq!(reap.slots[1].behind, Behind::None);
        assert_eq!(*reap.behind, 0);

        // Matching generation promotes `HeldMissed` and schedules the cancel retry.
        reap.start_member(Key::new(1, 2));
        assert_eq!(reap.slots[1].member, Member::FIRST);
        assert_eq!(reap.slots[1].behind, Behind::Cancel);
        assert_eq!(*reap.behind, 1);

        // Freeing a slot with `Behind::Cancel` decrements `behind` exactly.
        super::super::free_slot(reap.slots, reap.free, reap.retired, reap.behind, 1);
        assert_eq!(reap.slots[1].state, State::Free);
        assert_eq!(reap.slots[1].behind, Behind::None);
        assert_eq!(*reap.behind, 0);
    }

    /// Tell the queue that a cancel of slot zero found nothing. How many wait to ask again.
    fn miss(slots: &mut [Slot; 1]) -> u32 {
        // SAFETY: a view of no sides is never dereferenced.
        let sides = unsafe { crate::pinned::Pinned::view(core::ptr::NonNull::dangling(), 0) };
        let mut groups = super::super::Groups::empty();
        let (mut free, mut retired, mut behind) = (NONE, 0, 0);
        let mut reap = Reap {
            slots,
            sides: &sides,
            groups: &mut groups,
            free: &mut free,
            retired: &mut retired,
            behind: &mut behind,
            draining: false,
        };
        reap.cancel_missed(Key::new(0, 0));
        behind
    }

    fn file_read() -> Op {
        Op::Read {
            fd: Fd::Raw(0),
            mem: Mem::EMPTY,
            at: 0,
        }
    }

    /// Each miss counts, so a read no cancel finds, one on a disk say, is left alone.
    #[test]
    fn a_read_that_cancels_keep_missing_is_left_alone() {
        let mut ring = Ring::new(&Setup::new(crate::queue::Want::Uring), 8).expect("ring");
        let mut slots = [Slot::new()];
        (slots[0].generation, slots[0].state) = (0, State::Flying);
        slots[0].op = file_read();
        let mut asked = 0;
        for _ in 0..MAX_MISSES * 2 + 2 {
            assert_eq!(miss(&mut slots), 1);
            slots[0].behind = Behind::None;
            let before = ring.ring.submission().len();
            let key = Key::new(0, 0);
            ring.cancel_again(&mut slots[0], key).expect("cancel");
            asked += ring.ring.submission().len() - before;
            ring.submit().expect("submit");
            while ring.ring.completion().next().is_some() {}
        }
        assert_eq!(asked, MAX_MISSES as usize);
    }

    /// With task work left a cancel may miss because of it, so the misses do not count.
    #[test]
    fn misses_start_over_while_task_work_is_left() {
        let setup = Setup {
            single_issuer: true,
            ..Setup::new(crate::queue::Want::Uring)
        };
        let mut ring = Ring::new(&setup, 8).expect("ring");
        if ring.flags != RingFlags::Deferred {
            return;
        }
        let (rx, tx) = crate::queue::fds::pipe(true).expect("pipe");
        let mut side = Side::new();
        let poll = Op::Poll {
            fd: Fd::Raw(rx.as_raw_fd()),
            events: libc::POLLIN as u32,
            multi: false,
        };
        let key = Key::new(3, 0);
        ring.push(&poll, &mut side, key, false, PushMode::Normal)
            .expect("push");
        ring.submit().expect("submit");
        rustix::io::write(&tx, b"x").expect("write");
        assert!(ring.ring.submission().taskrun(), "no task work waits");
        let mut slot = Slot::new();
        slot.op = file_read();
        slot.member = Member::Started {
            misses: MAX_MISSES + 1,
        };
        ring.cancel_again(&mut slot, Key::new(0, 0))
            .expect("cancel");
        assert!(ring.unsubmitted(), "not asked again");
    }
}

#[cfg(kani)]
mod kani_proofs;
