//! Deterministic simulation. The real queue and driver over a fake kernel, one thread, no
//! real descriptors and no real time.
//!
//! A seed picks a [`mix::Plan`], a list of steps and the sizes to run them with. [`flows`]
//! runs one on the queue and [`turns`] one on the driver, each against its own record of
//! what must come back. The fake kernel, [`kernel::Kernel`], draws every choice it has from
//! the seed too, and checks what the crate asks of it.
//!
//! `STEIN_SIM` picks what the test `schedules` runs, see [`Order::parse`].

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use kernel::Kernel;
use mix::{Mix, Plan};
use rng::Rng;

mod files;
mod flows;
mod issue;
mod kernel;
mod ledger;
mod mix;
mod poll;
mod ring;
mod rng;
pub(crate) mod shim;
mod sock;
mod turns;

/// Calls into the kernel a schedule never comes near.
const MOST_CALLS: u64 = 4_000_000;
/// Seconds of real time a schedule never comes near, for a loop that calls nothing.
const MOST_SECONDS: f32 = 20.0;
/// Two gigabytes in pages of 4096 bytes.
const MOST_PAGES: u64 = 1 << 19;

thread_local! {
    /// The kernel of the simulation this thread runs, null for none and while it is in use,
    /// so what the fake itself allocates or closes goes to the real one.
    static ACTIVE: Cell<*mut Kernel> = const { Cell::new(core::ptr::null_mut()) };
    /// What the last panic said.
    static PANIC: RefCell<String> = const { RefCell::new(String::new()) };
}

/// A simulation runs on this thread.
pub(crate) fn active() -> bool {
    !ACTIVE.get().is_null()
}

/// Puts the kernel back once a call into it is over, a panic included.
struct Entered(*mut Kernel);

impl Drop for Entered {
    fn drop(&mut self) {
        ACTIVE.set(self.0);
    }
}

thread_local! {
    /// States the crate or the fake went through and how often, kept with `count=1`.
    static SEEN: RefCell<Option<std::collections::BTreeMap<&'static str, u64>>> =
        const { RefCell::new(None) };
}

/// Count a state worth reaching.
pub(crate) fn seen(what: &'static str) {
    if active() {
        tally(what);
    }
}

/// States are counted in this run.
fn counting() -> bool {
    SEEN.with_borrow(Option::is_some)
}

/// [`seen`] from within the fake kernel or a program.
fn tally(what: &'static str) {
    SEEN.with_borrow_mut(|seen| {
        if let Some(seen) = seen {
            *seen.entry(what).or_default() += 1;
        }
    });
}

/// Call into the fake kernel, `None` when no simulation runs.
fn with<T>(work: impl FnOnce(&mut Kernel) -> T) -> Option<T> {
    let endless = |kernel: &mut Kernel| {
        // Once, so the drops of an unwind may still call.
        kernel.calls > MOST_CALLS && !core::mem::replace(&mut kernel.endless, true)
    };
    let endless = with_no_unwind(endless)?;
    assert!(!endless, "a loop that does not end");
    with_no_unwind(work)
}

/// [`with`] for a caller that cannot unwind.
fn with_no_unwind<T>(work: impl FnOnce(&mut Kernel) -> T) -> Option<T> {
    let kernel = ACTIVE.replace(core::ptr::null_mut());
    if kernel.is_null() {
        return None;
    }
    let _entered = Entered(kernel);
    // SAFETY: `run` keeps the kernel alive while it is set, and it is unset during the call,
    // so this is the only reference.
    let kernel = unsafe { &mut *kernel };
    kernel.calls += 1;
    Some(work(kernel))
}

/// [`with`] from a program, which only runs in a simulation.
fn kernel<T>(work: impl FnOnce(&mut Kernel) -> T) -> T {
    with(work).expect("a program runs in a simulation")
}

/// Why a program stopped. The rule broken is with the kernel.
#[derive(Debug)]
struct Broken;

/// Whether faults that are known already count, see [`mix::Knob::known`].
fn known() -> bool {
    kernel(|kernel| kernel.mix.get(mix::Knob::known) > 0)
}

/// The generation a new slot of the queue starts at, late in its life when the schedule
/// asked for that.
pub(crate) fn first_generation() -> u32 {
    with(|kernel| kernel.born).unwrap_or(0)
}

/// Stop at the first broken rule.
fn check() -> Result<(), Broken> {
    match kernel(|kernel| kernel.fault.is_some()) {
        true => Err(Broken),
        false => Ok(()),
    }
}

/// Break a rule of the reference model.
#[cold]
fn broken(text: String) -> Broken {
    kernel(|kernel| kernel.fail(text));
    Broken
}

