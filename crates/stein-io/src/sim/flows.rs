//! A program on the bare queue, and what it must see.

use std::os::fd::{FromRawFd, OwnedFd};
use std::time::Duration;

use super::kernel::{Object, Owner, Span, note};
use super::ledger::{Ledger, Sent, message};
use super::mix::{Backing, Knob, Plan, Step};
use super::rng::Rng;
use super::sock::{Phase, peer_of};
use super::{Broken, alarm_for, broken, check, kernel, task_work_ran};
use crate::error::IoError;
use crate::msg;
use crate::queue::{
    self, Backend, Cqe, Fd, Group, Key, Mem, Op, Owned, POSITION, Queue, Setup, Want,
};
use rustix::fs::{Mode, OFlags};

const BLOCK: usize = 512;
/// Entries of the provided ring.
const RING: u16 = 8;
const NAMES: [&[u8]; 5] = [b"f0\0", b"f1\0", b"f2\0", b"f3\0", b"f4\0"];

/// One operation the queue took and has not ended.
#[derive(Clone)]
struct Flight {
    user: u64,
    key: Key,
    kind: Knob,
    op: Op,
    fd: i32,
    object: Object,
    /// The block of memory it has, and its bytes in use.
    block: Option<usize>,
    len: u32,
    serial: u32,
    /// The kernel's clock when it was pushed.
    since: u64,
    cancelled: bool,
    multi: bool,
    /// Shared by the members of a chain, zero for none.
    chain: u32,
    /// Every event a repeating poll has told of.
    told: u32,
    /// Its number was closed under it, which `forget` tells the queue.
    forgotten: bool,
}

/// The program and its model.
struct Flow {
    queue: Queue,
    ring: bool,
    /// Slots retire in this schedule.
    aged: bool,
    rng: Rng,
    ledger: Ledger,
    flights: Vec<Flight>,
    /// Posts that completed before their value came, as a deferred ring takes it later.
    unread_posts: Vec<u32>,
    /// Memory for operations, `true` while the program holds it.
    blocks: Vec<(Box<[u8; BLOCK]>, bool)>,
    /// Buffers for the provided ring, `true` as above.
    lent: Vec<(Box<[u8; BLOCK]>, bool)>,
    group: Option<Group>,
    /// Descriptors the program may use.
    fds: Vec<i32>,
    most_fds: usize,
    /// Other numbers of files the program closed one number of, as a child process has.
    twins: Vec<i32>,
    users: u64,
    /// A close linked to an operation waits for it on epoll too.
    awaited: bool,
    /// The next push is linked to the one after it.
    linking: bool,
    /// The chain the next push joins, zero for none.
    open: u32,
    chains: u32,
    /// Chains a member of which failed.
    failed: Vec<u32>,
    /// Chains with a close that failed, which breaks one only from its front.
    unsure: Vec<u32>,
    /// Chains with a member the kernel refuses to take.
    refused: Vec<u32>,
}

fn block_span(block: &[u8; BLOCK]) -> Span {
    Span {
        at: block.as_ptr() as usize,
        len: BLOCK,
    }
}

pub(super) fn run(plan: &Plan) -> Result<(), Broken> {
    let mut flow = Flow::new(plan)?;
    for (at, step) in plan.steps.iter().enumerate() {
        kernel(|kernel| {
            kernel.rng = Rng::new(step.seed);
            note!(kernel, "{at:3} {:?}", step.kind);
        });
        flow.rng = Rng::new(step.seed ^ 0x5eed);
        flow.step(*step)?;
        check()?;
    }
    flow.end(plan)
}

/// `Again` and the like are what a kernel short of memory says, nothing else is fine.
fn tolerate(result: Result<(), IoError>) -> Result<(), Broken> {
    match result {
        Ok(()) => Ok(()),
        Err(IoError::Kernel(errno))
            if [libc::EAGAIN, libc::EBUSY].contains(&errno.raw_os_error()) =>
        {
            Ok(())
        }
        Err(error) => Err(broken(format!("the queue failed, {error}"))),
    }
}

/// How long a tick waits at most.
pub(super) fn patience(rng: &mut Rng) -> Duration {
    if rng.chance(kernel(|kernel| kernel.mix.get(Knob::far))) {
        // More milliseconds than an epoll wait counts, which are 24.8 days.
        return Duration::from_secs(30 * 24 * 3600);
    }
    match rng.below(4) {
        0 => Duration::ZERO,
        1 => Duration::from_micros(300),
        2 => Duration::from_millis(5),
        _ => Duration::from_millis(80),
    }
}

impl Flow {
    fn new(plan: &Plan) -> Result<Flow, Broken> {
        let mut rng = Rng::new(plan.seed ^ 0xf10e);
        let want = match plan.backing {
            // A kernel without a ring falls back by itself.
            Backing::Epoll if rng.chance(500) => Want::Any,
            Backing::Epoll => Want::Epoll,
            _ => Want::Uring,
        };
        let setup = Setup {
            single_issuer: plan.backing == Backing::Deferred || rng.chance(500),
            fixed_buffers: 4,
            punt_reads: rng.chance(200),
            ..Setup::new(want)
        };
        // The last uses of a slot, after which it is gone.
        let aged = kernel(|kernel| {
            let aged = kernel.roll(Knob::aged);
            kernel.born = if aged {
                u32::MAX - kernel.rng.below(6)
            } else {
                0
            };
            aged
        });
        let small = kernel(|kernel| kernel.strikes(Knob::small_watch));
        let watched = if small { rng.below(8) as usize } else { 64 };
        let store = Owned::with_rings(plan.ops as usize, watched, 4);
        let mut queue = match Queue::new(store, setup) {
            Ok(queue) => queue,
            Err(refused) => return Err(broken(format!("no queue, {}", refused.error))),
        };
        if watched == 0 {
            queue.reserve_fds(1 + rng.below(4) as usize);
        }
        let memory = |count: usize| -> Vec<_> {
            (0..count).map(|_| (Box::new([0u8; BLOCK]), true)).collect()
        };
        let mut flow = Flow {
            ring: queue.backend() == Backend::Uring,
            aged,
            queue,
            rng,
            ledger: Ledger::default(),
            flights: Vec::new(),
            unread_posts: Vec::new(),
            blocks: memory(plan.ops as usize + 2),
            lent: memory(plan.bufs as usize),
            group: None,
            fds: Vec::new(),
            most_fds: plan.fds as usize,
            twins: Vec::new(),
            users: 0,
            awaited: kernel(|kernel| kernel.strikes(Knob::chain_close)),
            linking: false,
            open: 0,
            chains: 0,
            failed: Vec::new(),
            unsure: Vec::new(),
            refused: Vec::new(),
        };
        kernel(|kernel| {
            for (block, _) in flow.blocks.iter().chain(&flow.lent) {
                kernel.hold(block_span(block));
            }
            kernel.add_node(b"f0", false, 300);
            kernel.add_node(b"f1", false, 40);
        });
        if let Ok(group) = flow.queue.add_ring(RING) {
            flow.group = Some(group);
            flow.provide();
        }
        for _ in 0..plan.fds {
            flow.new_fd();
        }
        Ok(flow)
    }

    /// Another descriptor of the program's own.
    fn new_fd(&mut self) {
        let pick = self.rng.below(13);
        let fd = kernel(|kernel| {
            let blocking = kernel.rng.chance(200);
            let object = match pick {
                0..=5 if kernel.backing == Backing::Epoll && kernel.strikes(Knob::idle) => {
                    Object::Stream(kernel.add_stream(Phase::Idle))
                }
                0..=5 => Object::Stream(kernel.add_stream(Phase::Open)),
                6 | 7 => Object::Listener(kernel.add_listener()),
                8 | 9 => Object::Dgram(kernel.add_dgram(Some(peer_of(200)))),
                10 => Object::PipeRead(kernel.add_pipe(true, false)),
                11 => Object::Dir,
                _ => Object::PipeWrite(kernel.add_pipe(false, true)),
            };
            kernel.give(object, !blocking)
        });
        self.fds.push(fd);
    }

