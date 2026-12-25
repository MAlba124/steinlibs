//! A program on the driver, and what it must see.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::flows::patience;
use super::kernel::{Kernel, Object, Owner, Span, note};
use super::ledger::{Ledger, Sent, message};
use super::mix::{Backing, Knob, Plan, Step};
use super::rng::{Rng, scramble};
use super::sock::{Phase, peer_of};
use super::{Broken, alarm_for, broken, check, kernel, task_work_ran};
use crate::buf::{Buf, BufId};
use crate::driver::{Backend, CWD, Io, Peer, Region, Storage, Waker};
use crate::error::IoError;
use crate::msg;
use crate::op::{Completion, Kind, OpId};
use crate::queue::{self, POSITION};

const REGION: usize = 2048;
const NAMES: [&[u8]; 5] = [b"f0", b"f1", b"f2", b"f3", b"f4"];

/// One operation the program started and has not seen end.
#[derive(Clone, Debug)]
struct Flight {
    op: OpId,
    kind: Knob,
    fd: i32,
    /// A splice's source.
    other: i32,
    object: Object,
    len: u32,
    serial: u32,
    /// Offset in the file, and of the range in its buffer or region.
    at: u64,
    from: usize,
    since: u64,
    repeating: bool,
    stopped: bool,
    /// Shared by what the program linked, zero for none.
    chain: u32,
}

/// A value posted and not seen.
struct Posted {
    value: u64,
    /// Waits for the operation before it, so later ones may come first.
    chained: bool,
    /// Its post was cancelled, so it may never come.
    dropped: bool,
}

/// A second driver, which only gets values the first posts.
struct Far {
    /// `None` once dropped, which its mailboxes may outlive.
    io: Option<Io>,
    peers: Vec<Peer>,
    posted: Vec<Posted>,
}

struct Turn {
    io: Io,
    far: Option<Far>,
    ring: bool,
    rng: Rng,
    ledger: Ledger,
    flights: Vec<Flight>,
    /// Cancelled operations with completions the program has still to take.
    dying: Vec<(OpId, usize)>,
    /// Buffers the program filled or got empty, and completions it still reads.
    empty: Vec<BufId>,
    full: Vec<Buf>,
    count: usize,
    size: u32,
    ops: usize,
    /// The queue was full since everything last settled, so a re-arm may have found no slot.
    pressed: bool,
    /// It waits on the driver's descriptor in a loop of its own, see [`Io::as_fd`].
    embed: bool,
    /// No cancel or close since everything last settled, so the tables hold only flights.
    clean: bool,
    fds: Vec<i32>,
    most_fds: usize,
    region: Region,
    peer: Option<Peer>,
    /// A copy of the peer closed last.
    gone: Option<Peer>,
    /// The queue may be full, so an operation may be refused or fail for that.
    tight: bool,
    /// Entries the submission queue has room for.
    entries: u32,
    /// Opens that failed, and how.
    unopened: Vec<(OpId, Errno)>,
    posted: Vec<Posted>,
    waker: Option<Waker>,
    wakes: u32,
    woken: u32,
    /// A wake since the last one seen.
    dirty: bool,
    /// A chain call since the last operation, or one that is still open.
    linking: bool,
    /// The chain the next operation joins, zero for none. The driver ends one early at a
    /// call that queues nothing, so this says what may be linked and not what is.
    open: u32,
    chains: u32,
    /// Chains with a member that failed, came short or was given up, whose rest may be
    /// cancelled.
    spoilt: Vec<u32>,
    /// The open just issued has no name, which the kernel refuses with its whole chain.
    unnamed: bool,
    /// The stream of a send in the open chain, which the next send may use too.
    sending: Option<i32>,
    shared: Vec<Weak<Vec<u8>>>,
}

pub(super) fn run(plan: &Plan) -> Result<(), Broken> {
    let mut turn = Turn::new(plan)?;
    for (at, step) in plan.steps.iter().enumerate() {
        kernel(|kernel| {
            kernel.rng = Rng::new(step.seed);
            note!(kernel, "{at:3} {:?}", step.kind);
        });
        turn.rng = Rng::new(step.seed ^ 0x5eed);
        turn.step(*step)?;
        turn.feel_pressure();
        turn.count_states();
        if let Some(text) = turn.io.unsound() {
            return Err(broken(text));
        }
        check()?;
    }
    turn.end(plan)
}

fn span_of(bytes: &[u8]) -> Span {
    Span {
        at: bytes.as_ptr() as usize,
        len: bytes.len(),
    }
}

/// Errors of a flush or tick a program shrugs off.
fn tolerate(result: Result<(), IoError>) -> Result<(), Broken> {
    match result {
        Ok(()) | Err(IoError::Kernel(Errno::AGAIN | Errno::BUSY)) => Ok(()),
        Err(error) => Err(broken(format!("the driver failed, {error}"))),
    }
}

impl Turn {
    fn new(plan: &Plan) -> Result<Turn, Broken> {
        let mut rng = Rng::new(plan.seed ^ 0xf10e);
        let (ops, bufs) = (plan.ops as usize, plan.bufs as usize);
        let mut store = Storage::new(ops, bufs);
        // Apart from the other choices, so they stay as they were without these.
        let mut shape = Rng::new(plan.seed ^ 0xbed);
        let (slots, embed) = kernel(|kernel| {
            let per_op = kernel.mix.get(Knob::per_op);
            let (least, most) = (
                kernel.mix.get(Knob::spare_min),
                kernel.mix.get(Knob::spare_max),
            );
            let slots = per_op * plan.ops + shape.between(least, most);
            (slots as usize, shape.chance(kernel.mix.get(Knob::embed)))
        });
        // The room the default makes, without its share for a large process.
        let slots = match plan.slots {
            0 => slots.max(1),
            slots => slots as usize,
        };
        store.queue = queue::Owned::with_rings(slots, 64, 1);
        let size = if rng.chance(300) { 700 } else { 320 };
        let made = match plan.backing {
            Backing::Deferred => Io::single_issuer(store, size),
            Backing::Epoll if rng.chance(500) => Io::with_backend(store, size, Backend::Epoll),
            _ if rng.chance(500) => Io::single_issuer(store, size),
            _ => Io::new(store, size),
        };
        let mut io = made.map_err(|error| broken(format!("no driver, {error}")))?;
        if rng.chance(300) {
            io.shrink_fd_counts(rng.between(0, 12) as usize);
        }
        let region = io.add_region(vec![0u8; REGION].into_boxed_slice());
        let region = region.map_err(|error| broken(format!("no region, {error}")))?;
        let mut turn = Turn {
            ring: io.backend() == Backend::Uring,
            io,
            far: None,
            rng,
            ledger: Ledger::default(),
            flights: Vec::new(),
            dying: Vec::new(),
            empty: Vec::new(),
            full: Vec::new(),
            count: bufs,
            size,
            ops,
            pressed: false,
            embed,
            clean: true,
            fds: Vec::new(),
            most_fds: plan.fds as usize,
            region,
            peer: None,
            gone: None,
            tight: plan.slots > 0,
            entries: (slots as u32).clamp(8, 4096).next_power_of_two(),
            unopened: Vec::new(),
            posted: Vec::new(),
            waker: None,
            wakes: 0,
            woken: 0,
            dirty: false,
            linking: false,
            open: 0,
            chains: 0,
            sending: None,
            spoilt: Vec::new(),
            unnamed: false,
            shared: Vec::new(),
        };
        kernel(|kernel| {
            kernel.add_node(b"f0", false, 300);
            kernel.add_node(b"f1", false, 40);
        });
        for _ in 0..plan.fds {
            turn.new_fd();
        }
        Ok(turn)
    }

    /// Another descriptor for the driver, half of them blocking.
    fn new_fd(&mut self) {
        let pick = self.rng.below(13);
        let fd = kernel(|kernel| {
            let blocking = kernel.rng.chance(200);
            let object = match pick {
                0..=5 => Object::Stream(kernel.add_stream(Phase::Open)),
                6 | 7 => Object::Listener(kernel.add_listener()),
                8 | 9 => Object::Dgram(kernel.add_dgram(Some(peer_of(200)))),
                10 => Object::PipeRead(kernel.add_pipe(true, false)),
                11 => Object::Dir,
                _ => Object::PipeWrite(kernel.add_pipe(false, true)),
            };
            kernel.give(object, !blocking)
        });
        // SAFETY: just opened, and the driver's from here.
        self.fds
            .push(self.io.own(unsafe { OwnedFd::from_raw_fd(fd) }));
    }

    fn object(&self, fd: i32) -> Object {
        kernel(|kernel| kernel.object_of(fd)).expect("the program closes through the driver")
    }

    /// As in the queue program, one receive and one send at a time on a descriptor.
    fn pick_fd(&mut self, write: bool, fits: impl Fn(Object) -> bool) -> Option<(i32, Object)> {
        let count = self.fds.len();
        let skip = self.rng.below(count as u32) as usize;
        for turn in 0..count {
            let fd = self.fds[(skip + turn) % count];
            // Bytes other than a post's are not for a mailbox.
            if self.is_peer(fd) {
                continue;
            }
            let object = self.object(fd);
            let busy = |flight: &Flight| flight.fd == fd && writes(flight.kind) == write;
            if fits(object) && !self.flights.iter().any(busy) {
                return Some((fd, object));
            }
        }
        None
    }

    /// A socket that still connects, with nothing else going the same way.
    fn early_fd(&mut self, write: bool) -> Option<(i32, Object)> {
        if !kernel(|kernel| kernel.roll(Knob::early)) {
            return None;
        }
        let connects = |flight: &&Flight| flight.kind == Knob::d_connect && !self.ended(flight);
        let fd = self.flights.iter().find(connects)?.fd;
        let busy = |flight: &Flight| {
            flight.fd == fd && flight.kind != Knob::d_connect && writes(flight.kind) == write
        };
        (!self.flights.iter().any(busy)).then(|| (fd, self.object(fd)))
    }

