//! The fake `io_uring`. Entries are taken as the real crate encoded them and read by the
//! kernel's layout, so everything above the ring's two queues is production code.
//!
//! A request goes through [`Stage`]s. Task work, the part of the kernel that runs in the
//! submitter's own calls, issues links and posts what finished elsewhere. When it runs
//! depends on how the ring was set up, see [`Kernel::ring_look`] and [`Kernel::ring_enter`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU16, Ordering};

use super::kernel::{Desc, Kernel, NONE, Object, Owner, Span, note};
use super::mix::{Backing, Knob};

/// `struct io_uring_sqe`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) opcode: u8,
    pub(super) flags: u8,
    pub(super) ioprio: u16,
    pub(super) fd: i32,
    pub(super) off: u64,
    pub(super) addr: u64,
    pub(super) len: u32,
    pub(super) op_flags: u32,
    pub(super) user: u64,
    pub(super) buf: u16,
    pub(super) personality: u16,
    pub(super) other_fd: i32,
    pub(super) addr3: u64,
    pub(super) pad: u64,
}

const _: () = assert!(size_of::<Entry>() == 64);

/// The chain of values posted to a ring, which only keeps them in order.
const POSTS: u32 = u32::MAX;

impl Entry {
    const NOP: Entry = Entry {
        opcode: code::NOP,
        flags: 0,
        ioprio: 0,
        fd: -1,
        off: 0,
        addr: 0,
        len: 0,
        op_flags: 0,
        user: 0,
        buf: 0,
        personality: 0,
        other_fd: 0,
        addr3: 0,
        pad: 0,
    };
}

/// `struct io_uring_cqe`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Reply {
    pub(super) user: u64,
    pub(super) res: i32,
    pub(super) flags: u32,
}

const _: () = assert!(size_of::<Reply>() == 16);

const FIXED_FILE: u8 = 1 << 0;
const LINK: u8 = 1 << 2;
const ASYNC: u8 = 1 << 4;
pub(super) const BUFFER_SELECT: u8 = 1 << 5;
const GETEVENTS: u32 = 1;
/// `IO_LOCAL_TW_DEFAULT_MAX`, pieces of task work an enter runs when it waits for nothing.
const PORTION: usize = 20;
/// Times the crate asks for the cancel of a started member again.
const ASKED_AGAIN: u8 = 3;
const F_BUFFER: u32 = 1;
const F_MORE: u32 = 2;

pub(super) mod code {
    pub(in crate::sim) const NOP: u8 = 0;
    pub(in crate::sim) const FSYNC: u8 = 3;
    pub(in crate::sim) const READ_FIXED: u8 = 4;
    pub(in crate::sim) const WRITE_FIXED: u8 = 5;
    pub(in crate::sim) const POLL_ADD: u8 = 6;
    pub(in crate::sim) const SYNC_FILE_RANGE: u8 = 8;
    pub(in crate::sim) const SENDMSG: u8 = 9;
    pub(in crate::sim) const RECVMSG: u8 = 10;
    pub(in crate::sim) const TIMEOUT: u8 = 11;
    pub(in crate::sim) const ACCEPT: u8 = 13;
    pub(in crate::sim) const ASYNC_CANCEL: u8 = 14;
    pub(in crate::sim) const CONNECT: u8 = 16;
    pub(in crate::sim) const FALLOCATE: u8 = 17;
    pub(in crate::sim) const OPENAT: u8 = 18;
    pub(in crate::sim) const CLOSE: u8 = 19;
    pub(in crate::sim) const STATX: u8 = 21;
    pub(in crate::sim) const READ: u8 = 22;
    pub(in crate::sim) const WRITE: u8 = 23;
    pub(in crate::sim) const FADVISE: u8 = 24;
    pub(in crate::sim) const SEND: u8 = 26;
    pub(in crate::sim) const RECV: u8 = 27;
    pub(in crate::sim) const OPENAT2: u8 = 28;
    pub(in crate::sim) const SPLICE: u8 = 30;
    pub(in crate::sim) const RENAMEAT: u8 = 35;
    pub(in crate::sim) const UNLINKAT: u8 = 36;
    pub(in crate::sim) const MKDIRAT: u8 = 37;
    pub(in crate::sim) const MSG_RING: u8 = 40;
    pub(in crate::sim) const URING_CMD: u8 = 46;
    pub(in crate::sim) const FTRUNCATE: u8 = 55;
}

/// Names of the modelled entries, for traces. `?` for one that is not.
pub(super) fn name_of(opcode: u8) -> &'static str {
    match opcode {
        code::NOP => "nop",
        code::FSYNC => "fsync",
        code::READ_FIXED | code::READ => "read",
        code::WRITE_FIXED | code::WRITE => "write",
        code::POLL_ADD => "poll",
        code::SYNC_FILE_RANGE => "sync_range",
        code::SENDMSG => "sendmsg",
        code::RECVMSG => "recvmsg",
        code::TIMEOUT => "timeout",
        code::ACCEPT => "accept",
        code::ASYNC_CANCEL => "cancel",
        code::CONNECT => "connect",
        code::FALLOCATE => "fallocate",
        code::OPENAT | code::OPENAT2 => "open",
        code::CLOSE => "close",
        code::STATX => "statx",
        code::FADVISE => "fadvise",
        code::SEND => "send",
        code::RECV => "recv",
        code::SPLICE => "splice",
        code::RENAMEAT => "rename",
        code::UNLINKAT => "unlink",
        code::MKDIRAT => "mkdir",
        code::MSG_RING => "msg_ring",
        code::URING_CMD => "uring_cmd",
        code::FTRUNCATE => "ftruncate",
        _ => "?",
    }
}

/// Where a request stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    /// Waits for the link before it.
    Held,
    /// Task work issues it, again after a poll `woken`.
    Start { woken: bool },
    /// Waits for its descriptor to say one of these.
    Armed(u32),
    /// Waits for the clock.
    Timer(u64),
    /// With a worker thread, `running` once one took it, not done before `until`.
    Worker {
        running: bool,
        killed: bool,
        until: u64,
    },
    /// Over, task work posts it.
    Finish { res: i32, flags: u32 },
}