/// A submit that went well leaves no completion in the kernel that only waits for a call.
fn task_work_ran(submitted: bool) -> Result<(), Broken> {
    match submitted && kernel(|kernel| kernel.task_work_left()) {
        true => Err(broken("task work waits behind a good submit".into())),
        false => Ok(()),
    }
}

/// A program that sleeps on the descriptor of a readiness queue wakes for the first of
/// these times, read a little before the queue read its clock.
fn alarm_for(first: Option<u64>) -> Result<(), Broken> {
    let (alarm, now) = kernel(|kernel| (kernel.alarm(), kernel.now));
    match first {
        Some(due) if alarm.is_none_or(|alarm| alarm > (due + 1_000_000).max(now + 1000)) => {
            Err(broken(format!("a timeout due at {due} has no alarm")))
        }
        _ => Ok(()),
    }
}

/// A schedule that broke a rule.
struct Failure {
    text: String,
    trace: Vec<String>,
}

impl Failure {
    /// The rule without its numbers and the kind of operation, so a shorter schedule breaks the same one.
    fn class(&self) -> String {
        let kindless = self.text.split(' ').filter(|word| {
            !word.contains('_') && !word.contains(|letter: char| letter.is_ascii_digit())
        });
        kindless.collect::<Vec<&str>>().join(" ")
    }
}

/// Keep panics of a simulated program quiet, they are failures with a trace.
fn quiet_panics() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if QUIET.get() {
                PANIC.replace(info.to_string());
            } else {
                usual(info);
            }
        }));
    });
}