    // Buffers.

    fn hold_empty(&mut self, id: BufId) {
        let span = span_of(self.io.buf_mut(&id));
        kernel(|kernel| kernel.hold(span));
        self.empty.push(id);
    }

    /// A buffer of the program's, filled with `bytes`, to hand to an operation.
    fn take_buf(&mut self, bytes: &[u8]) -> Option<BufId> {
        let id = match self.empty.pop() {
            Some(id) => id,
            None => {
                let id = self.io.alloc().ok()?;
                self.hold_empty(id);
                self.empty.pop()?
            }
        };
        let room = self.io.buf_mut(&id);
        room[..bytes.len()].copy_from_slice(bytes);
        let span = span_of(room);
        note_it(format!("   uses buffer {}", id.index()));
        kernel(|kernel| kernel.unhold(span));
        Some(id)
    }

    fn release(&mut self, buf: impl Into<BufId>) -> Result<(), Broken> {
        let id = buf.into();
        let span = span_of(self.io.buf_mut(&id));
        kernel(|kernel| kernel.unhold(span));
        match self.io.release(id) {
            true => check(),
            false => Err(broken("the driver did not know a buffer it gave".into())),
        }
    }

    fn release_all(&mut self) -> Result<(), Broken> {
        for buf in core::mem::take(&mut self.full) {
            self.release(buf)?;
        }
        for id in core::mem::take(&mut self.empty) {
            self.release(id)?;
        }
        Ok(())
    }

    // Steps.

    fn step(&mut self, step: Step) -> Result<(), Broken> {
        match step.kind {
            Knob::d_chain => {
                self.io.chain();
                self.linking = true;
            }
            Knob::d_cancel => self.cancel()?,
            Knob::d_stop => self.stop()?,
            Knob::d_close => self.close()?,
            Knob::d_flush => self.flush()?,
            Knob::d_stale_post => self.stale_post()?,
            Knob::d_crowd => self.crowd()?,
            Knob::d_tick => self.tick()?,
            Knob::d_take => self.take()?,
            Knob::d_release => {
                if !self.full.is_empty() {
                    let at = self.rng.below(self.full.len() as u32) as usize;
                    let buf = self.full.swap_remove(at);
                    self.release(buf)?;
                }
                if self.rng.chance(300)
                    && let Some(id) = self.empty.pop()
                {
                    self.release(id)?;
                }
            }
            Knob::d_region => self.look_at_region()?,
            Knob::d_wake => self.wake()?,
            Knob::d_world => {
                kernel(|kernel| {
                    for _ in 0..1 + kernel.rng.below(4) {
                        kernel.world_moves();
                    }
                });
                if self.fds.len() < self.most_fds {
                    self.new_fd();
                }
            }
            Knob::d_settle => self.settle()?,
            Knob::d_outside => self.wait_outside()?,
            Knob::d_far => self.far_step()?,
            Knob::d_wait => self.wait_for_a_wake()?,
            kind => self.start(kind)?,
        }
        Ok(())
    }

    /// The chain an entry pushed now is in.
    fn join(&mut self) -> u32 {
        let link = core::mem::take(&mut self.linking);
        if link && self.open == 0 {
            self.chains += 1;
            self.open = self.chains;
        }
        let chain = self.open;
        if !link {
            self.open = 0;
        }
        chain
    }

    fn chain_ends(&mut self) {
        (self.linking, self.open, self.sending) = (false, 0, None);
    }

    fn tick(&mut self) -> Result<(), Broken> {
        // With completions to take it comes back at once and submits nothing.
        if self.io.queued().is_empty() {
            self.chain_ends();
        }
        let timeout = patience(&mut self.rng);
        if self.embed {
            return self.embedded_turn(timeout);
        }
        let had = !self.io.queued().is_empty();
        let served = self.next_served(had);
        let at_once = had || timeout.is_zero() || served.iter().any(|op| self.ends_now(*op));
        let slept = kernel(|kernel| kernel.slept);
        let ticked = self.io.tick(Some(timeout));
        if at_once && slept != kernel(|kernel| kernel.slept) {
            return Err(broken("a tick slept with no reason to".into()));
        }
        if ticked.is_ok() {
            let waiting = self.io.waiting();
            // One that got something had its turn, and waits for the next.
            let passed = |op: &&OpId| waiting.contains(op) && self.queued(**op) == 0;
            if let Some(op) = served.iter().find(passed) {
                return Err(broken(format!("{op:?} was passed over for a buffer")));
            }
        }
        tolerate(ticked.map(drop))
    }

    /// Fill the submission queue to its last entry while the kernel has no memory, so what
    /// goes on by itself finds no room, the driver's own polls among it.
    fn crowd(&mut self) -> Result<(), Broken> {
        self.chain_ends();
        if !self.ring || self.io.flush().is_err() {
            return Ok(());
        }
        self.wake()?;
        // The poll of a new waker goes out first.
        if self.io.flush().is_err() {
            return Ok(());
        }
        self.clean = false;
        for _ in 0..self.entries / 2 {
            let Ok(op) = self.io.timeout(Duration::from_millis(1)) else {
                break;
            };
            if !self.io.cancel(op) {
                return Err(broken("a timeout just made could not be cancelled".into()));
            }
        }
        kernel(|kernel| kernel.short = kernel.rng.between(2, 8));
        for _ in 0..self.rng.between(1, 3) {
            tolerate(self.io.tick(Some(Duration::ZERO)).map(drop))?;
            self.take()?;
        }
        kernel(|kernel| kernel.short = 0);
        // There is room again, which the next flush or tick has to find.
        self.wake()?;
        match self.rng.chance(500) {
            true => self.flush(),
            false => {
                let calm = kernel(|kernel| core::mem::replace(&mut kernel.calm, true));
                let ticked = self.idle_tick();
                kernel(|kernel| kernel.calm = calm);
                ticked
            }
        }
    }

    /// A tick that does not wait. It finds nothing when the driver said so.
    fn idle_tick(&mut self) -> Result<(), Broken> {
        kernel(Kernel::background);
        let pending = self.io.pending();
        tolerate(self.io.tick(Some(Duration::ZERO)).map(drop))?;
        match !pending && !self.io.queued().is_empty() {
            true => Err(broken("a tick found work with nothing pending".into())),
            false => check(),
        }
    }

    /// Receives the next tick has a buffer for, oldest first.
    fn next_served(&mut self, had: bool) -> Vec<OpId> {
        let mut waiting = self.io.waiting();
        // A tick with completions there does nothing else.
        let served = match had || self.io.room() <= waiting.len() + 2 {
            true => 0,
            false => self.io.bufs().available(),
        };
        waiting.truncate(served);
        // A repeating one may take a second buffer before the next has its first.
        let repeats = |op: &OpId| {
            self.flights
                .iter()
                .any(|flight| flight.op == *op && flight.repeating)
        };
        if let Some(first) = waiting.iter().position(repeats) {
            waiting.truncate(first + 1);
        }
        waiting
    }

    /// Whether a receive on readiness has something to take, so a try of it ends.
    fn ends_now(&self, op: OpId) -> bool {
        let Some(flight) = self.flights.iter().find(|flight| flight.op == op) else {
            return false;
        };
        !self.ring && self.readiness(flight.fd) & (libc::POLLIN as u32 | super::poll::ALWAYS) != 0
    }

    fn readiness(&self, fd: i32) -> u32 {
        kernel(|kernel| kernel.desc_of(fd).map_or(0, |desc| kernel.readiness(desc)))
    }

    /// Flush, after which a program may sleep on the driver's descriptor. Then either that is
    /// readable or a tick has nothing to do.
    fn flush(&mut self) -> Result<(), Broken> {
        self.chain_ends();
        let calm = self.rng.chance(500);
        kernel(|kernel| kernel.calm = calm);
        let flushed = self.io.flush();
        task_work_ran(flushed.is_ok())?;
        if calm && flushed.is_ok() && self.io.queued().is_empty() {
            self.sleep_on_fd()?;
        }
        kernel(|kernel| kernel.calm = false);
        tolerate(flushed)
    }

    fn sleep_on_fd(&mut self) -> Result<(), Broken> {
        // Known, a flush does not arm a receive that waited for a buffer.
        if !super::known() && self.io.rearms() {
            return Ok(());
        }
        if !self.ring {
            let running = |flight: &&Flight| {
                flight.kind == Knob::d_timeout && !flight.stopped && !self.ended(flight)
            };
            let timeouts = self.flights.iter().filter(running);
            alarm_for(timeouts.map(|flight| flight.since + flight.at).min())?;
        }
        let set = self.io.as_fd().as_raw_fd();
        let sleeps = kernel(|kernel| {
            for _ in 0..50 {
                kernel.background();
            }
            // A timer set to go off at once does so a moment later.
            kernel.pass(1000);
            let awake = match self.ring {
                true => kernel.rings.iter().any(super::ring::Ring::has_work),
                false => kernel.set_readable(set),
            };
            !awake && !kernel.slow()
        });
        if !sleeps {
            return Ok(());
        }
        tolerate(self.io.tick(Some(Duration::ZERO)).map(drop))?;
        // The clock runs on during the tick.
        let missed = |done: &&Completion| done.kind != Kind::Timeout;
        match self.io.queued().iter().find(missed) {
            Some(done) => {
                let kind = done.kind;
                Err(broken(format!("a sleeper misses a {kind:?}")))
            }
            None => check(),
        }
    }

