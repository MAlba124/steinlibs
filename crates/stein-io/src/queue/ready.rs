//! Readiness emulation of the ring, shared by the `epoll` and `kqueue` backends.
//!
//! File ops run at submission. Socket and pipe ops are tried at submission,
//! then queued per descriptor (FIFO) and retried on its edge-triggered signal.
//! Multishot ops deliver once, then go on a retry list so the edge is drained,
//! by a reap with room left or by the next tick.
//!
//! No try blocks the loop on a blocking descriptor. Sockets get `MSG_DONTWAIT`, a read
//! or write at the position `RWF_NOWAIT` where the target has it, and an accept on a
//! blocking listener waits for readable first. A connect or splice sets `O_NONBLOCK` on a
//! blocking end for the call only, which whoever shares the file description sees
//! meanwhile. A regular file cannot be waited on, so its read or write at the position
//! blocks as a file op does.
//!
//! The poller, `epoll::Poll` or `kqueue::Poll`, watches descriptors edge triggered, keeps
//! one timer armed to the earliest deadline, and runs the target's own syscalls.

use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use rustix::io::Errno;

use super::poller::sys as os;
use super::slot::{Blocks, Kept, List, PushMode, Slot, State, TimerEntry, Watch};
use super::{Cqe, F_BUFFER, F_MORE, FOREVER, Fd, Mem, NONE, Op, POSITION, Queue, ring_entry};
use crate::error::IoError;
use crate::fd_table::Entry;

/// Count a state the simulation wants to reach. Nothing in any other build.
macro_rules! seen {
    ($what:literal $(if $when:expr)?) => {
        #[cfg(all(test, sim))]
        if true $(&& $when)? {
            crate::sim::seen($what);
        }
    };
}

/// Events per wait. The rest come on the next.
pub(super) const EVENTS: usize = 64;

/// Tries of one splice whose ends both look ready after an `EAGAIN`.
const SPLICE_TRIES: u32 = 4;

/// One descriptor's readiness from a wait. A broken descriptor is both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Event {
    pub(super) fd: RawFd,
    pub(super) read: bool,
    pub(super) write: bool,
    /// `POLL*` bits for the polls that the wait may have taken from the file, as one that
    /// tells each priority event once does.
    pub(super) told: u16,
}

// Every wait blanks an array of them, so they stay a word each.
const _: () = assert!(size_of::<Event>() == 8);

impl Event {
    pub(super) const EMPTY: Event = Event {
        fd: -1,
        read: false,
        write: false,
        told: 0,
    };
}

/// Which wait list of a descriptor an op joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// Run in order on a readable edge, until one would block.
    Read,
    /// Run in order on a writable edge, until one would block.
    Write,
    /// Polls, each run on any edge since each asks its own bits.
    Poll,
}

enum Try {
    /// Would block.
    Again,
    /// Finished with result and flags.
    Done(i32, u32),
    /// Multishot delivered once, still armed.
    More(i32, u32),
}

impl Queue {
    /// The readiness poller, `None` on the ring.
    fn poller(&self) -> Option<&super::poller::Poll> {
        match &self.engine {
            super::Engine::Ready(p) => Some(p),
            #[cfg(uring)]
            super::Engine::Uring(_) => None,
        }
    }

    pub(super) fn start_ready(&mut self, i: u32) {
        // Matched in place, the arms copy only the fields they bind.
        match self.slots[i as usize].op {
            Op::Timeout { after } => {
                // Clamped first, so no deadline overflows the clock and panics.
                let Some(deadline) = Instant::now().checked_add(after.min(FOREVER)) else {
                    return self.finish(i, -Errno::INVAL.raw_os_error(), 0, true);
                };
                let prev_earliest = self.earliest();
                self.timer_push(i, deadline);
                if self.earliest() != prev_earliest {
                    self.arm_timer();
                }
            }
            Op::FutexWait { .. } | Op::Post { .. } => {
                self.finish(i, -Errno::OPNOTSUPP.raw_os_error(), 0, true)
            }
            Op::Read { fd, mem, at } if at != POSITION => {
                // A nowait read that cannot be had fails, as on the ring. It never blocks.
                let r = match self.slots[i as usize].mode {
                    PushMode::Nowait => os::nowait(raw(fd), mem, at, false),
                    _ => sys::pread(raw(fd), mem, at),
                };
                if r == -Errno::SPIPE.raw_os_error() {
                    return self.unseekable(i, fd, at);
                }
                self.finish(i, r, 0, true)
            }
            Op::Write { fd, at, .. } if at != POSITION => {
                let r = file(&self.slots[i as usize].op);
                if r == -Errno::SPIPE.raw_os_error() {
                    return self.unseekable(i, fd, at);
                }
                self.finish(i, r, 0, true)
            }
            Op::Close { fd } => {
                self.forget(fd.raw());
                self.finish(i, sys::close(fd.raw()), 0, true);
            }
            Op::Nop
            | Op::Open { .. }
            | Op::Open2 { .. }
            | Op::Statx { .. }
            | Op::Rename { .. }
            | Op::Unlink { .. }
            | Op::Mkdir { .. }
            | Op::Fsync { .. }
            | Op::SyncFileRange { .. }
            | Op::Fadvise { .. }
            | Op::Fallocate { .. }
            | Op::Truncate { .. }
            | Op::SetSockOpt { .. } => {
                let r = file(&self.slots[i as usize].op);
                self.finish(i, r, 0, true);
            }
            Op::Connect { fd, to } => self.connect(i, fd, to),
            _ => self.stream(i),
        }
    }

    /// A read or write at `at` the descriptor cannot seek to, run as the ring runs it. A
    /// socket refuses any offset but zero, anything else moves bytes at the stream.
    #[cold]
    fn unseekable(&mut self, i: u32, fd: Fd, at: u64) {
        if at != 0 && sys::socket(raw(fd)) {
            return self.finish(i, -Errno::SPIPE.raw_os_error(), 0, true);
        }
        self.stream(i)
    }

    /// Tried now unless an older op waits on the same side, to keep order.
    fn stream(&mut self, i: u32) {
        let (fd, on) = side_of(&self.slots[i as usize].op);
        let Some(fd) = self.watched(i, fd) else {
            return;
        };
        let nowait_read = self.slots[i as usize].mode == PushMode::Nowait
            && matches!(self.slots[i as usize].op, Op::Read { .. });
        // A poll keeps no order with other polls, so it is tried at once.
        if on == Wait::Poll || self.list(fd, on).is_empty() {
            seen!("push, tried at once");
            match self.attempt(i) {
                Try::Again if nowait_read => {
                    return self.finish(i, -Errno::AGAIN.raw_os_error(), 0, true);
                }
                Try::Again => {}
                Try::Done(r, f) => return self.finish(i, r, f, true),
                // Still waits, see `rearm`. If the poller refuses the fd, deliver as final.
                Try::More(r, f) => {
                    if self.add(fd).is_err() {
                        return self.finish(i, r, f, true);
                    }
                    self.finish(i, r, f | F_MORE, false);
                }
            }
        } else if nowait_read {
            seen!("push, a nowait read finds others waiting");
            return self.finish(i, -Errno::AGAIN.raw_os_error(), 0, true);
        }
        seen!("push, waits behind others" if !self.list(fd, on).is_empty());
        self.wait(i, fd, on);
    }

    /// Connect now. In progress waits for writable.
    fn connect(&mut self, i: u32, fd: Fd, to: std::net::SocketAddr) {
        let Some(raw) = self.watched(i, fd) else {
            return;
        };
        match sys::unblocked([raw, -1], || sys::connect(raw, to)) {
            0 => self.finish(i, 0, 0, true),
            r if r == -Errno::INPROGRESS.raw_os_error() || r == -Errno::ALREADY.raw_os_error() => {
                self.wait(i, raw, Wait::Write)
            }
            r => self.finish(i, r, 0, true),
        }
    }

    /// The raw fd, the watch table grown to cover it. Else finish the op, with `EMFILE`
    /// for a queue without a table, which waits on no descriptor, `ENOMEM` for a table
    /// that cannot grow that far, or `EBADF`. The table grows only for an open descriptor,
    /// so a bogus number allocates nothing.
    fn watched(&mut self, i: u32, fd: Fd) -> Option<RawFd> {
        match fd {
            Fd::Raw(_) if self.watches.is_empty() => {
                self.finish(i, -Errno::MFILE.raw_os_error(), 0, true);
                None
            }
            Fd::Raw(fd) if fd >= 0 && (fd as usize) < self.watches.len() => Some(fd),
            Fd::Raw(fd) if fd >= 0 && sys::is_open(fd) => {
                // Rare, the table starts sized for the expected descriptors.
                if self.cover(fd as usize) {
                    seen!("the watch table grows" if self.live > 1);
                    return Some(fd);
                }
                self.finish(i, -Errno::NOMEM.raw_os_error(), 0, true);
                None
            }
            _ => {
                self.finish(i, -Errno::BADF.raw_os_error(), 0, true);
                None
            }
        }
    }