thread_local! {
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// Run one schedule.
fn run(plan: &Plan, trace: u64) -> (Option<Failure>, Vec<String>) {
    quiet_panics();
    let mut kernel = Box::new(Kernel::new(&plan.mix, plan.backing, trace > 0));
    kernel.rng = Rng::new(plan.seed);
    kernel.loud = trace > 1;
    kernel.driver = plan.driver;
    ACTIVE.set(&raw mut *kernel);
    QUIET.set(true);
    let program = || match plan.driver {
        true => turns::run(plan),
        false => flows::run(plan),
    };
    let ended = catch_unwind(AssertUnwindSafe(program));
    QUIET.set(false);
    ACTIVE.set(core::ptr::null_mut());
    if ended.is_err() {
        let text = PANIC.take();
        kernel.fail(format!("panic, {text}"));
    }
    let trace = kernel.trace.take().unwrap_or_default();
    match kernel.fault.take() {
        Some(text) => (Some(Failure { text, trace }), Vec::new()),
        None => (None, trace),
    }
}

/// The steps a shortened plan keeps.
fn kept(plan: &Plan, keep: &[usize]) -> Plan {
    let steps = keep.iter().filter_map(|at| plan.steps.get(*at)).copied();
    Plan {
        steps: steps.collect(),
        ..plan.clone()
    }
}

/// Drop steps while the same rule still breaks, in halves first and then one by one.
fn shorten(plan: &Plan, class: &str) -> Vec<usize> {
    let fails = |keep: &[usize]| {
        let (failure, _) = run(&kept(plan, keep), 0);
        failure.is_some_and(|failure| failure.class() == class)
    };
    let mut keep: Vec<usize> = (0..plan.steps.len()).collect();
    let mut size = keep.len().div_ceil(2);
    while size > 0 {
        let mut at = 0;
        let before = keep.len();
        while at < keep.len() {
            let mut fewer = keep.clone();
            fewer.drain(at..(at + size).min(keep.len()));
            match fails(&fewer) {
                true => keep = fewer,
                false => at += size,
            }
        }
        // Once more at one step, as dropping a late one may free an early one.
        if size > 1 || keep.len() == before {
            size /= 2;
        }
    }
    keep
}

/// The trace without calls that repeat, as a wait for the last operations makes thousands.
fn folded(trace: &[String]) -> String {
    let mut text = String::new();
    let mut skipped = 0;
    for (at, line) in trace.iter().enumerate() {
        let repeats = at >= 4 && (line == &trace[at - 2] && line == &trace[at - 4]);
        if repeats && line.starts_with("   enter") {
            skipped += 1;
            continue;
        }
        if skipped > 0 {
            text.push_str(&format!("   {skipped} lines like these\n"));
            skipped = 0;
        }
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// What to run, from `STEIN_SIM` or the suite's own.
struct Order {
    first: u64,
    last: u64,
    seconds: u64,
    threads: usize,
    keep: Option<Vec<usize>>,
    trace: u64,
    most: usize,
    count: bool,
    mix: Mix,
}

impl Order {
    /// What the suite runs, two seconds or so.
    fn suite() -> Order {
        Order {
            first: 0,
            last: 40_000,
            seconds: 60,
            threads: 4,
            keep: None,
            trace: 0,
            most: 1,
            count: false,
            mix: Mix::new(),
        }
    }

    /// Words apart by spaces. `seeds=0..1000000` a range, `seed=77` one, `secs=60` a time
    /// limit, `threads=8`, `keep=1.4.5` the steps of a shortened schedule, `trace=1` traces
    /// of those that hold too, `trace=2` printed at once for a crash, `count=1` for how often each state was reached, `most=5` failures to look for, and any [`mix::Knob`] by name.
    fn parse(text: &str) -> Result<Order, String> {
        let mut order = Order {
            seconds: 0,
            ..Order::suite()
        };
        for word in text.split_whitespace() {
            let (name, value) = word.split_once('=').ok_or(format!("no `=` in `{word}`"))?;
            let number = value
                .parse::<u64>()
                .map_err(|_| format!("no number in `{word}`"));
            match name {
                "seeds" => {
                    let (first, last) = value.split_once("..").ok_or("seeds=FIRST..LAST")?;
                    let bound = |text: &str| text.parse().map_err(|_| format!("bad `{word}`"));
                    (order.first, order.last) = (bound(first)?, bound(last)?);
                }
                "seed" => (order.first, order.last) = (number.clone()?, number? + 1),
                "secs" => order.seconds = number?,
                "threads" => order.threads = number?.max(1) as usize,
                "trace" => order.trace = number?,
                "count" => order.count = number? > 0,
                "most" => order.most = number?.max(1) as usize,
                "keep" => {
                    let steps = value.split('.').filter(|step| !step.is_empty());
                    let steps: Result<Vec<usize>, _> = steps.map(str::parse).collect();
                    order.keep = Some(steps.map_err(|_| format!("bad `{word}`"))?);
                }
                _ if order.mix.set(name, number? as u32) => {}
                _ => return Err(format!("no knob `{name}`")),
            }
        }
        Ok(order)
    }

    fn plan(&self, seed: u64) -> Plan {
        let plan = Plan::new(seed, &self.mix);
        match &self.keep {
            Some(keep) => kept(&plan, keep),
            None => plan,
        }
    }

    /// A failed seed, shortened, with its trace and how to run it again.
    fn report(&self, seed: u64, failure: &Failure) -> String {
        let plan = Plan::new(seed, &self.mix);
        let keep = match &self.keep {
            Some(keep) => keep.clone(),
            None => shorten(&plan, &failure.class()),
        };
        let short = kept(&plan, &keep);
        let (again, _) = run(&short, 1);
        let steps: Vec<String> = keep.iter().map(usize::to_string).collect();
        let (text, trace) = match again {
            Some(again) => (again.text, folded(&again.trace)),
            None => (
                "does not fail again, the rig is not deterministic".into(),
                String::new(),
            ),
        };
        format!(
            "\nseed {seed} on {:?}, {} ops, {} bufs, {} of {} steps\n{trace}\n{text}\nSTEIN_SIM=\"seed={seed} keep={}{}\"\n",
            plan.backing,
            plan.ops,
            plan.bufs,
            keep.len(),
            plan.steps.len(),
            steps.join("."),
            self.mix.changed(),
        )
    }

    /// Run the range on every thread. Returns schedules run and the failed seeds.
    fn work(&self) -> (u64, Vec<(u64, Failure)>) {
        let next = AtomicU64::new(self.first);
        let ran = AtomicU64::new(0);
        let stop = AtomicBool::new(false);
        let left = AtomicUsize::new(self.threads);
        let failed = std::sync::Mutex::new(Vec::new());
        let start = Instant::now();
        let limit = Duration::from_secs(self.seconds);
        let totals = std::sync::Mutex::new(std::collections::BTreeMap::new());
        // What each thread runs, for `watch`.
        let running: Vec<AtomicU64> = (0..self.threads).map(|_| AtomicU64::new(IDLE)).collect();
        let one_thread = |now: &AtomicU64| {
            SEEN.replace(self.count.then(Default::default));
            self.work_on(now, &next, &ran, &stop, &failed, limit, start);
            for (what, count) in SEEN.take().unwrap_or_default() {
                *totals.lock().unwrap().entry(what).or_insert(0u64) += count;
            }
            now.store(IDLE, Ordering::Relaxed);
            left.fetch_sub(1, Ordering::Relaxed);
        };
        std::thread::scope(|scope| {
            for now in &running {
                scope.spawn(|| one_thread(now));
            }
            scope.spawn(|| watch(&running, &left));
        });
        for (what, count) in totals.into_inner().unwrap() {
            println!("{count:12} {what}");
        }
        (ran.into_inner(), failed.into_inner().unwrap())
    }

    /// One thread's share of [`Order::work`].
    #[allow(clippy::too_many_arguments)]
    fn work_on(
        &self,
        now: &AtomicU64,
        next: &AtomicU64,
        ran: &AtomicU64,
        stop: &AtomicBool,
        failed: &std::sync::Mutex<Vec<(u64, Failure)>>,
        limit: Duration,
        start: Instant,
    ) {
        while !stop.load(Ordering::Relaxed) {
            let from = next.fetch_add(64, Ordering::Relaxed);
            if from >= self.last || (self.seconds > 0 && start.elapsed() > limit) {
                return;
            }
            for seed in from..self.last.min(from + 64) {
                if self.trace > 1 {
                    println!("seed {seed}");
                }
                now.store(seed, Ordering::Relaxed);
                let (failure, trace) = run(&self.plan(seed), self.trace);
                if self.trace == 1 && failure.is_none() {
                    println!("seed {seed}\n{}", trace.join("\n"));
                }
                ran.fetch_add(1, Ordering::Relaxed);
                if let Some(failure) = failure {
                    let mut failed = failed.lock().unwrap();
                    failed.push((seed, failure));
                    stop.store(failed.len() >= self.most, Ordering::Relaxed);
                }
            }
        }
    }
}

/// No seed runs on a thread.
const IDLE: u64 = u64::MAX;

/// End the process when a schedule does not, as nothing else can, and say which. One that
/// fills memory on the way ends before it takes the machine along.
fn watch(running: &[AtomicU64], left: &AtomicUsize) {
    let mut since: Vec<(u64, Instant)> = vec![(IDLE, Instant::now()); running.len()];
    while left.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(5));
        let full = resident_pages() > MOST_PAGES;
        for (now, since) in running.iter().zip(&mut since) {
            let seed = now.load(Ordering::Relaxed);
            if seed != since.0 {
                *since = (seed, Instant::now());
            }
            let seconds = since.1.elapsed().as_secs_f32();
            if seed != IDLE && (seconds > MOST_SECONDS || full && seconds > 0.5) {
                eprintln!(
                    "1 seeds failed\nseed {seed} is in a loop that does not end, see trace=2"
                );
                std::process::exit(101);
            }
        }
    }
}

/// Memory of the process, zero where the kernel does not say.
fn resident_pages() -> u64 {
    let text = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages = text.split(' ').nth(1);
    pages.and_then(|pages| pages.parse().ok()).unwrap_or(0)
}

#[test]
fn schedules() {
    let order = match std::env::var("STEIN_SIM") {
        Ok(text) => Order::parse(&text).expect("STEIN_SIM"),
        Err(_) => Order::suite(),
    };
    let start = Instant::now();
    let (ran, mut failed) = order.work();
    let seconds = start.elapsed().as_secs_f64();
    let rate = ran as f64 / seconds / order.threads as f64;
    println!("{ran} schedules in {seconds:.1} s, {rate:.0} a second on a thread");
    // One of each kind, the lowest seed of it.
    failed.sort_by_key(|(seed, _)| *seed);
    let mut seen: Vec<String> = Vec::new();
    let mut text = String::new();
    for (seed, failure) in &failed {
        if !seen.contains(&failure.class()) {
            seen.push(failure.class());
            let (now, left) = ([AtomicU64::new(*seed)], AtomicUsize::new(1));
            let report = std::thread::scope(|scope| {
                scope.spawn(|| watch(&now, &left));
                let report = order.report(*seed, failure);
                left.store(0, Ordering::Relaxed);
                report
            });
            text.push_str(&report);
        }
    }
    assert!(failed.is_empty(), "{} seeds failed\n{text}", failed.len());
}

/// The same seed gives the same calls and completions, so a failure can be run again.
#[test]
fn a_seed_replays_exactly() {
    let mix = Mix::new();
    for seed in 0..200 {
        let plan = Plan::new(seed, &mix);
        let (first, second) = (run(&plan, 1), run(&plan, 1));
        assert_eq!(
            first.0.map(|failure| failure.text),
            second.0.map(|failure| failure.text)
        );
        assert_eq!(first.1, second.1, "seed {seed}");
    }
}

/// A kernel that lies is found out, and the schedule gets shorter without losing it.
#[test]
fn a_failure_is_shortened() {
    let order = Order::parse("seeds=0..2000 corrupt=300");
    let order = order.expect("words");
    let (_, failed) = order.work();
    let (seed, failure) = failed.first().expect("corrupt=300 shows in 2000 seeds");
    let plan = Plan::new(*seed, &order.mix);
    let keep = shorten(&plan, &failure.class());
    assert!(keep.len() < plan.steps.len());
    let (again, _) = run(&kept(&plan, &keep), 1);
    let again = again.expect("the short schedule fails too");
    assert_eq!(again.class(), failure.class());
    assert!(
        order
            .report(*seed, failure)
            .contains(&format!("seed={seed} keep="))
    );
}

/// End-to-end split-chain regression on `Queue`: a cut `Slot0 -> Slot1` chain lets `Slot1`
/// finish and be reused as `HeldMissed` in `Slot2 -> Slot1` before `Slot0` reaps.
#[test]
fn split_chain_reused_slot_keeps_held_missed_and_exact_behind() {
    use crate::queue::{Op, Owned, Queue, Setup, Want};

    let mut mix = Mix::new();
    mix.set("again", 500);
    mix.set("cut_chain", 1000);
    mix.set("small_sq", 0);
    mix.set("eintr", 0);
    mix.set("busy", 0);
    mix.set("portion", 0);
    mix.set("race", 0);

    let mut verified = false;
    for seed in 0..64u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Plain, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let setup = Setup {
                want: Want::Uring,
                ..Setup::default()
            };
            let mut queue = Queue::new(Owned::new(3, 0), setup).expect("ring queue");
            queue.link();
            let first = queue
                .push(
                    Op::Timeout {
                        after: Duration::from_secs(10),
                    },
                    1,
                )
                .expect("first");
            let second = queue.push(Op::Nop, 2).expect("second");

            for _ in 0..16 {
                let _ = queue.submit();
                if queue.ready() {
                    break;
                }
            }
            if !queue.ready() {
                return false;
            }

            // Push `third` into fresh slot 2 before popping `second`, so `reused` takes slot 1.
            kernel(|sim| sim.calm = true);
            queue.link();
            let third = queue
                .push(
                    Op::Timeout {
                        after: Duration::from_secs(20),
                    },
                    3,
                )
                .expect("third");
            let Some(cqe) = queue.pop() else {
                return false;
            };
            if cqe.user != 2 {
                return false;
            }
            // The chain was split so `second` completed while `first` stayed in flight.
            assert_eq!(queue.in_flight(), 2);
            assert_eq!(queue.unsound(), None);

            let reused = queue
                .push(
                    Op::Timeout {
                        after: Duration::from_secs(30),
                    },
                    4,
                )
                .expect("reused");
            assert_eq!(reused.slot(), second.slot());
            assert_ne!(reused.generation(), second.generation());

            queue.submit().expect("submit second chain");
            assert!(queue.cancel(reused));
            queue.submit().expect("submit cancel miss");
            assert!(queue.pop().is_none());
            assert!(queue.is_held_missed_only(reused));
            assert_eq!(queue.unsound(), None);

            // Reaping `first` calls `start_member` with the stale `(second.slot, second.gen)`.
            assert!(queue.cancel(first));
            queue.submit().expect("cancel first");
            let first_cqe = queue.pop().expect("first completed");
            assert_eq!(first_cqe.user, 1);
            assert!(queue.is_held_missed_only(reused));
            assert_eq!(queue.unsound(), None);

            // Cancelling `third` ends the second chain cleanly.
            assert!(queue.cancel(third));
            queue.submit().expect("cancel third");
            let mut seen = Vec::new();
            while let Some(done) = queue.pop() {
                seen.push(done);
            }
            assert_eq!(seen.len(), 2);
            assert!(seen.iter().all(|done| done.result().is_err()));
            assert_eq!(queue.in_flight(), 0);
            assert_eq!(queue.unsound(), None);
            true
        }));
        ACTIVE.set(core::ptr::null_mut());
        if outcome.expect("split-chain test panicked") {
            verified = true;
            break;
        }
    }
    assert!(verified, "no seed split the chain in 64 attempts");
}