    /// A post to a peer that was closed names no one, whoever has the number now.
    fn stale_post(&mut self) -> Result<(), Broken> {
        let Some(peer) = self.gone else {
            return Ok(());
        };
        match self.io.post(peer, 1) {
            Err(IoError::Kernel(Errno::BADF)) => {
                self.chain_ends();
                check()
            }
            Err(error) => Err(broken(format!("a stale post gave {error}"))),
            Ok(_) => Err(broken("a post to a closed peer went out".into())),
        }
    }

    /// A turn of a loop that waits on the driver's descriptor. Flush, take what is done, and
    /// tick only once the descriptor is readable, as [`Io::as_fd`] says.
    fn embedded_turn(&mut self, limit: Duration) -> Result<(), Broken> {
        self.feel_pressure();
        // Known, a flush arms no receive that waited for a buffer.
        if !super::known()
            && self
                .io
                .odd()
                .contains(&("a waiting receive could be armed", true))
        {
            return tolerate(self.io.tick(Some(Duration::ZERO)).map(drop));
        }
        self.chain_ends();
        tolerate(self.io.flush())?;
        if !self.io.queued().is_empty() {
            return check();
        }
        let fd = self.io.as_fd().as_raw_fd();
        let readable = kernel(|kernel| {
            let until = kernel.now + limit.as_nanos() as u64;
            kernel.wait_readable(fd, Some(until))
        });
        match readable {
            true => tolerate(self.io.tick(Some(Duration::ZERO)).map(drop)),
            false => check(),
        }
    }

    /// Note a queue whose slots the waiting receives alone could use up. See `pressed`.
    fn feel_pressure(&mut self) {
        self.pressed |= self.io.room() <= self.ops || kernel(|kernel| kernel.sq_room() == 0);
    }

    /// For `count=1`.
    fn count_states(&mut self) {
        if !super::counting() {
            return;
        }
        let odd = self.io.odd();
        let unread = self.io.queued().len() > self.ops;
        kernel(|kernel| {
            for (state, _) in odd.iter().filter(|(_, now)| *now) {
                kernel.saw(state);
            }
            if unread {
                kernel.saw("more completions unread than ops");
            }
        });
    }

    fn pick_flight(&mut self) -> Option<usize> {
        let count = self.flights.len() as u32;
        (count > 0).then(|| self.rng.below(count) as usize)
    }

    /// Completions of `op` that wait to be taken.
    fn queued(&self, op: OpId) -> usize {
        let own = |done: &&Completion| done.op == op && !is_own(done);
        self.io.queued().iter().filter(own).count()
    }

    /// The program is done with an operation, but for completions already there.
    fn forget(&mut self, at: usize) {
        let flight = self.flights.swap_remove(at);
        self.clean = false;
        for posted in self.posted_by(flight.kind).into_iter().flatten() {
            posted.dropped |= posted.value == flight.at;
        }
        self.spoilt.push(flight.chain);
        let queued = self.queued(flight.op);
        if queued > 0 {
            self.dying.push((flight.op, queued));
        }
        if writes(flight.kind) {
            let (serial, len) = (flight.serial, flight.len);
            kernel(|kernel| {
                self.ledger
                    .sent(kernel, flight.object, serial, len, Sent::Perhaps);
            });
        } else {
            self.ledger.dropped_receive(flight.object);
        }
    }

    fn cancel(&mut self) -> Result<(), Broken> {
        let Some(at) = self.pick_flight() else {
            return Ok(());
        };
        let flight = self.flights[at].clone();
        // Its socket is the program's to close, by the number it asked for.
        let connect = flight.kind == Knob::d_connect;
        if (connect && self.ended(&flight)) || !self.may_close(flight.fd) {
            return Ok(());
        }
        // An open or accept that ended gave a descriptor, which the program has to see.
        if !self.sparing(|io| io.cancel(flight.op)) {
            // One that could not go on is gone before its final is taken.
            return match self.ended(&flight) {
                true => Ok(()),
                false => Err(broken(format!(
                    "{:?} in flight could not be cancelled",
                    flight.kind
                ))),
            };
        }
        if self.io.is_live(flight.op) || self.io.cancel(flight.op) {
            return Err(broken(format!("{:?} lives after its cancel", flight.kind)));
        }
        note_it(format!(
            "   cancelled {:?} on fd {}",
            flight.kind, flight.fd
        ));
        self.forget(at);
        match connect {
            true => self.close_fd(flight.fd),
            false => check(),
        }
    }

    /// False when a known fault would strike now.
    fn may_close(&mut self, fd: i32) -> bool {
        // Known, a submit that fails before a ring peer's close leaves posts naming it, and
        // a close the queue has no slot for runs before the entries that wait. With the
        // submission queue full and no memory to submit it that close does too, and a
        // cancel is lost.
        let peer = self.is_peer(fd);
        let entries = 2 * self.ops + 2;
        let full = self.io.room() == 0 || kernel(|kernel| kernel.sq_room() < entries);
        if self.ring && !super::known() && (peer || full) {
            self.chain_ends();
            return self.io.flush().is_ok();
        }
        true
    }

    fn stop(&mut self) -> Result<(), Broken> {
        let Some(at) = self.pick_flight() else {
            return Ok(());
        };
        if !self.may_close(-1) {
            return Ok(());
        }
        let (op, kind) = (self.flights[at].op, self.flights[at].kind);
        let last = self
            .io
            .queued()
            .iter()
            .any(|done| done.op == op && done.is_final());
        let stopped = self.sparing(|io| io.stop(op));
        note_it(format!("   stop {kind:?} says {stopped}"));
        // One that waits on an open has no entry of its own.
        if !stopped && !last && kind != Knob::d_stat_opened && !self.flights[at].stopped {
            return Err(broken(format!("{kind:?} in flight could not be stopped")));
        }
        self.flights[at].stopped |= stopped;
        Ok(())
    }

    fn close(&mut self) -> Result<(), Broken> {
        let count = self.fds.len() as u32;
        if count == 0 {
            return Ok(());
        }
        let at = self.rng.below(count) as usize;
        let fd = self.fds[at];
        if !self.may_close(fd) {
            return Ok(());
        }
        self.fds.swap_remove(at);
        self.close_fd(fd)
    }

    /// Known, a cancel, stop or close whose entry finds a full submission queue that cannot
    /// be submitted is lost, or closes at once. So the kernel has memory meanwhile.
    fn sparing<T>(&mut self, call: impl FnOnce(&mut Io) -> T) -> T {
        let calm = kernel(|kernel| kernel.calm);
        let spared = self.ring && !super::known();
        kernel(|kernel| kernel.calm |= spared);
        let result = call(&mut self.io);
        kernel(|kernel| kernel.calm = calm);
        result
    }

    fn close_fd(&mut self, fd: i32) -> Result<(), Broken> {
        kernel(|kernel| kernel.set_owner(fd, Owner::Closing));
        if self.peer.is_some_and(|peer| peer.fd() == fd) {
            self.gone = self.peer.take();
        }
        if let Some(far) = &mut self.far {
            far.peers.retain(|peer| peer.fd() != fd);
        }
        note_it(format!("   io.close({fd})"));
        if !self.sparing(|io| io.close(fd)) {
            return Err(broken(format!("the driver does not own fd {fd}")));
        }
        // It cancels what names the number.
        while let Some(at) = self
            .flights
            .iter()
            .position(|flight| (flight.fd == fd || flight.other == fd) && !self.ended(flight))
        {
            self.forget(at);
        }
        // A batched close takes the place of an operation in a chain. Its error is not told.
        let chain = self.join();
        self.spoilt.push(chain);
        self.clean = false;
        self.sending = None;
        check()
    }

    /// Its final completion waits to be taken.
    fn ended(&self, flight: &Flight) -> bool {
        let last = |done: &Completion| done.op == flight.op && done.is_final();
        self.io.queued().iter().any(last)
    }

    /// Any range the driver shows must not be the kernel's, and it shows all others.
    fn look_at_region(&mut self) -> Result<(), Broken> {
        let mut at = self.rng.below(REGION as u32 - 64) as usize;
        let len = self.rng.between(1, 64) as usize;
        // Often around an operation of no bytes, which lends nothing.
        let mem = |flight: &&Flight| matches!(flight.kind, Knob::d_read_mem | Knob::d_write_mem);
        if let Some(flight) = self
            .flights
            .iter()
            .find(|flight| mem(flight) && flight.len == 0)
        {
            at = flight.from.saturating_sub(len / 2).min(REGION - len);
        }
        if self.uses(&[Knob::d_read_mem], at, len) {
            return Ok(());
        }
        let lent = self.uses(&[Knob::d_write_mem], at, len);
        let view = self.io.region_at_mut(self.region, at, len);
        let span = span_of(view);
        view.fill(0);
        if self.clean && !lent && view.len() != len {
            return Err(broken(format!("{len} free region bytes at {at} are lent")));
        }
        if !view.is_empty()
            && let Some(user) = kernel(|kernel| kernel.user_of(span, true))
        {
            return Err(broken(format!(
                "a region range is lent while {user} has it"
            )));
        }
        Ok(())
    }

    /// An operation of these kinds on this range that the program has not seen end.
    fn uses(&self, kinds: &[Knob], at: usize, len: usize) -> bool {
        let uses = |flight: &Flight| {
            kinds.contains(&flight.kind)
                && flight.len > 0
                && flight.from < at + len
                && at < flight.from + flight.len as usize
        };
        self.flights.iter().any(uses)
    }