/// What one try of a request came to.
pub(super) enum Outcome {
    Done(i32),
    /// Final with a provided buffer.
    DoneWith(i32, u16),
    /// A multishot delivery, more to come.
    More(i32),
    MoreWith(i32, u16),
    /// Would block until the descriptor says one of these.
    Wait(u32),
    /// Would block without a poll, so a worker does it.
    Punt,
    /// Waits for the clock, its stage is set.
    Parked,
}

pub(super) struct Request {
    pub(super) entry: Entry,
    /// Shared by the links of one chain, zero for none.
    pub(super) chain: u32,
    pub(super) stage: Stage,
    /// The open file once looked up, held until the end. A splice's source too.
    pub(super) desc: u32,
    pub(super) source: u32,
    /// Data, control, name and length word, what the kernel may still touch.
    pub(super) uses: [Span; 4],
    /// Bytes moved by earlier tries.
    pub(super) done: u32,
    /// Copied at submission.
    pub(super) paths: [Vec<u8>; 2],
    /// Copied too, a timeout's nanoseconds, an open's flags, or the name and control room
    /// of a multishot message in the two halves.
    pub(super) number: u64,
    pub(super) to: Option<std::net::SocketAddr>,
    /// The errno the kernel gave as it took the entry, zero for none.
    pub(super) refused: i32,
    /// Has a link before it.
    pub(super) follows: bool,
    /// Its place in the task work, zero for not in it yet.
    pub(super) ticket: u32,
    /// Cancels that missed it once it was task work's.
    pub(super) missed: u8,
}

pub(super) struct Group {
    pub(super) id: u16,
    pub(super) base: usize,
    pub(super) entries: u16,
    pub(super) head: u16,
}

pub(super) struct Ring {
    pub(super) entries: usize,
    pub(super) cq_entries: usize,
    pub(super) mode: Backing,
    pub(super) sq: Vec<Entry>,
    pub(super) cq: VecDeque<Reply>,
    pub(super) overflow: VecDeque<Reply>,
    pub(super) requests: Vec<Request>,
    pub(super) groups: Vec<Group>,
    pub(super) fixed: Vec<Span>,
    pub(super) files: Vec<u32>,
    pub(super) chains: u32,
    pub(super) tickets: u32,
    /// Its last descriptor is closed.
    pub(super) gone: bool,
}

impl Ring {
    /// Requests that still use memory or descriptors of the program.
    pub(super) fn in_use(&self) -> usize {
        let used = self
            .requests
            .iter()
            .filter(|request| !request.is(&[code::NOP]));
        used.count()
    }

    /// Completions wait to be read.
    pub(super) fn has_news(&self) -> bool {
        !self.cq.is_empty() || !self.overflow.is_empty()
    }

    /// What a poll of the ring's descriptor tells, task work put off for the program included.
    pub(super) fn has_work(&self) -> bool {
        let runs =
            |request: &Request| matches!(request.stage, Stage::Start { .. } | Stage::Finish { .. });
        self.has_news() || self.requests.iter().any(runs)
    }
}

impl Request {
    pub(super) fn is(&self, opcodes: &[u8]) -> bool {
        opcodes.contains(&self.entry.opcode)
    }

    /// The result of a cancel, the bytes that moved before it if any did.
    fn halted(&self) -> i32 {
        match self.done {
            0 => -libc::ECANCELED,
            done => done as i32,
        }
    }

    /// `MSG_WAITALL` keeps a transfer going until all of it moved.
    pub(super) fn whole(&self) -> bool {
        self.is(&[code::SEND, code::RECV]) && self.entry.op_flags & libc::MSG_WAITALL as u32 != 0
    }

    /// Whether the end with `res` breaks the chain, see io_uring_linked_requests(7).
    pub(super) fn breaks(&self, res: i32) -> bool {
        let exact = self.whole()
            || self.is(&[
                code::READ,
                code::WRITE,
                code::READ_FIXED,
                code::WRITE_FIXED,
                code::SPLICE,
            ]);
        res < 0 || (exact && res as u32 != self.entry.len)
    }

    /// Whether the kernel looks a number up when it issues it.
    fn needs_file(&self) -> bool {
        !self.is(&[
            code::NOP,
            code::TIMEOUT,
            code::ASYNC_CANCEL,
            code::OPENAT,
            code::OPENAT2,
            code::STATX,
            code::RENAMEAT,
            code::UNLINKAT,
            code::MKDIRAT,
            code::CLOSE,
        ])
    }

    /// Its descriptor is the directory of a path.
    fn on_path(&self) -> bool {
        self.is(&[
            code::OPENAT,
            code::OPENAT2,
            code::STATX,
            code::RENAMEAT,
            code::UNLINKAT,
            code::MKDIRAT,
        ])
    }

    /// Descriptor numbers it has still to look up, a path's directory too.
    fn numbers(&self) -> [i32; 2] {
        let none = -1;
        let by_index = self.entry.flags & FIXED_FILE != 0;
        let looked_up = self.desc != NONE || matches!(self.stage, Stage::Finish { .. });
        if looked_up || by_index || self.is(&[code::NOP, code::TIMEOUT, code::ASYNC_CANCEL]) {
            return [none; 2];
        }
        match self.entry.opcode {
            code::SPLICE => [self.entry.fd, self.entry.other_fd],
            code::RENAMEAT => [self.entry.fd, self.entry.len as i32],
            _ => [self.entry.fd, none],
        }
    }
}