/// Full-SQ `close_chain` under partial drains and `EAGAIN`/`EBUSY` keeps `ring.chained <= sq.len()`.
#[test]
fn close_chain_partial_drain_syncs_ring_chained() {
    use crate::queue::{Op, Owned, Queue, Setup, Want};

    let mut mix = Mix::new();
    mix.set("small_sq", 1000);
    mix.set("again", 500);
    mix.set("cut_chain", 1000);
    mix.set("busy", 500);
    mix.set("portion", 1000);
    mix.set("eintr", 0);

    let mut partial_drains = 0u32;
    for seed in 0..64u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Deferred, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let setup = Setup {
                want: Want::Uring,
                single_issuer: true,
                ..Setup::default()
            };
            let mut queue = Queue::new(Owned::new(16, 0), setup).expect("ring queue");
            // Push linked nops until the SQ is full of an open chain.
            let mut chain_fills_sq = false;
            for user in 0..16u64 {
                queue.link();
                if queue.push(Op::Nop, user).is_err() {
                    chain_fills_sq = true;
                    break;
                }
            }
            let queued = kernel(|sim| sim.rings[0].sq.len());
            // Drive `close_chain` through partial submits and errors; invariants must hold every step.
            let mut partial = false;
            for turn in 0..32 {
                let _ = queue.submit();
                if turn == 0 {
                    let left = kernel(|sim| sim.rings[0].sq.len());
                    partial = chain_fills_sq && (1..queued).contains(&left);
                }
                assert_eq!(queue.unsound(), None, "seed {seed}");
                while queue.pop().is_some() {
                    assert_eq!(queue.unsound(), None, "seed {seed}");
                }
                if queue.in_flight() == 0 && !queue.unsubmitted() {
                    break;
                }
            }
            kernel(|sim| sim.calm = true);
            for _ in 0..16 {
                queue.submit().expect("calm drain");
                while queue.pop().is_some() {}
                if queue.in_flight() == 0 {
                    break;
                }
            }
            assert_eq!(queue.in_flight(), 0);
            assert_eq!(queue.unsound(), None);
            partial
        }));
        ACTIVE.set(core::ptr::null_mut());
        partial_drains += u32::from(outcome.expect("close_chain partial drain test panicked"));
    }
    assert!(partial_drains > 0, "no seed drained a full chain in part");
}