    fn wake(&mut self) -> Result<(), Broken> {
        if self.waker.is_none() {
            match self.io.waker() {
                Ok(waker) => self.waker = Some(waker),
                Err(error) => return self.refused(Knob::d_wake, error),
            }
        }
        if let Some(waker) = &self.waker {
            waker.wake();
            self.wakes += 1;
            self.dirty = true;
        }
        Ok(())
    }

    /// Wake the driver, then wait without limit. The fake fails a wait nothing can end.
    fn wait_for_a_wake(&mut self) -> Result<(), Broken> {
        self.wake()?;
        for _ in 0..400 {
            // Such a poll waits for an operation to end, as [`Io::waker`] says.
            let deferred = self.io.odd().contains(&("wake poll deferred", true));
            if !self.dirty || self.waker.is_none() || deferred {
                return check();
            }
            // A tick with completions to take submits nothing, and a chain stays open.
            if self.embed || self.io.queued().is_empty() {
                self.chain_ends();
            }
            if !self.embed {
                tolerate(self.io.tick(None).map(drop))?;
            } else if self.io.flush().is_ok() && self.io.queued().is_empty() {
                let fd = self.io.as_fd().as_raw_fd();
                if !kernel(|kernel| kernel.wait_readable(fd, None)) {
                    return Err(broken("the descriptor sleeps through a wake".into()));
                }
                tolerate(self.io.tick(Some(Duration::ZERO)).map(drop))?;
            }
            while let Some(done) = self.io.next_completion() {
                self.complete(done)?;
            }
            check()?;
        }
        Err(broken("a wake never came".into()))
    }

    /// A call that did not start its operation.
    fn refused(&mut self, kind: Knob, error: IoError) -> Result<(), Broken> {
        note_it(format!("   refused, {error}"));
        self.chain_ends();
        match error {
            IoError::OpsFull if !self.clean || self.tight => Ok(()),
            IoError::OpsFull if self.flights.len() >= self.ops => Ok(()),
            IoError::OpsFull if self.pressed || self.io.room() == 0 => Ok(()),
            // A chain that fills the submission queue has no room for one more.
            IoError::OpsFull if kernel(|kernel| kernel.sq_full()) => Ok(()),
            IoError::BuffersFull | IoError::Kernel(Errno::AGAIN | Errno::BUSY) => Ok(()),
            // The epoll set takes memory.
            IoError::Kernel(Errno::NOMEM) if !self.ring => Ok(()),
            IoError::NoBufRing if self.io.provided_buffers() == 0 => Ok(()),
            IoError::NotOpening => Ok(()),
            error => Err(broken(format!("{kind:?} was refused, {error}"))),
        }
    }

    // Operations.

    fn start(&mut self, kind: Knob) -> Result<(), Broken> {
        let early = match kind {
            Knob::d_recv | Knob::d_recv_multi | Knob::d_recv_into => self.early_fd(false),
            Knob::d_send | Knob::d_send_shared => self.early_fd(true),
            _ => None,
        };
        let Some((fd, object)) = early.or_else(|| self.target(kind)) else {
            return Ok(());
        };
        let mut flight = Flight {
            op: OpId::from_user_data(0),
            kind,
            fd,
            other: -1,
            object,
            len: self.rng.between(1, 300),
            serial: self.ledger.next_send(),
            at: u64::from(self.rng.below(600)),
            from: 0,
            since: kernel(|kernel| kernel.now),
            repeating: false,
            stopped: false,
            chain: 0,
        };
        let Some(started) = self.issue(&mut flight) else {
            return Ok(());
        };
        match started {
            Ok(op) => {
                flight.op = op;
                flight.chain = self.join();
                let sends = matches!(kind, Knob::d_send | Knob::d_send_shared);
                // The rest of a send cut short by a reset goes on, but the link failed. Known,
                // so do a repeating receive that finds no buffer and a short write.
                let known = flight.repeating || matches!(kind, Knob::d_write | Knob::d_append);
                let unnamed = core::mem::take(&mut self.unnamed);
                if sends || unnamed || (known && !super::known()) {
                    self.spoilt.push(flight.chain);
                }
                self.sending = (self.open != 0 && sends).then_some(fd);
                note_it(format!("   {kind:?} fd {} len {}", flight.fd, flight.len));
                self.flights.push(flight);
                check()
            }
            Err(error) => {
                if let Some(posted) = self.posted_by(kind) {
                    posted.retain(|posted| posted.value != flight.at);
                }
                self.refused(kind, error)
            }
        }
    }

    /// A socket whose connect is still in flight, which [`Io::op_fd`] names.
    fn pick_connecting(&mut self) -> Option<(i32, Object)> {
        let connects = |flight: &&Flight| flight.kind == Knob::d_connect && !flight.stopped;
        let fd = self.flights.iter().find(connects)?.fd;
        let taken = |flight: &Flight| flight.fd == fd && flight.kind == Knob::d_early;
        let open = kernel(|kernel| kernel.object_of(fd))?;
        (!self.flights.iter().any(taken)).then_some((fd, open))
    }

    fn target(&mut self, kind: Knob) -> Option<(i32, Object)> {
        let stream = |object: Object| matches!(object, Object::Stream(_));
        let dgram = |object: Object| matches!(object, Object::Dgram(_));
        let socket = |object: Object| matches!(object, Object::Stream(_) | Object::Dgram(_));
        let file = |append: bool| move |object: Object| matches!(object, Object::File { append: old, .. } if old == append);
        match kind {
            Knob::d_recv | Knob::d_recv_multi => self.pick_fd(false, socket),
            Knob::d_recv_msg => self.pick_fd(false, socket),
            Knob::d_recv_into => self.pick_fd(false, stream),
            Knob::d_early => self.pick_connecting(),
            Knob::d_recv_from => self.pick_fd(false, dgram),
            // The second of two linked sends follows the first on its stream.
            Knob::d_send | Knob::d_send_shared => match self.sending {
                Some(fd) if self.rng.chance(700) => Some((fd, self.object(fd))),
                _ => self.pick_fd(true, stream),
            },
            Knob::d_send_msg => self.pick_fd(true, socket),
            Knob::d_send_to => self.pick_fd(true, dgram),
            Knob::d_accept | Knob::d_accept_multi => {
                self.pick_fd(false, |object| matches!(object, Object::Listener(_)))
            }
            Knob::d_read_stream => self.pick_fd(false, |object| {
                matches!(object, Object::PipeRead(_) | Object::Stream(_))
            }),
            Knob::d_ready => {
                let count = self.fds.len() as u32;
                let fd = *self.fds.get(self.rng.below(count) as usize)?;
                Some((fd, self.object(fd)))
            }
            Knob::d_read
            | Knob::d_read_into
            | Knob::d_write
            | Knob::d_read_mem
            | Knob::d_write_mem
            | Knob::d_sync
            | Knob::d_grow => self.pick_file(file(false)),
            Knob::d_append => self.pick_fd(true, file(true)),
            Knob::d_sockopt => self.pick_fd(true, stream),
            Knob::d_splice => self.pick_fd(true, |object| matches!(object, Object::PipeWrite(_))),
            _ => Some((-1, Object::Dir)),
        }
    }

    fn pick_file(&mut self, fits: impl Fn(Object) -> bool) -> Option<(i32, Object)> {
        let files = self.fds.iter().copied();
        let files: Vec<i32> = files.filter(|fd| fits(self.object(*fd))).collect();
        let fd = *files.get(self.rng.below(files.len() as u32) as usize)?;
        Some((fd, self.object(fd)))
    }

    /// Make the call. `None` when the program lacks something for it.
    fn issue(&mut self, flight: &mut Flight) -> Option<Result<OpId, IoError>> {
        let (fd, len, serial) = (flight.fd, flight.len, flight.serial);
        let some = Some;
        match flight.kind {
            Knob::d_recv | Knob::d_early => some(self.io.recv(fd, false)),
            Knob::d_recv_multi => {
                flight.repeating = true;
                some(self.io.recv(fd, true))
            }
            Knob::d_recv_from => {
                flight.repeating = self.rng.chance(500);
                some(self.io.recv_from(fd, flight.repeating))
            }
            Knob::d_recv_msg => {
                flight.repeating = true;
                // A name needs a longer head than the small buffers have room for data.
                flight.from = usize::from(self.rng.chance(500));
                some(match flight.from {
                    0 => self.io.recv_msg(fd),
                    _ => self.io.recv_msg_from(fd),
                })
            }
            Knob::d_recv_into => {
                flight.from = self.rng.below(20) as usize;
                let buf = self.take_buf(&[])?;
                some(self.io.recv_into(fd, buf, flight.from as u32, len))
            }
            Knob::d_send => {
                let buf = self.take_buf(&message(serial, len as usize))?;
                some(self.io.send(fd, buf, len))
            }
            Knob::d_send_shared => {
                let len = self.rng.between(1, 1500);
                flight.len = len;
                let before = self.rng.below(9) as usize;
                let mut bytes = vec![0u8; before];
                bytes.extend(message(serial, len as usize));
                let data = Arc::new(bytes);
                self.shared.push(Arc::downgrade(&data));
                some(self.io.send_shared(fd, data, before, len as usize))
            }
            Knob::d_send_to => {
                let buf = self.take_buf(&message(serial, len as usize))?;
                some(self.io.send_to(fd, buf, len, peer_of(serial % 50)))
            }
            Knob::d_send_msg => {
                let buf = self.take_buf(&message(serial, len as usize))?;
                let control = msg::Control {
                    level: libc::SOL_SOCKET,
                    kind: 42,
                    data: &[1, 2, 3, 4],
                };
                some(match flight.object {
                    Object::Dgram(_) if self.rng.chance(500) => {
                        self.io.send_msg_to(fd, buf, len, control, peer_of(3))
                    }
                    _ => self.io.send_msg(fd, buf, len, control),
                })
            }
            Knob::d_accept => some(self.io.accept(fd, false)),
            Knob::d_accept_multi => {
                flight.repeating = true;
                some(self.io.accept(fd, true))
            }
            Knob::d_connect => some(self.io.connect(peer_of(serial % 50)).inspect(|op| {
                flight.fd = self.io.op_fd(*op).unwrap_or(-1);
            })),
            Knob::d_ready => some(self.io.ready(fd, self.rng.chance(500))),
            Knob::d_timeout => {
                flight.at = u64::from(self.rng.below(20_000)) * 1000;
                some(self.io.timeout(Duration::from_nanos(flight.at)))
            }
            Knob::d_post => self.issue_post(flight),
            Knob::d_far => self.issue_far(flight),
            Knob::d_sockopt => {
                let buf = self.take_buf(&1i32.to_ne_bytes())?;
                let level = libc::SOL_SOCKET;
                some(self.io.set_sockopt(fd, level, libc::SO_KEEPALIVE, buf, 4))
            }
            _ => self.issue_file(flight),
        }
    }