impl Kernel {
    /// `io_uring_setup`. Refuses the flags this kernel is too old for.
    pub(super) fn ring_setup(
        &mut self,
        entries: u32,
        cq_entries: u32,
        mode: Backing,
    ) -> Result<(i32, u32), i32> {
        let known = match self.backing {
            Backing::Deferred => true,
            Backing::Coop => mode != Backing::Deferred,
            Backing::Plain => mode == Backing::Plain,
            Backing::Epoll => return Err(libc::ENOSYS),
        };
        if !known {
            return Err(libc::EINVAL);
        }
        let index = self.rings.len() as u32;
        let cq_entries = match self.roll(Knob::small_cq) {
            true => self.rng.between(2, 8),
            false => cq_entries,
        };
        let entries = match self.roll(Knob::small_sq) {
            true => self.rng.between(2, 8),
            false => entries,
        };
        self.rings.push(Ring {
            entries: entries as usize,
            cq_entries: cq_entries as usize,
            mode,
            sq: Vec::with_capacity(entries as usize),
            cq: VecDeque::with_capacity(cq_entries as usize),
            overflow: VecDeque::new(),
            requests: Vec::with_capacity(32),
            groups: Vec::new(),
            fixed: Vec::new(),
            files: Vec::new(),
            chains: 0,
            tickets: 0,
            gone: false,
        });
        let fd = self.open(Object::Ring(index), false, Owner::Crate);
        Ok((fd, index))
    }

    fn ring(&mut self, ring: u32) -> &mut Ring {
        &mut self.rings[ring as usize]
    }

    pub(super) fn request(&mut self, ring: u32, at: usize) -> &mut Request {
        &mut self.rings[ring as usize].requests[at]
    }

    /// The program reads one of the queues. Time has passed since its last call, so workers
    /// may be done, and a ring without `DEFER_TASKRUN` may have had its task work run.
    pub(super) fn ring_look(&mut self, ring: u32) {
        let mode = self.ring(ring).mode;
        if mode == Backing::Deferred || self.ring(ring).requests.is_empty() {
            return;
        }
        if self.calm || self.rng.chance(self.mix.get(Knob::late) / 2) {
            self.workers(ring);
            self.task_work(ring);
        }
    }

    /// `IORING_SQ_TASKRUN`, set by the rings that asked for the flag.
    pub(super) fn ring_taskrun(&mut self, ring: u32) -> bool {
        self.ring(ring).mode != Backing::Plain && self.next_work(ring, true).is_some()
    }

    /// A ring in use has completions that only wait for a call to run them.
    pub(super) fn task_work_left(&mut self) -> bool {
        // One that runs task work in portions tells of the rest by its descriptor.
        let portions = self.mix.get(Knob::portion) > 0;
        (0..self.rings.len() as u32).any(|ring| {
            let held = self.ring(ring);
            let told = portions && held.mode == Backing::Deferred;
            !held.gone && !told && self.ring_taskrun(ring)
        })
    }

    /// `io_uring_enter(2)`. `until` is the wait's deadline.
    pub(super) fn ring_enter(
        &mut self,
        ring: u32,
        submit: u32,
        want: u32,
        flags: u32,
        until: Option<u64>,
    ) -> i32 {
        note!(
            self,
            "   enter(submit {submit}, want {want}, flags {flags:#x})"
        );
        let queued = self.ring(ring).sq.len().min(submit as usize);
        let full = self.ring(ring).sq.len() == self.ring(ring).entries;
        if full {
            self.saw("submission queue full");
        }
        let taken = self.admitted(ring, queued);
        if full && taken < queued {
            self.saw("submission queue full and no memory");
        }
        if queued > 0 && taken == 0 {
            note!(self, "   enter gives EAGAIN");
            self.saw("submit eagain");
            return -libc::EAGAIN;
        }
        if taken < queued {
            self.saw("submit short");
        }
        let taken = self.submit(ring, taken);
        self.workers(ring);
        let mut waited = 0;
        if flags & GETEVENTS != 0 && taken == queued {
            waited = self.get_events(ring, want as usize, until);
        }
        // Task work of the other setups runs on the way out of any call.
        if self.ring(ring).mode != Backing::Deferred {
            self.task_work(ring);
        }
        let res = match taken {
            0 => waited,
            taken => taken as i32,
        };
        if res != submit as i32 {
            note!(self, "   enter gives {res}");
        }
        res
    }

    /// No entry fits before the next submit.
    pub(super) fn sq_full(&self) -> bool {
        let full = |ring: &Ring| ring.sq.len() >= ring.entries;
        self.rings.first().is_some_and(full)
    }

    /// The chain at the end of the submission queue, still open, has a close for its first.
    pub(super) fn chain_begins_with_close(&self) -> bool {
        let Some(ring) = self.rings.first() else {
            return false;
        };
        let members = ring.sq.iter().rev();
        let first = members.take_while(|entry| entry.flags & LINK != 0).last();
        first.is_some_and(|entry| entry.opcode == code::CLOSE)
    }

    /// Entries the kernel has memory for. A cut in a chain moves before it, unless
    /// `cut_chain` asks for what real memory pressure could do.
    fn admitted(&mut self, ring: u32, queued: usize) -> usize {
        if queued == 0 || self.calm {
            return queued;
        }
        if self.short > 0 {
            self.short -= 1;
            // Mostly not even for one.
            if self.rng.chance(500) {
                return 0;
            }
        } else if self.strikes(Knob::again) {
            self.short = self.rng.below(6);
        } else {
            return queued;
        }
        // Known, the driver forgets a cancel that finds the queue full and no memory.
        let full = queued == self.ring(ring).entries;
        if full && self.driver && self.mix.get(Knob::known) == 0 {
            return queued;
        }
        let mut cut = self.rng.below(queued as u32) as usize;
        if !self.strikes(Knob::cut_chain) {
            let sq = &self.ring(ring).sq;
            while cut > 0 && sq[cut - 1].flags & LINK != 0 {
                cut -= 1;
            }
        } else if cut > 0 && self.ring(ring).sq[cut - 1].flags & LINK != 0 {
            self.saw("chain cut");
        }
        cut
    }

