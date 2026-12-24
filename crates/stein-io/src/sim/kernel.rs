//! The fake kernel. Descriptors, the objects behind them, time, and who holds which memory.
//!
//! Every choice comes from [`Kernel::rng`], which the runner seeds again before each step,
//! so a step taken out of a plan leaves the others' choices alone.

use std::os::fd::RawFd;

use super::files::Node;
use super::mix::{Backing, Knob, Mix};
use super::poll::Interest;
use super::ring::Ring;
use super::rng::Rng;
use super::sock::{Dgram, Listener, Pipe, Stream};

pub(super) const NONE: u32 = u32::MAX;
/// First number handed out, as a process has its standard three open.
const FIRST_FD: usize = 3;

/// Who may close a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    /// The crate made it or got it from the kernel and has not shown it to the program.
    Crate,
    /// The program knows it and has not given it up.
    Program,
    /// The program asked for its close.
    Closing,
}

/// One descriptor number.
#[derive(Clone, Copy)]
pub(super) struct Number {
    /// The open file behind it, [`NONE`] for a closed number.
    pub(super) desc: u32,
    pub(super) owner: Owner,
}

/// What an open file is. The index names a record that is never reused in a schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Object {
    Stream(u32),
    Listener(u32),
    Dgram(u32),
    PipeRead(u32),
    PipeWrite(u32),
    File { node: u32, append: bool },
    Dir,
    Event,
    Timer,
    Epoll,
    Ring(u32),
}

/// An open file description.
#[derive(Clone, Copy)]
pub(super) struct Desc {
    pub(super) object: Object,
    /// Numbers and requests in flight that hold it. Freed at zero.
    pub(super) refs: u32,
    pub(super) nonblock: bool,
    /// The file position, an eventfd's count, or a timer's deadline.
    pub(super) word: u64,
}

/// Bytes `[at, at + len)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) at: usize,
    pub(super) len: usize,
}

impl Span {
    pub(super) const EMPTY: Span = Span { at: 0, len: 0 };

    pub(super) fn hits(self, other: Span) -> bool {
        self.len > 0
            && other.len > 0
            && self.at < other.at + other.len
            && other.at < self.at + self.len
    }
}

pub(super) struct Kernel {
    pub(super) rng: Rng,
    pub(super) mix: Mix,
    pub(super) backing: Backing,
    /// No injected faults and a world that stands still, for checks of what must happen.
    pub(super) calm: bool,
    /// The program is the driver and not a bare queue.
    pub(super) driver: bool,
    /// The program drops its queue or driver.
    pub(super) dropping: bool,
    /// Numbers whose close waited for an operation when the drop began.
    pub(super) parked: Vec<i32>,
    /// Calls so far.
    pub(super) calls: u64,
    /// It ran past the most of them.
    pub(super) endless: bool,
    /// Submits that still find no memory, as a shortage lasts for a while.
    pub(super) short: u32,
    /// Waits that did not come back at once.
    pub(super) slept: u32,
    /// Nanoseconds since the start.
    pub(super) now: u64,
    pub(super) numbers: Vec<Number>,
    pub(super) descs: Vec<Desc>,
    pub(super) streams: Vec<Stream>,
    pub(super) listeners: Vec<Listener>,
    pub(super) dgrams: Vec<Dgram>,
    pub(super) pipes: Vec<Pipe>,
    pub(super) nodes: Vec<Node>,
    pub(super) rings: Vec<Ring>,
    pub(super) interests: Vec<Interest>,
    /// Edges so far, which order the ready list of an epoll.
    pub(super) edges: u32,
    /// Memory the program holds, which no request may touch.
    pub(super) held: Vec<Span>,
    /// See [`super::first_generation`].
    pub(super) born: u32,
    /// The first rule broken.
    pub(super) fault: Option<String>,
    pub(super) trace: Option<Vec<String>>,
    /// Print the trace as it grows, for a crash.
    pub(super) loud: bool,
}

/// Write a trace line, formatted only while a trace is kept.
macro_rules! note {
    ($kernel:expr, $($text:tt)*) => {
        if let (Some(trace), None) = (&mut $kernel.trace, &$kernel.fault) {
            let line = format!($($text)*);
            if $kernel.loud {
                println!("{line}");
            }
            trace.push(line);
        }
    };
}
pub(super) use note;