    fn issue_post(&mut self, flight: &mut Flight) -> Option<Result<OpId, IoError>> {
        if self.peer.is_none() {
            let mailbox = match self.io.mailbox() {
                Ok(mailbox) => mailbox,
                Err(error) => {
                    return Some(Err(error));
                }
            };
            let peer = self.io.peer(mailbox);
            kernel(|kernel| kernel.set_owner(peer.fd(), Owner::Program));
            self.fds.push(peer.fd());
            self.peer = Some(peer);
        }
        let peer = self.peer?;
        flight.fd = peer.fd();
        flight.at = scramble(u64::from(flight.serial));
        self.posted.push(Posted {
            value: flight.at,
            chained: self.linking || self.open != 0,
            dropped: false,
        });
        Some(self.io.post(peer, flight.at))
    }

    /// Values the operations of one kind put on their way.
    fn posted_by(&mut self, kind: Knob) -> Option<&mut Vec<Posted>> {
        match kind {
            Knob::d_post => Some(&mut self.posted),
            Knob::d_far => self.far.as_mut().map(|far| &mut far.posted),
            _ => None,
        }
    }

    fn is_peer(&self, fd: i32) -> bool {
        let far = self.far.iter().flat_map(|far| &far.peers);
        self.peer.iter().chain(far).any(|peer| peer.fd() == fd)
    }

    /// The second driver comes, goes, looks at its mail or is sent some.
    fn far_step(&mut self) -> Result<(), Broken> {
        let pick = self.rng.below(100);
        let Some(far) = &mut self.far else {
            let store = Storage::new(1 + pick as usize % 3, 2);
            let made = match self.ring {
                true => Io::single_issuer(store, 64),
                false => Io::with_backend(store, 64, Backend::Epoll),
            };
            let io = made.map_err(|error| broken(format!("no second driver, {error}")))?;
            note_it(format!("   second driver {:?}", io.ring_flags()));
            self.far = Some(Far {
                io: Some(io),
                peers: Vec::new(),
                posted: Vec::new(),
            });
            return check();
        };
        match pick {
            0..=1 => {
                note_it("   drops the second driver".into());
                far.io = None;
                far.posted.clear();
                check()
            }
            2..=34 => self.far_looks(Duration::from_micros(300)),
            _ => self.start(Knob::d_far),
        }
    }

    /// A turn of the second driver, whose values come in the order they were posted.
    fn far_looks(&mut self, limit: Duration) -> Result<(), Broken> {
        let Some(far) = &mut self.far else {
            return Ok(());
        };
        let Some(io) = &mut far.io else {
            return Ok(());
        };
        note_it("   second driver ticks".into());
        tolerate(io.tick(Some(limit)).map(drop))?;
        while let Some(done) = io.next_completion() {
            note_it(format!("   <- second {:?} {:?}", done.kind, done.result));
            if done.kind != Kind::Msg {
                return Err(broken("the second driver got more than mail".into()));
            }
            if done.result.is_err() {
                // No memory for the poll of its pipe, so its mail is gone.
                if self.ring {
                    return Err(broken("the second driver's mail failed".into()));
                }
                far.posted.clear();
                far.io = None;
                return check();
            }
            let value = done.value().unwrap_or(0);
            take_posted(&mut far.posted, value)?;
        }
        check()
    }

    fn far_settles(&mut self) -> Result<(), Broken> {
        for _ in 0..8 {
            self.far_looks(Duration::ZERO)?;
        }
        let lost = |posted: &&Posted| !posted.dropped;
        let posting = self.flights.iter().any(|flight| flight.kind == Knob::d_far);
        let lost = self
            .far
            .iter()
            .flat_map(|far| &far.posted)
            .filter(lost)
            .count();
        match lost > 0 && !posting {
            true => Err(broken(format!(
                "{lost} values never reached the second driver"
            ))),
            false => check(),
        }
    }

    fn issue_far(&mut self, flight: &mut Flight) -> Option<Result<OpId, IoError>> {
        let most = self.rng.between(1, 3) as usize;
        let far = self.far.as_mut()?;
        if far.peers.len() < most
            && let Some(io) = &mut far.io
        {
            let mailbox = match io.mailbox() {
                Ok(mailbox) => mailbox,
                Err(error) => return Some(Err(error)),
            };
            let peer = self.io.peer(mailbox);
            kernel(|kernel| kernel.set_owner(peer.fd(), Owner::Program));
            self.fds.push(peer.fd());
            far.peers.push(peer);
        }
        let count = far.peers.len() as u32;
        let peer = *far.peers.get(self.rng.below(count) as usize)?;
        flight.fd = peer.fd();
        flight.at = scramble(u64::from(flight.serial));
        far.posted.push(Posted {
            value: flight.at,
            chained: self.linking || self.open != 0,
            dropped: far.io.is_none(),
        });
        Some(self.io.post(peer, flight.at))
    }

    fn issue_file(&mut self, flight: &mut Flight) -> Option<Result<OpId, IoError>> {
        let (fd, at, len) = (flight.fd, flight.at, flight.len);
        let node = match flight.object {
            Object::File { node, .. } => node,
            _ => 0,
        };
        let own: Vec<u8> = (at..at + u64::from(len))
            .map(|at| super::files::file_byte(node, at))
            .collect();
        match flight.kind {
            Knob::d_read => Some(self.io.read_at(fd, at)),
            Knob::d_read_into => {
                flight.from = self.rng.below(20) as usize;
                let buf = self.take_buf(&[])?;
                Some(self.io.read_at_into(fd, at, buf, flight.from as u32, len))
            }
            Knob::d_read_stream => Some(self.io.read_stream(fd)),
            Knob::d_write => {
                let buf = self.take_buf(&own)?;
                Some(self.io.write(fd, buf, len, at))
            }
            Knob::d_append => {
                let buf = self.take_buf(&message(flight.serial, len as usize))?;
                Some(self.io.write(fd, buf, len, POSITION))
            }
            Knob::d_read_mem | Knob::d_write_mem => {
                if self.rng.chance(80) {
                    flight.len = 0;
                }
                let len = flight.len;
                flight.from = self.rng.below((REGION - len as usize) as u32) as usize;
                if self.uses(&[Knob::d_read_mem], flight.from, len as usize) {
                    return None;
                }
                let room = self
                    .io
                    .region_at_mut(self.region, flight.from, len as usize);
                if room.len() != len as usize {
                    return None;
                }
                if flight.kind == Knob::d_read_mem {
                    room.fill(0);
                    return Some(self.io.read_mem(fd, at, self.region, flight.from, len));
                }
                room.copy_from_slice(&own[..len as usize]);
                Some(self.io.write_mem(fd, at, self.region, flight.from, len))
            }
            Knob::d_sync => Some(self.io.sync(fd, self.rng.chance(500))),
            Knob::d_grow => Some(match self.rng.chance(500) {
                true => self.io.fallocate(fd, 0, at),
                false => self.io.truncate(fd, at),
            }),
            Knob::d_splice => {
                let (from, _) = self.pick_file(|object| matches!(object, Object::File { .. }))?;
                flight.other = from;
                Some(self.io.splice(from, at / 3, fd, len))
            }
            _ => self.issue_path(flight),
        }
    }

    fn issue_path(&mut self, flight: &mut Flight) -> Option<Result<OpId, IoError>> {
        let first = NAMES[self.rng.below(NAMES.len() as u32) as usize];
        let second = NAMES[self.rng.below(NAMES.len() as u32) as usize];
        let mode = Mode::from_raw_mode(0o644);
        let flags = OFlags::RDWR | OFlags::CREATE;
        // Under a directory the program opened, if there is one.
        let known = self.pick_file(|object| object == Object::Dir);
        let dir = known.map_or(CWD, |(fd, _)| fd);
        if flight.kind == Knob::d_path {
            flight.fd = dir;
        }
        // Known, a close at the front of a chain with an open of no name never runs.
        let bad = self
            .rng
            .chance(kernel(|kernel| kernel.mix.get(Knob::bad_path)));
        let safe = super::known() || !kernel(|kernel| kernel.chain_begins_with_close());
        let first: &[u8] = match bad && safe && flight.kind == Knob::d_open {
            true => b"",
            false => first,
        };
        self.unnamed = first.is_empty();
        match flight.kind {
            Knob::d_open => Some(match self.rng.below(6) {
                0 => self.io.open(first),
                1 => self.io.open_append(first),
                2 => {
                    flight.fd = dir;
                    let resolve = queue::ResolveFlags::BENEATH;
                    self.io.open_beneath(dir, first, flags, mode, resolve)
                }
                3 => {
                    flight.fd = dir;
                    self.io.open_with(dir, first, flags, mode)
                }
                _ => self.io.open_rw(first),
            }),
            Knob::d_stat_opened => {
                let opens = |flight: &&Flight| flight.kind == Knob::d_open && flight.other < 0;
                let open = self.flights.iter().find(opens)?.op;
                flight.at = open.to_user_data();
                Some(self.io.stat_opened(open))
            }
            Knob::d_stat => {
                let files: Vec<i32> = self.fds.clone();
                match self.rng.chance(500) {
                    true if self.size > 300 => Some(self.io.stat(first)),
                    _ => {
                        let fd = *files.get(self.rng.below(files.len() as u32) as usize)?;
                        flight.fd = fd;
                        Some(self.io.stat_fd(fd))
                    }
                }
            }
            Knob::d_path => Some(match self.rng.below(3) {
                // Often from one directory of the program's to another.
                0 => {
                    let other = self.pick_file(|object| object == Object::Dir);
                    let other = other.map_or(CWD, |(fd, _)| fd);
                    flight.other = if other == CWD { -1 } else { other };
                    self.io.rename(dir, first, other, second)
                }
                1 => self.io.unlink(dir, first, self.rng.chance(200)),
                _ => self.io.mkdir(dir, first, mode),
            }),
            _ => None,
        }
    }