    /// Grow the watch table past `fd`, to the next power of two. False, the table as it
    /// was, when that memory cannot be had, so a number near `RLIMIT_NOFILE`'s top fails
    /// its op rather than the process.
    #[cold]
    pub(super) fn cover(&mut self, fd: usize) -> bool {
        let n = fd.saturating_add(1).next_power_of_two();
        self.watches.cover(n).is_ok()
    }

    fn list(&mut self, fd: RawFd, on: Wait) -> List {
        let w = &self.watches[fd as usize];
        match on {
            Wait::Read => w.read.list(),
            Wait::Write => w.write.list(),
            Wait::Poll => w.poll.list(),
        }
    }

    fn set_list(&mut self, fd: RawFd, on: Wait, l: List) {
        let l = Kept::of(l);
        let w = &mut self.watches[fd as usize];
        match on {
            Wait::Read => w.read = l,
            Wait::Write => w.write = l,
            Wait::Poll => w.poll = l,
        }
    }

    /// Append to the descriptor's wait list and register it with the poller.
    fn wait(&mut self, i: u32, fd: RawFd, on: Wait) {
        if let Err(e) = self.add(fd) {
            seen!("no watch");
            seen!("no watch after a part moved" if self.slots[i as usize].progress > 0);
            if self.slots[i as usize].state == State::Flying {
                self.finish(i, -e.raw_os_error(), 0, true);
            }
            return;
        }
        let mut l = self.list(fd, on);
        match l.tail {
            NONE => l.head = i,
            t => self.slots[t as usize].wait_next = i,
        }
        l.tail = i;
        self.slots[i as usize].wait_next = NONE;
        self.set_list(fd, on, l);
    }

    fn add(&mut self, fd: RawFd) -> Result<(), Errno> {
        if self.watches[fd as usize].added {
            return Ok(());
        }
        let Some(p) = self.poller() else {
            return Ok(());
        };
        p.add(fd)?;
        self.watches[fd as usize].added = true;
        Ok(())
    }

    /// Take `i` off its wait list. The next in line gets a try, as `i` may leave data
    /// behind and their edge is spent.
    fn unlink(&mut self, i: u32) {
        let (fd, on) = side_of(&self.slots[i as usize].op);
        let Fd::Raw(fd) = fd else { return };
        if fd < 0 || fd as usize >= self.watches.len() {
            return;
        }
        let mut prev = NONE;
        let mut at = self.list(fd, on).head;
        while at != NONE && at != i {
            prev = at;
            at = self.slots[at as usize].wait_next;
        }
        if at == i {
            let next = self.slots[i as usize].wait_next;
            self.unlink_after(fd, on, prev, i);
            if next != NONE && prev == NONE && on != Wait::Poll {
                self.retry_later(next);
            }
        }
    }

    fn unlink_after(&mut self, fd: RawFd, on: Wait, prev: u32, i: u32) {
        let next = self.slots[i as usize].wait_next;
        let mut l = self.list(fd, on);
        match prev {
            NONE => l.head = next,
            p => self.slots[p as usize].wait_next = next,
        }
        if l.tail == i {
            l.tail = prev;
        }
        self.slots[i as usize].wait_next = NONE;
        self.set_list(fd, on, l);
    }

    /// Drop readiness state for `fd` and cancel its waiters. Call after closing an
    /// fd yourself so a reused number is watched afresh. No-op on the ring.
    pub fn forget(&mut self, fd: RawFd) {
        if !matches!(self.engine, super::Engine::Ready(_))
            || fd < 0
            || fd as usize >= self.watches.len()
        {
            return;
        }
        for on in [Wait::Read, Wait::Write, Wait::Poll] {
            loop {
                let i = self.list(fd, on).head;
                if i == NONE {
                    break;
                }
                self.unlink_after(fd, on, NONE, i);
                seen!("forget, ends a waiter");
                seen!("forget, a delivery is not taken" if self.slots[i as usize].state == State::Queued);
                seen!("forget, a part had moved" if self.slots[i as usize].progress > 0);
                seen!("forget, a retry was due" if self.slots[i as usize].on_retry);
                self.end(i);
            }
        }
        if self.watches[fd as usize].added
            && let Some(p) = self.poller()
        {
            p.remove(fd);
        }
        self.watches[fd as usize] = Watch::EMPTY;
    }

    /// Whether the poller watches `fd`, for the driver's tests of `forget`.
    #[cfg(all(test, feature = "driver"))]
    pub(crate) fn is_watched(&self, fd: RawFd) -> bool {
        self.watches.get(fd as usize).is_some_and(|w| w.added)
    }

    /// End a waiter no list holds. Bytes a half done receive or send moved are gone from
    /// the stream, so it ends with their count, as on the ring.
    fn ends_short(&mut self, i: u32) {
        let res = match self.slots[i as usize].progress {
            0 => -Errno::CANCELED.raw_os_error(),
            moved => moved as i32,
        };
        self.finish(i, res, 0, true);
    }

    /// End an op that may still have a delivery queued.
    fn end(&mut self, i: u32) {
        match self.slots[i as usize].state {
            State::Flying => self.ends_short(i),
            // Ends when the queued delivery is taken.
            State::Queued => self.slots[i as usize].cancel = true,
            _ => {}
        }
    }

    /// Queue a completion. A final one ends the operation once it is taken.
    pub(super) fn finish(&mut self, i: u32, res: i32, flags: u32, last: bool) {
        if last {
            // Ended, so its retry must not run once the slot is reused.
            self.unretry(i);
        }
        let s = &mut self.slots[i as usize];
        (s.res, s.flags, s.next) = (res, flags, NONE);
        s.state = if last { State::Done } else { State::Queued };
        let tail = self.done.tail;
        match tail {
            NONE => self.done.head = i,
            t => self.slots[t as usize].next = i,
        }
        self.done.tail = i;
    }

    pub(super) fn cancel_ready(&mut self, slot_idx: u32) {
        let slot_op = self.slots[slot_idx as usize].op;
        let slot_state = self.slots[slot_idx as usize].state;
        match slot_op {
            Op::Timeout { .. } => {
                let prev_earliest = self.earliest();
                if self.timer_remove(slot_idx) {
                    seen!("cancel, the earliest timer" if self.earliest() != prev_earliest);
                    seen!("cancel, a later timer" if self.earliest() == prev_earliest);
                    self.finish(slot_idx, -Errno::CANCELED.raw_os_error(), 0, true);
                    if self.earliest() != prev_earliest {
                        self.arm_timer();
                    }
                }
            }
            _ if slot_state == State::Flying => {
                seen!("cancel, a waiter");
                seen!("cancel, a part had moved" if self.slots[slot_idx as usize].progress > 0);
                seen!("cancel, a retry was due" if self.slots[slot_idx as usize].on_retry);
                seen!("cancel, others wait behind" if self.slots[slot_idx as usize].wait_next != NONE);
                // `finish` takes it off the retry list too.
                self.unlink(slot_idx);
                self.ends_short(slot_idx);
            }
            // A delivery is queued. `rearm` ends it.
            _ => {
                seen!("cancel, a delivery is not taken");
            }
        }
    }

    pub(super) fn reap_ready(&mut self, out: &mut [Cqe]) -> usize {
        let mut n = self.reap_done(out, 0);
        // A multishot that delivered may have more waiting on its edge. Taking it
        // here drains a burst in one reap, where a tick would take one a wait.
        while n < out.len() && !self.retry.is_empty() {
            self.run_retries();
            let took = self.reap_done(out, n);
            if took == n {
                break;
            }
            n = took;
        }
        n
    }

    /// Move finished completions into `out` from `n` on. Returns the new count.
    fn reap_done(&mut self, out: &mut [Cqe], mut n: usize) -> usize {
        while n < out.len() && self.done.head != NONE {
            let i = self.done.head;
            let s = &self.slots[i as usize];
            let op = s.op;
            let flags = s.flags;
            let state = s.state;
            let res = s.res;
            let user = s.user;
            self.done.head = s.next;
            if self.done.head == NONE {
                self.done.tail = NONE;
            }
            if flags & F_BUFFER != 0 {
                self.groups.handed_back(&op, (flags >> 16) as u16);
            }
            // SAFETY: no kernel holds a side on readiness, syscalls use it only while they run.
            let side = unsafe { &*self.sides.at(i as usize) };
            out[n] = Cqe {
                user,
                res,
                flags,
                addr: super::slot::peer(&op, side, res),
            };
            n += 1;
            if self.draining {
                super::orphan(&op, res);
            }
            match state {
                State::Done => self.release(i),
                _ => self.rearm(i),
            }
        }
        n
    }

    /// A multishot delivery was taken. End if cancelled, else retry next tick.
    fn rearm(&mut self, i: u32) {
        let s = &mut self.slots[i as usize];
        s.state = State::Flying;
        if s.cancel {
            seen!("the last delivery of a cancelled one is taken");
            seen!("the last delivery taken, others wait behind" if self.slots[i as usize].wait_next != NONE);
            self.unlink(i);
            self.finish(i, -Errno::CANCELED.raw_os_error(), 0, true);
            return;
        }
        // Multishot poll reports edges, as on the ring.
        if !matches!(s.op, Op::Poll { .. }) {
            self.retry_later(i);
        }
    }