/// Cancel a receive that stands in task work, where the cancel misses it, and which finds no
/// data and waits again. With `cut` it was linked behind a long timeout and a short submit cut
/// the chain, so the kernel runs it while the timeout still waits. Whether it ended.
fn raced_cancel_ends(cut: bool) -> bool {
    use crate::queue::{Fd, Mem, Op, Owned, Queue, Setup, Want};

    let mut mix = Mix::new();
    for knob in ["small_sq", "small_cq", "eintr", "busy", "portion", "race"] {
        mix.set(knob, 0);
    }
    mix.set("again", if cut { 500 } else { 0 });
    mix.set("cut_chain", 1000);

    for seed in 0..64u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Deferred, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut bytes = [0u8; 8];
            let setup = Setup {
                want: Want::Uring,
                single_issuer: true,
                ..Setup::default()
            };
            let mut queue = Queue::new(Owned::new(2, 0), setup).expect("ring queue");
            let fd = kernel(|sim| {
                let stream = sim.add_stream(sock::Phase::Open);
                sim.give(kernel::Object::Stream(stream), true)
            });
            if cut {
                queue.link();
                let after = Duration::from_secs(10);
                queue.push(Op::Timeout { after }, 1).expect("timeout");
            }
            // SAFETY: `bytes` outlives the queue, whose drop drains the ring.
            let mem = unsafe { Mem::raw(bytes.as_mut_ptr(), bytes.len()) };
            let fd = Fd::Raw(fd);
            let receive = queue.push(Op::Recv { fd, mem }, 2).expect("receive");
            for _ in 0..16 {
                let _ = queue.submit();
                if !queue.unsubmitted() {
                    break;
                }
            }

            // Data came before the poll and another reader took it, so task work tries in vain.
            let raced = kernel(|sim| {
                sim.calm = true;
                let requests = &mut sim.rings[0].requests;
                let armed = requests
                    .iter_mut()
                    .find(|request| matches!(request.stage, ring::Stage::Armed(_)));
                armed
                    .map(|request| request.stage = ring::Stage::Start { woken: false })
                    .is_some()
            });
            if !raced {
                return None;
            }
            assert!(queue.cancel(receive));
            queue.submit().expect("submit cancel");
            let missed = kernel(|sim| sim.rings[0].requests.iter().any(|req| req.missed == 1));
            assert!(missed, "the cancel found the receive");
            for _ in 0..16 {
                queue.submit().expect("submit");
                if let Some(done) = queue.pop() {
                    assert_eq!(done.user, 2);
                    assert!(done.result().is_err());
                    return Some(true);
                }
            }
            Some(false)
        }));
        ACTIVE.set(core::ptr::null_mut());
        if let Some(ended) = outcome.expect("raced cancel panicked") {
            return ended;
        }
    }
    panic!("no seed left the receive waiting in 64 attempts");
}