    /// Take `count` entries. Without `IORING_SETUP_SUBMIT_ALL` it stops behind one it refused.
    fn submit(&mut self, ring: u32, count: usize) -> usize {
        let mut entries: Vec<Entry> = self.ring(ring).sq.drain(..count).collect();
        let (mut open, mut members) = (0, 0);
        let mut taken = 0;
        while taken < entries.len() {
            let entry = entries[taken];
            taken += 1;
            let linked = entry.flags & LINK != 0;
            members = if open == 0 { 1 } else { members + 1 };
            if members == 3 {
                self.saw("chain of three or more");
            }
            if open == 0 && linked {
                self.ring(ring).chains += 1;
                open = self.ring(ring).chains;
            }
            let mut request = self.prepare(entry, open);
            request.follows = members > 1;
            note!(
                self,
                "   sqe {} fd {} len {} user {:#x} chain {open}",
                name_of(entry.opcode),
                entry.fd,
                entry.len,
                entry.user
            );
            self.ring(ring).requests.push(request);
            if !linked {
                let refused = self.issue_first(ring, open);
                open = 0;
                if refused && self.ring(ring).mode == Backing::Plain {
                    break;
                }
            }
        }
        // The end of a submit ends a chain left open.
        if open != 0 {
            self.issue_first(ring, open);
        }
        let left = entries.split_off(taken);
        self.ring(ring).sq.splice(0..0, left);
        taken
    }

    /// Issue the entry just taken, or the first of the chain it closed. A chain with a member
    /// the kernel refused fails whole and runs nothing. True for that.
    fn issue_first(&mut self, ring: u32, chain: u32) -> bool {
        let requests = &self.ring(ring).requests;
        let at = match chain {
            0 => requests.len() - 1,
            _ => match requests.iter().position(|request| request.chain == chain) {
                Some(at) => at,
                None => return false,
            },
        };
        let members = &mut self.ring(ring).requests[at..];
        if members.iter().any(|member| member.refused != 0) {
            for member in members {
                let res = match member.refused {
                    0 => -libc::ECANCELED,
                    errno => errno,
                };
                member.stage = Stage::Finish { res, flags: 0 };
            }
            if chain != 0 {
                self.saw("chain refused at submit");
            }
            return true;
        }
        self.request(ring, at).stage = Stage::Start { woken: false };
        self.attempt(ring, at, false);
        false
    }

    /// Run a request until it ends, waits or goes to a worker.
    pub(super) fn attempt(&mut self, ring: u32, at: usize, worker: bool) {
        if !worker && self.request(ring, at).entry.flags & ASYNC != 0 && self.first_try(ring, at) {
            self.saw("punted");
            return self.punt(ring, at);
        }
        let mut outcome = match self.look_up(ring, at) {
            Ok(()) => self.perform(ring, at, worker),
            Err(errno) => Outcome::Done(errno),
        };
        let mut turns = 0;
        while let Outcome::More(_) | Outcome::MoreWith(..) = outcome {
            let (res, flags) = match outcome {
                Outcome::MoreWith(res, bid) => (res, F_BUFFER | u32::from(bid) << 16),
                Outcome::More(res) => (res, 0),
                _ => (0, 0),
            };
            // Without room in the queue, or by its own choice, the kernel ends it here.
            let full = self.ring(ring).cq.len() >= self.ring(ring).cq_entries;
            if full || !self.ring(ring).overflow.is_empty() || self.strikes(Knob::multi_end) {
                return self.end(ring, at, res, flags, worker);
            }
            let user = self.request(ring, at).entry.user;
            self.post(
                ring,
                Reply {
                    user,
                    res,
                    flags: flags | F_MORE,
                },
            );
            turns += 1;
            outcome = match self.request(ring, at).is(&[code::POLL_ADD]) {
                true => Outcome::Wait(self.request(ring, at).entry.op_flags),
                false => self.perform(ring, at, worker),
            };
            debug_assert!(turns < 10_000, "a multishot never dries up");
        }
        match outcome {
            Outcome::Done(res) => self.end(ring, at, res, 0, worker),
            Outcome::DoneWith(res, bid) => {
                self.end(ring, at, res, F_BUFFER | u32::from(bid) << 16, worker);
            }
            // The signal of a cancel ends what would wait.
            Outcome::Wait(_) if self.killed(ring, at) => {
                let res = match self.request(ring, at).halted() {
                    res if res < 0 && self.stays(ring, at) => -libc::EINTR,
                    res => res,
                };
                self.end(ring, at, res, 0, worker);
            }
            Outcome::Wait(events) if worker && self.stays(ring, at) => {
                self.block(ring, at, events);
            }
            Outcome::Wait(events) => self.arm(ring, at, events, worker),
            Outcome::Punt if !worker => self.punt(ring, at),
            _ => {}
        }
    }

    /// `io_uring_poll`, see [`Kernel::wait_readable`].
    pub(super) fn ring_readable(&mut self, ring: u32) -> bool {
        self.workers(ring);
        if self.ring(ring).mode != Backing::Deferred {
            self.task_work(ring);
        }
        self.ring(ring).has_news()
            || (self.ring(ring).mode == Backing::Deferred && self.next_work(ring, true).is_some())
    }

    /// A worker that went on with a link makes the call as a blocking one and stays in it.
    /// Only `IOSQE_ASYNC` lets it leave a request to a poll.
    fn stays(&mut self, ring: u32, at: usize) -> bool {
        let request = self.request(ring, at);
        request.entry.flags & ASYNC == 0 && !request.is(&[code::POLL_ADD])
    }

    /// The call waits inside the worker, or fails as `O_NONBLOCK` asks. Receives and sends do
    /// not look at that flag of the file, accept and read do.
    fn block(&mut self, ring: u32, at: usize, events: u32) {
        let request = self.request(ring, at);
        let (desc, looks) = (
            request.desc,
            request.is(&[code::ACCEPT, code::READ, code::WRITE]),
        );
        if looks && self.descs[desc as usize].nonblock {
            self.saw("worker eagain");
            // Known, see SIM.md. Without it such a member waits as any other.
            match self.mix.get(Knob::known) > 0 {
                true => self.end(ring, at, -libc::EAGAIN, 0, true),
                false => self.request(ring, at).stage = Stage::Armed(events),
            }
            return;
        }
        self.saw("member blocked on worker");
        self.request(ring, at).stage = Stage::Worker {
            running: true,
            killed: false,
            until: 0,
        };
    }