    /// Put `i` on the retry list, where a slot is at most once.
    fn retry_later(&mut self, i: u32) {
        let s = &mut self.slots[i as usize];
        if s.on_retry {
            return;
        }
        (s.on_retry, s.retry_next) = (true, NONE);
        match self.retry.tail {
            NONE => self.retry.head = i,
            t => self.slots[t as usize].retry_next = i,
        }
        self.retry.tail = i;
    }

    /// Take `i` off the retry list, if on it.
    fn unretry(&mut self, i: u32) {
        if !self.slots[i as usize].on_retry {
            return;
        }
        let (mut prev, mut at) = (NONE, self.retry.head);
        while at != NONE && at != i {
            prev = at;
            at = self.slots[at as usize].retry_next;
        }
        let next = self.slots[i as usize].retry_next;
        if at == i {
            match prev {
                NONE => self.retry.head = next,
                p => self.slots[p as usize].retry_next = next,
            }
            if self.retry.tail == i {
                self.retry.tail = prev;
            }
        }
        let s = &mut self.slots[i as usize];
        (s.on_retry, s.retry_next) = (false, NONE);
    }

    fn run_retries(&mut self) {
        let mut i = core::mem::replace(&mut self.retry, List::EMPTY).head;
        while i != NONE {
            let s = &mut self.slots[i as usize];
            let next = s.retry_next;
            // Off the list before the try, so a finish does not look for it there.
            (s.on_retry, s.retry_next) = (false, NONE);
            if s.state == State::Flying {
                match self.attempt(i) {
                    Try::Again => {
                        seen!("retry, nothing more");
                    }
                    Try::More(r, f) => {
                        seen!("retry, more was there");
                        self.finish(i, r, f | F_MORE, false);
                    }
                    Try::Done(r, f) => {
                        seen!("retry, ends it");
                        seen!("retry, ends it before others" if self.slots[i as usize].wait_next != NONE);
                        self.unlink(i);
                        self.finish(i, r, f, true);
                    }
                }
            }
            i = next;
        }
    }

    pub(super) fn tick_ready(&mut self, timeout: Option<Duration>) -> Result<(), IoError> {
        self.run_retries();
        let mut wait = if self.done.head != NONE {
            Some(Duration::ZERO)
        } else {
            timeout
        };
        if let Some(at) = self.earliest() {
            let left = at.saturating_duration_since(Instant::now());
            wait = Some(wait.map_or(left, |w| w.min(left)));
        }
        // Clamped, past it the second goes negative and the wait fails.
        let wait = wait.map(|d| d.min(FOREVER));
        let mut ready = [Event::EMPTY; EVENTS];
        let (n, timer) = {
            let Some(p) = self.poller() else {
                return Ok(());
            };
            match p.wait(wait, &mut ready) {
                Ok(got) => got,
                Err(Errno::INTR) => (0, false),
                Err(e) => return Err(IoError::Kernel(e)),
            }
        };
        for e in &ready[..n] {
            if e.read {
                self.run(e.fd, Wait::Read, 0);
            }
            if e.write {
                self.run(e.fd, Wait::Write, 0);
            }
            // Only `/proc` and `/sys` tell an event once, files that count as regular. Any
            // other tells the poll itself, and this may be of the number's last file.
            let told = match e.told != 0 && sys::regular(e.fd) {
                true => u32::from(e.told),
                false => 0,
            };
            self.run(e.fd, Wait::Poll, told);
        }
        self.fire_timers(timer);
        Ok(())
    }

    /// Try one side's waiters oldest first until one would block. Every poll is tried, and
    /// gets what the wait `told`.
    fn run(&mut self, fd: RawFd, on: Wait, told: u32) {
        if fd < 0 || fd as usize >= self.watches.len() {
            return;
        }
        let mut prev = NONE;
        let mut i = self.list(fd, on).head;
        while i != NONE {
            let next = self.slots[i as usize].wait_next;
            if self.slots[i as usize].state == State::Queued {
                // Last delivery not yet taken.
                seen!("edge, a delivery is not taken");
                if on == Wait::Poll {
                    self.widen(i, told);
                } else if self.slots[i as usize].whole {
                    break;
                }
                (prev, i) = (i, next);
                continue;
            }
            let mut tried = self.attempt(i);
            if told != 0 {
                tried = self.with_told(i, tried, told);
            }
            match tried {
                Try::Again if on != Wait::Poll => {
                    seen!("edge, would block");
                    seen!("edge, would block before others" if next != NONE);
                    seen!("edge, a part had moved" if self.slots[i as usize].progress > 0);
                    break;
                }
                Try::Again => prev = i,
                Try::More(r, f) => {
                    seen!("edge, a delivery");
                    self.finish(i, r, f | F_MORE, false);
                    if on != Wait::Poll && self.slots[i as usize].whole {
                        break;
                    }
                    prev = i;
                }
                Try::Done(r, f) => {
                    seen!("edge, ends a waiter");
                    seen!("edge, ends one before others" if next != NONE && on != Wait::Poll);
                    seen!("edge, ends one behind others" if prev != NONE && on != Wait::Poll);
                    seen!("edge, ends a poll beside data" if on == Wait::Poll && !(self.list(fd, Wait::Read).is_empty() && self.list(fd, Wait::Write).is_empty()));
                    self.unlink_after(fd, on, prev, i);
                    self.finish(i, r, f, true);
                }
            }
            i = next;
        }
    }

    /// Add what `i`'s descriptor is ready for now to the poll result still waiting to be
    /// taken, as this edge comes only once.
    fn widen(&mut self, i: u32, told: u32) {
        let slot = &mut self.slots[i as usize];
        if let Op::Poll { fd, events, .. } = slot.op {
            let fired = sys::poll(raw(fd), events).max(0) | asked(told, events);
            seen!("edge, widens a poll" if fired & !slot.res != 0);
            slot.res |= fired;
        }
    }

    /// Add to a poll's try what the wait told of its events.
    #[cold]
    fn with_told(&self, i: u32, tried: Try, told: u32) -> Try {
        let Op::Poll { events, multi, .. } = self.slots[i as usize].op else {
            return tried;
        };
        match (tried, asked(told, events)) {
            (tried, 0) => tried,
            (Try::Again, more) => repeat(more, multi, 0),
            (Try::Done(r, flags), more) if r >= 0 => Try::Done(r | more, flags),
            (Try::More(r, flags), more) => Try::More(r | more, flags),
            (failed, _) => failed,
        }
    }

    pub(super) fn earliest(&self) -> Option<Instant> {
        self.timer_heap.first().map(|timer| timer.at)
    }

    fn arm_timer(&mut self) {
        let deadline = self.earliest();
        if let Some(poller) = self.poller() {
            poller.arm(deadline);
        }
    }

    /// Make the poller readable while completions or retries wait, as their edges are
    /// spent. The next tick sees the timer expired and arms it for the earliest deadline.
    pub(super) fn signal_waiting(&self) {
        if self.done.is_empty() && self.retry.is_empty() {
            return;
        }
        seen!("submit, signals what waits");
        seen!("submit, signals a retry" if self.done.is_empty());
        if let Some(poller) = self.poller() {
            poller.arm(Some(Instant::now()));
        }
    }

    /// Fire due timeouts earliest first and clear the poller's timer.
    fn fire_timers(&mut self, fired: bool) {
        let expired = fired && self.poller().is_some_and(|poller| poller.expired());
        let waiting = self.timer_heap.len();
        self.fire_due();
        seen!("timers, several at once" if self.timer_heap.len() + 1 < waiting);
        seen!("timers, one" if self.timer_heap.len() + 1 == waiting);
        seen!("timers, the poller's went off for nothing" if expired && self.timer_heap.len() == waiting);
        if expired || self.timer_heap.len() != waiting {
            self.arm_timer();
        }
    }

    fn fire_due(&mut self) {
        // Reads no clock without timers.
        if self.timer_heap.is_empty() {
            return;
        }
        self.fire_due_at(Instant::now());
    }

    fn fire_due_at(&mut self, now: Instant) {
        while let Some(deadline) = self.earliest() {
            if deadline > now {
                return;
            }
            let Some(root_slot) = self.timer_pop_root() else {
                return;
            };
            self.finish(root_slot, -Errno::TIME.raw_os_error(), 0, true);
        }
    }

    /// Never past the slots, which the heap has room for.
    fn timer_push(&mut self, slot_idx: u32, at: Instant) {
        timer_heap_push(&mut self.slots, &mut self.timer_heap, slot_idx, at);
    }

    pub(super) fn timer_remove(&mut self, slot_idx: u32) -> bool {
        timer_heap_remove(&mut self.slots, &mut self.timer_heap, slot_idx)
    }

    fn timer_pop_root(&mut self) -> Option<u32> {
        timer_heap_pop_root(&mut self.slots, &mut self.timer_heap)
    }