/// The control of the test below, alone the receive is asked again and ends.
#[test]
fn a_cancel_that_missed_is_asked_again() {
    assert!(raced_cancel_ends(false));
}

/// The first member after a cut waits for no other, so a cancel that missed it does not wait
/// for the member before the cut to end.
#[test]
fn a_cancel_that_missed_after_a_chain_cut_is_asked_again() {
    assert!(raced_cancel_ends(true), "the cancel was never asked again");
}

/// However often short submits cut a chain, after a reap the queue takes for held just the
/// members the kernel holds. The chain has entries before and behind it, goes out by submits
/// or ticks, and may meet a full SQ.
#[test]
fn a_cut_chain_is_held_as_the_kernel_holds_it() {
    use crate::queue::{Op, Owned, Queue, Setup, Want};

    let mut mix = Mix::new();
    for (knob, chance) in [("again", 600), ("cut_chain", 1000), ("small_sq", 300)] {
        mix.set(knob, chance);
    }
    let long = Op::Timeout {
        after: Duration::from_secs(1000),
    };
    let mut cut_twice = 0u32;
    for seed in 0..256u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Deferred, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let setup = Setup {
                want: Want::Uring,
                single_issuer: true,
                ..Setup::default()
            };
            let mut queue = Queue::new(Owned::new(16, 0), setup).expect("ring queue");
            let mut keys = Vec::new();
            for user in 0..12u64 {
                if (2..9).contains(&user) {
                    queue.link();
                }
                keys.extend(queue.push(long, user));
            }
            for _ in 0..64 {
                let _ = match seed % 2 {
                    0 => queue.submit(),
                    _ => queue.tick(Some(Duration::from_millis(1))),
                };
                if !queue.unsubmitted() {
                    break;
                }
            }
            assert!(queue.pop().is_none(), "seed {seed}");
            assert_eq!(queue.unsound(), None, "seed {seed}");
            let mut heads = 0;
            for key in keys {
                let (held, chained) = kernel(|sim| {
                    let mut requests = sim.rings[0].requests.iter();
                    let request = requests.find(|request| request.entry.user == key.0);
                    let request = request.expect("the kernel has it");
                    (request.stage == ring::Stage::Held, request.chain != 0)
                });
                assert_eq!(queue.is_held(key), held, "seed {seed} slot {}", key.slot());
                heads += u32::from(chained && !held);
            }
            kernel(|sim| sim.calm = true);
            heads
        }));
        ACTIVE.set(core::ptr::null_mut());
        cut_twice += u32::from(outcome.expect("cut chain test panicked") > 2);
    }
    assert!(cut_twice > 0, "no seed cut a chain twice");
}