    /// Wait for the descriptor. What becomes ready since the try is not polled for, task
    /// work tries again. A multishot stands in the poll table all the same.
    fn arm(&mut self, ring: u32, at: usize, events: u32, worker: bool) {
        self.request(ring, at).stage = Stage::Armed(events);
        let desc = self.request(ring, at).desc;
        if worker || !self.strikes(Knob::race) {
            return;
        }
        // Taken off the table, so a wake of the world leaves the request alone.
        self.request(ring, at).stage = Stage::Held;
        for _ in 0..3 {
            self.world_moves();
        }
        let ready = self.readiness(desc) & (events | super::poll::ALWAYS) != 0;
        let entry = self.request(ring, at).entry;
        let multi = entry.ioprio != 0 || entry.opcode == code::POLL_ADD;
        self.request(ring, at).stage = match ready {
            true => Stage::Start { woken: multi },
            false => Stage::Armed(events),
        };
        if ready && !multi {
            note!(self, "   ready before its poll, left to task work");
            self.saw("raced before poll");
        }
    }

    fn killed(&mut self, ring: u32, at: usize) -> bool {
        matches!(
            self.request(ring, at).stage,
            Stage::Worker { killed: true, .. }
        )
    }

    fn first_try(&mut self, ring: u32, at: usize) -> bool {
        self.request(ring, at).stage != Stage::Start { woken: true }
    }

    fn punt(&mut self, ring: u32, at: usize) {
        let until = match self.strikes(Knob::wedge) {
            true => self.now + 3_000_000_000,
            false => 0,
        };
        self.request(ring, at).stage = Stage::Worker {
            running: false,
            killed: false,
            until,
        };
    }

    /// Look the number up, which happens when a request is issued and not before.
    fn look_up(&mut self, ring: u32, at: usize) -> Result<(), i32> {
        let request = self.request(ring, at);
        if request.desc != NONE || !request.needs_file() {
            return Ok(());
        }
        let entry = request.entry;
        let desc = match entry.flags & FIXED_FILE != 0 {
            true => self.ring(ring).files.get(entry.fd as usize).copied(),
            false => self.desc_of(entry.fd),
        };
        let desc = desc.filter(|desc| *desc != NONE).ok_or(-libc::EBADF)?;
        if entry.opcode == code::SPLICE {
            let source = self.desc_of(entry.other_fd).ok_or(-libc::EBADF)?;
            self.descs[source as usize].refs += 1;
            self.request(ring, at).source = source;
        }
        self.descs[desc as usize].refs += 1;
        self.request(ring, at).desc = desc;
        Ok(())
    }

    /// A request ended. Its completion goes out here, or by task work from a worker.
    fn end(&mut self, ring: u32, at: usize, res: i32, flags: u32, worker: bool) {
        if worker && self.ring(ring).mode == Backing::Deferred {
            self.request(ring, at).stage = Stage::Finish { res, flags };
            return;
        }
        self.finish(ring, at, res, flags, worker);
    }

    fn finish(&mut self, ring: u32, at: usize, res: i32, flags: u32, worker: bool) {
        let request = self.ring(ring).requests.remove(at);
        let breaks = request.breaks(res);
        let user = request.entry.user;
        self.post(ring, Reply { user, res, flags });
        for desc in [request.desc, request.source] {
            if desc != NONE {
                self.drop_ref(desc);
            }
        }
        if request.chain == 0 {
            return;
        }
        let in_worker = worker && self.strikes(Knob::punt);
        if breaks {
            self.saw(match res {
                -125 => "chain broken by cancel",
                0.. => "chain broken by short",
                _ => "chain broken by error",
            });
        }
        let gone = self.ring(ring).gone;
        let (mut next, mut onward) = (true, false);
        for member in &mut self.ring(ring).requests {
            if member.chain != request.chain || member.stage != Stage::Held {
                continue;
            }
            if breaks || gone {
                member.stage = Stage::Finish {
                    res: -libc::ECANCELED,
                    flags: 0,
                };
            } else if next {
                // A worker goes on with the next link itself, or leaves it to task work.
                member.stage = match in_worker {
                    true => Stage::Worker {
                        running: true,
                        killed: false,
                        until: 0,
                    },
                    false => Stage::Start { woken: false },
                };
                next = false;
                if in_worker {
                    onward = true;
                }
            }
        }
        if onward {
            self.saw("member on worker");
        }
    }

    fn post(&mut self, ring: u32, reply: Reply) {
        let held = &self.rings[ring as usize];
        if held.cq.len() >= held.cq_entries || !held.overflow.is_empty() {
            note!(self, "   overflow");
            self.saw("cq overflow");
        }
        note!(
            self,
            "   cqe user {:#x} res {} flags {:#x}",
            reply.user,
            reply.res,
            reply.flags
        );
        let ring = self.ring(ring);
        if ring.cq.len() < ring.cq_entries && ring.overflow.is_empty() {
            ring.cq.push_back(reply);
        } else {
            ring.overflow.push_back(reply);
        }
    }

    /// Something for task work to do. The links of a chain go in their order, else any.
    fn next_work(&mut self, ring: u32, first: bool) -> Option<usize> {
        let requests = &self.ring(ring).requests;
        let mut ready: Vec<usize> = Vec::new();
        for (at, request) in requests.iter().enumerate() {
            let due = matches!(request.stage, Stage::Start { .. } | Stage::Finish { .. });
            let blocked = request.chain != 0
                && requests[..at]
                    .iter()
                    .any(|earlier| earlier.chain == request.chain);
            if due && !blocked {
                if first {
                    return Some(at);
                }
                ready.push(at);
            }
        }
        match ready.len() {
            0 => None,
            1 => Some(ready[0]),
            count => Some(ready[self.rng.below(count as u32) as usize]),
        }
    }