    /// One non-blocking try.
    fn attempt(&mut self, i: u32) -> Try {
        let op = self.slots[i as usize].op;
        match op {
            Op::Recv { fd, mem } => once(sys::recv(raw(fd), mem)),
            Op::Send { fd, mem } if self.slots[i as usize].whole => self.send_all(i, raw(fd), mem),
            Op::Send { fd, mem } => once(sys::send(raw(fd), mem)),
            Op::SendTo { fd, mem, to } => once(sys::send_to(raw(fd), mem, to)),
            Op::RecvFrom { fd, mem } => {
                // SAFETY: as in `reap_done`, no kernel holds this side.
                let side = unsafe { &mut *self.sides.at(i as usize) };
                once(sys::recv_from(
                    raw(fd),
                    mem,
                    &mut side.name,
                    &mut side.hdr.msg_namelen,
                ))
            }
            Op::RecvAll { fd, mem } => self.recv_all(i, raw(fd), mem),
            Op::SendMsg {
                fd,
                mem,
                control,
                to,
            } => once(sys::send_msg(raw(fd), mem, control, to)),
            Op::Splice { from, at, to, len } => {
                // A source at an offset is a file, which never waits.
                let src = if at == POSITION { raw(from) } else { -1 };
                self.splice(raw(from), at, raw(to), len, src)
            }
            Op::RecvMsgMulti {
                fd,
                group,
                name,
                control,
            } => self.recvmsg_group(raw(fd), group.0 as usize, name, control),
            Op::Read { fd, mem, .. } => {
                let nowait = self.slots[i as usize].mode == PushMode::Nowait;
                self.at_position(raw(fd), mem, false, nowait)
            }
            Op::Write { fd, mem, .. } if self.slots[i as usize].whole => {
                self.write_all(i, raw(fd), mem)
            }
            Op::Write { fd, mem, .. } => self.at_position(raw(fd), mem, true, false),
            Op::Accept { fd, .. } if !self.acceptable(raw(fd)) => Try::Again,
            Op::Accept { fd, multi: true } => repeat(os::accept(raw(fd), None), true, 0),
            Op::Accept { fd, multi: false } => {
                // SAFETY: as in `reap_done`.
                let side = unsafe { &mut *self.sides.at(i as usize) };
                once(os::accept(
                    raw(fd),
                    Some((&mut side.name, &mut side.namelen)),
                ))
            }
            Op::Connect { fd, .. } => once(sys::connected(raw(fd))),
            Op::Poll { fd, events, multi } => match sys::poll(raw(fd), events) {
                0 => Try::Again,
                r => repeat(r, multi, 0),
            },
            Op::RecvMulti { fd, group } => self.recv_group(raw(fd), group.0 as usize),
            _ => Try::Done(-Errno::INVAL.raw_os_error(), 0),
        }
    }

    /// A splice's try. `EAGAIN` with room at `to` means the source is empty, unless `to`
    /// drained after the call, so it is made again while both are ready.
    fn splice(&self, from: RawFd, at: u64, to: RawFd, len: u32, src: RawFd) -> Try {
        let mut tries = 0;
        loop {
            let r = sys::unblocked([src, to], || os::splice(from, at, to, len));
            if r != -Errno::AGAIN.raw_os_error() {
                return Try::Done(r, 0);
            }
            if sys::poll(to, libc::POLLOUT as u32) == 0 {
                return Try::Again;
            }
            tries += 1;
            if tries == SPLICE_TRIES || sys::poll(from, libc::POLLIN as u32) == 0 {
                return Try::Done(r, 0);
            }
        }
    }

    /// A read or write at the position that never blocks the loop. A regular file, which
    /// the poller cannot wait on, blocks as a file op. Without `RWF_NOWAIT` support the try
    /// runs once the descriptor polls ready, a write at most `PIPE_BUF` long so a pipe
    /// with room takes all of it. A socket takes a longer one whole, a datagram has to go
    /// in one.
    fn at_position(&mut self, fd: RawFd, mem: Mem, write: bool, nowait: bool) -> Try {
        let r = os::nowait(fd, mem, POSITION, write);
        let unsupported =
            r == -Errno::OPNOTSUPP.raw_os_error() || r == -Errno::NOSYS.raw_os_error();
        // Added to the poller means pollable, so no stat is needed past the first wait.
        let added = self.watches.get(fd as usize).is_some_and(|w| w.added);
        if r > 0 && (r as usize) < mem.len() && !nowait && !added && sys::regular(fd) {
            // Only what the page cache had moved. The rest blocks, as the ring moves it too.
            let rest = sys::rw(fd, mem.part(r as usize, mem.len()), write);
            return Try::Done(r + rest.max(0), 0);
        }
        if r != -Errno::AGAIN.raw_os_error() && !unsupported {
            return Try::Done(r, 0);
        }
        if nowait {
            return Try::Done(r, 0);
        }
        if !added && sys::regular(fd) {
            seen!("a file op that would block, blocks");
            return once(sys::rw(fd, mem, write));
        }
        if !unsupported {
            return Try::Again;
        }
        if write && mem.len() > libc::PIPE_BUF {
            let sent = sys::send(fd, mem);
            if sent != -Errno::NOTSOCK.raw_os_error() {
                return once(sent);
            }
        }
        let events = if write { libc::POLLOUT } else { libc::POLLIN };
        match sys::poll(fd, events as u32) {
            0 => Try::Again,
            r if r < 0 => Try::Done(r, 0),
            _ if write => once(sys::rw(fd, mem.part(0, libc::PIPE_BUF), true)),
            _ => once(sys::rw(fd, mem, false)),
        }
    }

    /// An accept can be tried without blocking. A blocking listener waits for readable.
    fn acceptable(&mut self, fd: RawFd) -> bool {
        let Some(w) = self.watches.get_mut(fd as usize) else {
            return true;
        };
        if w.blocks == Blocks::Unknown {
            w.blocks = match sys::blocks(fd) {
                true => Blocks::Yes,
                false => Blocks::No,
            };
        }
        w.blocks == Blocks::No || sys::poll(fd, libc::POLLIN as u32) != 0
    }

    fn recv_all(&mut self, i: u32, fd: RawFd, mem: Mem) -> Try {
        loop {
            let have = self.slots[i as usize].progress;
            let r = sys::recv(fd, mem.part(have as usize, mem.len()));
            match r {
                r if r == -Errno::AGAIN.raw_os_error() => {
                    seen!("a whole receive waits for the rest" if have > 0);
                    return Try::Again;
                }
                r if r < 0 && have == 0 => return Try::Done(r, 0),
                r if r <= 0 => {
                    seen!("a whole receive ends short");
                    return Try::Done(have as i32, 0);
                }
                r if have as usize + r as usize >= mem.len() => {
                    return Try::Done(mem.len() as i32, 0);
                }
                r => self.slots[i as usize].progress = have + r as u32,
            }
        }
    }

    /// A linked send keeps its place at the head of the write list until all of it went, so
    /// the next send on the stream cannot start before the rest, as `MSG_WAITALL` does on
    /// the ring. Up to an `i32` count, the caller continues past it.
    fn send_all(&mut self, i: u32, fd: RawFd, mem: Mem) -> Try {
        let end = mem.part(0, i32::MAX as usize).len();
        loop {
            let have = self.slots[i as usize].progress as usize;
            match sys::send(fd, mem.part(have, end - have)) {
                r if r == -Errno::AGAIN.raw_os_error() => {
                    seen!("a whole send waits for the rest" if have > 0);
                    return Try::Again;
                }
                r if r < 0 && have == 0 => return Try::Done(r, 0),
                r if r <= 0 => {
                    seen!("a whole send ends short");
                    return Try::Done(have as i32, 0);
                }
                r if have + r as usize >= end => return Try::Done(end as i32, 0),
                r => self.slots[i as usize].progress = (have + r as usize) as u32,
            }
        }
    }

    /// [`Queue::send_all`] for a linked write at the position.
    fn write_all(&mut self, i: u32, fd: RawFd, mem: Mem) -> Try {
        let end = mem.part(0, i32::MAX as usize).len();
        loop {
            let have = self.slots[i as usize].progress as usize;
            match self.at_position(fd, mem.part(have, end - have), true, false) {
                Try::Done(r, _) if r > 0 && have + (r as usize) < end => {
                    self.slots[i as usize].progress = (have + r as usize) as u32;
                }
                Try::Done(r, _) if r > 0 => return Try::Done(end as i32, 0),
                Try::Done(_, _) if have > 0 => return Try::Done(have as i32, 0),
                tried => return tried,
            }
        }
    }

    /// The group's next buffer, as the kernel would take it. Ends the op with `ENOBUFS`
    /// for an empty or removed group.
    fn next_buffer(&self, group: usize) -> Result<(Mem, u16), Try> {
        match self.groups.entry.get(group) {
            Some(Some(g)) if g.removed || g.head == g.tail => {
                Err(Try::Done(-Errno::NOBUFS.raw_os_error(), 0))
            }
            Some(Some(g)) => Ok(ring_entry(g.ring, g.head & (g.entries - 1))),
            _ => Err(Try::Done(-Errno::INVAL.raw_os_error(), 0)),
        }
    }

    /// Advance the group ring head once a buffer is filled. Its hold clears on reap.
    fn take_buffer(&mut self, group: usize) {
        if let Some(Some(g)) = self.groups.entry.get_mut(group) {
            g.head = g.head.wrapping_add(1);
        }
    }