/// However short submits cut a chain, a close in it ends after every member before it, so none
/// looks its number up once another file may have it. A cancelled member ends whatever closes
/// stand around it.
#[test]
fn a_close_waits_for_all_before_it_in_a_cut_chain() {
    use crate::queue::{Op, Owned, Queue, Setup, Want};
    use std::os::fd::{FromRawFd as _, OwnedFd};

    let mut mix = Mix::new();
    for (knob, chance) in [("again", 600), ("cut_chain", 1000), ("small_sq", 0)] {
        mix.set(knob, chance);
    }
    let mut landed = 0u32;
    for seed in 0..1024u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Deferred, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut rng = Rng::new(seed ^ 0xc105e);
            let setup = Setup {
                want: Want::Uring,
                single_issuer: true,
                ..Setup::default()
            };
            let mut queue = Queue::new(Owned::new(16, 0), setup).expect("ring queue");
            let mut closes = Vec::new();
            let mut timers = Vec::new();
            let members = 3 + u64::from(rng.below(6));
            for user in 0..members {
                if user + 1 < members {
                    queue.link();
                }
                if user > 0 && (user + 1 == members || rng.chance(400)) {
                    let fd = kernel(|sim| {
                        let stream = sim.add_stream(sock::Phase::Open);
                        let fd = sim.give(kernel::Object::Stream(stream), true);
                        sim.set_owner(fd, kernel::Owner::Closing);
                        fd
                    });
                    // SAFETY: handed over for good.
                    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                    queue.close(fd, user).expect("close");
                    closes.push(user);
                } else {
                    let after = Duration::from_millis(u64::from(rng.below(900)) + 1);
                    timers.push(queue.push(Op::Timeout { after }, user).expect("timeout"));
                }
            }
            let mut ended = 0u64;
            let mut held = false;
            for turn in 0..200 {
                if turn == 80 {
                    kernel(|sim| sim.calm = true);
                }
                if turn < 40 && rng.chance(100) {
                    let _ = queue.cancel(timers[rng.below(timers.len() as u32) as usize]);
                }
                let _ = queue.tick(Some(Duration::from_millis(20)));
                while let Some(done) = queue.pop() {
                    if closes.contains(&done.user) {
                        let before = (1u64 << done.user) - 1;
                        assert_eq!(ended & before, before, "seed {seed} close {}", done.user);
                    }
                    ended |= 1 << done.user;
                }
                held |= queue.holds_close();
                assert_eq!(queue.unsound(), None, "seed {seed}");
                if queue.in_flight() == 0 {
                    break;
                }
            }
            assert_eq!(ended, (1 << members) - 1, "seed {seed}");
            held
        }));
        ACTIVE.set(core::ptr::null_mut());
        landed += u32::from(outcome.expect("a chain with closes panicked"));
    }
    assert!(landed > 0, "no close landed before a member before it");
}