    fn object(&self, fd: i32) -> Object {
        kernel(|kernel| kernel.object_of(fd)).expect("the program keeps its descriptors open")
    }

    /// A descriptor of the right kind that no operation outside the open chain uses the
    /// same way. The queue promises no order between two of them.
    fn pick_fd(&mut self, write: bool, fits: impl Fn(Object) -> bool) -> Option<(i32, Object)> {
        let count = self.fds.len();
        let skip = self.rng.below(count as u32) as usize;
        // On epoll all runs in one order, so what two of them see is known.
        let (follow, crowd) = match self.ring {
            true => (false, false),
            false => kernel(|kernel| (kernel.strikes(Knob::follow), kernel.strikes(Knob::crowd))),
        };
        for turn in 0..count {
            let fd = self.fds[(skip + turn) % count];
            let object = self.object(fd);
            let used =
                |flight: &&Flight| names(&flight.op).contains(&fd) && writes(flight.kind) == write;
            let busy = self.flights.iter().filter(used).any(|flight| {
                let joined = self.open != 0 && flight.chain == self.open;
                // One that repeats takes what the next would, until it is cancelled.
                let shares = !flight.multi && (joined || crowd);
                !shares && !(flight.cancelled && (follow || crowd))
            });
            if fits(object) && !busy && !unconnected(object) {
                if self.flights.iter().any(|flight| used(&flight)) {
                    super::tally("an operation joins others on its descriptor");
                }
                return Some((fd, object));
            }
        }
        None
    }

    /// Give a free block to an operation.
    fn take_block(&mut self) -> Option<usize> {
        let at = self.blocks.iter().position(|(_, held)| *held)?;
        self.blocks[at].1 = false;
        kernel(|kernel| kernel.unhold(block_span(&self.blocks[at].0)));
        Some(at)
    }

    fn block_back(&mut self, at: usize) {
        self.blocks[at].1 = true;
        kernel(|kernel| kernel.hold(block_span(&self.blocks[at].0)));
    }

    fn mem(&mut self, block: usize, len: usize) -> Mem {
        let at = self.blocks[block].0.as_mut_ptr();
        // SAFETY: the block is the operation's until its last completion, which `flight_ended`
        // waits for, and lives as long as the program.
        unsafe { Mem::raw(at, len) }
    }

    /// Offer every buffer the program holds to the group.
    fn provide(&mut self) {
        let Some(group) = self.group else { return };
        let count = self.lent.len();
        let first = self.rng.below(count as u32) as usize;
        for bid in (first..count).chain(0..first) {
            if !self.lent[bid].1 {
                continue;
            }
            let at = self.lent[bid].0.as_mut_ptr();
            kernel(|kernel| kernel.unhold(block_span(&self.lent[bid].0)));
            // SAFETY: as in `mem`, the buffer's until a completion hands it back.
            let mem = unsafe { Mem::raw(at, 160 + BLOCK / 4) };
            if let Err(error) = self.queue.provide(group, bid as u16, mem) {
                let lent = self.lent.iter().filter(|(_, held)| !held).count();
                return kernel(|kernel| {
                    kernel.hold(block_span(&self.lent[bid].0));
                    if lent < RING as usize {
                        kernel.fail(format!("{lent} buffers are lent and {error}"));
                    }
                });
            }
            self.lent[bid].1 = false;
        }
    }

    // Steps.

    fn step(&mut self, step: Step) -> Result<(), Broken> {
        match step.kind {
            Knob::q_link => self.link(),
            Knob::q_cancel => self.cancel(),
            Knob::q_stale => self.stale_cancel()?,
            Knob::q_submit => {
                self.chain_ends();
                let submitted = self.queue.submit();
                self.all_out(submitted.is_ok())?;
                task_work_ran(submitted.is_ok())?;
                if !self.ring && !self.queue.ready() {
                    let timeouts = self.flights.iter().filter(|flight| !flight.cancelled);
                    alarm_for(timeouts.filter_map(due_of).min())?;
                }
                tolerate(submitted)?;
            }
            Knob::q_tick => self.tick()?,
            Knob::q_wait => self.wait()?,
            Knob::q_reap => self.reap()?,
            Knob::q_provide => self.provide(),
            Knob::q_group => self.swap_group(),
            Knob::q_world => {
                kernel(|kernel| {
                    for _ in 0..1 + kernel.rng.below(4) {
                        kernel.world_moves();
                    }
                });
                if self.fds.len() < self.most_fds {
                    self.new_fd();
                }
            }
            Knob::q_settle => self.settle()?,
            Knob::q_close => self.close(),
            Knob::q_forget => self.close_outside(),
            Knob::q_outside => self.wait_outside()?,
            Knob::q_alarms => self.alarms()?,
            kind => self.push(kind)?,
        }
        Ok(())
    }

    fn link(&mut self) {
        self.queue.link();
        self.linking = true;
    }

    /// A submit, a tick or a refused push ends the chain.
    fn chain_ends(&mut self) {
        (self.linking, self.open) = (false, 0);
    }

    fn tick(&mut self) -> Result<(), Broken> {
        self.chain_ends();
        let timeout = patience(&mut self.rng);
        let had = self.queue.ready();
        let slept = kernel(|kernel| kernel.slept);
        let ticked = self.queue.tick(Some(timeout));
        if (had || timeout.is_zero()) && slept != kernel(|kernel| kernel.slept) {
            return Err(broken("a tick slept with no reason to".into()));
        }
        if had && ticked.is_err() {
            return Err(broken("a tick failed with completions to take".into()));
        }
        self.all_out(ticked.is_ok())?;
        tolerate(ticked)
    }

    /// After a submit that went well nothing waits for the next, unless completions must be
    /// taken first.
    fn all_out(&mut self, submitted: bool) -> Result<(), Broken> {
        match submitted && !self.queue.ready() && self.queue.unsubmitted() {
            true => Err(broken("entries stay behind a good submit".into())),
            false => Ok(()),
        }
    }

    /// A tick without a limit returns if a timeout runs, or else it hangs for good.
    fn wait(&mut self) -> Result<(), Broken> {
        let runs = |flight: &Flight| {
            flight.kind == Knob::q_timeout && flight.chain == 0 && !flight.cancelled
        };
        if !self.flights.iter().any(runs) {
            return Ok(());
        }
        self.chain_ends();
        let waited = match self.rng.chance(200) {
            true => Some(Duration::MAX),
            false => None,
        };
        tolerate(self.queue.tick(waited))?;
        check()
    }

    fn cancel(&mut self) {
        if self.flights.is_empty() {
            return;
        }
        let at = self.rng.below(self.flights.len() as u32) as usize;
        let key = self.flights[at].key;
        let asked = self.queue.cancel(key);
        self.flights[at].cancelled |= asked;
    }

    /// A key whose operation ended names nothing.
    fn stale_cancel(&mut self) -> Result<(), Broken> {
        let slot = self.rng.below(16);
        let live = |flight: &Flight| flight.key.slot() == slot;
        let generation = match self.flights.iter().find(|flight| live(flight)) {
            Some(flight) => flight.key.generation().wrapping_sub(1),
            None => 7_000,
        };
        let stale = Key(u64::from(generation) << 32 | u64::from(slot));
        match self.queue.cancel(stale) {
            true => Err(broken(format!(
                "cancel of stale key {:#x} found something",
                stale.0
            ))),
            false => Ok(()),
        }
    }

    /// Remove the group, or make the next one.
    fn swap_group(&mut self) {
        match self.group.take() {
            Some(group) => {
                if self.queue.remove_group(group).is_err() {
                    kernel(|kernel| kernel.fail("a live group could not be removed".into()));
                }
                self.group_ended();
            }
            None => {
                self.group_ended();
                let lent = self.lent.iter().any(|(_, held)| !held);
                if !lent && let Ok(group) = self.queue.add_ring(RING) {
                    self.group = Some(group);
                    self.provide();
                }
            }
        }
    }

