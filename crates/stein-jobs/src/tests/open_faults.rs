//! Faults found and not fixed yet, each test fails until its fault is.
//! `cargo test -p stein-jobs open_faults -- --ignored`.

use super::*;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

/// A panic payload whose drop panics too.
struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        // Once only, so the payload that carries this one out drops quietly.
        resume_unwind(Box::new("the payload's drop"));
    }
}

/// Two tasks on two lanes. Both start, then the one on `lane` panics with a [`Bomb`].
fn bomb_on(lane: usize, mine: usize, started: &AtomicUsize) -> bool {
    started.fetch_add(1, Ordering::Relaxed);
    while started.load(Ordering::Relaxed) < 2 {
        std::thread::yield_now();
    }
    if mine == lane {
        std::panic::panic_any(Bomb);
    }
    true
}

/// The drop of the payload unwinds out of `work` on the caller, past the join, and the
/// borrow ends while a worker still uses it. The closure here outlives that on purpose.
#[test]
#[ignore = "fails, the run returns while a worker is still in its closure"]
fn a_payload_that_panics_on_the_caller_does_not_end_the_run_early() {
    let pool = Pool::new(2);
    let (started, returned) = (AtomicUsize::new(0), AtomicBool::new(false));
    let (late, done) = (AtomicBool::new(false), AtomicBool::new(false));
    let task = |lane: usize, _: usize| {
        if bomb_on(0, lane, &started) {
            let until = Instant::now() + Duration::from_millis(500);
            while !returned.load(Ordering::Acquire) && Instant::now() < until {
                std::thread::yield_now();
            }
            late.store(returned.load(Ordering::Acquire), Ordering::Relaxed);
            done.store(true, Ordering::Release);
        }
    };
    assert!(catch_unwind(AssertUnwindSafe(|| pool.run(2, &task))).is_err());
    returned.store(true, Ordering::Release);
    while !done.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    drop(pool);
    assert!(!late.load(Ordering::Relaxed), "a task ran past its run");
}

/// The worker's thread ends without reporting in, so the caller waits for good.
#[test]
#[ignore = "fails, the caller hangs"]
fn a_payload_that_panics_on_a_worker_does_not_hang_the_caller() {
    let (tell, told) = mpsc::channel();
    // Left behind when it hangs.
    std::thread::spawn(move || {
        let pool = Pool::new(2);
        let started = AtomicUsize::new(0);
        let run = || {
            pool.run(2, &|lane, _| {
                bomb_on(1, lane, &started);
            })
        };
        let failed = catch_unwind(AssertUnwindSafe(run)).is_err();
        let _ = tell.send(failed);
    });
    assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(true));
}

/// [`Pool::run`] says a run with a panicking task completes. One that runs inline, on a
/// single lane, for a nested call or beside another caller, stops at the panic.
#[test]
#[ignore = "fails, an inline run stops at its first panic"]
fn a_panic_leaves_the_other_tasks_done_on_any_pool() {
    for lanes in [2, 1] {
        let pool = Pool::new(lanes);
        let ran = AtomicUsize::new(0);
        let run = || {
            pool.run(4, &|_, task| {
                ran.fetch_add(1, Ordering::Relaxed);
                assert_ne!(task, 0, "the first task");
            })
        };
        assert!(catch_unwind(AssertUnwindSafe(run)).is_err());
        assert_eq!(ran.load(Ordering::Relaxed), 4, "on {lanes} lanes");
    }
}

/// [`Pool::run`] says `worker` is unique among calls that run at once, and callers size
/// scratch by it. A second caller gets worker 0 beside the first one's.
#[test]
#[ignore = "fails, two callers at once are both worker 0"]
fn two_callers_never_share_a_worker_index() {
    let pool = Pool::new(2);
    let inside: Vec<AtomicUsize> = (0..2).map(|_| AtomicUsize::new(0)).collect();
    let shared = AtomicBool::new(false);
    let task = |lane: usize, _: usize| {
        if inside[lane].fetch_add(1, Ordering::Relaxed) > 0 {
            shared.store(true, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(20));
        inside[lane].fetch_sub(1, Ordering::Relaxed);
    };
    std::thread::scope(|scope| {
        scope.spawn(|| pool.run(4, &task));
        scope.spawn(|| pool.run(4, &task));
    });
    assert!(!shared.load(Ordering::Relaxed), "one index on two threads");
}
