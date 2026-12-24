//! Every interleaving of small runs, `RUSTFLAGS="--cfg loom" cargo test -p stein-jobs --release`.
//!
//! Loom fails a model on a deadlock, which is what a lost wake becomes, on accesses to a
//! cell that no lock or atomic orders, and on a leaked `Arc`. It makes no spurious wakeups.
//! Each lane is a loom thread, and one model has at most five.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use loom::cell::UnsafeCell;

/// What each task wrote, one cell a task. Unordered or repeated writes fail the model.
struct Hits(Vec<UnsafeCell<u32>>);

// SAFETY: loom checks that accesses to a cell are ordered.
unsafe impl Sync for Hits {}

impl Hits {
    fn new(tasks: usize) -> Hits {
        Hits((0..tasks).map(|_| UnsafeCell::new(0)).collect())
    }

    fn add(&self, task: usize) {
        // SAFETY: loom fails the model if this is not the only access.
        self.0[task].with_mut(|count| unsafe { *count += 1 });
    }

    /// Read by the caller after the run, so every write has to be visible to it.
    fn assert_once_each(&self) {
        for (task, cell) in self.0.iter().enumerate() {
            // SAFETY: as in `add`.
            assert_eq!(cell.with(|count| unsafe { *count }), 1, "task {task}");
        }
    }
}

/// A run whose closure and results live on this frame, as a caller's do.
fn run_and_check(pool: &Pool, tasks: usize) {
    let hits = Hits::new(tasks);
    pool.run(tasks, &|lane, task| {
        assert!(lane < pool.lanes());
        hits.add(task);
    });
    hits.assert_once_each();
}

/// Without the panic hook, whose output every interleaving would repeat.
fn fail() {
    resume_unwind(Box::new("task"));
}

/// Whether `body` unwound.
fn unwinds(body: impl FnOnce()) -> bool {
    catch_unwind(AssertUnwindSafe(body)).is_err()
}

/// With at most `preemptions` forced switches in an interleaving, for the models with too many.
fn bounded(preemptions: usize, model: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(preemptions);
    builder.check(model);
}

#[test]
fn a_run_does_each_task_once_and_ends() {
    loom::model(|| run_and_check(&Pool::new(2), 2));
}

#[test]
fn a_run_of_more_tasks_than_lanes_does_each_once() {
    loom::model(|| run_and_check(&Pool::new(2), 3));
}

#[test]
fn a_run_on_three_lanes_does_each_task_once() {
    bounded(5, || run_and_check(&Pool::new(3), 2));
}

#[test]
fn later_runs_neither_miss_a_wake_nor_repeat_an_epoch() {
    bounded(5, || {
        let pool = Pool::new(2);
        run_and_check(&pool, 2);
        run_and_check(&pool, 3);
        run_and_check(&pool, 2);
    });
}

#[test]
fn a_panic_on_three_lanes_leaves_the_next_run_whole() {
    bounded(3, || {
        let pool = Pool::new(3);
        let hits = Hits::new(2);
        let failed = unwinds(|| {
            pool.run(2, &|_, task| {
                hits.add(task);
                fail();
            })
        });
        assert!(failed, "the panic was lost");
        hits.assert_once_each();
        run_and_check(&pool, 2);
    });
}

#[test]
fn a_pool_drops_before_during_and_after_its_workers_wait() {
    loom::model(|| drop(Pool::new(3)));
}

#[test]
fn a_panic_reaches_the_caller_and_the_next_run_is_whole() {
    bounded(5, || {
        let pool = Pool::new(2);
        let hits = Hits::new(3);
        let failed = unwinds(|| {
            pool.run(3, &|_, task| {
                hits.add(task);
                if task == 1 {
                    fail();
                }
            })
        });
        assert!(failed, "the panic was lost");
        hits.assert_once_each();
        run_and_check(&pool, 2);
    });
}

#[test]
fn a_panic_in_a_run_of_one_task_leaves_the_pool_parallel() {
    bounded(5, || {
        let pool = Pool::new(2);
        assert!(unwinds(|| pool.run(1, &|_, _| fail())));
        assert!(pool.shared.busy.try_lock().is_ok(), "later runs are inline");
        run_and_check(&pool, 2);
    });
}

/// Two callers at once. The later one runs inline or after, and only one of them fails.
fn two_callers(tasks_a: usize, tasks_b: usize) {
    bounded(5, move || {
        let pool = Arc::new(Pool::new(2));
        let theirs = Arc::clone(&pool);
        let other = spawn(move || {
            assert!(
                unwinds(|| theirs.run(tasks_a, &|_, task| {
                    if task == 0 {
                        fail();
                    }
                })),
                "a panic was lost to another caller"
            );
        });
        // Fails the model if the other caller's panic lands here.
        run_and_check(&pool, tasks_b);
        other.join().unwrap();
        run_and_check(&pool, 2);
    });
}

#[test]
fn a_panic_reaches_its_own_caller_of_two() {
    two_callers(2, 2);
}

#[test]
fn a_panic_in_a_run_of_one_task_stays_with_its_caller_of_two() {
    two_callers(1, 2);
}

#[test]
fn a_task_calling_its_own_pool_neither_hangs_nor_repeats() {
    bounded(5, || {
        let pool = Pool::new(2);
        let (outer, inner) = (Hits::new(2), [Hits::new(2), Hits::new(2)]);
        pool.run(2, &|_, task| {
            outer.add(task);
            pool.run(2, &|_, nested| inner[task].add(nested));
        });
        outer.assert_once_each();
        inner.iter().for_each(Hits::assert_once_each);
    });
}

/// The last owner to let go joins the workers, from whichever thread it is on.
#[test]
fn the_last_of_two_callers_drops_the_pool() {
    bounded(5, || {
        let pool = Arc::new(Pool::new(2));
        let theirs = Arc::clone(&pool);
        let other = spawn(move || run_and_check(&theirs, 2));
        drop(pool);
        other.join().unwrap();
    });
}

#[test]
fn map_hands_back_every_value_in_order() {
    loom::model(|| {
        let pool = Pool::new(2);
        assert_eq!(pool.map(3, &|_, task| task + 7), [7, 8, 9]);
    });
}

/// Three values through a ring that holds one, so a slot is written again after a read and
/// the ring is seen full.
#[test]
fn a_ring_hands_values_over_whole_and_in_order() {
    loom::model(|| {
        let (mut sender, mut receiver) = stream::spsc::<u32, 2>();
        let producer = spawn(move || {
            for value in 0..3 {
                while sender.push(value).is_err() {
                    loom::thread::yield_now();
                }
            }
        });
        for expected in 0..3 {
            let value = loop {
                match receiver.pop() {
                    Some(value) => break value,
                    None => loom::thread::yield_now(),
                }
            };
            assert_eq!(value, expected);
        }
        assert!(receiver.is_empty());
        producer.join().unwrap();
    });
}

/// Neither end ever counts more than fits, whatever the other does meanwhile.
#[test]
fn a_ring_counts_within_its_room_from_both_ends() {
    loom::model(|| {
        let (mut sender, mut receiver) = stream::spsc::<u32, 3>();
        let consumer = spawn(move || {
            assert!(receiver.len() <= 2);
            let taken = usize::from(receiver.pop().is_some());
            assert!(receiver.len() <= 2);
            taken
        });
        let pushed = (0..2).filter(|value| sender.push(*value).is_ok()).count();
        assert!(sender.len() <= 2);
        let taken = consumer.join().unwrap();
        assert_eq!(sender.len() + taken, pushed);
    });
}