    /// Without a group and an operation on one, its buffers are the program's again.
    fn group_ended(&mut self) {
        let takes = |flight: &Flight| matches!(flight.kind, Knob::q_recv_multi | Knob::q_recv_msg);
        if self.group.is_some() || self.flights.iter().any(takes) {
            return;
        }
        for (buffer, held) in self.lent.iter_mut().filter(|(_, held)| !held) {
            *held = true;
            kernel(|kernel| kernel.hold(block_span(buffer)));
        }
    }

    fn close(&mut self) {
        let count = self.fds.len() as u32;
        if count == 0 {
            return;
        }
        let at = self.rng.below(count) as usize;
        let fd = self.fds[at];
        // A close behind a chain waits for it, so the chain may still use the number.
        let blocked = self.flights.iter().any(|flight| {
            let waits = self.ring || self.awaited;
            let before = waits && self.open != 0 && flight.chain == self.open;
            names(&flight.op).contains(&fd) && !before
        });
        if blocked {
            return;
        }
        let object = self.object(fd);
        kernel(|kernel| kernel.set_owner(fd, Owner::Closing));
        self.users += 1;
        let user = self.users;
        // SAFETY: the program's own number, not used after.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        match self.queue.close(owned, user) {
            Ok(key) => {
                self.fds.swap_remove(at);
                let op = Op::Nop;
                self.took(user, key, Knob::q_close, op, fd, object, None, 0, 0);
            }
            Err(refused) => {
                let _ = std::os::fd::IntoRawFd::into_raw_fd(refused.fd);
                kernel(|kernel| kernel.set_owner(fd, Owner::Program));
                self.chain_ends();
            }
        }
    }

    /// Many timeouts at once and a few cancelled, for the order they are kept in.
    fn alarms(&mut self) -> Result<(), Broken> {
        for _ in 0..self.rng.between(6, 12) {
            self.push(Knob::q_timeout)?;
        }
        for _ in 0..self.rng.between(1, 4) {
            self.cancel();
        }
        Ok(())
    }

    /// Close a number without the queue and tell it, as [`Queue::forget`] asks.
    fn close_outside(&mut self) {
        let count = self.fds.len() as u32;
        if count == 0 || self.ring {
            return;
        }
        let at = self.rng.below(count) as usize;
        let fd = self.fds[at];
        let spliced = |flight: &Flight| matches!(flight.op, Op::Splice { from: Fd::Raw(from), .. } if from == fd);
        if self.flights.iter().any(spliced) {
            return;
        }
        self.fds.swap_remove(at);
        if self.rng.chance(300) {
            let twin = kernel(|kernel| {
                let desc = kernel.desc_of(fd).expect("open");
                kernel.install(desc, Owner::Program)
            });
            self.twins.push(twin);
        }
        kernel(|kernel| kernel.set_owner(fd, Owner::Closing));
        // SAFETY: the program's own number, not used after.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        for flight in self.flights.iter_mut().filter(|flight| flight.fd == fd) {
            (flight.cancelled, flight.forgotten) = (true, true);
            super::tally("a number is closed under a waiting operation");
        }
        self.queue.forget(fd);
        if self.rng.chance(700) {
            self.new_fd();
        }
    }

    /// Wait on the queue's descriptor, as a program with a loop of its own does. All that
    /// can end has ended once it stays quiet.
    fn wait_outside(&mut self) -> Result<(), Broken> {
        if self.ring {
            return Ok(());
        }
        kernel(|kernel| kernel.calm = true);
        self.chain_ends();
        for turn in 0.. {
            tolerate(self.queue.submit())?;
            let set = std::os::fd::AsRawFd::as_raw_fd(&self.queue.as_fd());
            let news = kernel(|kernel| {
                kernel.pass(2_000);
                kernel.poll_now(set, libc::POLLIN as u32) != 0
            });
            if !news {
                break;
            }
            if turn > 400 {
                return Err(broken("the queue's descriptor never gets quiet".into()));
            }
            super::tally("the queue's descriptor polls readable");
            tolerate(self.queue.tick(Some(Duration::ZERO)))?;
            let mut out = [Cqe::EMPTY; 4];
            let most = 1 + self.rng.below(4) as usize;
            let count = self.queue.reap(&mut out[..most]);
            for cqe in &out[..count] {
                self.complete(cqe)?;
            }
        }
        for flight in self.flights.clone() {
            if !self.may_wait(&flight) {
                let kind = flight.kind;
                return Err(broken(format!("{kind:?} waits, its descriptor is quiet")));
            }
        }
        kernel(|kernel| kernel.calm = false);
        check()
    }

    /// Record a push the queue took.
    #[allow(clippy::too_many_arguments)]
    fn took(
        &mut self,
        user: u64,
        key: Key,
        kind: Knob,
        op: Op,
        fd: i32,
        object: Object,
        block: Option<usize>,
        len: u32,
        serial: u32,
    ) {
        let link = core::mem::take(&mut self.linking);
        if link && self.open == 0 {
            self.chains += 1;
        }
        let chain = match (link, self.open) {
            (true, 0) => self.chains,
            (_, open) => open,
        };
        self.open = if link { chain } else { 0 };
        if chain != 0
            && matches!(op, Op::Open { path, .. } | Op::Open2 { path, .. } if path.len() == 1)
        {
            self.refused.push(chain);
        }
        self.flights.push(Flight {
            user,
            key,
            kind,
            op,
            fd,
            object,
            block,
            len,
            serial,
            since: kernel(|kernel| kernel.now),
            cancelled: false,
            multi: multi(kind),
            chain,
            told: 0,
            forgotten: false,
        });
    }

    /// Push an operation of `kind` if there is something to push it on.
    fn push(&mut self, kind: Knob) -> Result<(), Broken> {
        let chained = self.linking || self.open != 0;
        if chained && multi(kind) {
            return Ok(());
        }
        let Some((fd, object)) = self.target(kind) else {
            return Ok(());
        };
        let len = self.rng.between(1, 300);
        let block = match needs_block(kind) {
            true => match self.take_block() {
                Some(block) => Some(block),
                None => return Ok(()),
            },
            false => None,
        };
        let serial = self.ledger.next_send();
        let Some(op) = self.build(kind, fd, object, block, len, serial) else {
            if let Some(block) = block {
                self.block_back(block);
            }
            return Ok(());
        };
        self.users += 1;
        let user = self.users;
        let since = kernel(|kernel| kernel.now);
        // One of its own next to an open chain waits for that to end.
        let alone = !self
            .flights
            .iter()
            .any(|flight| names(&flight.op).contains(&fd));
        let aside = kind == Knob::q_send && self.open != 0 && alone && self.rng.chance(300);
        let apart = kind == Knob::q_apart || aside;
        let pushed = match kind {
            Knob::q_send_msg => {
                let control = [16u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0];
                self.queue.push_control(op, &control, user)
            }
            _ if apart => self.queue.push_apart(op, user),
            Knob::q_read if self.rng.chance(150) => self.queue.push_nowait(op, user),
            _ if self.rng.chance(150) => self.queue.push_punted(op, user),
            _ => self.queue.push(op, user),
        };
        match pushed {
            Ok(key) if apart => {
                // It joins no chain and leaves the pending link to the next push.
                let before = (self.linking, self.open);
                (self.linking, self.open) = (false, 0);
                self.took(user, key, kind, op, fd, object, block, len, serial);
                (self.linking, self.open) = before;
            }
            Ok(key) => self.took(user, key, kind, op, fd, object, block, len, serial),
            Err(error) => {
                if let Some(block) = block {
                    self.block_back(block);
                }
                if !apart {
                    self.chain_ends();
                }
                let full = matches!(error, IoError::OpsFull);
                if full && self.flights.len() < self.queue.in_flight() {
                    return Err(broken("the queue is full of operations that ended".into()));
                }
                if !full {
                    return tolerate(Err(error));
                }
            }
        }
        if let Some(last) = self.flights.last_mut()
            && last.user == user
        {
            last.since = since;
        }
        Ok(())
    }

    /// What an operation of this kind works on, a number of -1 for nothing.
    fn target(&mut self, kind: Knob) -> Option<(i32, Object)> {
        let stream = |object: Object| matches!(object, Object::Stream(_));
        let dgram = |object: Object| matches!(object, Object::Dgram(_));
        let piped = |object: Object| matches!(object, Object::PipeWrite(_));
        let file = |append: bool| move |object: Object| matches!(object, Object::File { append: old, .. } if old == append);
        match kind {
            Knob::q_recv | Knob::q_recv_multi | Knob::q_recv_msg => {
                self.pick_fd(false, |object| stream(object) || dgram(object))
            }
            Knob::q_recv_all => self.pick_fd(false, stream),
            Knob::q_recv_from => self.pick_fd(false, dgram),
            Knob::q_send => self.pick_fd(true, stream),
            Knob::q_send_msg => self.pick_fd(true, |object| stream(object) || dgram(object)),
            Knob::q_send_to => self.pick_fd(true, dgram),
            Knob::q_connect => {
                if let Some(idle) = self.pick_idle() {
                    return Some(idle);
                }
                let fd = kernel(|kernel| {
                    let nonblock = kernel.rng.chance(500);
                    let stream = kernel.add_stream(Phase::Idle);
                    kernel.give(Object::Stream(stream), nonblock)
                });
                self.fds.push(fd);
                Some((fd, self.object(fd)))
            }
            Knob::q_accept | Knob::q_accept_multi => {
                self.pick_fd(false, |object| matches!(object, Object::Listener(_)))
            }
            Knob::q_read_stream => self.pick_fd(false, |object| {
                matches!(object, Object::PipeRead(_) | Object::Stream(_))
            }),
            Knob::q_poll | Knob::q_poll_multi => {
                let count = self.fds.len() as u32;
                let fd = *self.fds.get(self.rng.below(count) as usize)?;
                Some((fd, self.object(fd)))
            }
            Knob::q_read | Knob::q_write | Knob::q_fsync => self.pick_file(file(false)),
            Knob::q_append => self.pick_fd(true, file(true)),
            Knob::q_sockopt => self.pick_fd(true, stream),
            Knob::q_splice => self.pick_fd(true, piped),
            Knob::q_splice_pipe if self.ring => None,
            Knob::q_write_stream | Knob::q_splice_pipe => {
                self.pick_fd(true, |object| stream(object) || piped(object))
            }
            _ => Some((-1, Object::Dir)),
        }
    }

    /// A socket nobody connected yet.
    fn pick_idle(&mut self) -> Option<(i32, Object)> {
        let mut fds = self.fds.iter().copied();
        // On a ring the connect may be pushed and not begun.
        let begun = |fd: i32| self.flights.iter().any(|flight| flight.fd == fd);
        let fd = fds.find(|fd| unconnected(self.object(*fd)) && !begun(*fd))?;
        Some((fd, self.object(fd)))
    }

    fn pick_file(&mut self, fits: impl Fn(Object) -> bool) -> Option<(i32, Object)> {
        let files: Vec<i32> = self
            .fds
            .iter()
            .copied()
            .filter(|fd| fits(self.object(*fd)))
            .collect();
        let fd = *files.get(self.rng.below(files.len() as u32) as usize)?;
        Some((fd, self.object(fd)))
    }

    fn build_poll(&mut self, kind: Knob, fd: Fd) -> Op {
        let half_closed = kernel(|kernel| kernel.strikes(Knob::poll_end));
        let events = match self.rng.below(3) {
            _ if half_closed => libc::POLLRDHUP as u32,
            0 => libc::POLLIN as u32,
            1 => libc::POLLOUT as u32,
            _ => (libc::POLLIN | libc::POLLOUT) as u32,
        };
        let multi = kind == Knob::q_poll_multi;
        Op::Poll { fd, events, multi }
    }

    fn build_timeout(&mut self) -> Op {
        let most = match kernel(|kernel| kernel.strikes(Knob::short_time)) {
            true => 100,
            false => 20_000,
        };
        let after = Duration::from_micros(u64::from(self.rng.below(most)));
        Op::Timeout { after }
    }

    fn build_splice_pipe(&mut self, fd: Fd, len: u32) -> Option<Op> {
        let (from, source) = self.pick_file(|object| matches!(object, Object::PipeRead(_)))?;
        // It takes bytes the program never sees.
        self.ledger.dropped_receive(source);
        Some(Op::Splice {
            from: Fd::Raw(from),
            at: POSITION,
            to: fd,
            len,
        })
    }

    fn build(
        &mut self,
        kind: Knob,
        raw: i32,
        object: Object,
        block: Option<usize>,
        len: u32,
        serial: u32,
    ) -> Option<Op> {
        let fd = Fd::Raw(raw);
        let mem = match block {
            Some(block) => self.mem(block, len as usize),
            None => Mem::EMPTY,
        };
        let to = peer_of(self.rng.below(50));
        Some(match kind {
            Knob::q_recv => Op::Recv { fd, mem },
            Knob::q_recv_all => Op::RecvAll { fd, mem },
            Knob::q_recv_from => Op::RecvFrom { fd, mem },
            Knob::q_recv_multi => Op::RecvMulti {
                fd,
                group: self.group?,
            },
            Knob::q_recv_msg => Op::RecvMsgMulti {
                fd,
                group: self.group?,
                name: serial.is_multiple_of(2),
                control: 16,
            },
            Knob::q_connect => Op::Connect { fd, to },
            Knob::q_send
            | Knob::q_send_to
            | Knob::q_send_msg
            | Knob::q_append
            | Knob::q_write_stream => {
                self.fill(block?, &message(serial, len as usize));
                match kind {
                    Knob::q_send => Op::Send { fd, mem },
                    Knob::q_send_to => Op::SendTo { fd, mem, to },
                    Knob::q_append => Op::Write {
                        fd,
                        mem,
                        at: POSITION,
                    },
                    Knob::q_write_stream => Op::Write {
                        fd,
                        mem,
                        at: self.offset(),
                    },
                    _ => Op::SendMsg {
                        fd,
                        mem,
                        control: Mem::EMPTY,
                        to: None,
                    },
                }
            }
            Knob::q_accept => Op::Accept { fd, multi: false },
            Knob::q_accept_multi => Op::Accept { fd, multi: true },
            Knob::q_poll | Knob::q_poll_multi => self.build_poll(kind, fd),
            Knob::q_read_stream => Op::Read {
                fd,
                mem,
                at: self.offset(),
            },
            Knob::q_read => Op::Read {
                fd,
                mem,
                at: u64::from(self.rng.below(600)),
            },
            Knob::q_write => {
                let at = u64::from(self.rng.below(600));
                let Object::File { node, .. } = object else {
                    return None;
                };
                let bytes = at..at + u64::from(len);
                let bytes: Vec<u8> = bytes.map(|at| super::files::file_byte(node, at)).collect();
                self.fill(block?, &bytes);
                Op::Write { fd, mem, at }
            }
            Knob::q_fsync => self.build_file(fd, len),
            Knob::q_sockopt => Op::SetSockOpt {
                fd,
                level: libc::SOL_SOCKET as u32,
                name: libc::SO_KEEPALIVE as u32,
                value: mem.part(0, 4),
            },
            Knob::q_timeout => self.build_timeout(),
            Knob::q_splice => self.build_splice(fd, len)?,
            Knob::q_splice_pipe => self.build_splice_pipe(fd, len)?,
            Knob::q_statx | Knob::q_open | Knob::q_path => return self.build_path(kind, block?),
            Knob::q_post if self.ring => Op::Post {
                ring: std::os::fd::AsRawFd::as_raw_fd(&self.queue.as_fd()),
                value: 1 << 62 | u64::from(serial),
            },
            Knob::q_post => return None,
            _ => Op::Nop,
        })
    }

    /// Where to read or write what has no offsets. A pipe ignores it and a socket refuses all
    /// but zero.
    fn offset(&mut self) -> u64 {
        match self.rng.below(5) {
            0 => 7,
            1 | 2 => 0,
            _ => POSITION,
        }
    }

    /// What a file takes besides bytes.
    fn build_file(&mut self, fd: Fd, len: u32) -> Op {
        match self.rng.below(5) {
            0 => Op::Fallocate {
                fd,
                at: 0,
                len: u64::from(len) * 2,
            },
            1 => Op::Truncate {
                fd,
                len: u64::from(len) * 2,
            },
            2 => Op::Fadvise {
                fd,
                at: 0,
                len: 0,
                advice: 3,
            },
            data => Op::Fsync {
                fd,
                data_only: data == 3,
            },
        }
    }

    /// From a file at an offset, which never waits, or from a stream.
    fn build_splice(&mut self, to: Fd, len: u32) -> Option<Op> {
        if self.rng.chance(300) {
            let stream = |object: Object| matches!(object, Object::Stream(_));
            let (from, object) = self.pick_fd(false, stream)?;
            // Its bytes go to the pipe and not to the program.
            self.ledger.dropped_receive(object);
            return Some(Op::Splice {
                from: Fd::Raw(from),
                at: POSITION,
                to,
                len,
            });
        }
        let (from, _) = self.pick_file(|object| matches!(object, Object::File { .. }))?;
        Some(Op::Splice {
            from: Fd::Raw(from),
            at: u64::from(self.rng.below(200)),
            to,
            len,
        })
    }

    fn build_path(&mut self, kind: Knob, block: usize) -> Option<Op> {
        let first = NAMES[self.rng.below(NAMES.len() as u32) as usize];
        let second = NAMES[self.rng.below(NAMES.len() as u32) as usize];
        self.fill(block, &[first, second].concat());
        let whole = self.mem(block, BLOCK);
        let path = whole.part(0, first.len());
        let mode = Mode::from_raw_mode(0o644);
        let mut some_dir = || {
            let known = self.pick_file(|object| object == Object::Dir);
            known.map_or(queue::CWD, |(fd, _)| fd)
        };
        let (dir, to_dir) = (some_dir(), some_dir());
        Some(match kind {
            Knob::q_statx => Op::Statx {
                dir,
                path,
                out: whole.part(256, queue::STATX_LEN),
                follow: true,
            },
            Knob::q_open => {
                let flags = match self.rng.below(4) {
                    0 => OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND,
                    1 => OFlags::RDONLY,
                    _ => OFlags::RDWR | OFlags::CREATE,
                };
                let bad = self
                    .rng
                    .chance(kernel(|kernel| kernel.mix.get(Knob::bad_path)));
                // Known, a close at the front of such a chain never runs and leaks its number.
                let front = self
                    .flights
                    .iter()
                    .find(|flight| self.open != 0 && flight.chain == self.open);
                let closes = front.is_some_and(|flight| flight.kind == Knob::q_close);
                let bad = bad && (super::known() || !closes);
                let path = if bad {
                    whole.part(first.len() - 1, 1)
                } else {
                    path
                };
                match self.rng.chance(300) {
                    true => Op::Open2 {
                        dir,
                        path,
                        flags,
                        mode,
                        resolve: queue::ResolveFlags::BENEATH,
                    },
                    false => Op::Open {
                        dir,
                        path,
                        flags,
                        mode,
                    },
                }
            }
            _ => match self.rng.below(3) {
                0 => Op::Rename {
                    from_dir: dir,
                    from: path,
                    to_dir,
                    to: whole.part(first.len(), second.len()),
                },
                1 => Op::Unlink {
                    dir,
                    path,
                    rmdir: self.rng.chance(200),
                },
                _ => Op::Mkdir { dir, path, mode },
            },
        })
    }

    fn fill(&mut self, block: usize, bytes: &[u8]) {
        self.blocks[block].0[..bytes.len()].copy_from_slice(bytes);
    }

    // Completions.

    fn reap(&mut self) -> Result<(), Broken> {
        let mut out = [Cqe::EMPTY; 16];
        let lazy = kernel(|kernel| kernel.strikes(Knob::lazy));
        let most = if lazy {
            1 + self.rng.below(4) as usize
        } else {
            16
        };
        loop {
            let count = self.queue.reap(&mut out[..most]);
            for cqe in &out[..count] {
                self.complete(cqe)?;
            }
            if count == 0 || lazy {
                return Ok(());
            }
        }
    }

    fn complete(&mut self, cqe: &Cqe) -> Result<(), Broken> {
        kernel(|kernel| {
            let flight = self.flights.iter().find(|flight| flight.user == cqe.user);
            let kind = flight.map(|flight| flight.kind);
            let (user, res, flags) = (cqe.user, cqe.res, cqe.flags);
            note!(
                kernel,
                "   <- user {user} {kind:?} res {res} flags {flags:#x}"
            );
        });
        if cqe.is_posted() {
            return self.posted(cqe.user);
        }
        let Some(at) = self
            .flights
            .iter()
            .position(|flight| flight.user == cqe.user)
        else {
            return Err(broken(format!(
                "a completion of {}, which is not in flight",
                cqe.user
            )));
        };
        let flight = self.flights[at].clone();
        if cqe.more() && !flight.multi {
            return Err(broken(format!("{:?} is not a multishot", flight.kind)));
        }
        if cqe.more() && cqe.res < 0 {
            return Err(broken(format!("{:?} goes on after an error", flight.kind)));
        }
        if cqe.more() {
            self.flights[at].told |= cqe.res as u32;
        } else {
            self.flights.remove(at);
            self.chain_member_ended(&flight, cqe.res)?;
        }
        self.look_at(&flight, cqe)?;
        if !cqe.more() {
            if let Some(block) = flight.block {
                self.block_back(block);
            }
            self.group_ended();
        }
        check()
    }

    /// A posted value comes once, before or after its post completes.
    fn posted(&mut self, value: u64) -> Result<(), Broken> {
        let serial = (value & 0xffff_ffff) as u32;
        if let Some(at) = self.unread_posts.iter().position(|post| *post == serial) {
            self.unread_posts.remove(at);
            return Ok(());
        }
        let post = |flight: &&mut Flight| flight.kind == Knob::q_post && flight.serial == serial;
        match self.flights.iter_mut().find(post) {
            // `len` counts what is still to come.
            Some(flight) if flight.len != 0 => {
                flight.len = 0;
                Ok(())
            }
            _ => Err(broken(format!(
                "value {value:#x} was not posted, or came twice"
            ))),
        }
    }

    /// A chain runs in order and stops at the first member that fails, and only there.
    fn chain_member_ended(&mut self, flight: &Flight, res: i32) -> Result<(), Broken> {
        let cancelled = res == -libc::ECANCELED;
        if !self.ring || flight.chain == 0 {
            return match cancelled && !flight.cancelled {
                true => Err(broken(format!("{:?} was cancelled by nobody", flight.kind))),
                false => Ok(()),
            };
        }
        let earlier = |other: &Flight| other.chain == flight.chain && other.user < flight.user;
        if self.flights.iter().any(earlier) {
            return Err(broken(format!(
                "{:?} ended before the chain got to it",
                flight.kind
            )));
        }
        // Known, the members before a refused one are cancelled though none failed.
        if !super::known() && self.refused.contains(&flight.chain) {
            return Ok(());
        }
        let broke = self.failed.contains(&flight.chain);
        if flight.kind == Knob::q_close && res < 0 {
            self.unsure.push(flight.chain);
        }
        if flight.kind == Knob::q_close || self.unsure.contains(&flight.chain) {
            return Ok(());
        }
        if broke && !cancelled {
            return Err(broken(format!("{:?} ran in a broken chain", flight.kind)));
        }
        if cancelled && !broke && !flight.cancelled {
            return Err(broken(format!(
                "{:?} was cancelled in a sound chain",
                flight.kind
            )));
        }
        // The last push of a chain is not linked, so its result breaks nothing.
        let exact = matches!(
            flight.op,
            Op::Send { .. }
                | Op::RecvAll { .. }
                | Op::Read { .. }
                | Op::Write { .. }
                | Op::Splice { .. }
        );
        if res < 0 || (exact && res as u32 != flight.len) {
            self.failed.push(flight.chain);
        }
        Ok(())
    }

    /// Check a completion's result and bytes against what the operation asked.
    fn look_at(&mut self, flight: &Flight, cqe: &Cqe) -> Result<(), Broken> {
        let wrong = || Err(broken(format!("{:?} gave {}", flight.kind, cqe.res)));
        let object = flight.object;
        if flight.kind == Knob::q_post && cqe.res >= 0 && flight.len != 0 {
            // A deferred ring takes the value by its task work, any other had it already.
            if kernel(|kernel| kernel.rings[0].mode) != Backing::Deferred {
                return Err(broken("a post completed without its value".into()));
            }
            self.unread_posts.push(flight.serial);
        }
        if let Some(bid) = cqe.buffer() {
            self.buffer_back(flight, cqe, bid as usize)?;
            return Ok(());
        }
        // Known, a close under an operation loses what it moved.
        let forgot = flight.forgotten && !super::known();
        // Bytes of a splice are not the program's, so what follows them is not checked.
        if flight.kind == Knob::q_splice_pipe {
            kernel(|kernel| {
                let (serial, len) = (flight.serial, flight.len);
                self.ledger.sent(kernel, object, serial, len, Sent::Perhaps);
            });
        }
        if matches!(
            flight.kind,
            Knob::q_send | Knob::q_send_msg | Knob::q_write_stream
        ) {
            let sent = match forgot || Ledger::forgot_part(self.ring, -cqe.res) {
                true => Sent::Perhaps,
                false => Sent::Exactly(cqe.res.max(0) as u32),
            };
            let (serial, len) = (flight.serial, flight.len);
            kernel(|kernel| self.ledger.sent(kernel, object, serial, len, sent));
        }
        if cqe.res < 0 {
            let forgot = forgot || Ledger::forgot_part(self.ring, -cqe.res);
            if flight.kind == Knob::q_recv_all && forgot {
                self.ledger.dropped_receive(object);
            }
            return match self.may_fail(flight, -cqe.res) {
                true => Ok(()),
                false => wrong(),
            };
        }
        let count = cqe.res as u32;
        if seeks_socket(flight) {
            return wrong();
        }
        match flight.kind {
            Knob::q_recv | Knob::q_recv_all | Knob::q_read_stream | Knob::q_recv_from => {
                if count > flight.len {
                    return wrong();
                }
                let block = &self.blocks[flight.block.expect("a receive has memory")].0;
                let bytes = &block[..count as usize];
                kernel(|kernel| match object {
                    Object::Dgram(index) => self.ledger.packet(kernel, index, bytes, cqe.addr),
                    _ => self.ledger.delivered(kernel, object, bytes),
                });
                if count < flight.len && flight.kind == Knob::q_recv_all {
                    let ended = kernel(|kernel| ended(kernel, object));
                    if !ended && !flight.cancelled {
                        return wrong();
                    }
                }
            }
            // An empty datagram ends a multishot without a buffer.
            Knob::q_recv_multi => {
                if let (0, Object::Dgram(index)) = (count, object) {
                    kernel(|kernel| self.ledger.packet(kernel, index, &[], None));
                }
            }
            Knob::q_send | Knob::q_send_msg | Knob::q_send_to | Knob::q_write_stream
                if count > flight.len =>
            {
                return wrong();
            }
            Knob::q_connect => {
                let done = kernel(|kernel| match object {
                    Object::Stream(index) => {
                        let stream = &kernel.streams[index as usize];
                        stream.phase == Phase::Open && !stream.refused
                    }
                    _ => false,
                });
                // Known, a receive that waits too takes the error, and an event of the file
                // that had the number before ends it early.
                if count != 0 || (!done && super::known()) {
                    return Err(broken("a connect that did not succeed says it did".into()));
                }
            }
            Knob::q_accept | Knob::q_accept_multi => self.accepted(flight, cqe)?,
            Knob::q_open => self.opened(cqe.res),
            Knob::q_read => self.file_read(flight, count)?,
            Knob::q_write => self.file_written(flight, count)?,
            Knob::q_poll | Knob::q_poll_multi => {
                let Op::Poll { events, .. } = flight.op else {
                    return wrong();
                };
                if count == 0 || count & !(events | super::poll::ALWAYS) != 0 {
                    return wrong();
                }
            }
            Knob::q_timeout => return wrong(),
            Knob::q_nop | Knob::q_apart | Knob::q_path | Knob::q_sockopt if count != 0 => {
                return wrong();
            }
            _ => {}
        }
        check()
    }

    /// Errors the fake kernel gives for this kind, or that follow from a cancel or a chain.
    fn may_fail(&self, flight: &Flight, errno: i32) -> bool {
        if errno == libc::ECANCELED {
            return true;
        }
        if errno == libc::EINTR {
            return flight.cancelled;
        }
        // Adding to an epoll set takes memory, see epoll_ctl(2).
        if errno == libc::ENOMEM && !self.ring {
            return flight.fd >= 0;
        }
        if errno == libc::ESPIPE {
            return seeks_socket(flight);
        }
        let refused = kernel(|kernel| match flight.object {
            Object::Stream(index) => kernel.streams[index as usize].refused,
            _ => false,
        });
        if errno == libc::ECONNREFUSED {
            return refused || flight.kind == Knob::q_splice;
        }
        match flight.kind {
            Knob::q_connect => [libc::ECONNRESET, libc::ECONNABORTED].contains(&errno),
            Knob::q_write_stream => [libc::ECONNRESET, libc::EPIPE].contains(&errno),
            // A file has no other side that ends, and an epoll set takes none.
            Knob::q_poll | Knob::q_poll_multi => {
                let file = matches!(flight.object, Object::File { .. } | Object::Dir);
                !self.ring && errno == libc::EPERM && file
            }
            Knob::q_splice_pipe => [libc::EAGAIN, libc::EPIPE].contains(&errno),
            Knob::q_timeout => {
                let Op::Timeout { after } = flight.op else {
                    return false;
                };
                let due = flight.since + after.as_nanos() as u64;
                // Readiness fires them in the order they are due.
                let running = self.flights.iter().filter(|other| !other.cancelled);
                let passed = running
                    .filter_map(due_of)
                    .any(|other| other + 1_000_000 < due);
                let in_turn = self.ring || !passed;
                errno == libc::ETIME && in_turn && kernel(|kernel| kernel.now >= due)
            }
            Knob::q_recv_multi | Knob::q_recv_msg if errno == libc::ENOBUFS => true,
            // A group that is gone.
            Knob::q_recv_multi | Knob::q_recv_msg if errno == libc::EINVAL => {
                !self.ring && self.group.is_none()
            }
            Knob::q_recv
            | Knob::q_recv_multi
            | Knob::q_recv_all
            | Knob::q_recv_msg
            | Knob::q_read_stream => errno == libc::ECONNRESET,
            Knob::q_send | Knob::q_send_msg => [libc::ECONNRESET, libc::EPIPE].contains(&errno),
            Knob::q_accept | Knob::q_accept_multi => {
                [libc::ECONNABORTED, libc::EMFILE].contains(&errno)
            }
            Knob::q_read | Knob::q_write | Knob::q_append | Knob::q_fsync | Knob::q_splice => {
                let moved = [libc::EIO, libc::EAGAIN, libc::ENOSPC, libc::EBADF];
                let gone = [libc::ECONNRESET, libc::EPIPE].contains(&errno);
                let peer = flight.kind == Knob::q_splice && gone;
                peer || moved.contains(&errno)
            }
            Knob::q_open | Knob::q_path | Knob::q_statx => true,
            Knob::q_close => errno == libc::EIO,
            _ => false,
        }
    }

    /// A completion handed a provided buffer back.
    fn buffer_back(&mut self, flight: &Flight, cqe: &Cqe, bid: usize) -> Result<(), Broken> {
        let lent = self.lent.get(bid).is_some_and(|(_, held)| !held);
        if !lent || cqe.res < 0 {
            return Err(broken(format!(
                "buffer {bid} came back, which was not lent"
            )));
        }
        self.lent[bid].1 = true;
        kernel(|kernel| kernel.hold(block_span(&self.lent[bid].0)));
        let bytes = &self.lent[bid].0[..cqe.res as usize];
        let (payload, from) = match flight.op {
            Op::RecvMsgMulti { name, .. } => {
                let head = msg::OUT_LEN + if name { queue::ADDR_LEN } else { 0 } + 16;
                let stated = msg::payload_len_at(bytes, head).unwrap_or(u32::MAX) as usize;
                let Some(payload) = bytes.get(head..head + stated) else {
                    return Err(broken(format!("a message states {stated} bytes")));
                };
                let from = queue::addr_of(&bytes[msg::OUT_LEN..]).filter(|_| name);
                (payload, from)
            }
            _ => (bytes, None),
        };
        kernel(|kernel| match flight.object {
            Object::Dgram(index) => self.ledger.packet(kernel, index, payload, from),
            object => self.ledger.delivered(kernel, object, payload),
        });
        check()
    }

    fn accepted(&mut self, flight: &Flight, cqe: &Cqe) -> Result<(), Broken> {
        let fd = cqe.res;
        let peer = kernel(|kernel| {
            kernel.set_owner(fd, Owner::Program);
            match kernel.object_of(fd) {
                Some(Object::Stream(index)) => Some(kernel.streams[index as usize].peer),
                _ => None,
            }
        });
        if peer.is_none() || (!flight.multi && cqe.addr != peer) {
            let addr = cqe.addr;
            return Err(broken(format!(
                "accepted fd {fd} is {peer:?} and not {addr:?}"
            )));
        }
        self.fds.push(fd);
        Ok(())
    }

    fn opened(&mut self, fd: i32) {
        kernel(|kernel| kernel.set_owner(fd, Owner::Program));
        self.fds.push(fd);
    }

    fn file_read(&mut self, flight: &Flight, count: u32) -> Result<(), Broken> {
        let (Op::Read { at, .. }, Object::File { node, .. }) = (flight.op, flight.object) else {
            return Ok(());
        };
        let block = &self.blocks[flight.block.expect("a read has memory")].0;
        let own = |(index, byte): (usize, &u8)| {
            *byte == 0
                || *byte == super::files::file_byte(node, at + index as u64)
                || append_node(node)
        };
        let bytes = block.get(..count as usize).unwrap_or(&[]);
        match count <= flight.len && bytes.iter().enumerate().all(own) {
            true => Ok(()),
            false => Err(broken(format!(
                "{count} bytes read at {at} are not the file's"
            ))),
        }
    }

    fn file_written(&mut self, flight: &Flight, count: u32) -> Result<(), Broken> {
        let (Op::Write { at, .. }, Object::File { node, .. }) = (flight.op, flight.object) else {
            return Ok(());
        };
        let there = kernel(|kernel| {
            let node = &kernel.nodes[node as usize];
            node.cut || node.bytes.len() as u64 >= at + u64::from(count)
        });
        match there && count <= flight.len {
            true => Ok(()),
            false => Err(broken(format!(
                "{count} bytes written at {at} are not there"
            ))),
        }
    }

    // Ends.

    /// Let the kernel finish what it can. What stays in flight must have a reason to.
    fn settle(&mut self) -> Result<(), Broken> {
        kernel(|kernel| kernel.calm = true);
        self.chain_ends();
        let mut quiet = 0;
        for _ in 0..200 {
            let before = self.flights.len();
            tolerate(self.queue.tick(Some(Duration::ZERO)))?;
            let mut out = [Cqe::EMPTY; 16];
            let count = self.queue.reap(&mut out);
            for cqe in &out[..count] {
                self.complete(cqe)?;
            }
            let more = kernel(|kernel| kernel.rings.iter().any(super::ring::Ring::has_news));
            let idle = !more && count == 0 && before == self.flights.len();
            quiet = if idle { quiet + 1 } else { 0 };
            if quiet > 5 {
                break;
            }
        }
        super::tally("a settled queue is checked");
        for at in 0..self.flights.len() {
            if kernel(|kernel| kernel.slow()) {
                break;
            }
            let flight = self.flights[at].clone();
            // A send tells of its bytes as they go out, unless a chain needs it whole.
            if flight.kind == Knob::q_send && flight.chain == 0 {
                let untold = kernel(|kernel| self.ledger.untold(kernel, flight.object));
                if untold > 0 {
                    return Err(broken(format!("a send keeps {untold} bytes to itself")));
                }
            }
            let earlier = |other: &Flight| other.chain == flight.chain && other.user < flight.user;
            if self.ring && flight.chain != 0 && self.flights.iter().any(earlier) {
                continue;
            }
            if !self.may_wait(&flight) {
                let kind = flight.kind;
                return Err(broken(format!(
                    "{kind:?} user {} waits for nothing",
                    flight.user
                )));
            }
        }
        if !self.unread_posts.is_empty() {
            return Err(broken("a posted value never came".into()));
        }
        if self.queue.in_flight() != self.flights.len() {
            let (has, live) = (self.queue.in_flight(), self.flights.len());
            return Err(broken(format!(
                "the queue counts {has} in flight, {live} are"
            )));
        }
        kernel(|kernel| kernel.calm = false);
        check()
    }

    /// Whether the descriptor or the clock gives an operation nothing yet.
    fn may_wait(&self, flight: &Flight) -> bool {
        if flight.cancelled {
            return false;
        }
        let ready = kernel(|kernel| match kernel.desc_of(flight.fd) {
            Some(desc) => kernel.readiness(desc),
            None => 0,
        });
        let (read, write) = (libc::POLLIN as u32, libc::POLLOUT as u32);
        match flight.op {
            // The ring's clock starts when the kernel takes it.
            Op::Timeout { .. } if self.ring => kernel(|kernel| kernel.timers() > 0),
            Op::Timeout { after } => {
                // The deadline is taken from the clock and armed a little later.
                let late = flight.since + after.as_nanos() as u64 + 1_000_000;
                kernel(|kernel| kernel.now < late && kernel.timers() > 0)
            }
            // It goes on, and must have told of all that holds now.
            Op::Poll {
                multi: true,
                events,
                ..
            } => ready & (events | super::poll::ALWAYS) & !flight.told == 0,
            Op::Poll { events, .. } => ready & (events | super::poll::ALWAYS) == 0,
            Op::Recv { .. }
            | Op::RecvAll { .. }
            | Op::RecvFrom { .. }
            | Op::RecvMulti { .. }
            | Op::RecvMsgMulti { .. }
            | Op::Accept { .. }
            | Op::Read {
                at: 0 | POSITION, ..
            } => ready & (read | super::poll::ALWAYS) == 0,
            Op::Read { .. } if flight.kind == Knob::q_read_stream => {
                ready & (read | super::poll::ALWAYS) == 0
            }
            Op::Splice {
                from: Fd::Raw(from),
                at: POSITION,
                ..
            } if kernel(|kernel| match kernel.desc_of(from) {
                Some(desc) => kernel.readiness(desc) & (read | super::poll::ALWAYS) == 0,
                None => false,
            }) =>
            {
                true
            }
            Op::Send { .. }
            | Op::SendTo { .. }
            | Op::SendMsg { .. }
            | Op::Splice { .. }
            | Op::Connect { .. }
            | Op::Write {
                at: 0 | POSITION, ..
            } => ready & (write | super::poll::ALWAYS) == 0,
            Op::Write { .. } if flight.kind == Knob::q_write_stream => {
                ready & (write | super::poll::ALWAYS) == 0
            }
            _ => false,
        }
    }

    fn end(mut self, plan: &Plan) -> Result<(), Broken> {
        kernel(|kernel| {
            kernel.rng = Rng::new(plan.seed ^ 0xe4d);
            note!(kernel, "end, quiet {}", plan.quiet_end);
        });
        if plan.quiet_end {
            self.settle()?;
            self.quiet_end()?;
        }
        // The drop throws completions away, so what they would have said is unknown.
        let quiet = self.flights.is_empty();
        let mut fds = core::mem::take(&mut self.fds);
        fds.append(&mut self.twins);
        let Flow {
            queue,
            blocks,
            lent,
            mut ledger,
            ..
        } = self;
        kernel(|kernel| kernel.dropping = true);
        let drained = queue.into_store().is_some();
        check()?;
        kernel(|kernel| {
            note!(kernel, "dropped, drained {drained}");
            let left = kernel
                .rings
                .iter()
                .map(super::ring::Ring::in_use)
                .sum::<usize>();
            if !drained && plan.backing == Backing::Epoll {
                kernel.fail("a drain gave up with no kernel to wait for".into());
            }
            if drained && left > 0 {
                kernel.fail(format!(
                    "a drained queue left {left} operations in the kernel"
                ));
            }
            for fd in 0..kernel.numbers.len() as i32 {
                let Some(object) = kernel.object_of(fd) else {
                    continue;
                };
                let owner = kernel.numbers[fd as usize].owner;
                if drained && owner != Owner::Program {
                    kernel.fail(format!("fd {fd}, {object:?} of {owner:?}, leaks"));
                }
                if owner == Owner::Program && !fds.contains(&fd) {
                    kernel.fail(format!("fd {fd}, {object:?}, was forgotten"));
                }
            }
            if quiet {
                ledger.settled(kernel);
            }
        });
        check()?;
        kernel(super::kernel::Kernel::finish_orphans);
        // Memory outlives the queue, and the kernel's last touch of it.
        drop((blocks, lent));
        check()
    }

    /// Cancel all and wait. Every operation ends, and once.
    fn quiet_end(&mut self) -> Result<(), Broken> {
        kernel(|kernel| kernel.calm = true);
        for _ in 0..400 {
            if self.flights.is_empty() {
                break;
            }
            for at in 0..self.flights.len() {
                if !self.flights[at].cancelled {
                    self.flights[at].cancelled = self.queue.cancel(self.flights[at].key);
                }
            }
            tolerate(self.queue.tick(Some(Duration::from_millis(20))))?;
            self.reap()?;
        }
        if let Some(flight) = self.flights.first() {
            let kind = flight.kind;
            return Err(broken(format!("{kind:?} user {} never ends", flight.user)));
        }
        let retired = self.queue.retired_slots();
        if retired > 0 {
            kernel(|kernel| kernel.saw("slot retired"));
        }
        if retired > 0 && !self.aged {
            return Err(broken("a young slot retired".into()));
        }
        if self.queue.in_flight() != 0 || self.queue.room() + retired != self.queue_ops() {
            return Err(broken("a slot is lost".into()));
        }
        // A group is removed by the program, and its last operation ends it.
        match self.queue.leftovers() {
            0 => check(),
            left => Err(broken(format!("{left} counts or timers belong to no one"))),
        }
    }

    fn queue_ops(&self) -> usize {
        self.blocks.len() - 2
    }
}