    /// What an enter runs that waits for nothing, the task work there is now in its order and
    /// not what that adds. The rest stays, with `IORING_SQ_TASKRUN` set.
    fn task_work_once(&mut self, ring: u32) {
        let Ring {
            requests, tickets, ..
        } = self.ring(ring);
        let due = |stage: Stage| matches!(stage, Stage::Start { .. } | Stage::Finish { .. });
        for request in requests.iter_mut().filter(|request| due(request.stage)) {
            if request.ticket == 0 {
                *tickets += 1;
                request.ticket = *tickets;
            }
        }
        let last = *tickets;
        for _ in 0..PORTION {
            let requests = &self.ring(ring).requests;
            let first = |at: usize| {
                let chain = requests[at].chain;
                chain == 0 || !requests[..at].iter().any(|earlier| earlier.chain == chain)
            };
            let ready = (0..requests.len()).filter(|at| {
                let request = &requests[*at];
                due(request.stage) && (1..=last).contains(&request.ticket) && first(*at)
            });
            let Some(at) = ready.min_by_key(|at| requests[*at].ticket) else {
                break;
            };
            self.request(ring, at).ticket = 0;
            match self.request(ring, at).stage {
                Stage::Finish { res, flags } => self.finish(ring, at, res, flags, false),
                _ => self.attempt(ring, at, false),
            }
        }
        if self.next_work(ring, true).is_some() {
            self.saw("enter left task work");
        }
    }

    /// Run all task work there is.
    pub(super) fn task_work(&mut self, ring: u32) {
        while let Some(at) = self.next_work(ring, self.calm) {
            match self.request(ring, at).stage {
                Stage::Finish { res, flags } => self.finish(ring, at, res, flags, false),
                _ => self.attempt(ring, at, false),
            }
        }
    }

    /// Worker threads get on. True when one ended something.
    fn workers(&mut self, ring: u32) -> bool {
        let mut ended = false;
        let mut at = 0;
        while at < self.ring(ring).requests.len() {
            let count = self.ring(ring).requests.len();
            if let Stage::Worker {
                running,
                killed,
                until,
            } = self.request(ring, at).stage
            {
                let idle = !self.calm && self.rng.chance(self.mix.get(Knob::late));
                // One may have taken it and not got to the call, too late for a cancel.
                let started = Stage::Worker {
                    running: running || !idle || self.rng.chance(500),
                    killed,
                    until,
                };
                self.request(ring, at).stage = started;
                if !idle && until <= self.now {
                    self.work(ring, at, killed);
                    ended |= !matches!(
                        self.ring(ring)
                            .requests
                            .get(at)
                            .map(|request| request.stage),
                        Some(Stage::Worker { .. })
                    );
                }
            }
            // An ended one left its place to the next.
            at += usize::from(self.ring(ring).requests.len() == count);
        }
        ended
    }

    fn work(&mut self, ring: u32, at: usize, killed: bool) {
        // A signal ends a call that waits, one that moves bytes runs to its end. The worker
        // looks for a cancel before the call too.
        if killed && self.request(ring, at).is(&[code::SPLICE]) {
            return self.end(ring, at, -libc::EINTR, 0, true);
        }
        if killed && (self.request(ring, at).is(&[code::TIMEOUT]) || self.rng.chance(300)) {
            let res = self.request(ring, at).halted();
            return self.end(ring, at, res, 0, true);
        }
        self.attempt(ring, at, true);
    }

    /// The `IORING_ENTER_GETEVENTS` half of an enter.
    fn get_events(&mut self, ring: u32, want: usize, until: Option<u64>) -> i32 {
        let mut looks = 0;
        loop {
            let once = self.ring(ring).mode == Backing::Deferred && self.strikes(Knob::portion);
            match once {
                true => self.task_work_once(ring),
                false => self.task_work(ring),
            }
            let moved = self.flush_overflow(ring);
            let ready = self.ring(ring).cq.len();
            if !self.ring(ring).overflow.is_empty() && !moved && self.strikes(Knob::busy) {
                self.saw("enter ebusy");
                return -libc::EBUSY;
            }
            if ready >= want.min(self.ring(ring).cq_entries) {
                return 0;
            }
            // It goes on while it has work and too few completions.
            if once && self.next_work(ring, true).is_some() {
                continue;
            }
            self.slept += 1;
            if self.strikes(Knob::eintr) {
                self.saw("enter eintr");
                return -libc::EINTR;
            }
            if self.workers(ring) || self.idle_wait(until) {
                continue;
            }
            // A worker that is late gets there. One that waits for good never does.
            let at_worker = |request: &Request| matches!(request.stage, Stage::Worker { .. });
            if until.is_none() && looks < 64 && self.ring(ring).requests.iter().any(at_worker) {
                looks += 1;
                continue;
            }
            if until.is_none() {
                self.fail("io_uring_enter would never return".into());
                return -libc::EINTR;
            }
            self.saw("enter etime");
            return -libc::ETIME;
        }
    }

    /// Move what waited for room into the queue. True when all of it fit.
    fn flush_overflow(&mut self, ring: u32) -> bool {
        let held = self.ring(ring);
        if held.overflow.len() > held.cq_entries - held.cq.len() {
            self.saw("cq flushed in parts");
        }
        let ring = self.ring(ring);
        while ring.cq.len() < ring.cq_entries {
            let Some(reply) = ring.overflow.pop_front() else {
                return true;
            };
            ring.cq.push_back(reply);
        }
        ring.overflow.is_empty()
    }

    /// The descriptor woke, so its waiting requests are tried again by task work.
    pub(super) fn wake_requests(&mut self, desc: u32) {
        for ring in 0..self.rings.len() {
            for at in 0..self.rings[ring].requests.len() {
                let Request {
                    stage, desc: on, ..
                } = self.rings[ring].requests[at];
                let Stage::Armed(events) = stage else {
                    continue;
                };
                if on == desc && self.readiness(desc) & (events | super::poll::ALWAYS) != 0 {
                    self.rings[ring].requests[at].stage = Stage::Start { woken: true };
                }
            }
        }
    }

    pub(super) fn expire_timeouts(&mut self) {
        for ring in &mut self.rings {
            for request in &mut ring.requests {
                if matches!(request.stage, Stage::Timer(due) if due <= self.now) {
                    request.stage = Stage::Finish {
                        res: -libc::ETIME,
                        flags: 0,
                    };
                }
            }
        }
    }

    /// A worker sits in a slow call, so what waits for it has a reason to.
    pub(super) fn slow(&self) -> bool {
        let slow = |request: &Request| matches!(request.stage, Stage::Worker { until, .. } if until > self.now);
        self.rings.iter().any(|ring| ring.requests.iter().any(slow))
    }