    /// Multishot recvmsg into the group's next buffer, in the ring's layout.
    fn recvmsg_group(&mut self, fd: RawFd, group: usize, name: bool, control: u32) -> Try {
        let (mem, bid) = match self.next_buffer(group) {
            Ok(b) => b,
            Err(t) => return t,
        };
        match sys::recv_msg_out(fd, mem, name, control) {
            r if r == -Errno::AGAIN.raw_os_error() => Try::Again,
            r if r < 0 => Try::Done(r, 0),
            r => {
                self.take_buffer(group);
                let flags = F_BUFFER | (bid as u32) << 16;
                if sys::payload_of(mem) == 0 {
                    Try::Done(r, flags)
                } else {
                    Try::More(r, flags)
                }
            }
        }
    }

    /// Multishot recv into the group's next buffer. Consumed only on data.
    fn recv_group(&mut self, fd: RawFd, group: usize) -> Try {
        let (mem, bid) = match self.next_buffer(group) {
            Ok(b) => b,
            Err(t) => return t,
        };
        match sys::recv(fd, mem) {
            r if r == -Errno::AGAIN.raw_os_error() => Try::Again,
            0 => Try::Done(0, 0),
            r if r < 0 => Try::Done(r, 0),
            r => {
                self.take_buffer(group);
                Try::More(r, F_BUFFER | (bid as u32) << 16)
            }
        }
    }
}

trait HeapPos {
    fn heap_pos_mut(&mut self) -> &mut u32;
}

impl HeapPos for Slot {
    #[inline(always)]
    fn heap_pos_mut(&mut self) -> &mut u32 {
        &mut self.heap_pos
    }
}

#[cfg(kani)]
impl HeapPos for u32 {
    #[inline(always)]
    fn heap_pos_mut(&mut self) -> &mut u32 {
        self
    }
}

trait TimerStorage<K> {
    fn len(&self) -> usize;
    fn first(&self) -> Option<&TimerEntry<K>>;
    fn push(&mut self, entry: TimerEntry<K>);
    fn swap_remove(&mut self, index: usize);
    fn as_mut_slice(&mut self) -> &mut [TimerEntry<K>];
}

impl<K> TimerStorage<K> for Vec<TimerEntry<K>> {
    #[inline(always)]
    fn len(&self) -> usize {
        Vec::len(self)
    }

    #[inline(always)]
    fn first(&self) -> Option<&TimerEntry<K>> {
        <[TimerEntry<K>]>::first(self)
    }

    #[inline(always)]
    fn push(&mut self, entry: TimerEntry<K>) {
        Vec::push(self, entry);
    }

    #[inline(always)]
    fn swap_remove(&mut self, index: usize) {
        Vec::swap_remove(self, index);
    }

    #[inline(always)]
    fn as_mut_slice(&mut self) -> &mut [TimerEntry<K>] {
        Vec::as_mut_slice(self)
    }
}

fn timer_heap_push<S: HeapPos, K: Ord + Copy, B: TimerStorage<K>>(
    slots: &mut [S],
    heap: &mut B,
    slot_idx: u32,
    at: K,
) {
    debug_assert_eq!(*slots[slot_idx as usize].heap_pos_mut(), NONE);
    let pos = heap.len();
    heap.push(TimerEntry { at, slot: slot_idx });
    timer_sift_up(slots, heap.as_mut_slice(), pos);
}

fn timer_heap_remove<S: HeapPos, K: Ord + Copy, B: TimerStorage<K>>(
    slots: &mut [S],
    heap: &mut B,
    slot_idx: u32,
) -> bool {
    let pos = core::mem::replace(slots[slot_idx as usize].heap_pos_mut(), NONE) as usize;
    if pos >= heap.len() {
        return false;
    }
    heap.swap_remove(pos);
    // The last one took its place, unless it was the last.
    if pos < heap.len() && timer_sift_up(slots, heap.as_mut_slice(), pos) == pos {
        timer_sift_down(slots, heap.as_mut_slice(), pos);
    }
    true
}

fn timer_heap_pop_root<S: HeapPos, K: Ord + Copy, B: TimerStorage<K>>(
    slots: &mut [S],
    heap: &mut B,
) -> Option<u32> {
    let root_slot = heap.first()?.slot;
    timer_heap_remove(slots, heap, root_slot);
    Some(root_slot)
}

fn timer_sift_up<S: HeapPos, K: Ord + Copy>(
    slots: &mut [S],
    heap: &mut [TimerEntry<K>],
    start_pos: usize,
) -> usize {
    let timer = heap[start_pos];
    let mut pos = start_pos;
    while pos > 0 {
        let parent_pos = (pos - 1) / 2;
        let parent = heap[parent_pos];
        if timer >= parent {
            break;
        }
        heap[pos] = parent;
        *slots[parent.slot as usize].heap_pos_mut() = pos as u32;
        pos = parent_pos;
    }
    heap[pos] = timer;
    *slots[timer.slot as usize].heap_pos_mut() = pos as u32;
    pos
}

fn timer_sift_down<S: HeapPos, K: Ord + Copy>(
    slots: &mut [S],
    heap: &mut [TimerEntry<K>],
    start_pos: usize,
) {
    let timer = heap[start_pos];
    let mut pos = start_pos;
    loop {
        let left_pos = pos * 2 + 1;
        let Some(&left) = heap.get(left_pos) else {
            break;
        };
        let (child_pos, child) = match heap.get(left_pos + 1) {
            Some(&right) if right < left => (left_pos + 1, right),
            _ => (left_pos, left),
        };
        if child >= timer {
            break;
        }
        heap[pos] = child;
        *slots[child.slot as usize].heap_pos_mut() = pos as u32;
        pos = child_pos;
    }
    heap[pos] = timer;
    *slots[timer.slot as usize].heap_pos_mut() = pos as u32;
}

/// Descriptor an op waits on, and on which of its lists.
fn side_of(op: &Op) -> (Fd, Wait) {
    match *op {
        Op::Send { fd, .. }
        | Op::SendTo { fd, .. }
        | Op::SendMsg { fd, .. }
        | Op::Write { fd, .. }
        | Op::Connect { fd, .. }
        | Op::Splice { to: fd, .. } => (fd, Wait::Write),
        Op::Poll { fd, .. } => (fd, Wait::Poll),
        Op::Recv { fd, .. }
        | Op::RecvMulti { fd, .. }
        | Op::RecvFrom { fd, .. }
        | Op::RecvAll { fd, .. }
        | Op::RecvMsgMulti { fd, .. }
        | Op::Read { fd, .. }
        | Op::Accept { fd, .. } => (fd, Wait::Read),
        _ => (Fd::Fixed(NONE), Wait::Read),
    }
}

fn raw(fd: Fd) -> RawFd {
    match fd {
        Fd::Raw(fd) => fd,
        Fd::Fixed(_) => -1,
    }
}

fn once(r: i32) -> Try {
    if r == -Errno::AGAIN.raw_os_error() {
        Try::Again
    } else {
        Try::Done(r, 0)
    }
}

/// The bits of `told` a poll for `events` reports, errors asked for or not.
fn asked(told: u32, events: u32) -> i32 {
    (told & (events | libc::POLLERR as u32)) as i32
}

/// Result of a maybe-multishot op. Errors always end it.
fn repeat(r: i32, multi: bool, flags: u32) -> Try {
    match r {
        r if r == -Errno::AGAIN.raw_os_error() => Try::Again,
        r if multi && r >= 0 => Try::More(r, flags),
        r => Try::Done(r, flags),
    }
}

/// Run a file op synchronously.
fn file(op: &Op) -> i32 {
    match *op {
        Op::Nop => 0,
        Op::Read { fd, mem, at } => sys::pread(raw(fd), mem, at),
        Op::Write { fd, mem, at } => sys::pwrite(raw(fd), mem, at),
        Op::Open {
            dir,
            path,
            flags,
            mode,
        } => sys::open(dir, path, flags.bits() as i32, mode),
        Op::Open2 {
            dir,
            path,
            flags,
            mode,
            resolve,
        } => os::open2(dir, path, flags, mode, resolve),
        Op::Statx {
            dir,
            path,
            out,
            follow,
        } => os::statx(dir, path, out, follow),
        Op::Rename {
            from_dir,
            from,
            to_dir,
            to,
        } => sys::rename(from_dir, from, to_dir, to),
        Op::Unlink { dir, path, rmdir } => sys::unlink(dir, path, rmdir),
        Op::Mkdir { dir, path, mode } => sys::mkdir(dir, path, mode),
        Op::Fsync { fd, data_only } => os::fsync(raw(fd), data_only),
        Op::SyncFileRange { fd, at, len, flags } => os::sync_range(raw(fd), at, len, flags),
        Op::Fadvise {
            fd,
            at,
            len,
            advice,
        } => os::fadvise(raw(fd), at, len, advice),
        Op::Fallocate { fd, at, len } => os::fallocate(raw(fd), at, len),
        Op::Truncate { fd, len } => sys::truncate(raw(fd), len),
        Op::SetSockOpt { fd, opt } => sys::set_sockopt(raw(fd), opt.level, opt.name, opt.value),
        _ => -Errno::INVAL.raw_os_error(),
    }
}

/// Raw syscalls returning what the ring would, a count or fd or negated errno.
/// `EINTR` is retried. The target's own are in its poller's `sys`.
pub(super) mod sys {
    use std::net::SocketAddr;
    use std::os::fd::RawFd;