/// A socket nobody connected yet.
fn unconnected(object: Object) -> bool {
    let Object::Stream(index) = object else {
        return false;
    };
    kernel(|kernel| kernel.streams[index as usize].phase == Phase::Idle)
}

/// The peer sends no more on it.
pub(super) fn ended(kernel: &super::kernel::Kernel, object: Object) -> bool {
    match object {
        Object::Stream(index) => kernel.streams[index as usize].ended(),
        Object::PipeRead(index) => !kernel.pipes[index as usize].writable_end,
        _ => false,
    }
}

/// An append writes messages and not the file's own bytes, so a read cannot tell them.
fn append_node(node: u32) -> bool {
    kernel(|kernel| kernel.nodes[node as usize].appended)
}

/// When a timeout ends.
fn due_of(flight: &Flight) -> Option<u64> {
    match flight.op {
        Op::Timeout { after } => Some(flight.since + after.as_nanos() as u64),
        _ => None,
    }
}

/// Refused before it moves anything, see [`Flow::offset`].
fn seeks_socket(flight: &Flight) -> bool {
    let sought = matches!(flight.op, Op::Read { at: 7, .. } | Op::Write { at: 7, .. });
    sought && matches!(flight.object, Object::Stream(_))
}

fn multi(kind: Knob) -> bool {
    matches!(
        kind,
        Knob::q_recv_multi | Knob::q_recv_msg | Knob::q_accept_multi | Knob::q_poll_multi
    )
}