    // Completions.

    fn take(&mut self) -> Result<(), Broken> {
        let lazy = kernel(|kernel| kernel.strikes(Knob::lazy));
        let most = if lazy {
            self.rng.between(1, 4)
        } else {
            u32::MAX
        };
        for _ in 0..most {
            let Some(done) = self.io.next_completion() else {
                break;
            };
            self.complete(done)?;
        }
        Ok(())
    }

    fn complete(&mut self, done: Completion) -> Result<(), Broken> {
        note_it(format!(
            "   <- {:?} fd {} {:?} more {}",
            done.kind, done.fd, done.result, done.more
        ));
        if let Some(buf) = &done.buf {
            let span = span_of(self.io.buf_mut(&buf.id));
            note_it(format!("   gets buffer {}", buf.id.index()));
            kernel(|kernel| kernel.hold(span));
        }
        if is_own(&done) {
            return self.own_completion(&done);
        }
        if let Some(at) = self.dying.iter().position(|(op, _)| *op == done.op) {
            self.dying[at].1 -= 1;
            if self.dying[at].1 == 0 {
                self.dying.swap_remove(at);
            }
            return self.last_words(done);
        }
        let Some(at) = self.flights.iter().position(|flight| flight.op == done.op) else {
            return Err(broken(format!(
                "a {:?} completed that is not in flight",
                done.kind
            )));
        };
        let mut flight = self.flights[at].clone();
        if done.more && !flight.repeating {
            return Err(broken(format!("{:?} does not repeat", flight.kind)));
        }
        if done.is_final() {
            self.flights.remove(at);
            if self.io.is_live(done.op) {
                return Err(broken(format!("{:?} lives after its final", flight.kind)));
            }
        }
        if flight.kind == Knob::d_connect {
            flight.fd = done.fd;
        }
        self.names_fd(&flight, &done)?;
        self.look_at(&flight, &done)?;
        if done.result.is_err() || flight.stopped || self.may_fail_the_link(flight.kind) {
            self.spoilt.push(flight.chain);
        }
        self.keep(done);
        check()
    }

    /// A transfer short of what its entry asked for fails the link, see
    /// io_uring_linked_requests(7), though it completes with a count.
    fn may_fail_the_link(&self, kind: Knob) -> bool {
        let transfers = matches!(
            kind,
            Knob::d_read
                | Knob::d_read_into
                | Knob::d_read_stream
                | Knob::d_read_mem
                | Knob::d_write
                | Knob::d_write_mem
                | Knob::d_append
                | Knob::d_splice
                | Knob::d_recv_into
        );
        // Known, a timeout that ran out does too.
        transfers || (kind == Knob::d_timeout && !super::known())
    }

    /// A completion names the descriptor its operation worked on, none for a path, a timeout
    /// or an open that failed.
    fn names_fd(&self, flight: &Flight, done: &Completion) -> Result<(), Broken> {
        let expected = match flight.kind {
            Knob::d_open if done.result.is_ok() => return Ok(()),
            Knob::d_open | Knob::d_path | Knob::d_timeout => -1,
            Knob::d_stat_opened => return Ok(()),
            _ => flight.fd,
        };
        match done.fd == expected {
            true => Ok(()),
            false => {
                let (kind, fd) = (flight.kind, done.fd);
                Err(broken(format!("{kind:?} names fd {fd}, not {expected}")))
            }
        }
    }

    /// Hold a completion's buffer for a while or give it back.
    fn keep(&mut self, done: Completion) {
        if let Some(buf) = done.buf {
            self.full.push(buf);
        }
    }

    /// What was queued before the program cancelled is still delivered.
    fn last_words(&mut self, done: Completion) -> Result<(), Broken> {
        let opened = matches!(done.kind, Kind::Accept | Kind::Open | Kind::Open2);
        if let (true, Ok(fd)) = (opened, done.result) {
            self.adopt(fd as i32);
        }
        self.keep(done);
        check()
    }

    fn adopt(&mut self, fd: i32) {
        kernel(|kernel| kernel.set_owner(fd, Owner::Program));
        self.fds.push(fd);
    }

    /// A posted value or a wake.
    fn own_completion(&mut self, done: &Completion) -> Result<(), Broken> {
        if done.result.is_err() {
            return match done.kind {
                // The epoll set had no memory for the pipe or the eventfd.
                _ if self.ring || done.result != Err(Errno::NOMEM) => {
                    let (kind, result) = (done.kind, done.result);
                    Err(broken(format!("{kind:?} failed, {result:?}")))
                }
                Kind::Wake => {
                    (self.waker, self.dirty) = (None, false);
                    Ok(())
                }
                _ => {
                    for posted in &mut self.posted {
                        posted.dropped = true;
                    }
                    match self.peer.map(|peer| peer.fd()) {
                        Some(fd) => {
                            self.fds.retain(|old| *old != fd);
                            self.close_fd(fd)
                        }
                        None => Ok(()),
                    }
                }
            };
        }
        if done.kind == Kind::Wake {
            self.woken += 1;
            self.dirty = false;
            return match self.woken > self.wakes {
                true => Err(broken("a wake nobody made".into())),
                false => Ok(()),
            };
        }
        take_posted(&mut self.posted, done.value().unwrap_or(0))
    }

    fn look_at(&mut self, flight: &Flight, done: &Completion) -> Result<(), Broken> {
        let object = flight.object;
        let sends = matches!(
            flight.kind,
            Knob::d_send | Knob::d_send_shared | Knob::d_send_msg
        );
        if sends {
            let sent = match done.result {
                Ok(count) => Sent::Exactly(count),
                // It never started, else a stopped one tells what it moved.
                Err(Errno::CANCELED) => Sent::Exactly(0),
                // An error after a part of the bytes tells of none, as documented.
                Err(_) => Sent::Perhaps,
            };
            let (serial, len) = (flight.serial, flight.len);
            kernel(|kernel| self.ledger.sent(kernel, object, serial, len, sent));
        }
        let count = match done.result {
            Ok(count) => count,
            Err(error) => return self.failed(flight, done, error),
        };
        let wrong = || Err(broken(format!("{:?} gave {count}", flight.kind)));
        match flight.kind {
            Knob::d_recv
            | Knob::d_early
            | Knob::d_recv_multi
            | Knob::d_recv_into
            | Knob::d_read_stream => self.received(flight, done, count),
            Knob::d_recv_from | Knob::d_recv_msg => self.received(flight, done, count),
            // The driver goes on until all is out, unless stopped.
            Knob::d_send | Knob::d_send_shared | Knob::d_write | Knob::d_append
                if count != flight.len && !flight.stopped =>
            {
                wrong()
            }
            Knob::d_send | Knob::d_send_shared | Knob::d_send_msg | Knob::d_send_to
                if count > flight.len =>
            {
                wrong()
            }
            Knob::d_write | Knob::d_write_mem => self.file_written(flight, count),
            Knob::d_accept | Knob::d_accept_multi => self.accepted(done, count as i32),
            Knob::d_open => {
                if done.fd != count as i32 {
                    return wrong();
                }
                self.adopt(done.fd);
                check()
            }
            Knob::d_connect => {
                self.adopt(done.fd);
                let open = kernel(|kernel| match kernel.object_of(done.fd) {
                    Some(Object::Stream(index)) => {
                        let stream = &kernel.streams[index as usize];
                        stream.phase == Phase::Open && !stream.refused
                    }
                    _ => false,
                });
                if open { check() } else { wrong() }
            }
            Knob::d_read | Knob::d_read_into | Knob::d_read_mem => {
                self.file_read(flight, done, count)
            }
            Knob::d_stat | Knob::d_stat_opened => {
                let meta = done.buf.as_ref().map(|buf| self.io.filled(buf));
                match meta
                    .and_then(crate::file::meta)
                    .is_some_and(|meta| meta.mode != 0)
                {
                    true => Ok(()),
                    false => wrong(),
                }
            }
            Knob::d_timeout => {
                let due = flight.since + flight.at;
                match count == 0 && kernel(|kernel| kernel.now >= due) {
                    true => Ok(()),
                    false => wrong(),
                }
            }
            Knob::d_post
            | Knob::d_far
            | Knob::d_ready
            | Knob::d_path
            | Knob::d_sync
            | Knob::d_sockopt
                if count != 0 =>
            {
                wrong()
            }
            _ => Ok(()),
        }
    }

