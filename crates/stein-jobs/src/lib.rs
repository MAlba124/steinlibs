//! A scoped fork-join worker pool.
//!
//! ```text
//! run(tasks, f) --> caller + workers pull indices --> barrier --> returns
//! ```
//!
//! One shape of parallelism, done plainly: a fixed set of persistent
//! threads, a task counter they race on, and a barrier the call returns
//! through. No futures, no work stealing, no queue: the tasks of one run
//! are uniform enough that an atomic counter balances them, which is the
//! shape a data pipeline's parallel phases actually have.
//!
//! The caller participates as a worker, so a pool of parallelism N holds
//! N - 1 threads and `run` on a single-core pool degenerates to a plain
//! loop with no thread ever involved.
//!
//! # Why the closure crosses by pointer
//!
//! `run` takes a borrowed closure and blocks until every task finishes, so
//! the borrow genuinely outlives every use. The workers are persistent
//! threads though, so the compiler cannot see that; the closure crosses to
//! them as a raw pointer and the barrier is what makes it sound. That is
//! the crate's one job, and the reason the unsafe lives here rather than
//! in every caller.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::Ordering;

use sync::{Arc, AtomicUsize, Condvar, JoinHandle, Mutex, MutexGuard, spawn};

/// The job the workers currently see: the erased closure and how many
/// tasks it has. Present only between fork and join.
#[derive(Clone, Copy)]
struct Job {
    /// The borrowed `&dyn Fn(usize, usize) + Sync`, erased. Valid for the
    /// duration of the `run` that published it, which does not return until
    /// every worker is done with it.
    f: *const (dyn Fn(usize, usize) + Sync),
    tasks: usize,
}

// SAFETY: the pointer is only dereferenced between fork and join of one
// `run`, during which the closure it points at is alive and borrowed
// shared. `Sync` on the closure is required by `run`'s signature.
unsafe impl Send for Job {}

/// What the mutex guards: which run the workers should be on, and whether
/// the pool is shutting down.
struct State {
    /// Incremented per `run`. A worker sleeps until it changes.
    epoch: u64,
    job: Option<Job>,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    /// Wakes workers for a new epoch or shutdown.
    fork: Condvar,
    /// Wakes the caller when the last worker finishes.
    join: Condvar,
    /// Next task index of the current run.
    next: AtomicUsize,
    /// Workers still inside the current run.
    active: Mutex<usize>,
    /// A task panicked. The run still completes; the caller re-panics.
    poisoned: AtomicUsize,
    /// Held for the whole of a `run`. A second caller, or a task calling
    /// back into its own pool, finds it taken and runs inline instead of
    /// corrupting the fork state.
    busy: Mutex<()>,
    /// Stands for the borrow behind [`Job::f`]. Read while a lane may use the pointer,
    /// written once `run` gives the borrow back, so a use past that fails the model.
    #[cfg(loom)]
    lent: sync::UnsafeCell<()>,
}

// SAFETY: loom checks every access to `lent`, the rest is `Sync` by itself.
#[cfg(loom)]
unsafe impl Sync for Shared {}

/// The pool. Create one and keep it; the threads persist and park between
/// runs, so a run costs two condvar sweeps rather than thread spawns.
pub struct Pool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    /// Total lanes, including the caller.
    lanes: usize,
}

