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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Once;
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
    let kernel = ACTIVE.replace(core::ptr::null_mut());
    if kernel.is_null() {
        return None;
    }
    let _entered = Entered(kernel);
    // SAFETY: `run` keeps the kernel alive while it is set, and it is unset during the call,
    // so this is the only reference.
    Some(work(unsafe { &mut *kernel }))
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
fn run(plan: &Plan, mix: &Mix, trace: u64) -> (Option<Failure>, Vec<String>) {
    quiet_panics();
    let mut kernel = Box::new(Kernel::new(mix, plan.backing, trace > 0));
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
fn shorten(plan: &Plan, mix: &Mix, class: &str) -> Vec<usize> {
    let fails = |keep: &[usize]| {
        let (failure, _) = run(&kept(plan, keep), mix, 0);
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
            None => shorten(&plan, &self.mix, &failure.class()),
        };
        let short = kept(&plan, &keep);
        let (again, _) = run(&short, &self.mix, 1);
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
        let failed = std::sync::Mutex::new(Vec::new());
        let start = Instant::now();
        let limit = Duration::from_secs(self.seconds);
        let totals = std::sync::Mutex::new(std::collections::BTreeMap::new());
        let one_thread = || {
            SEEN.replace(self.count.then(Default::default));
            self.work_on(&next, &ran, &stop, &failed, limit, start);
            for (what, count) in SEEN.take().unwrap_or_default() {
                *totals.lock().unwrap().entry(what).or_insert(0u64) += count;
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..self.threads {
                scope.spawn(one_thread);
            }
        });
        for (what, count) in totals.into_inner().unwrap() {
            println!("{count:12} {what}");
        }
        (ran.into_inner(), failed.into_inner().unwrap())
    }

    /// One thread's share of [`Order::work`].
    fn work_on(
        &self,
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
                let (failure, trace) = run(&self.plan(seed), &self.mix, self.trace);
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
            text.push_str(&order.report(*seed, failure));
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
        let (first, second) = (run(&plan, &mix, 1), run(&plan, &mix, 1));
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
    let keep = shorten(&plan, &order.mix, &failure.class());
    assert!(keep.len() < plan.steps.len());
    let (again, _) = run(&kept(&plan, &keep), &order.mix, 1);
    let again = again.expect("the short schedule fails too");
    assert_eq!(again.class(), failure.class());
    assert!(
        order
            .report(*seed, failure)
            .contains(&format!("seed={seed} keep="))
    );
}