fn writes(kind: Knob) -> bool {
    matches!(
        kind,
        Knob::q_send
            | Knob::q_send_to
            | Knob::q_send_msg
            | Knob::q_append
            | Knob::q_splice
            | Knob::q_splice_pipe
            | Knob::q_write_stream
            | Knob::q_connect
    )
}

fn needs_block(kind: Knob) -> bool {
    matches!(
        kind,
        Knob::q_recv
            | Knob::q_recv_all
            | Knob::q_recv_from
            | Knob::q_send
            | Knob::q_send_to
            | Knob::q_send_msg
            | Knob::q_append
            | Knob::q_write_stream
            | Knob::q_read
            | Knob::q_write
            | Knob::q_read_stream
            | Knob::q_statx
            | Knob::q_open
            | Knob::q_path
            | Knob::q_sockopt
    )
}

/// Descriptor numbers an operation names.
fn names(op: &Op) -> [i32; 2] {
    let raw = |fd: Fd| match fd {
        Fd::Raw(fd) => fd,
        Fd::Fixed(_) => -1,
    };
    match *op {
        Op::Splice { from, to, .. } => [raw(from), raw(to)],
        Op::Read { fd, .. }
        | Op::Write { fd, .. }
        | Op::Recv { fd, .. }
        | Op::RecvAll { fd, .. }
        | Op::RecvFrom { fd, .. }
        | Op::RecvMulti { fd, .. }
        | Op::RecvMsgMulti { fd, .. }
        | Op::Send { fd, .. }
        | Op::SendTo { fd, .. }
        | Op::SendMsg { fd, .. }
        | Op::Accept { fd, .. }
        | Op::Connect { fd, .. }
        | Op::Poll { fd, .. }
        | Op::Fsync { fd, .. }
        | Op::Fallocate { fd, .. }
        | Op::Truncate { fd, .. }
        | Op::Fadvise { fd, .. }
        | Op::SetSockOpt { fd, .. } => [raw(fd), -1],
        Op::Open { dir, .. }
        | Op::Open2 { dir, .. }
        | Op::Statx { dir, .. }
        | Op::Unlink { dir, .. }
        | Op::Mkdir { dir, .. } => [dir, -1],
        Op::Rename {
            from_dir, to_dir, ..
        } => [from_dir, to_dir],
        _ => [-1, -1],
    }
}