    fn received(&mut self, flight: &Flight, done: &Completion, count: u32) -> Result<(), Broken> {
        let object = flight.object;
        let wrong = |what: &str| Err(broken(format!("{:?} of {count}, {what}", flight.kind)));
        let mut from = done.addr;
        let bytes: Vec<u8> = match (&done.buf, flight.kind) {
            (None, _) if count == 0 => Vec::new(),
            (None, _) => return wrong("without a buffer"),
            (Some(buf), Knob::d_recv_msg) => {
                let parsed = match flight.from {
                    0 => self.io.msg(buf),
                    _ => self.io.msg_from(buf),
                };
                let Some(parsed) = parsed else {
                    return wrong("which does not parse");
                };
                from = parsed.from;
                parsed.payload.to_vec()
            }
            (Some(buf), Knob::d_recv_into) => self.io.filled(buf)[flight.from..].to_vec(),
            (Some(buf), _) => self.io.filled(buf).to_vec(),
        };
        if bytes.len() != count as usize {
            return wrong("with a buffer of another length");
        }
        if let Object::Dgram(index) = object {
            kernel(|kernel| self.ledger.packet(kernel, index, &bytes, from));
            // An empty datagram ends nothing but a receive of messages, as documented.
            let goes_on = flight.repeating && !flight.stopped && flight.kind != Knob::d_recv_msg;
            if done.is_final() && goes_on {
                return wrong("and the last of a repeating one");
            }
            return check();
        }
        kernel(|kernel| self.ledger.delivered(kernel, object, &bytes));
        let short = flight.kind == Knob::d_recv_into && count < flight.len;
        let ended = kernel(|kernel| super::flows::ended(kernel, object));
        if (count == 0 || short) && !ended && !flight.stopped {
            return wrong("on a stream that goes on");
        }
        if done.is_final() && flight.repeating && count > 0 {
            return wrong("and the last of a repeating one");
        }
        check()
    }

    fn accepted(&mut self, done: &Completion, fd: i32) -> Result<(), Broken> {
        let peer = kernel(|kernel| match kernel.object_of(fd) {
            Some(Object::Stream(index)) => Some(kernel.streams[index as usize].peer),
            _ => None,
        });
        self.adopt(fd);
        if peer.is_none() || done.addr != peer {
            let addr = done.addr;
            return Err(broken(format!(
                "accepted fd {fd} is {peer:?} and not {addr:?}"
            )));
        }
        check()
    }

    fn file_read(&mut self, flight: &Flight, done: &Completion, count: u32) -> Result<(), Broken> {
        let Object::File { node, .. } = flight.object else {
            return Ok(());
        };
        let bytes = match &done.buf {
            Some(buf) => &self.io.filled(buf)[flight.from..],
            None => self.io.region_at(self.region, flight.from, count as usize),
        };
        let own = |(index, byte): (usize, &u8)| {
            *byte == 0 || *byte == super::files::file_byte(node, flight.at + index as u64)
        };
        let appended = kernel(|kernel| kernel.nodes[node as usize].appended);
        let sound = bytes.len() == count as usize && bytes.iter().enumerate().all(own);
        match sound || appended {
            true => Ok(()),
            false => {
                let at = flight.at;
                Err(broken(format!(
                    "{count} bytes read at {at} are not the file's"
                )))
            }
        }
    }

    fn file_written(&mut self, flight: &Flight, count: u32) -> Result<(), Broken> {
        let Object::File { node, .. } = flight.object else {
            return Ok(());
        };
        let (start, end) = (flight.at as usize, flight.at as usize + count as usize);
        let there = kernel(|kernel| {
            let node_now = &kernel.nodes[node as usize];
            let own = |at: usize| node_now.bytes[at] == super::files::file_byte(node, at as u64);
            node_now.cut
                || node_now.appended
                || (node_now.bytes.len() >= end && (start..end).all(own))
        });
        match there && count <= flight.len {
            true => Ok(()),
            false => Err(broken(format!(
                "{count} bytes written at {start} are not there"
            ))),
        }
    }

    /// Whether an operation may end with this error.
    fn failed(&mut self, flight: &Flight, done: &Completion, error: Errno) -> Result<(), Broken> {
        if done.buf.is_some() || done.more {
            return Err(broken(format!("{:?} failed and went on", flight.kind)));
        }
        if let Some(posted) = self.posted_by(flight.kind) {
            posted.retain(|posted| posted.value != flight.at);
        }
        if flight.kind == Knob::d_connect {
            // The number is the program's to close, whatever came of it.
            self.close_fd(done.fd)?;
        }
        let errno = error.raw_os_error();
        let early = kernel(|kernel| kernel.mix.get(Knob::early) > 0);
        if flight.kind == Knob::d_open {
            self.unopened.push((flight.op, error));
        }
        let opened = |open: &&(OpId, Errno)| open.0.to_user_data() == flight.at;
        if flight.kind == Knob::d_stat_opened
            && let Some((_, cause)) = self.unopened.iter().find(opened)
            && *cause != error
        {
            return Err(broken(format!("a stat gave {error} for an open's {cause}")));
        }
        if flight.kind == Knob::d_recv_into && Ledger::forgot_part(self.ring, errno) {
            self.ledger.dropped_receive(flight.object);
        }
        let of_kind: &[i32] = match flight.kind {
            Knob::d_recv | Knob::d_recv_multi | Knob::d_recv_into | Knob::d_recv_msg => {
                &[libc::ECONNRESET]
            }
            Knob::d_read_stream => &[libc::ECONNRESET],
            Knob::d_send | Knob::d_send_shared | Knob::d_send_msg => {
                &[libc::ECONNRESET, libc::EPIPE]
            }
            // Its own mailbox pipe is gone.
            Knob::d_post | Knob::d_far if !self.ring => &[libc::EPIPE],
            Knob::d_accept | Knob::d_accept_multi => &[libc::ECONNABORTED, libc::EMFILE],
            Knob::d_connect | Knob::d_early => {
                &[libc::ECONNREFUSED, libc::ECONNRESET, libc::ECONNABORTED]
            }
            Knob::d_open | Knob::d_path | Knob::d_stat | Knob::d_stat_opened => {
                return check();
            }
            Knob::d_splice => &[libc::EIO, libc::EAGAIN, libc::EPIPE],
            Knob::d_read
            | Knob::d_read_into
            | Knob::d_read_mem
            | Knob::d_write
            | Knob::d_write_mem
            | Knob::d_append
            | Knob::d_sync
            | Knob::d_grow => &[libc::EIO, libc::EBADF],
            _ => &[],
        };
        let known = match errno {
            libc::ECANCELED => {
                let linked = self.ring && flight.chain != 0;
                flight.stopped || (linked && self.spoilt.contains(&flight.chain))
            }
            // Its socket was refused.
            libc::ECONNREFUSED | libc::ENOTCONN | libc::EPIPE if early => true,
            libc::EINTR => flight.stopped,
            libc::ENOMEM => !self.ring,
            // A re-arm, or the rest of a short send, found no queue slot.
            libc::ENOBUFS | libc::EAGAIN if self.pressed => true,
            // The queue had no slot when it was to go on, or the kernel no memory.
            libc::ENOBUFS => self.tight || !self.clean,
            libc::EAGAIN if self.ring => true,
            errno => of_kind.contains(&errno),
        };
        match known {
            true => check(),
            false => Err(broken(format!("{:?} failed with {error}", flight.kind))),
        }
    }

    // Ends.

    /// Let the kernel finish what it can. What stays in flight must have a reason to.
    fn settle(&mut self) -> Result<(), Broken> {
        kernel(|kernel| kernel.calm = true);
        self.chain_ends();
        let mut quiet = 0;
        for _ in 0..200 {
            self.release_all()?;
            match self.embed {
                // The flush signals by a timer a nanosecond out.
                true => self.embedded_turn(Duration::from_micros(1))?,
                false => self.idle_tick()?,
            }
            // Completions of cancels and closes are not shown.
            let more = kernel(|kernel| {
                kernel
                    .rings
                    .first()
                    .is_some_and(super::ring::Ring::has_news)
            });
            quiet = if more { 0 } else { quiet + 1 };
            while let Some(done) = self.io.next_completion() {
                self.complete(done)?;
                quiet = 0;
            }
            if quiet > 5 {
                break;
            }
        }
        for at in 0..self.flights.len() {
            let flight = self.flights[at].clone();
            let earlier =
                |other: &Flight| other.chain == flight.chain && other.serial < flight.serial;
            let linked = self.ring && flight.chain != 0 && self.flights.iter().any(earlier);
            let slow = kernel(|kernel| kernel.slow());
            if !linked && !slow && !self.may_wait(&flight) {
                let kind = flight.kind;
                return Err(broken(format!(
                    "{kind:?} on fd {} waits for nothing",
                    flight.fd
                )));
            }
            if !self.io.is_live(flight.op) {
                return Err(broken(format!("{:?} is gone without a final", flight.kind)));
            }
        }
        if self.io.in_flight() != self.flights.len() {
            let (has, live) = (self.io.in_flight(), self.flights.len());
            return Err(broken(format!(
                "the driver counts {has} in flight, {live} are"
            )));
        }
        // A full queue holds the poll back, see `Io::waker`.
        if self.dirty && self.io.room() > 0 && !kernel(|kernel| kernel.slow()) {
            return Err(broken("a wake was lost".into()));
        }
        self.far_settles()?;
        kernel(held_up)?;
        let posting = |flight: &Flight| flight.kind == Knob::d_post;
        let lost = self.posted.iter().filter(|posted| !posted.dropped).count();
        if lost > 0 && !self.flights.iter().any(posting) {
            return Err(broken(format!("{lost} posted values are lost")));
        }
        kernel(|kernel| kernel.calm = false);
        check()
    }