impl Pool {
    /// A pool of `parallelism` total lanes, the caller included. Zero and
    /// one both mean "no threads at all": `run` executes inline.
    pub fn new(parallelism: usize) -> Pool {
        let lanes = parallelism.max(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                epoch: 0,
                job: None,
                shutdown: false,
            }),
            fork: Condvar::new(),
            join: Condvar::new(),
            next: AtomicUsize::new(0),
            active: Mutex::new(0),
            poisoned: AtomicUsize::new(0),
            busy: Mutex::new(()),
            #[cfg(loom)]
            lent: sync::UnsafeCell::new(()),
        });
        let workers = (1..lanes)
            .map(|w| {
                let shared = Arc::clone(&shared);
                spawn(move || worker(w, &shared))
            })
            .collect();
        Pool {
            shared,
            workers,
            lanes,
        }
    }

    /// A pool sized to the machine.
    pub fn with_default() -> Pool {
        let n = std::thread::available_parallelism()
            .map(|x| x.get())
            .unwrap_or(1);
        Pool::new(n)
    }

    /// Total lanes, including the caller. What a caller sizes per-worker
    /// scratch by.
    pub fn lanes(&self) -> usize {
        self.lanes
    }

    /// Run `f(worker, task)` for every task index, in parallel, returning
    /// when all of them have. `worker` is unique among the concurrent calls of one
    /// run and below [`Pool::lanes`]; the caller runs as worker 0. A run that finds
    /// the pool busy, from a second thread or a task, goes inline as worker 0 beside
    /// the first, so scratch sized by lanes is not to be shared between runs.
    ///
    /// A panicking task does not tear the pool down: the run completes and
    /// the panic resumes on the caller.
    pub fn run(&self, tasks: usize, f: &(dyn Fn(usize, usize) + Sync)) {
        if tasks == 0 {
            return;
        }
        // Inline when parallelism cannot help. Without the lock, a panic in here
        // would poison it and leave every later run inline.
        if self.lanes == 1 || tasks == 1 {
            return inline(tasks, f);
        }
        // Inline when the pool is already mid-run too. A task calling back into
        // its own pool, or a second thread, degrades to a plain loop rather than
        // corrupting the fork.
        let Ok(guard) = self.shared.busy.try_lock() else {
            return inline(tasks, f);
        };
        let job = Job { f: erase(f), tasks };
        self.fork(job);
        work(0, job, &self.shared);
        self.join();
        #[cfg(loom)]
        self.shared.lent.with_mut(|_| ());
        // Counted before the next run may start and add its own.
        let p = self.shared.poisoned.swap(0, Ordering::Relaxed);
        drop(guard);
        if p != 0 {
            resume_unwind(Box::new(format!("{p} pool task(s) panicked")));
        }
    }

    /// [`Pool::run`] that collects one value per task, in task order.
    pub fn map<T: Send>(&self, tasks: usize, f: &(dyn Fn(usize, usize) -> T + Sync)) -> Vec<T> {
        let mut out: Vec<Option<T>> = (0..tasks).map(|_| None).collect();
        {
            let slots = Slots::over(&mut out);
            self.run(tasks, &|w, i| write_slot(&slots, i, f(w, i)));
        }
        out.into_iter().flatten().collect()
    }

    fn fork(&self, job: Job) {
        self.shared.next.store(0, Ordering::Relaxed);
        {
            let mut active = lock(&self.shared.active);
            *active = self.workers.len();
        }
        {
            let mut st = lock(&self.shared.state);
            st.job = Some(job);
            st.epoch += 1;
        }
        self.shared.fork.notify_all();
    }

    fn join(&self) {
        let mut active = lock(&self.shared.active);
        while *active > 0 {
            active = wait(&self.shared.join, active);
        }
        let mut st = lock(&self.shared.state);
        st.job = None;
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        {
            let mut st = lock(&self.shared.state);
            st.shutdown = true;
        }
        self.shared.fork.notify_all();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

/// One persistent worker: sleep until the epoch moves, run the job, report
/// in, repeat.
fn worker(index: usize, shared: &Shared) {
    let mut seen = 0u64;
    while let Some((job, epoch)) = await_job(shared, seen) {
        seen = epoch;
        work(index, job, shared);
        let mut active = lock(&shared.active);
        *active -= 1;
        if *active == 0 {
            shared.join.notify_all();
        }
    }
}

/// Sleep until an epoch this worker has not run yet, or shutdown.
fn await_job(shared: &Shared, seen: u64) -> Option<(Job, u64)> {
    let mut st = lock(&shared.state);
    loop {
        if st.shutdown {
            return None;
        }
        if st.epoch != seen
            && let Some(j) = st.job
        {
            return Some((j, st.epoch));
        }
        st = wait(&shared.fork, st);
    }
}

/// A plain loop, for the cases parallelism cannot serve. A panic lets the other tasks run
/// first here too. The first one resumes.
fn inline(tasks: usize, f: &(dyn Fn(usize, usize) + Sync)) {
    let (mut next, mut first) = (0, None);
    while next < tasks {
        // One catch for all up to a panic, so a loop without one costs no more.
        let ran = catch_unwind(AssertUnwindSafe(|| {
            while next < tasks {
                next += 1;
                f(0, next - 1);
            }
        }));
        match ran {
            Ok(()) => {}
            Err(payload) if first.is_none() => first = Some(payload),
            Err(payload) => discard(payload),
        }
    }
    if let Some(payload) = first {
        resume_unwind(payload);
    }
}

/// One task's value into its slot.
fn write_slot<T>(slots: &Slots<T>, i: usize, v: T) {
    // SAFETY: each task index is handed to exactly one worker by the
    // counter, so slot `i` has one writer and no reader.
    unsafe { *slots.get(i) = Some(v) };
}

/// Pull task indices until they run out. Shared by workers and the caller.
fn work(index: usize, job: Job, shared: &Shared) {
    #[cfg(loom)]
    let _in_use = shared.lent.get();
    // SAFETY: `run` does not return until every worker has left this loop,
    // so the closure behind the pointer outlives every call through it.
    let f = unsafe { &*job.f };
    loop {
        let i = shared.next.fetch_add(1, Ordering::Relaxed);
        if i >= job.tasks {
            return;
        }
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| f(index, i))) {
            shared.poisoned.fetch_add(1, Ordering::Relaxed);
            discard(payload);
        }
    }
}