    /// Entries the submission queue still takes.
    pub(super) fn sq_room(&self) -> usize {
        let room = |ring: &Ring| ring.entries - ring.sq.len();
        self.rings.first().map_or(usize::MAX, room)
    }

    /// Workers go on while the program does nothing. Task work waits for its next call on a
    /// ring that asked for that.
    pub(super) fn background(&mut self) {
        for ring in 0..self.rings.len() as u32 {
            self.workers(ring);
            if self.ring(ring).mode == Backing::Plain {
                self.task_work(ring);
            }
        }
    }

    /// Whether an entry that names `fd` has not ended, or a nop that stands for a close waits
    /// in a chain.
    pub(super) fn holds_up(&self, fd: i32) -> bool {
        let names = |entry: &Entry| {
            if entry.opcode == code::NOP {
                return true;
            }
            let other = match entry.opcode {
                code::SPLICE => entry.other_fd,
                code::RENAMEAT => entry.len as i32,
                _ => -1,
            };
            entry.fd == fd || other == fd
        };
        self.rings.iter().any(|ring| {
            let mut requests = ring.requests.iter();
            requests.any(|request| names(&request.entry)) || ring.sq.iter().any(names)
        })
    }

    /// Timeouts and timer descriptors that run.
    pub(super) fn timers(&self) -> usize {
        let armed =
            |desc: &&Desc| desc.refs > 0 && desc.object == Object::Timer && desc.word > self.now;
        let descs = self.descs.iter().filter(armed).count();
        let requests = self.rings.iter().flat_map(|ring| &ring.requests);
        let runs = |request: &&Request| matches!(request.stage, Stage::Timer(_));
        descs + requests.filter(runs).count()
    }

    /// When a ring's timeouts and slow workers are due.
    pub(super) fn ring_deadlines(&self) -> impl Iterator<Item = u64> + '_ {
        let requests = self.rings.iter().flat_map(|ring| &ring.requests);
        requests.filter_map(|request| match request.stage {
            Stage::Timer(due) => Some(due),
            Stage::Worker { until, .. } if until > self.now => Some(until),
            _ => None,
        })
    }

    /// `IORING_OP_ASYNC_CANCEL` by user data, which stops the first match it finds.
    pub(super) fn cancel(&mut self, ring: u32, target: u64) -> i32 {
        let requests = &self.ring(ring).requests;
        let hit = |request: &Request| {
            request.entry.user == target && request.entry.opcode != code::ASYNC_CANCEL
        };
        let Some(at) = requests.iter().position(hit) else {
            self.saw("cancel missed ended");
            return -libc::ENOENT;
        };
        self.cancel_seen(ring, at);
        let known = self.mix.get(Knob::known) > 0;
        let request = self.request(ring, at);
        let ended = Stage::Finish {
            res: request.halted(),
            flags: 0,
        };
        match &mut request.stage {
            // Not in any of the tables a cancel looks at.
            // Known, a request task work holds is missed for good unless it is a chain's member,
            // and that after a few cancels. Without it the last one finds it.
            Stage::Start { woken: false }
                if !known && (!request.follows || request.missed > ASKED_AGAIN) =>
            {
                request.stage = ended;
                0
            }
            Stage::Held | Stage::Start { woken: false } | Stage::Finish { .. } => -libc::ENOENT,
            Stage::Worker {
                running: true,
                killed,
                ..
            } => {
                *killed = true;
                -libc::EALREADY
            }
            stage => {
                *stage = ended;
                0
            }
        }
    }

    /// Count what a cancel meets.
    fn cancel_seen(&mut self, ring: u32, at: usize) {
        let request = self.request(ring, at);
        let started = request.stage == Stage::Start { woken: false };
        request.missed += u8::from(started);
        let (chained, missed) = (request.chain != 0, request.missed);
        let state = match request.stage {
            Stage::Held => "cancel missed held",
            Stage::Start { woken: false } if chained => "cancel missed started",
            Stage::Start { woken: false } => "cancel missed raced",
            Stage::Finish { .. } => "cancel missed ended",
            Stage::Worker { running: true, .. } => "cancel of running",
            _ => "cancel hit",
        };
        self.saw(state);
        if started && missed == 2 {
            self.saw("cancel asked again");
        }
        if started && missed == ASKED_AGAIN + 1 {
            self.saw("cancel asked four times");
        }
    }

    /// `IORING_OP_MSG_RING` with data. A `DEFER_TASKRUN` target gets it by its own task
    /// work, in the order of the posts, see `io_msg_data_remote`. Older kernels post at once.
    pub(super) fn message(&mut self, desc: u32, value: u64, res: i32) -> i32 {
        let Object::Ring(target) = self.object(desc) else {
            return -libc::EBADFD;
        };
        if self.ring(target).mode == Backing::Deferred && !self.ring(target).gone {
            let mut entry = Entry::NOP;
            entry.user = value;
            let mut posted = self.prepare(entry, POSTS);
            posted.stage = Stage::Finish { res, flags: 0 };
            self.ring(target).requests.push(posted);
            return 0;
        }
        self.post(
            target,
            Reply {
                user: value,
                res,
                flags: 0,
            },
        );
        0
    }

    /// The next buffer of a provided ring, `ENOBUFS` for none.
    pub(super) fn provided(&mut self, ring: u32, id: u16) -> Result<(Span, u16), i32> {
        let groups = &self.ring(ring).groups;
        let Some(group) = groups.iter().find(|group| group.id == id) else {
            self.saw("group gone in flight");
            return Err(-libc::ENOBUFS);
        };
        if group.head == tail_of(group) {
            self.saw("group dry");
            return Err(-libc::ENOBUFS);
        }
        let (wrapped, picked) = (group.head == group.entries, slot_of(group, group.head));
        if wrapped {
            self.saw("group ring wrapped");
        }
        Ok(picked)
    }

    pub(super) fn take_provided(&mut self, ring: u32, id: u16) {
        for group in &mut self.ring(ring).groups {
            if group.id == id {
                group.head = group.head.wrapping_add(1);
            }
        }
    }

    // Checks.

    /// Who in the kernel may still touch these bytes. A provided buffer is only written for
    /// a request that selects one, so without one it is no `use`, but it is still `lent`.
    pub(super) fn user_of(&self, span: Span, lent: bool) -> Option<String> {
        for ring in &self.rings {
            let selects = |request: &Request| request.entry.flags & BUFFER_SELECT != 0;
            let groups = match lent || ring.requests.iter().any(selects) {
                true => ring.groups.as_slice(),
                false => &[],
            };
            for entry in &ring.sq {
                if data_of(entry).hits(span) {
                    return Some(format!("a queued {}", name_of(entry.opcode)));
                }
            }
            for request in &ring.requests {
                if request.uses.iter().any(|used| used.hits(span)) {
                    let name = name_of(request.entry.opcode);
                    return Some(format!("{name} user {:#x}", request.entry.user));
                }
            }
            for group in groups {
                let mut head = group.head;
                while head != tail_of(group) {
                    let (buffer, bid) = slot_of(group, head);
                    if buffer.hits(span) {
                        return Some(format!("provided buffer {bid}"));
                    }
                    head = head.wrapping_add(1);
                }
            }
        }
        None
    }

    /// An entry that still has to look this number up.
    pub(super) fn waits_for_number(&self, fd: i32) -> Option<String> {
        for ring in &self.rings {
            let queued = ring.sq.iter().filter(|entry| entry.opcode != code::CLOSE);
            for entry in queued {
                let names = entry.fd == fd && entry.flags & FIXED_FILE == 0;
                let fileless =
                    matches!(entry.opcode, code::NOP | code::TIMEOUT | code::ASYNC_CANCEL);
                if names && !fileless {
                    return Some(format!("a queued {}", name_of(entry.opcode)));
                }
            }
            // Known, an entry on a path looks its directory up in a worker, and a drop that
            // did not drain closes numbers of a ring a mailbox keeps alive.
            let known = self.mix.get(Knob::known) > 0;
            let late = |request: &&Request| {
                let excused = self.dropping && !self.parked.contains(&fd);
                request.numbers().contains(&fd) && (known || !(request.on_path() || excused))
            };
            if let Some(request) = ring.requests.iter().find(late) {
                let name = name_of(request.entry.opcode);
                return Some(format!("{name} user {:#x}", request.entry.user));
            }
        }
        None
    }

    /// The ring's last descriptor is gone. Requests are cancelled, but one a worker runs
    /// ends in its own time and may touch its memory until then.
    pub(super) fn ring_exit(&mut self, ring: u32) {
        let gone = self.ring(ring);
        gone.gone = true;
        gone.sq.clear();
        gone.groups.clear();
        let requests = core::mem::take(&mut gone.requests);
        let files = core::mem::take(&mut gone.files);
        // Only a worker's call holds a drain up, over by now or not, and the links behind it.
        let works = |request: &Request| {
            matches!(request.stage, Stage::Worker { .. } | Stage::Finish { .. })
        };
        // Nothing waits for the queue's own nops and cancels.
        let own = [code::NOP, code::ASYNC_CANCEL];
        let count = requests.iter().filter(|request| !request.is(&own)).count();
        if self.dropping && count > 0 && !requests.iter().any(works) {
            self.fail(format!(
                "a drain gave up on {count} operations that can end"
            ));
        }
        for request in requests {
            if matches!(request.stage, Stage::Worker { .. }) {
                self.saw("left ring at worker");
                self.ring(ring).requests.push(request);
                continue;
            }
            for desc in [request.desc, request.source] {
                if desc != NONE {
                    self.drop_ref(desc);
                }
            }
        }
        for desc in files.into_iter().filter(|desc| *desc != NONE) {
            self.drop_ref(desc);
        }
    }

    /// Requests that outlived their ring end now. Their memory must still be there.
    pub(super) fn finish_orphans(&mut self) {
        self.calm = true;
        for ring in 0..self.rings.len() as u32 {
            for request in &self.rings[ring as usize].requests {
                let lost = request.uses.iter().any(|span| !mapped(*span));
                if lost {
                    let name = name_of(request.entry.opcode);
                    return self.fail(format!("memory of a {name} in flight is unmapped"));
                }
            }
            self.pass(4_000_000_000);
            let mut rounds = 0;
            while !self.ring(ring).requests.is_empty() && rounds < 64 {
                self.workers(ring);
                self.task_work(ring);
                rounds += 1;
            }
        }
    }
}