    use rustix::fs::Mode;
    use rustix::net::SocketAddrAny;
    use rustix::net::addr::SocketAddrStorage;

    use super::super::Mem;
    #[cfg(all(test, sim))]
    use crate::sim::shim::os as libc;

    // The 64-bit offset calls, so a 32-bit `off_t` never cuts an offset or length, a file
    // past 2 GiB opens and its stat does not fail with `EOVERFLOW`.
    #[cfg(target_vendor = "apple")]
    use libc::{
        fstat as fstat_wide, ftruncate as ftruncate_wide, openat as openat_wide,
        pread as pread_wide, pwrite as pwrite_wide, stat as stat_wide,
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    use libc::{
        fstat64 as fstat_wide, ftruncate64 as ftruncate_wide, openat64 as openat_wide,
        pread64 as pread_wide, pwrite64 as pwrite_wide, stat64 as stat_wide,
    };

    pub(in crate::queue) fn ret(r: isize) -> i32 {
        if r < 0 {
            -std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        } else {
            r.min(i32::MAX as isize) as i32
        }
    }

    pub(in crate::queue) fn retry(mut f: impl FnMut() -> isize) -> i32 {
        loop {
            let r = ret(f());
            if r != -libc::EINTR {
                return r;
            }
        }
    }

    // SAFETY for every call below: arguments are integers, raw fd numbers and memory
    // within a `Mem`'s length, vouched for by its maker, or locals that outlive the call.
    // A raw number names whatever the caller holds open. A stale one gets `EBADF` or acts
    // on another descriptor, never on memory. `close` takes a number the queue owns, see
    // `Queue::close`. In `recv_msg_out` the name room and control bytes lie inside `m`
    // after its 16-byte header, as `head <= m.len()` is checked first, its sum checked.

    /// `f` with each blocking descriptor of `fds` non-blocking, put back after. Negative
    /// numbers are skipped. A flag that cannot be read or set fails the call, not risking
    /// a block.
    pub(super) fn unblocked(fds: [RawFd; 2], f: impl FnOnce() -> i32) -> i32 {
        let mut old = [-1; 2];
        let mut r = 0;
        for (k, &fd) in fds.iter().enumerate() {
            if fd < 0 || (k == 1 && fd == fds[0]) {
                continue;
            }
            let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if fl < 0 {
                r = ret(-1);
                break;
            }
            if fl & libc::O_NONBLOCK != 0 {
                continue;
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
                r = ret(-1);
                break;
            }
            old[k] = fl;
        }
        if r == 0 {
            r = f();
        }
        for (&fd, fl) in fds.iter().zip(old) {
            if fl >= 0 {
                // Fails only for a number gone meanwhile, whose flag no longer matters.
                unsafe { libc::fcntl(fd, libc::F_SETFL, fl) };
            }
        }
        r
    }

    /// `connect(2)`, see [`unblocked`] for a blocking socket.
    pub(super) fn connect(fd: RawFd, to: SocketAddr) -> i32 {
        let any = SocketAddrAny::from(to);
        #[allow(clippy::unnecessary_cast)]
        let addr_len = any.addr_len() as libc::socklen_t;
        retry(|| unsafe { libc::connect(fd, any.as_ptr().cast(), addr_len) } as isize)
    }

    pub(super) fn recv(fd: RawFd, m: Mem) -> i32 {
        retry(|| unsafe { libc::recv(fd, m.ptr().cast(), m.len(), libc::MSG_DONTWAIT) })
    }

    pub(super) fn send(fd: RawFd, m: Mem) -> i32 {
        retry(|| unsafe {
            libc::send(
                fd,
                m.ptr().cast(),
                m.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        })
    }

    pub(super) fn send_to(fd: RawFd, m: Mem, to: SocketAddr) -> i32 {
        let any = SocketAddrAny::from(to);
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[allow(clippy::unnecessary_cast)]
        let addr_len = any.addr_len() as libc::socklen_t;
        retry(|| unsafe {
            libc::sendto(
                fd,
                m.ptr().cast(),
                m.len(),
                flags,
                any.as_ptr().cast(),
                addr_len,
            )
        })
    }

    pub(super) fn recv_from(
        fd: RawFd,
        m: Mem,
        name: &mut SocketAddrStorage,
        len: &mut libc::socklen_t,
    ) -> i32 {
        *len = size_of::<SocketAddrStorage>() as libc::socklen_t;
        let name: *mut libc::sockaddr = (name as *mut SocketAddrStorage).cast();
        retry(|| unsafe {
            libc::recvfrom(
                fd,
                m.ptr().cast(),
                m.len(),
                libc::MSG_DONTWAIT,
                name,
                &mut *len,
            )
        })
    }

    pub(super) fn send_msg(fd: RawFd, m: Mem, control: Mem, to: Option<SocketAddr>) -> i32 {
        let any = to.map(SocketAddrAny::from);
        let mut iov = libc::iovec {
            iov_base: m.ptr().cast(),
            iov_len: m.len(),
        };
        // SAFETY: a header of integers and pointers, all zeros is a value.
        let mut hdr: libc::msghdr = unsafe { core::mem::zeroed() };
        (hdr.msg_iov, hdr.msg_iovlen) = (&mut iov, 1);
        (hdr.msg_control, hdr.msg_controllen) = (control.ptr().cast(), control.len() as _);
        if let Some(any) = &any {
            #[allow(clippy::unnecessary_cast)]
            let addr_len = any.addr_len() as libc::socklen_t;
            (hdr.msg_name, hdr.msg_namelen) = (any.as_ptr().cast_mut().cast(), addr_len);
        }
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        retry(|| unsafe { libc::sendmsg(fd, &hdr, flags) })
    }

    /// Receive into `m` in `io_uring_recvmsg_out` layout. Returns total bytes.
    pub(super) fn recv_msg_out(fd: RawFd, m: Mem, name: bool, control: u32) -> i32 {
        let name_room = if name {
            size_of::<SocketAddrStorage>()
        } else {
            0
        };
        let Some(head) = super::super::recv_msg_head(name, control).filter(|&head| head <= m.len())
        else {
            return -libc::ENOBUFS;
        };
        // At most what keeps the total an `i32` count.
        let body = m.part(head, i32::MAX as usize - head);
        let mut iov = libc::iovec {
            iov_base: body.ptr().cast(),
            iov_len: body.len(),
        };
        // SAFETY: a header of integers and pointers, all zeros is a value.
        let mut hdr: libc::msghdr = unsafe { core::mem::zeroed() };
        (hdr.msg_iov, hdr.msg_iovlen) = (&mut iov, 1);
        let room = m.ptr().wrapping_add(16);
        if name_room > 0 {
            (hdr.msg_name, hdr.msg_namelen) = (room.cast(), name_room as libc::socklen_t);
        }
        if control > 0 {
            (hdr.msg_control, hdr.msg_controllen) =
                (room.wrapping_add(name_room).cast(), control as _);
        }
        let n = retry(|| unsafe { libc::recvmsg(fd, &mut hdr, libc::MSG_DONTWAIT) });
        if n < 0 {
            return n;
        }
        #[allow(clippy::unnecessary_cast)]
        let words = [
            hdr.msg_namelen as u32,
            word(hdr.msg_controllen),
            n as u32,
            hdr.msg_flags as u32,
        ];
        // SAFETY: `m` holds the header's sixteen bytes, checked above.
        unsafe { core::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), m.ptr(), 16) };
        // `n` is at most the body, so the sum fits, saturated all the same.
        i32::try_from(head + n as usize).unwrap_or(i32::MAX)
    }

    /// A `msghdr` length as a header word, `usize` on Linux and `u32` on Apple.
    fn word(len: impl TryInto<u32>) -> u32 {
        len.try_into().unwrap_or(u32::MAX)
    }

    /// Payload length from a [`recv_msg_out`] header.
    pub(super) fn payload_of(m: Mem) -> u32 {
        let mut w = [0u8; 4];
        // SAFETY: the header was written, at least sixteen bytes.
        unsafe { core::ptr::copy_nonoverlapping(m.ptr().wrapping_add(8), w.as_mut_ptr(), 4) };
        u32::from_ne_bytes(w)
    }

    pub(super) fn truncate(fd: RawFd, len: u64) -> i32 {
        retry(|| unsafe { ftruncate_wide(fd, len.cast_signed()) } as isize)
    }

    pub(super) fn set_sockopt(fd: RawFd, level: u32, name: u32, v: Mem) -> i32 {
        let len = v.len() as libc::socklen_t;
        retry(
            || unsafe { libc::setsockopt(fd, level as i32, name as i32, v.ptr().cast(), len) }
                as isize,
        )
    }

    /// Plain `read(2)` or `write(2)` at the position, which may block.
    pub(super) fn rw(fd: RawFd, m: Mem, write: bool) -> i32 {
        retry(|| unsafe {
            match write {
                true => libc::write(fd, m.ptr().cast(), m.len()),
                false => libc::read(fd, m.ptr().cast(), m.len()),
            }
        })
    }