/// Drop what a task panicked with. A drop that panics as well must not unwind out of
/// [`work`], past the barrier, so what it throws is leaked.
#[cold]
fn discard(payload: Box<dyn Any + Send>) {
    if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(second);
    }
}

/// Erase the borrow's lifetime so the job can sit in shared state. Sound
/// because `run` holds the borrow across the barrier; see the module docs.
fn erase(f: &(dyn Fn(usize, usize) + Sync)) -> *const (dyn Fn(usize, usize) + Sync) {
    // SAFETY: only the lifetime changes; the layout of a fat pointer does
    // not depend on it.
    unsafe {
        std::mem::transmute::<&(dyn Fn(usize, usize) + Sync), &'static (dyn Fn(usize, usize) + Sync)>(
            f,
        )
    }
}

/// Per-task output slots, disjoint by construction.
struct Slots<T> {
    ptr: *mut Option<T>,
}

// SAFETY: every slot index is written by exactly one task and tasks never
// share an index; see `Pool::map`.
unsafe impl<T: Send> Sync for Slots<T> {}

impl<T> Slots<T> {
    fn over(v: &mut [Option<T>]) -> Slots<T> {
        Slots {
            ptr: v.as_mut_ptr(),
        }
    }

    /// SAFETY: the caller must never hand two live references to one index.
    #[allow(clippy::mut_from_ref)]
    unsafe fn get(&self, i: usize) -> &mut Option<T> {
        // SAFETY: index discipline is the caller's promise, see above.
        unsafe { &mut *self.ptr.add(i) }
    }
}

/// A mutex here can only be poisoned by a panic inside this crate's own
/// tiny critical sections, which hold no invariant a poisoned lock could
/// break. Taking the data over a panic-poisoned lock is strictly better
/// than deadlocking the pool.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

fn wait<'a, T>(cv: &Condvar, g: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    match cv.wait(g) {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

pub mod stream;
mod sync;

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_models;