/// The bytes an entry names itself, none for one that names a header.
pub(super) fn data_of(entry: &Entry) -> Span {
    let selects = entry.flags & BUFFER_SELECT != 0;
    match entry.opcode {
        code::READ | code::WRITE | code::READ_FIXED | code::WRITE_FIXED => {}
        code::SEND | code::RECV if !selects => {}
        _ => return Span::EMPTY,
    }
    Span {
        at: entry.addr as usize,
        len: entry.len as usize,
    }
}

/// Whether the pages of a range are mapped, by `mincore(2)`.
fn mapped(span: Span) -> bool {
    if span.len == 0 {
        return true;
    }
    let start = span.at & !4095;
    let pages = (span.at + span.len - start).div_ceil(4096);
    let mut resident = vec![0u8; pages];
    // SAFETY: only asks about the range, and `resident` has a byte a page.
    unsafe { libc::mincore(start as *mut _, pages * 4096, resident.as_mut_ptr()) == 0 }
}

/// The program's tail of a provided ring, in the first entry's reserved field.
fn tail_of(group: &Group) -> u16 {
    // SAFETY: registered memory, valid until the group is unregistered or the ring exits.
    unsafe { AtomicU16::from_ptr((group.base + 14) as *mut u16) }.load(Ordering::Acquire)
}

fn slot_of(group: &Group, at: u16) -> (Span, u16) {
    let entry = group.base + usize::from(at & (group.entries - 1)) * 16;
    // SAFETY: as in `tail_of`, one entry of the ring, `struct io_uring_buf`.
    let (addr, len, bid) = unsafe {
        (
            *(entry as *const u64),
            *((entry + 8) as *const u32),
            *((entry + 12) as *const u16),
        )
    };
    let span = Span {
        at: addr as usize,
        len: len as usize,
    };
    (span, bid)
}
