//! Another thread wakes and posts while the driver's own polls find a full queue. Only
//! the driver's own code can keep it full, a completion frees the slot its poll needs.

use super::review3::fill_queue;
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

const ITEMS: u64 = 300;
/// How many polls have to have waited. How often one does is up to the scheduler, so the
/// test goes on past `ITEMS` until enough did.
const WAITS: u32 = 20;
const MOST_ITEMS: u64 = 100_000;

/// Hand the driver what the queue finished, but for the fillers. Returns how many ended.
fn complete_all(io: &mut Io, wait: Duration) -> usize {
    io.q.tick(Some(wait)).expect("tick");
    let mut got = [Cqe::EMPTY; 64];
    let count = io.q.reap(&mut got);
    let mut fillers = 0;
    for entry in &got[..count] {
        match entry.user == CLOSING | 1 {
            true => fillers += 1,
            false => io.complete(entry),
        }
    }
    fillers
}

/// Complete what is ready with every slot taken, then free the slots again. Returns
/// whether a poll had to wait.
fn crowd(io: &mut Io) -> bool {
    io.q.tick(Some(Duration::from_millis(1))).expect("tick");
    let mut got = [Cqe::EMPTY; 64];
    let count = io.q.reap(&mut got);
    let keys = fill_queue(io);
    for entry in &got[..count] {
        io.complete(entry);
    }
    let waits = io.wake_rearm || io.mail_rearm;
    let mut left = keys.len();
    for key in keys {
        io.q.cancel(key);
    }
    let start = Instant::now();
    while left > 0 {
        assert!(start.elapsed() < LIMIT, "fillers never ended");
        left -= complete_all(io, Duration::from_millis(1));
    }
    waits
}

/// Each item is announced by one wake and one post, and the next follows only once the
/// driver saw both, so any that is lost stops the test.
fn check_nothing_is_lost(back: Backend) {
    driver!(io, back, ops = 4, bufs = 4, size = 64);
    let waker = io.waker().expect("waker");
    let mailbox = io.mailbox().expect("mailbox");
    let made = Arc::new(AtomicU64::new(0));
    let (ack, acked) = mpsc::channel::<()>();
    let producer = std::thread::spawn({
        let made = Arc::clone(&made);
        move || {
            driver!(sender, back, ops = 4, bufs = 4, size = 64);
            let peer = sender.peer(mailbox);
            for item in 1.. {
                made.store(item, Ordering::Release);
                waker.wake();
                sender.post(peer, item).expect("post");
                let posted = pump(&mut sender).expect("post completion");
                assert_eq!(posted.result, Ok(0));
                if acked.recv().is_err() {
                    return;
                }
            }
        }
    });
    let (mut woken, mut mailed, mut acks, mut waits) = (0, 0, 0, 0u32);
    let mut progress = Instant::now();
    while acks < ITEMS || waits < WAITS {
        waits += u32::from(crowd(&mut io));
        io.tick(Some(Duration::from_millis(1))).expect("tick");
        while let Some(done) = io.next_completion() {
            assert_eq!(done.result, Ok(0), "{back:?} {:?}", done.kind);
            match done.value() {
                Some(value) => {
                    assert_eq!(value, mailed + 1, "{back:?} out of order");
                    mailed = value;
                }
                // Looked at only when woken, as a consumer of a shared queue does.
                None => woken = made.load(Ordering::Acquire),
            }
        }
        if woken.min(mailed) > acks {
            acks += 1;
            progress = Instant::now();
            ack.send(()).expect("producer");
        }
        assert!(acks < MOST_ITEMS, "{back:?} only {waits} polls had to wait");
        assert!(
            progress.elapsed() < LIMIT,
            "{back:?} item {} woken {woken} mailed {mailed}",
            acks + 1
        );
    }
    drop(ack);
    producer.join().expect("producer");
}

#[test]
fn wakes_and_posts_survive_polls_that_wait_for_room() {
    for back in backends() {
        check_nothing_is_lost(back);
    }
}