    /// A regular file or block device, which epoll cannot wait on.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn regular(fd: RawFd) -> bool {
        let mode = type_of(fd);
        mode == Some(libc::S_IFREG as u32) || mode == Some(libc::S_IFBLK as u32)
    }

    /// A socket.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn socket(fd: RawFd) -> bool {
        type_of(fd) == Some(libc::S_IFSOCK as u32)
    }

    /// The `S_IFMT` bits of `fd`'s mode, `None` when `fstat` fails.
    #[allow(clippy::unnecessary_cast)]
    fn type_of(fd: RawFd) -> Option<u32> {
        let mut st = core::mem::MaybeUninit::<stat_wide>::uninit();
        if unsafe { fstat_wide(fd, st.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `fstat` succeeded and filled it.
        Some((unsafe { st.assume_init() }.st_mode as u32) & (libc::S_IFMT as u32))
    }

    /// Lacks `O_NONBLOCK`. A failed ask counts as blocking, the cautious answer.
    pub(super) fn blocks(fd: RawFd) -> bool {
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        fl < 0 || fl & libc::O_NONBLOCK == 0
    }

    /// An open descriptor number.
    pub(super) fn is_open(fd: RawFd) -> bool {
        (unsafe { libc::fcntl(fd, libc::F_GETFD) }) >= 0
    }

    pub(super) fn pread(fd: RawFd, m: Mem, at: u64) -> i32 {
        retry(|| unsafe { pread_wide(fd, m.ptr().cast(), m.len(), at.cast_signed()) })
    }

    pub(super) fn pwrite(fd: RawFd, m: Mem, at: u64) -> i32 {
        retry(|| unsafe { pwrite_wide(fd, m.ptr().cast(), m.len(), at.cast_signed()) })
    }

    /// How a pending connect went, `EAGAIN` while it goes on, as an event of the file that
    /// had the number before may wake it. `ENOTCONN` when another call took the error.
    pub(super) fn connected(fd: RawFd) -> i32 {
        if has_peer(fd) == 0 {
            return 0;
        }
        if poll(fd, libc::POLLOUT as u32) == 0 {
            return -libc::EAGAIN;
        }
        match pending_error(fd) {
            0 => has_peer(fd),
            error => error,
        }
    }

    fn has_peer(fd: RawFd) -> i32 {
        // SAFETY: an address is plain bytes, all zeros is one.
        let mut name: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
        let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        ret(unsafe { libc::getpeername(fd, (&raw mut name).cast(), &mut len) } as isize)
    }

    /// `SO_ERROR`, which reading clears.
    fn pending_error(fd: RawFd) -> i32 {
        let mut err: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        let p = (&mut err as *mut libc::c_int).cast();
        match ret(
            unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, p, &mut len) } as isize,
        ) {
            0 => -err,
            r => r,
        }
    }

    /// Ready subset of `events`, or zero.
    pub(super) fn poll(fd: RawFd, events: u32) -> i32 {
        let mut one = libc::pollfd {
            fd,
            events: events as i16,
            revents: 0,
        };
        match retry(|| unsafe { libc::poll(&mut one, 1, 0) } as isize) {
            r if r < 0 => r,
            _ => {
                (one.revents as u16 as i32)
                    & (events as i32 | libc::POLLERR as i32 | libc::POLLHUP as i32)
            }
        }
    }

    pub(in crate::queue) fn path(m: Mem) -> *const libc::c_char {
        if m.is_empty() {
            c"".as_ptr()
        } else {
            m.ptr().cast()
        }
    }

    pub(super) fn open(dir: RawFd, p: Mem, flags: i32, mode: Mode) -> i32 {
        let mode = mode_arg(mode);
        retry(|| unsafe { openat_wide(dir, path(p), flags, mode) } as isize)
    }

    /// A mode as variadic `openat(2)` takes it. `mode_t` is `u16` on Apple targets.
    #[allow(clippy::useless_conversion)]
    pub(in crate::queue) fn mode_arg(mode: Mode) -> libc::c_uint {
        libc::c_uint::from(mode.bits())
    }

    pub(super) fn rename(from_dir: RawFd, from: Mem, to_dir: RawFd, to: Mem) -> i32 {
        retry(|| unsafe { libc::renameat(from_dir, path(from), to_dir, path(to)) } as isize)
    }

    pub(super) fn unlink(dir: RawFd, p: Mem, rmdir: bool) -> i32 {
        let flags = if rmdir { libc::AT_REMOVEDIR } else { 0 };
        retry(|| unsafe { libc::unlinkat(dir, path(p), flags) } as isize)
    }

    pub(super) fn mkdir(dir: RawFd, p: Mem, mode: Mode) -> i32 {
        retry(|| unsafe { libc::mkdirat(dir, path(p), mode.bits() as libc::mode_t) } as isize)
    }

    pub(super) fn close(fd: RawFd) -> i32 {
        // Not retried, the fd is closed even after EINTR.
        ret(unsafe { libc::close(fd) } as isize)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::collections::BTreeSet;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use rustix::io::Errno;

    use super::super::{Cqe, Key, NONE, Op, Owned, Queue, Setup, Want};

    fn ready_queue(ops: usize) -> Queue {
        Queue::new(Owned::new(ops, 0), Setup::new(Want::READINESS)).expect("readiness queue")
    }

    /// A pressure trigger or a mount table tells an event to the wait and then no more.
    #[test]
    fn a_poll_gets_an_event_the_wait_took_from_its_file() {
        for multi in [false, true] {
            let mut queue = ready_queue(4);
            queue.reserve_fds(64);
            let file = rustix::event::eventfd(0, rustix::event::EventfdFlags::CLOEXEC);
            let file = file.expect("eventfd");
            let events = libc::POLLPRI as u32;
            let fd = super::Fd::Raw(file.as_raw_fd());
            let poll = Op::Poll { fd, events, multi };
            queue.push(poll, 1).expect("poll");
            let told = events | libc::POLLERR as u32 | libc::POLLOUT as u32;
            queue.run(file.as_raw_fd(), super::Wait::Poll, told);
            let done = queue.pop().expect("told");
            assert_eq!(done.result(), Ok(events | libc::POLLERR as u32));
            assert_eq!(done.more(), multi);
        }
    }

    fn push_timer_at(queue: &mut Queue, deadline: Instant, user: u64) -> Key {
        let key = queue
            .push(
                Op::Timeout {
                    after: Duration::from_secs(3600),
                },
                user,
            )
            .expect("push timeout");
        let slot_idx = key.slot();
        assert!(queue.timer_remove(slot_idx));
        queue.timer_push(slot_idx, deadline);
        key
    }

    fn assert_heap_valid(queue: &Queue) {
        let heap = &queue.timer_heap;
        assert!(heap.len() <= queue.slots.len());
        let mut seen = vec![false; queue.slots.len()];
        for (pos, timer) in heap.iter().enumerate() {
            let slot_idx = timer.slot as usize;
            assert!(!seen[slot_idx], "duplicate slot in timer heap");
            seen[slot_idx] = true;
            assert_eq!(queue.slots[slot_idx].heap_pos, pos as u32);
            if pos > 0 {
                assert!(heap[(pos - 1) / 2] < *timer, "heap order violated");
            }
        }
        for (slot, seen) in queue.slots.iter().zip(seen) {
            assert_eq!(slot.heap_pos == NONE, !seen);
        }
        let expected_min = heap.iter().map(|timer| timer.at).min();
        assert_eq!(queue.earliest(), expected_min);
    }

    fn reap_all(queue: &mut Queue) -> Vec<Cqe> {
        let mut out = Vec::new();
        while let Some(cqe) = queue.pop() {
            out.push(cqe);
        }
        out
    }

    fn next_rand(state: &mut u64) -> u64 {
        let mut mixed = *state;
        mixed ^= mixed << 13;
        mixed ^= mixed >> 7;
        mixed ^= mixed << 17;
        *state = mixed;
        mixed
    }

    /// A file past 2 GiB is told regular. The 32-bit `fstat` of 32-bit glibc fails on it
    /// with `EOVERFLOW`, which made it look pollable and its positioned read fail on epoll.
    #[test]
    fn a_file_past_two_gib_is_regular() {
        let name = format!("stein-io-regular-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(3 << 30).expect("sparse");
        let regular = super::sys::regular(file.as_raw_fd());
        let _ = std::fs::remove_file(&path);
        assert!(regular, "a sparse 3 GiB file is not regular");
    }

    #[test]
    fn timer_heap_empty_behavior() {
        let mut queue = ready_queue(8);
        assert_eq!(queue.earliest(), None);
        assert_eq!(queue.next_deadline(), None);
        assert_eq!(queue.timer_pop_root(), None);
        let idle = queue.fresh_slot().expect("a slot");
        assert!(!queue.timer_remove(idle));
        queue.fire_due_at(Instant::now());
        assert_eq!(queue.pop(), None);
        assert_heap_valid(&queue);
    }

    #[test]
    fn timer_heap_push_and_pop_sorted_order() {
        let mut queue = ready_queue(16);
        let base = Instant::now();
        let offsets = [50u64, 10, 40, 20, 60, 5, 30, 15];
        for offset in offsets {
            push_timer_at(&mut queue, base + Duration::from_millis(offset), offset);
            assert_heap_valid(&queue);
        }
        assert_eq!(queue.earliest(), Some(base + Duration::from_millis(5)));
        assert_eq!(queue.next_deadline(), Some(base + Duration::from_millis(5)));

        queue.fire_due_at(base + Duration::from_millis(25));
        let first_batch = reap_all(&mut queue);
        let first_users: Vec<(u64, Result<u32, Errno>)> = first_batch
            .iter()
            .map(|cqe| (cqe.user, cqe.result()))
            .collect();
        assert_eq!(
            first_users,
            vec![
                (5, Err(Errno::TIME)),
                (10, Err(Errno::TIME)),
                (15, Err(Errno::TIME)),
                (20, Err(Errno::TIME)),
            ]
        );
        assert_heap_valid(&queue);
        assert_eq!(queue.earliest(), Some(base + Duration::from_millis(30)));

        queue.fire_due_at(base + Duration::from_millis(100));
        let second_batch = reap_all(&mut queue);
        let second_users: Vec<(u64, Result<u32, Errno>)> = second_batch
            .iter()
            .map(|cqe| (cqe.user, cqe.result()))
            .collect();
        assert_eq!(
            second_users,
            vec![
                (30, Err(Errno::TIME)),
                (40, Err(Errno::TIME)),
                (50, Err(Errno::TIME)),
                (60, Err(Errno::TIME)),
            ]
        );
        assert_eq!(queue.timer_heap.len(), 0);
        assert_eq!(queue.in_flight(), 0);
        assert_heap_valid(&queue);
    }

    #[test]
    fn timer_heap_duplicate_deadlines_break_ties_by_slot() {
        let mut queue = ready_queue(16);
        let base = Instant::now();
        let shared = base + Duration::from_millis(10);
        let later = push_timer_at(&mut queue, base + Duration::from_millis(20), 999);
        let mut dup_keys = Vec::new();
        for index in 0..6u64 {
            let key = push_timer_at(&mut queue, shared, index);
            dup_keys.push((key, index));
            assert_heap_valid(&queue);
        }
        let earlier = push_timer_at(&mut queue, base + Duration::from_millis(5), 888);
        assert_heap_valid(&queue);

        let removed = dup_keys.remove(2);
        assert!(queue.cancel(removed.0));
        let cancelled = queue.pop().expect("cancelled cqe");
        assert_eq!(cancelled.user, removed.1);
        assert_eq!(cancelled.result(), Err(Errno::CANCELED));
        assert_heap_valid(&queue);

        queue.fire_due_at(base + Duration::from_millis(25));
        let fired = reap_all(&mut queue);
        dup_keys.sort_by_key(|entry| entry.0.slot());
        let mut expected_users = vec![888];
        expected_users.extend(dup_keys.iter().map(|entry| entry.1));
        expected_users.push(999);
        let actual_users: Vec<u64> = fired.iter().map(|cqe| cqe.user).collect();
        assert_eq!(actual_users, expected_users);
        assert!(fired.iter().all(|cqe| cqe.result() == Err(Errno::TIME)));
        assert!(!queue.cancel(earlier));
        assert!(!queue.cancel(later));
        assert_heap_valid(&queue);
    }

    #[test]
    fn timer_heap_cancel_head_middle_tail_and_sift_directions() {
        let mut queue = ready_queue(16);
        let base = Instant::now();
        // Insertion order produces heap [10, 50, 15, 60, 70, 20, 25] without sifting.
        let offsets = [10u64, 50, 15, 60, 70, 20, 25];
        let mut keys = Vec::new();
        for offset in offsets {
            keys.push(push_timer_at(
                &mut queue,
                base + Duration::from_millis(offset),
                offset,
            ));
            assert_heap_valid(&queue);
        }

        // Removing pos 3 (60) moves tail (25) to pos 3, which must sift up past 50 to pos 1.
        assert_eq!(queue.slots[keys[3].slot() as usize].heap_pos, 3);
        assert!(queue.cancel(keys[3]));
        assert!(!queue.cancel(keys[3]));
        assert_eq!(queue.slots[keys[6].slot() as usize].heap_pos, 1);
        assert_heap_valid(&queue);

        // Cancel head (10) so replacement sifts down from root.
        assert_eq!(queue.slots[keys[0].slot() as usize].heap_pos, 0);
        assert!(queue.cancel(keys[0]));
        assert_heap_valid(&queue);
        assert_eq!(queue.earliest(), Some(base + Duration::from_millis(15)));

        // Cancel current tail.
        let tail_slot = queue.timer_heap[queue.timer_heap.len() - 1].slot;
        let tail_key = keys
            .iter()
            .copied()
            .find(|key| key.slot() == tail_slot)
            .expect("tail key");
        let tail_user = queue.slots[tail_slot as usize].user;
        assert!(queue.cancel(tail_key));
        assert_heap_valid(&queue);

        let cancelled = reap_all(&mut queue);
        let cancelled_users: Vec<u64> = cancelled.iter().map(|cqe| cqe.user).collect();
        assert_eq!(cancelled_users, vec![60, 10, tail_user]);
        assert!(
            cancelled
                .iter()
                .all(|cqe| cqe.result() == Err(Errno::CANCELED))
        );

        queue.fire_due_at(base + Duration::from_millis(100));
        let fired = reap_all(&mut queue);
        let mut remaining: Vec<u64> = offsets
            .into_iter()
            .filter(|offset| *offset != 60 && *offset != 10 && *offset != tail_user)
            .collect();
        remaining.sort_unstable();
        let fired_users: Vec<u64> = fired.iter().map(|cqe| cqe.user).collect();
        assert_eq!(fired_users, remaining);
        assert_heap_valid(&queue);
    }

    fn drain_due_expected(
        queue: &mut Queue,
        cutoff: Instant,
        active: &mut Vec<(Key, Instant, u64)>,
        expected: &mut BTreeSet<(Instant, u32, u64)>,
    ) {
        queue.fire_due_at(cutoff);
        while expected.first().is_some_and(|entry| entry.0 <= cutoff) {
            let Some((_deadline, _slot, tag)) = expected.pop_first() else {
                break;
            };
            active.retain(|entry| entry.2 != tag);
            let cqe = queue.pop().expect("fired cqe");
            assert_eq!(cqe.user, tag);
            assert_eq!(cqe.result(), Err(Errno::TIME));
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn timer_heap_stress_randomized() {
        let mut queue = ready_queue(256);
        let base = Instant::now();
        let mut rng_state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_user = 1u64;
        let mut active: Vec<(Key, Instant, u64)> = Vec::new();
        let mut expected: BTreeSet<(Instant, u32, u64)> = BTreeSet::new();

        for step in 0..1500u64 {
            let roll = next_rand(&mut rng_state) % 100;
            if (roll < 55 && active.len() < 256) || active.is_empty() {
                let offset_ms = next_rand(&mut rng_state) % 400;
                let deadline = base + Duration::from_millis(offset_ms);
                let tag = next_user;
                next_user += 1;
                let key = push_timer_at(&mut queue, deadline, tag);
                active.push((key, deadline, tag));
                expected.insert((deadline, key.slot(), tag));
            } else if roll < 80 {
                let pick = (next_rand(&mut rng_state) as usize) % active.len();
                let (key, deadline, tag) = active.swap_remove(pick);
                assert!(expected.remove(&(deadline, key.slot(), tag)));
                assert!(queue.cancel(key));
                let cqe = queue.pop().expect("cancelled cqe");
                assert_eq!(cqe.user, tag);
                assert_eq!(cqe.result(), Err(Errno::CANCELED));
            } else {
                let cutoff_ms = next_rand(&mut rng_state) % 420;
                let cutoff = base + Duration::from_millis(cutoff_ms);
                drain_due_expected(&mut queue, cutoff, &mut active, &mut expected);
            }
            assert_eq!(queue.timer_heap.len(), expected.len());
            assert_eq!(queue.earliest(), expected.first().map(|entry| entry.0));
            if step % 16 == 0 {
                assert_heap_valid(&queue);
            }
        }

        drain_due_expected(
            &mut queue,
            base + Duration::from_millis(500),
            &mut active,
            &mut expected,
        );
        assert_eq!(queue.timer_heap.len(), 0);
        assert_eq!(queue.in_flight(), 0);
        assert_heap_valid(&queue);
    }

    #[test]
    fn timer_heap_store_roundtrip() {
        let mut queue = ready_queue(32);
        let base = Instant::now();
        for offset in [30u64, 10, 20] {
            push_timer_at(&mut queue, base + Duration::from_millis(offset), offset);
        }
        assert_heap_valid(&queue);

        let store = queue.into_store().expect("store returned");
        assert_eq!(store.ops(), 32);
        let mut reused =
            Queue::new(store, Setup::new(Want::READINESS)).expect("reused readiness queue");
        assert_eq!(reused.timer_heap.len(), 0);
        assert_eq!(reused.earliest(), None);
        assert_heap_valid(&reused);

        let key = push_timer_at(&mut reused, base + Duration::from_millis(10), 42);
        assert_heap_valid(&reused);
        assert!(reused.cancel(key));
        let cqe = reused.pop().expect("reused cancelled cqe");
        assert_eq!(cqe.user, 42);
        assert_eq!(cqe.result(), Err(Errno::CANCELED));
        assert_heap_valid(&reused);
    }
}

#[cfg(kani)]
mod kani_proofs;