/// A kernel with no trouble but a short SQ, and `again` in a thousand submits out of memory.
fn short_sq(again: u32) -> Mix {
    let mut mix = Mix::new();
    for knob in [
        "small_cq",
        "eintr",
        "busy",
        "portion",
        "race",
        "cut_chain",
        "late",
        "punt",
    ] {
        mix.set(knob, 0);
    }
    mix.set("small_sq", 1000);
    mix.set("again", again);
    mix
}

/// An entry apart that finds the SQ full and the kernel out of memory keeps its slot and goes
/// out later.
#[test]
fn an_entry_apart_waits_while_the_kernel_has_no_memory() {
    use crate::queue::{Op, Owned, Queue, Setup, Want};

    let mix = short_sq(1000);
    let mut waited = 0u32;
    for seed in 0..64u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Deferred, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let setup = Setup {
                want: Want::Uring,
                single_issuer: true,
                ..Setup::default()
            };
            let mut queue = Queue::new(Owned::new(32, 0), setup).expect("ring queue");
            let mut pushed = 0;
            while kernel(|sim| sim.sq_room()) > 0 {
                queue.push(Op::Nop, pushed).expect("nop");
                pushed += 1;
            }
            queue.push_apart(Op::Nop, 99).expect("apart");
            let held = kernel(|sim| sim.rings[0].sq.len()) == pushed as usize;
            kernel(|sim| sim.calm = true);
            for _ in 0..8 {
                queue.submit().expect("submit");
                while let Some(done) = queue.pop() {
                    if done.user == 99 {
                        return held;
                    }
                }
            }
            panic!("the entry apart never ended");
        }));
        ACTIVE.set(core::ptr::null_mut());
        waited += u32::from(outcome.expect("entry apart test panicked"));
    }
    assert!(waited > 0, "no seed held the entry back");
}

/// A close the full queue put off runs in the flush or tick that made room, and the tick does
/// not sleep first. Closes that were ready to run and met no error.
fn put_off_closes(tick: bool) -> u32 {
    use crate::driver::{Io, Storage};
    use std::os::fd::{FromRawFd, OwnedFd};

    let mix = short_sq(0);
    let mut ran = 0;
    for seed in 0..512u64 {
        let mut sim_kernel = Box::new(Kernel::new(&mix, mix::Backing::Coop, false));
        sim_kernel.rng = Rng::new(seed);
        ACTIVE.set(&raw mut *sim_kernel);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut store = Storage::new(4, 1);
            store.queue = crate::queue::Owned::with_rings(2, 64, 1);
            let mut io = Io::new(store, 64).expect("driver");
            let fd = kernel(|sim| {
                let stream = sim.add_stream(sock::Phase::Open);
                sim.give(kernel::Object::Stream(stream), true)
            });
            // SAFETY: a number the fake kernel just opened, closed through it too.
            let fd = io.own(unsafe { OwnedFd::from_raw_fd(fd) });
            for _ in 0..2 {
                io.timeout(Duration::from_secs(1000)).expect("timeout");
            }
            kernel(|sim| sim.mix.set("again", 700));
            assert!(io.close(fd));
            let ready = io.has_ready_parked_close();
            let before = kernel(|sim| sim.now);
            let turned = match tick {
                true => io.tick(Some(Duration::from_secs(10))).map(drop),
                false => io.flush(),
            };
            let slept = kernel(|sim| sim.now) - before;
            let left = io.has_ready_parked_close();
            kernel(|sim| sim.calm = true);
            if !ready || turned.is_err() {
                return false;
            }
            match tick {
                // It may sleep once the close ran.
                true => assert!(
                    !left || slept < 1_000_000_000,
                    "seed {seed} slept {slept} over a ready close"
                ),
                false => assert!(!left, "seed {seed} left a ready close"),
            }
            true
        }));
        ACTIVE.set(core::ptr::null_mut());
        ran += u32::from(outcome.expect("put off close test panicked"));
    }
    ran
}

#[test]
fn a_flush_runs_a_close_its_submit_made_room_for() {
    assert!(put_off_closes(false) > 0, "no seed put a close off");
}

#[test]
fn a_tick_does_not_sleep_over_a_put_off_close() {
    assert!(put_off_closes(true) > 0, "no seed put a close off");
}