impl Kernel {
    pub(super) fn new(mix: &Mix, backing: Backing, traced: bool) -> Kernel {
        Kernel {
            rng: Rng::new(0),
            mix: mix.clone(),
            backing,
            calm: false,
            driver: false,
            dropping: false,
            parked: Vec::new(),
            calls: 0,
            endless: false,
            short: 0,
            slept: 0,
            now: 0,
            numbers: Vec::with_capacity(32),
            descs: Vec::with_capacity(32),
            streams: Vec::with_capacity(16),
            listeners: Vec::new(),
            dgrams: Vec::new(),
            pipes: Vec::new(),
            nodes: Vec::with_capacity(8),
            rings: Vec::with_capacity(1),
            interests: Vec::with_capacity(16),
            edges: 0,
            held: Vec::with_capacity(64),
            born: 0,
            fault: None,
            trace: traced.then(Vec::new),
            loud: false,
        }
    }

    /// A state worth counting was reached.
    pub(super) fn saw(&mut self, state: &'static str) {
        super::tally(state);
    }

    /// Record a broken rule. The first one counts, what follows may be its doing.
    #[cold]
    pub(super) fn fail(&mut self, text: String) {
        if self.fault.is_none() {
            note!(self, "!! {text}");
            self.fault = Some(text);
        }
    }

    /// Whether a fault of this kind strikes now. Never while calm.
    pub(super) fn strikes(&mut self, knob: Knob) -> bool {
        !self.calm && self.rng.chance(self.mix.get(knob))
    }

    pub(super) fn roll(&mut self, knob: Knob) -> bool {
        self.rng.chance(self.mix.get(knob))
    }

    // Descriptors.

    pub(super) fn add_desc(&mut self, object: Object, nonblock: bool) -> u32 {
        let desc = Desc {
            object,
            refs: 0,
            nonblock,
            word: 0,
        };
        match self.descs.iter().position(|old| old.refs == 0) {
            Some(index) => {
                self.descs[index] = desc;
                index as u32
            }
            None => {
                self.descs.push(desc);
                self.descs.len() as u32 - 1
            }
        }
    }

    /// The lowest free number, as `open(2)` promises.
    pub(super) fn install(&mut self, desc: u32, owner: Owner) -> RawFd {
        self.descs[desc as usize].refs += 1;
        let number = Number { desc, owner };
        while self.numbers.len() < FIRST_FD {
            self.numbers.push(Number {
                desc: NONE,
                owner: Owner::Crate,
            });
        }
        let free = self.numbers[FIRST_FD..]
            .iter()
            .position(|old| old.desc == NONE);
        match free {
            Some(index) => {
                self.numbers[FIRST_FD + index] = number;
                (FIRST_FD + index) as RawFd
            }
            None => {
                self.numbers.push(number);
                self.numbers.len() as RawFd - 1
            }
        }
    }

    pub(super) fn open(&mut self, object: Object, nonblock: bool, owner: Owner) -> RawFd {
        let desc = self.add_desc(object, nonblock);
        self.install(desc, owner)
    }

    pub(super) fn desc_of(&self, fd: RawFd) -> Option<u32> {
        let number = self.numbers.get(usize::try_from(fd).ok()?)?;
        (number.desc != NONE).then_some(number.desc)
    }

    pub(super) fn object(&self, desc: u32) -> Object {
        self.descs[desc as usize].object
    }

    pub(super) fn object_of(&self, fd: RawFd) -> Option<Object> {
        self.desc_of(fd).map(|desc| self.object(desc))
    }

    pub(super) fn set_owner(&mut self, fd: RawFd, owner: Owner) {
        match usize::try_from(fd).ok() {
            Some(index) if index < self.numbers.len() && self.numbers[index].desc != NONE => {
                self.numbers[index].owner = owner;
            }
            _ => self.fail(format!("fd {fd} was handed out but is not open")),
        }
    }

    /// `close(2)`, from any of its callers. The number is free at once, the file goes with
    /// its last reference.
    pub(super) fn close(&mut self, fd: RawFd) -> i32 {
        let Some(desc) = self.desc_of(fd) else {
            self.fail(format!("close of fd {fd}, which is not open"));
            // Not `EBADF`, at which the standard library ends the process.
            return 0;
        };
        let number = &mut self.numbers[fd as usize];
        let owner = core::mem::replace(&mut number.owner, Owner::Crate);
        number.desc = NONE;
        note!(self, "   close({fd})");
        if owner == Owner::Program {
            self.fail(format!("fd {fd} closed while the program still owns it"));
        }
        if let Some(what) = self.waits_for_number(fd) {
            self.fail(format!("fd {fd} closed before {what} looked it up"));
        }
        self.drop_ref(desc);
        0
    }