    /// Wait on the driver's descriptor, as a program with a loop of its own does.
    fn wait_outside(&mut self) -> Result<(), Broken> {
        if self.ring {
            return Ok(());
        }
        kernel(|kernel| kernel.calm = true);
        self.chain_ends();
        for turn in 0.. {
            self.release_all()?;
            tolerate(self.io.flush())?;
            let mut took = false;
            while let Some(done) = self.io.next_completion() {
                self.complete(done)?;
                took = true;
            }
            // Their buffers go back first, and a flush comes before each wait.
            if took {
                continue;
            }
            let set = std::os::fd::AsRawFd::as_raw_fd(&self.io.as_fd());
            let news = kernel(|kernel| {
                kernel.pass(2_000);
                kernel.poll_now(set, libc::POLLIN as u32) != 0
            });
            if !news {
                break;
            }
            if turn > 400 {
                return Err(broken("the driver's descriptor never gets quiet".into()));
            }
            super::tally("the driver's descriptor polls readable");
            tolerate(self.io.tick(Some(Duration::ZERO)).map(drop))?;
        }
        for flight in self.flights.clone() {
            if !self.may_wait(&flight) {
                let kind = flight.kind;
                return Err(broken(format!("{kind:?} waits, the descriptor is quiet")));
            }
        }
        kernel(|kernel| kernel.calm = false);
        check()
    }

    fn may_wait(&self, flight: &Flight) -> bool {
        if flight.stopped {
            return false;
        }
        let ready = kernel(|kernel| match kernel.desc_of(flight.fd) {
            Some(desc) => kernel.readiness(desc),
            None => 0,
        });
        let always = super::poll::ALWAYS;
        let (read, write) = (libc::POLLIN as u32 | always, libc::POLLOUT as u32 | always);
        match flight.kind {
            Knob::d_timeout => kernel(|kernel| kernel.timers() > 0),
            Knob::d_stat_opened => self.flights.iter().any(|open| open.kind == Knob::d_open),
            Knob::d_ready => ready & (read & write) == 0,
            // It waits for one of the buffers other operations have.
            Knob::d_recv | Knob::d_early | Knob::d_recv_from if self.io.bufs().is_empty() => true,
            Knob::d_recv_multi if self.io.available() == 0 => true,
            Knob::d_recv
            | Knob::d_early
            | Knob::d_recv_multi
            | Knob::d_recv_into
            | Knob::d_recv_from
            | Knob::d_recv_msg
            | Knob::d_read_stream
            | Knob::d_accept
            | Knob::d_accept_multi => ready & read == 0,
            Knob::d_send
            | Knob::d_send_shared
            | Knob::d_send_msg
            | Knob::d_send_to
            | Knob::d_connect
            | Knob::d_splice => ready & write == 0,
            _ => false,
        }
    }

    fn end(mut self, plan: &Plan) -> Result<(), Broken> {
        kernel(|kernel| {
            kernel.rng = Rng::new(plan.seed ^ 0xe4d);
            note!(kernel, "end, quiet {}", plan.quiet_end);
        });
        self.rng = Rng::new(plan.seed ^ 0xe4e);
        if plan.quiet_end {
            self.settle()?;
            self.quiet_end()?;
        }
        let quiet = plan.quiet_end;
        let Turn {
            io,
            far,
            empty,
            full,
            mut ledger,
            shared,
            waker,
            ..
        } = self;
        let parked = io.parked_numbers();
        kernel(|kernel| {
            note!(kernel, "drop");
            kernel.dropping = true;
            kernel.parked = parked;
            // What the program held is the driver's to free.
            kernel.held.clear();
            for number in &mut kernel.numbers {
                number.owner = Owner::Closing;
            }
        });
        // Either may go first.
        match plan.seed % 2 {
            0 => drop((far, io)),
            _ => drop((io, far)),
        }
        drop(waker);
        check()?;
        kernel(|kernel| {
            let left = kernel
                .rings
                .iter()
                .map(super::ring::Ring::in_use)
                .sum::<usize>();
            for fd in 0..kernel.numbers.len() as i32 {
                if let Some(object) = kernel.object_of(fd)
                    && left == 0
                {
                    kernel.fail(format!("fd {fd}, {object:?}, outlives the driver"));
                }
            }
            note!(kernel, "dropped with {left} in the kernel");
            if quiet {
                ledger.settled(kernel);
            }
        });
        check()?;
        kernel(super::kernel::Kernel::finish_orphans);
        drop((empty, full));
        if quiet && shared.iter().any(|data| data.strong_count() > 0) {
            return Err(broken("shared memory is still held after the drop".into()));
        }
        check()
    }

    /// Stop or cancel all, and wait until the driver holds nothing.
    fn quiet_end(&mut self) -> Result<(), Broken> {
        kernel(|kernel| kernel.calm = true);
        while let Some(at) = self.flights.iter().position(|flight| !flight.stopped) {
            let flight = self.flights[at].clone();
            if flight.kind != Knob::d_connect && self.rng.chance(500) {
                if !self.io.cancel(flight.op) {
                    return Err(broken(format!("{:?} could not be cancelled", flight.kind)));
                }
                self.forget(at);
            } else {
                self.io.stop(flight.op);
                self.flights[at].stopped = true;
            }
        }
        for _ in 0..200 {
            self.release_all()?;
            self.feel_pressure();
            match self.embed {
                true => self.embedded_turn(Duration::from_millis(20))?,
                false => tolerate(self.io.tick(Some(Duration::from_millis(20))).map(drop))?,
            }
            while let Some(done) = self.io.next_completion() {
                self.complete(done)?;
            }
            if self.flights.is_empty() && self.at_rest() {
                break;
            }
        }
        if let Some(flight) = self.flights.first() {
            let kind = flight.kind;
            return Err(broken(format!("{kind:?} on fd {} never ends", flight.fd)));
        }
        self.release_all()?;
        if self.io.available() != self.count {
            let (free, all) = (self.io.available(), self.count);
            return Err(broken(format!("{free} of {all} buffers came back")));
        }
        if self.io.region_mut(self.region).len() != REGION {
            return Err(broken("the region is still lent".into()));
        }
        if self.shared.iter().any(|data| data.strong_count() > 0) {
            return Err(broken("shared memory is held by no send".into()));
        }
        match self.io.leftovers() {
            0 => self.leaks(),
            left => Err(broken(format!("{left} counts or lists belong to no one"))),
        }
    }

    /// No buffer is out and no close is under way.
    fn at_rest(&mut self) -> bool {
        if kernel(|kernel| kernel.slow()) {
            return false;
        }
        if self.io.region_mut(self.region).is_empty() {
            return false;
        }
        let shared = self.shared.iter().any(|data| data.strong_count() > 0);
        !shared
            && self.io.leftovers() == 0
            && kernel(|kernel| stray(kernel)).is_none()
            && self.io.available() + self.full.len() + self.empty.len() == self.count
    }

    /// Descriptors nobody will close before the driver goes.
    fn leaks(&mut self) -> Result<(), Broken> {
        if let Some(text) = kernel(|kernel| stray(kernel)) {
            return Err(broken(text));
        }
        for fd in &self.fds {
            if self.io.fd(*fd).is_none() {
                return Err(broken(format!("the driver lost fd {fd}")));
            }
        }
        check()
    }
}

/// A descriptor the driver neither told the program of nor closed as it was asked to.
fn stray(kernel: &Kernel) -> Option<String> {
    for fd in 0..kernel.numbers.len() as i32 {
        let Some(object) = kernel.object_of(fd) else {
            continue;
        };
        let its_own = matches!(
            object,
            Object::Ring(_)
                | Object::Epoll
                | Object::Timer
                | Object::Event
                | Object::PipeRead(_)
                | Object::PipeWrite(_)
        );
        match kernel.numbers[fd as usize].owner {
            Owner::Crate if !its_own => {
                return Some(format!("fd {fd}, {object:?}, was never told"));
            }
            Owner::Closing => return Some(format!("fd {fd}, {object:?}, never closes")),
            _ => {}
        }
    }
    None
}

/// A posted value came. One sender, so its values come in order.
fn take_posted(posted: &mut Vec<Posted>, value: u64) -> Result<(), Broken> {
    match posted.iter().position(|posted| posted.value == value) {
        Some(at) if posted[..at].iter().all(|old| old.chained || old.dropped) => {
            posted.remove(at);
            Ok(())
        }
        Some(_) => Err(broken(format!("value {value:#x} overtook another"))),
        None => Err(broken(format!(
            "value {value:#x} was not posted, or came twice"
        ))),
    }
}

/// Everything settled, so a close waits only for what still names its number.
fn held_up(kernel: &mut Kernel) -> Result<(), Broken> {
    if kernel.slow() {
        return Ok(());
    }
    for fd in 0..kernel.numbers.len() as i32 {
        let closing = kernel.numbers[fd as usize].owner == Owner::Closing;
        if closing && kernel.object_of(fd).is_some() && !kernel.holds_up(fd) {
            kernel.fail(format!("fd {fd} stays open and nothing names it"));
            return Err(Broken);
        }
    }
    Ok(())
}

/// Values and wakes have no operation behind them.
fn is_own(done: &Completion) -> bool {
    matches!(done.kind, Kind::Msg | Kind::Wake)
}

fn note_it(text: String) {
    kernel(|kernel| note!(kernel, "{text}"));
}

fn writes(kind: Knob) -> bool {
    matches!(
        kind,
        Knob::d_send
            | Knob::d_send_shared
            | Knob::d_send_msg
            | Knob::d_send_to
            | Knob::d_append
            | Knob::d_splice
    )
}
