#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

mod open_faults;

#[test]
fn every_task_runs_exactly_once() {
    let pool = Pool::new(4);
    let hits: Vec<AtomicUsize> = (0..1000).map(|_| AtomicUsize::new(0)).collect();
    pool.run(hits.len(), &|_, i| {
        hits[i].fetch_add(1, Ordering::Relaxed);
    });
    assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
}

#[test]
fn the_sum_is_right_across_many_reuses() {
    let pool = Pool::new(8);
    for round in 0..50 {
        let total = AtomicU64::new(0);
        let n = 1 + round * 37;
        pool.run(n, &|_, i| {
            total.fetch_add(i as u64 + 1, Ordering::Relaxed);
        });
        let expect = (n as u64 * (n as u64 + 1)) / 2;
        assert_eq!(total.load(Ordering::Relaxed), expect, "round {round}");
    }
}

#[test]
fn worker_ids_stay_below_the_lane_count() {
    let pool = Pool::new(3);
    let seen = AtomicUsize::new(0);
    pool.run(500, &|w, _| {
        assert!(w < pool.lanes());
        seen.fetch_or(1 << w, Ordering::Relaxed);
    });
    // The caller always participates.
    assert!(seen.load(Ordering::Relaxed) & 1 != 0, "worker 0 never ran");
}

#[test]
fn map_returns_values_in_task_order() {
    let pool = Pool::new(4);
    let out = pool.map(257, &|_, i| i * i);
    assert_eq!(out.len(), 257);
    for (i, v) in out.iter().enumerate() {
        assert_eq!(*v, i * i);
    }
}

#[test]
fn a_single_lane_pool_runs_inline() {
    let pool = Pool::new(1);
    let order = std::sync::Mutex::new(Vec::new());
    pool.run(5, &|w, i| {
        assert_eq!(w, 0);
        order.lock().unwrap().push(i);
    });
    assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3, 4]);
}

#[test]
fn zero_tasks_is_a_no_op() {
    let pool = Pool::new(4);
    pool.run(0, &|_, _| panic!("ran a task of an empty run"));
}

#[test]
fn borrowed_data_is_readable_from_every_worker() {
    let pool = Pool::new(4);
    let data: Vec<u64> = (0..10_000).collect();
    let total = AtomicU64::new(0);
    let chunk = succ_div(data.len(), 64);
    pool.run(64, &|_, i| {
        let lo = i * chunk;
        let hi = ((i + 1) * chunk).min(data.len());
        let s: u64 = data[lo..hi].iter().sum();
        total.fetch_add(s, Ordering::Relaxed);
    });
    assert_eq!(total.load(Ordering::Relaxed), data.iter().sum::<u64>());
}

fn succ_div(a: usize, b: usize) -> usize {
    a.div_ceil(b)
}

#[test]
fn a_panicking_task_reaches_the_caller_and_the_pool_survives() {
    let pool = Pool::new(4);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pool.run(100, &|_, i| assert_ne!(i, 37, "task 37"));
    }));
    assert!(r.is_err(), "the panic never reached the caller");
    // And the pool still works.
    let total = AtomicU64::new(0);
    pool.run(10, &|_, _| {
        total.fetch_add(1, Ordering::Relaxed);
    });
    assert_eq!(total.load(Ordering::Relaxed), 10);
}

/// Two tasks that wait for each other, they only meet on two threads.
fn two_tasks_meet(pool: &Pool) -> bool {
    let (started, met) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let until = Instant::now() + Duration::from_secs(5);
    pool.run(2, &|_, _| {
        started.fetch_add(1, Ordering::Relaxed);
        while started.load(Ordering::Relaxed) < 2 {
            if Instant::now() > until {
                return;
            }
            std::thread::yield_now();
        }
        met.fetch_add(1, Ordering::Relaxed);
    });
    met.load(Ordering::Relaxed) == 2
}

#[test]
fn a_panic_in_a_run_of_one_task_leaves_the_pool_parallel() {
    let pool = Pool::new(2);
    let run = AssertUnwindSafe(|| pool.run(1, &|_, _| panic!("the only task")));
    assert!(catch_unwind(run).is_err());
    assert!(two_tasks_meet(&pool), "later runs are inline");
}

#[test]
fn a_task_calling_its_own_pool_degrades_to_inline() {
    let pool = Pool::new(4);
    let total = AtomicU64::new(0);
    pool.run(8, &|_, _| {
        // Reentrant use must neither deadlock nor corrupt the outer run.
        pool.run(8, &|_, _| {
            total.fetch_add(1, Ordering::Relaxed);
        });
    });
    assert_eq!(total.load(Ordering::Relaxed), 64);
}

#[test]
fn dropping_the_pool_joins_its_threads() {
    let pool = Pool::new(4);
    pool.run(100, &|_, _| {});
    drop(pool);
}

#[test]
fn a_ring_keeps_order_and_reports_full() {
    let (mut tx, mut rx) = stream::spsc::<u32, 4>();
    assert!(rx.pop().is_none());
    for i in 0..3 {
        tx.push(i).unwrap();
    }
    assert_eq!(tx.push(9), Err(9), "three of four slots hold values");
    assert_eq!(tx.len(), 3);
    assert_eq!(rx.pop(), Some(0));
    tx.push(3).unwrap();
    assert_eq!(
        (rx.pop(), rx.pop(), rx.pop(), rx.pop()),
        (Some(1), Some(2), Some(3), None)
    );
    assert!(rx.is_empty() && tx.is_empty());
}

#[test]
fn loans_cross_to_a_worker_and_values_come_back_in_order() {
    // Fewer under Miri, still past the ring's room.
    const LOANS: u32 = if cfg!(miri) { 70 } else { 500 };
    let (mut jobs, mut work) = stream::spsc::<(u32, stream::Loan), 64>();
    let (mut answers, mut got) = stream::spsc::<(u32, u64), 64>();
    let data: Vec<Vec<u8>> = (0..LOANS)
        .map(|i| vec![(i % 251) as u8; 1000 + i as usize])
        .collect();
    let worker = std::thread::spawn(move || {
        let mut seen = 0;
        while seen < LOANS {
            let Some((i, loan)) = work.pop() else {
                std::thread::yield_now();
                continue;
            };
            let sum: u64 = loan.bytes().iter().map(|&b| u64::from(b)).sum();
            while answers.push((i, sum)).is_err() {
                std::thread::yield_now();
            }
            seen += 1;
        }
    });
    let mut next = 0u32;
    let mut back = 0;
    while back < LOANS {
        if next < LOANS
            && jobs
                .push((next, stream::Loan::new(&data[next as usize])))
                .is_ok()
        {
            next += 1;
        }
        while let Some((i, sum)) = got.pop() {
            assert_eq!(i, back, "answers keep the order of jobs");
            let d = &data[i as usize];
            assert_eq!(sum, d.len() as u64 * u64::from(d[0]));
            back += 1;
        }
    }
    worker.join().unwrap();
}