    pub(super) fn drop_ref(&mut self, desc: u32) {
        let slot = &mut self.descs[desc as usize];
        slot.refs -= 1;
        if slot.refs > 0 {
            return;
        }
        // The last reference takes it out of every epoll, see epoll(7).
        self.interests
            .retain(|interest| interest.desc != desc && interest.epoll != desc);
        match self.object(desc) {
            Object::PipeRead(pipe) => {
                self.pipes[pipe as usize].readable_end = false;
                self.wake(Object::PipeWrite(pipe));
            }
            Object::PipeWrite(pipe) => {
                self.pipes[pipe as usize].writable_end = false;
                self.wake(Object::PipeRead(pipe));
            }
            Object::Ring(ring) => self.ring_exit(ring),
            _ => {}
        }
    }

    // Memory.

    /// The program holds these bytes from here.
    pub(super) fn hold(&mut self, span: Span) {
        if let Some(what) = self.user_of(span, true) {
            self.fail(format!("memory handed to the program while {what} has it"));
        }
        self.held.push(span);
    }

    /// The program gave these bytes away.
    pub(super) fn unhold(&mut self, span: Span) {
        match self.held.iter().position(|old| *old == span) {
            Some(index) => {
                self.held.swap_remove(index);
            }
            None => self.fail("the program gave away memory it did not hold".into()),
        }
    }

    /// The kernel reads or writes these bytes now.
    pub(super) fn touch(&mut self, span: Span, what: &str) {
        if self.held.iter().any(|held| held.hits(span)) {
            self.fail(format!("{what} touches memory the program holds"));
        }
    }

    /// The allocator frees these bytes.
    pub(super) fn freed(&mut self, span: Span) {
        if let Some(what) = self.user_of(span, false) {
            self.fail(format!("{} bytes freed while {what} has them", span.len));
        }
    }

    /// Copy bytes in from the program.
    pub(super) fn copy_in(&mut self, span: Span, what: &str) -> Vec<u8> {
        self.touch(span, what);
        if span.len == 0 {
            return Vec::new();
        }
        // SAFETY: the caller of the operation vouched for the range, and `touch` found no
        // rule against it. A broken rule may still read freed memory, which ends the run.
        unsafe { core::slice::from_raw_parts(span.at as *const u8, span.len) }.to_vec()
    }

    /// Copy bytes out to the program.
    pub(super) fn copy_out(&mut self, at: usize, bytes: &[u8], what: &str) {
        let span = Span {
            at,
            len: bytes.len(),
        };
        self.touch(span, what);
        if self.fault.is_some() || bytes.is_empty() {
            return;
        }
        // SAFETY: as in `copy_in`, and nothing is written once a rule was broken.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    }

    // Time.

    /// The next instant something is due, a ring's timeout or a timer descriptor.
    pub(super) fn next_due(&self) -> Option<u64> {
        let timers = self
            .descs
            .iter()
            .filter(|desc| desc.refs > 0 && desc.object == Object::Timer && desc.word > self.now)
            .map(|desc| desc.word);
        self.ring_deadlines().chain(timers).min()
    }

    /// When the first timer descriptor that is set goes off.
    pub(super) fn alarm(&self) -> Option<u64> {
        let set = |desc: &&Desc| desc.refs > 0 && desc.object == Object::Timer && desc.word > 0;
        let descs = self.descs.iter().filter(set);
        descs.map(|desc| desc.word).min()
    }

    pub(super) fn pass(&mut self, nanos: u64) {
        let before = self.now;
        self.now = self.now.saturating_add(nanos);
        self.expire_timeouts();
        for desc in 0..self.descs.len() {
            let timer = self.descs[desc];
            let due = before < timer.word && timer.word <= self.now;
            if timer.refs > 0 && timer.object == Object::Timer && due {
                self.wake_desc(desc as u32);
            }
        }
    }

    /// Let time or the world move while the program waits until `until`. False when the
    /// wait is over, its time up or nothing left that could end it.
    pub(super) fn idle_wait(&mut self, until: Option<u64>) -> bool {
        if until.is_some_and(|until| self.now >= until) {
            return false;
        }
        self.slept += 1;
        if self.strikes(Knob::world) || (until.is_none() && self.next_due().is_none()) {
            if !self.calm && self.world_moves() {
                return true;
            }
            if until.is_none() && self.next_due().is_none() {
                return false;
            }
        }
        let next = match (self.next_due(), until) {
            (Some(due), Some(until)) => due.min(until),
            (Some(due), None) => due,
            (None, Some(until)) => until,
            (None, None) => return false,
        };
        self.pass(next.saturating_sub(self.now));
        true
    }
}
