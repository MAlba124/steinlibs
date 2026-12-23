//! Multi-threaded stress and edge-case tests for Waker, Mailbox, Peer, and Io::post.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use stein_io::{
    Backend, Completion, Errno, Io, IoError, Kind, Mailbox, Mode, OFlags, Peer, RingFlags, Storage,
};

const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriverKind {
    Epoll,
    Uring,
    SingleIssuer,
}

fn available_kinds() -> Vec<DriverKind> {
    let mut kinds = vec![DriverKind::Epoll];
    if Io::with_backend(Storage::new(4, 4), 64, Backend::Uring).is_ok() {
        kinds.push(DriverKind::Uring);
        kinds.push(DriverKind::SingleIssuer);
    }
    kinds
}

fn start_driver(kind: DriverKind, ops: usize) -> Io {
    let store = Storage::new(ops, 16);
    match kind {
        DriverKind::Epoll => Io::with_backend(store, 64, Backend::READINESS).expect("epoll driver"),
        DriverKind::Uring => Io::with_backend(store, 64, Backend::Uring).expect("uring driver"),
        DriverKind::SingleIssuer => {
            let driver = Io::single_issuer(store, 64).expect("single_issuer driver");
            assert_eq!(driver.backend(), Backend::Uring);
            driver
        }
    }
}

fn pump(driver: &mut Io) -> Option<Completion> {
    let started = Instant::now();
    loop {
        if let Some(completion) = driver.next_completion() {
            return Some(completion);
        }
        if started.elapsed() >= DEADLINE {
            return None;
        }
        driver
            .tick(Some(Duration::from_millis(10)))
            .expect("driver tick");
    }
}

/// Post and wait for it. The driver must have nothing else to deliver.
fn post_sync(driver: &mut Io, peer: Peer, value: u64) -> Result<u32, Errno> {
    let mut inbox = Vec::new();
    let result = post_keeping(driver, peer, value, &mut inbox);
    assert!(inbox.is_empty(), "unexpected messages {inbox:?}");
    result
}

/// Post and wait for it. Messages that come meanwhile go to `inbox`.
fn post_keeping(
    driver: &mut Io,
    peer: Peer,
    value: u64,
    inbox: &mut Vec<u64>,
) -> Result<u32, Errno> {
    let post_id = driver.post(peer, value).expect("post submit");
    let started = Instant::now();
    loop {
        while let Some(completion) = driver.next_completion() {
            if completion.op == post_id {
                assert_eq!(completion.kind, Kind::Post);
                assert!(completion.is_final());
                return completion.result;
            }
            assert_eq!(completion.kind, Kind::Msg, "unexpected {completion:?}");
            inbox.push(completion.value().expect("msg value"));
        }
        assert!(started.elapsed() < DEADLINE, "post completion timed out");
        driver
            .tick(Some(Duration::from_millis(10)))
            .expect("sender tick");
    }
}

fn post_with_retry(driver: &mut Io, peer: Peer, value: u64) {
    let started = Instant::now();
    loop {
        match post_sync(driver, peer, value) {
            Ok(0) => return,
            Err(Errno::AGAIN) => {
                assert!(started.elapsed() < DEADLINE, "pipe backpressure stalled");
                thread::yield_now();
            }
            other => panic!("unexpected post result {other:?}"),
        }
    }
}

fn take_messages(driver: &mut Io, expected_count: usize) -> Vec<u64> {
    let mut values = Vec::with_capacity(expected_count);
    let started = Instant::now();
    while values.len() < expected_count {
        while let Some(completion) = driver.next_completion() {
            assert_eq!(completion.kind, Kind::Msg, "unexpected {completion:?}");
            assert!(completion.more);
            assert_eq!(completion.fd, -1);
            values.push(completion.value().expect("message value"));
        }
        if values.len() >= expected_count {
            break;
        }
        assert!(
            started.elapsed() < DEADLINE,
            "received {} of {expected_count} messages",
            values.len()
        );
        driver
            .tick(Some(Duration::from_millis(10)))
            .expect("receiver tick");
    }
    values
}

fn unused_fd() -> RawFd {
    // SAFETY: F_GETFD only queries whether the descriptor number is open.
    (1 << 18..)
        .find(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } < 0)
        .expect("free fd number")
}

fn run_many_senders(kind: DriverKind) {
    const SENDERS: usize = 8;
    const PER_SENDER: u64 = 1000;
    const TOTAL: usize = SENDERS * PER_SENDER as usize;

    let (box_tx, box_rx) = mpsc::channel::<Vec<Mailbox>>();
    let receiver = thread::spawn(move || {
        let mut driver = start_driver(kind, 32);
        let mailboxes: Vec<Mailbox> = (0..SENDERS)
            .map(|_| driver.mailbox().expect("mailbox"))
            .collect();
        box_tx.send(mailboxes).expect("send mailboxes");
        let received = take_messages(&mut driver, TOTAL);
        driver
            .tick(Some(Duration::from_millis(20)))
            .expect("drain tick");
        assert!(driver.next_completion().is_none(), "extra completions");
        received
    });

    let mailboxes = box_rx.recv().expect("mailboxes");
    let barrier = Arc::new(Barrier::new(SENDERS));
    let mut handles = Vec::with_capacity(SENDERS);
    for (sender_idx, mailbox) in mailboxes.into_iter().enumerate() {
        let start_barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut driver = start_driver(kind, 16);
            let peer = driver.peer(mailbox);
            start_barrier.wait();
            let tag = (sender_idx as u64) << 32;
            for seq in 0..PER_SENDER {
                post_with_retry(&mut driver, peer, tag | seq);
            }
            assert!(driver.close(peer.fd()));
        }));
    }

    for handle in handles {
        handle.join().expect("sender thread");
    }
    let received = receiver.join().expect("receiver thread");
    assert_eq!(received.len(), TOTAL);
    let mut next_seq = [0u64; SENDERS];
    for word in received {
        let sender_idx = (word >> 32) as usize;
        let seq = word & 0xffff_ffff;
        assert_eq!(
            seq, next_seq[sender_idx],
            "{kind:?} sender {sender_idx} out of order"
        );
        next_seq[sender_idx] += 1;
    }
    assert!(next_seq.iter().all(|&count| count == PER_SENDER));
}

#[test]
fn many_senders_to_one_receiver_ordered_per_sender() {
    for kind in available_kinds() {
        run_many_senders(kind);
    }
}

fn run_token_ring(kind: DriverKind) {
    const NODES: usize = 4;
    const LAPS: u64 = 400;
    const TOTAL_HOPS: u64 = NODES as u64 * LAPS;

    let mut box_rxs = Vec::with_capacity(NODES);
    let mut peer_txs = Vec::with_capacity(NODES);
    let mut handles = Vec::with_capacity(NODES);

    for node_idx in 0..NODES {
        let (box_tx, box_rx) = mpsc::channel::<Mailbox>();
        let (peer_tx, peer_rx) = mpsc::channel::<Mailbox>();
        box_rxs.push(box_rx);
        peer_txs.push(peer_tx);
        handles.push(thread::spawn(move || {
            let mut driver = start_driver(kind, 16);
            box_tx
                .send(driver.mailbox().expect("mailbox"))
                .expect("box");
            let next_peer = driver.peer(peer_rx.recv().expect("next mailbox"));
            // The token can come round before its own post completes here.
            let mut inbox = Vec::new();
            if node_idx == 0 {
                let sent = post_keeping(&mut driver, next_peer, 1, &mut inbox);
                assert_eq!(sent, Ok(0));
            }
            for _ in 0..LAPS {
                let token = match inbox.pop() {
                    Some(token) => token,
                    None => take_messages(&mut driver, 1)[0],
                };
                assert!(inbox.is_empty(), "more than one token");
                if token < TOTAL_HOPS {
                    let sent = post_keeping(&mut driver, next_peer, token + 1, &mut inbox);
                    assert_eq!(sent, Ok(0));
                } else {
                    assert_eq!(node_idx, 0);
                    assert_eq!(token, TOTAL_HOPS);
                }
            }
            assert!(driver.close(next_peer.fd()));
        }));
    }

    let mut mailboxes: Vec<Option<Mailbox>> = box_rxs
        .into_iter()
        .map(|rx| Some(rx.recv().expect("mailbox")))
        .collect();
    for (node_idx, peer_tx) in peer_txs.into_iter().enumerate() {
        let next_idx = (node_idx + 1) % NODES;
        let target_box = mailboxes[next_idx].take().expect("unique mailbox");
        peer_tx.send(target_box).expect("send next mailbox");
    }
    for handle in handles {
        handle.join().expect("ring node");
    }
}

#[test]
fn ring_of_drivers_passes_tokens_cleanly() {
    for kind in available_kinds() {
        run_token_ring(kind);
    }
}

#[test]
fn mixed_backends_and_self_post_matrix() {
    let kinds = available_kinds();
    for &sender_kind in &kinds {
        for &target_kind in &kinds {
            let mut sender = start_driver(sender_kind, 16);
            let mut target = start_driver(target_kind, 16);
            let peer = sender.peer(target.mailbox().expect("mailbox"));
            let expect_ring = target_kind != DriverKind::Epoll;
            assert_eq!(peer.is_ring(), expect_ring);
            let result = post_sync(&mut sender, peer, 0xdead_beef_cafe_0001);
            if sender_kind == DriverKind::Epoll && expect_ring {
                assert_eq!(result, Err(Errno::OPNOTSUPP));
            } else {
                assert_eq!(result, Ok(0), "{sender_kind:?} -> {target_kind:?}");
                assert_eq!(take_messages(&mut target, 1), [0xdead_beef_cafe_0001]);
            }
            assert!(sender.close(peer.fd()));
        }
    }

    for kind in kinds {
        let mut driver = start_driver(kind, 16);
        let timer = driver
            .timeout(Duration::from_secs(30))
            .expect("live timeout");
        let self_mailbox = driver.mailbox().expect("self mailbox");
        let self_peer = driver.peer(self_mailbox);
        let edge_values = [0u64, 1, timer.to_user_data(), u64::MAX - 1, u64::MAX];
        for &value in &edge_values {
            driver.post(self_peer, value).expect("self post");
        }
        let mut received = Vec::new();
        let mut posts_done = 0usize;
        let started = Instant::now();
        while received.len() < edge_values.len() || posts_done < edge_values.len() {
            assert!(
                started.elapsed() < DEADLINE,
                "self-post stalled on {kind:?}"
            );
            let completion = pump(&mut driver).expect("self-post completion");
            match completion.kind {
                Kind::Post => {
                    assert_eq!(completion.result, Ok(0));
                    posts_done += 1;
                }
                Kind::Msg => received.push(completion.value().expect("msg value")),
                other => panic!("unexpected completion {other:?}"),
            }
        }
        assert_eq!(received, edge_values);
        assert!(driver.is_live(timer));
        assert!(driver.cancel(timer));
        assert!(driver.close(self_peer.fd()));
    }
}

fn check_pipe_backpressure(sender_kind: DriverKind) {
    let (drain_tx, drain_rx) = mpsc::channel::<usize>();
    let (resumed_tx, resumed_rx) = mpsc::channel::<()>();
    let (box_tx, box_rx) = mpsc::channel::<Mailbox>();

    let receiver = thread::spawn(move || {
        let mut driver = start_driver(DriverKind::Epoll, 32);
        box_tx
            .send(driver.mailbox().expect("mailbox"))
            .expect("box");
        let first_batch = drain_rx.recv().expect("first batch count");
        let mut all_values = take_messages(&mut driver, first_batch);
        resumed_tx.send(()).expect("notify drained");
        let second_batch = drain_rx.recv().expect("second batch count");
        all_values.extend(take_messages(&mut driver, second_batch));
        all_values
    });

    let mut sender = start_driver(sender_kind, 32);
    let peer = sender.peer(box_rx.recv().expect("mailbox"));
    assert!(!peer.is_ring());

    let mut sent_first = 0u64;
    let mut hit_eagain = false;
    for _ in 0..32_768 {
        match post_sync(&mut sender, peer, sent_first) {
            Ok(0) => sent_first += 1,
            Err(Errno::AGAIN) => {
                hit_eagain = true;
                break;
            }
            other => panic!("unexpected result on full pipe: {other:?}"),
        }
    }
    assert!(hit_eagain, "pipe never reported EAGAIN after {sent_first}");
    assert!(
        sent_first >= 512,
        "pipe capacity unexpectedly tiny: {sent_first}"
    );

    drain_tx
        .send(sent_first as usize)
        .expect("tell target to drain");
    resumed_rx.recv_timeout(DEADLINE).expect("target drained");

    const RECOVERY_COUNT: u64 = 2000;
    for offset in 0..RECOVERY_COUNT {
        post_with_retry(&mut sender, peer, sent_first + offset);
    }
    drain_tx
        .send(RECOVERY_COUNT as usize)
        .expect("tell target second batch");

    let all_values = receiver.join().expect("receiver");
    let total = sent_first + RECOVERY_COUNT;
    assert_eq!(all_values.len() as u64, total);
    for (idx, &value) in all_values.iter().enumerate() {
        assert_eq!(value, idx as u64, "mismatch at {idx}");
    }
    assert!(sender.close(peer.fd()));
}

#[test]
fn pipe_backpressure_eagain_and_recovery() {
    for kind in available_kinds() {
        check_pipe_backpressure(kind);
    }
}

fn check_waker_sleep_and_drop(mut driver: Io, waker: stein_io::Waker) {
    let done_flag = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let sleeper_waker = waker.clone();
    let done_copy = Arc::clone(&done_flag);
    let sleeper = thread::spawn(move || {
        ready_rx.recv().expect("ready");
        thread::sleep(Duration::from_millis(30));
        done_copy.store(true, Ordering::Release);
        sleeper_waker.wake();
    });
    ready_tx.send(()).expect("signal sleeper");
    let wake_start = Instant::now();
    while !done_flag.load(Ordering::Acquire) {
        driver
            .tick(Some(Duration::from_secs(5)))
            .expect("sleep tick");
        while let Some(completion) = driver.next_completion() {
            assert_eq!(completion.kind, Kind::Wake);
            assert_eq!(completion.result, Ok(0));
        }
        assert!(
            wake_start.elapsed() < DEADLINE,
            "sleeping driver missed wake"
        );
    }
    sleeper.join().expect("sleeper");

    drop(driver);
    let mut post_drop = Vec::new();
    for _ in 0..4 {
        let orphan = waker.clone();
        post_drop.push(thread::spawn(move || {
            for _ in 0..200 {
                orphan.wake();
            }
        }));
    }
    for handle in post_drop {
        handle.join().expect("orphan waker thread");
    }
}

fn check_waker_stress(kind: DriverKind) {
    const PRODUCERS: usize = 8;
    const ITEMS_PER_PRODUCER: usize = 500;
    const TOTAL_ITEMS: usize = PRODUCERS * ITEMS_PER_PRODUCER;

    let mut driver = start_driver(kind, 16);
    let waker = driver.waker().expect("waker");
    // Many wakes before tick collapse into one Kind::Wake.
    for _ in 0..100 {
        waker.wake();
    }
    let first = pump(&mut driver).expect("coalesced wake");
    assert_eq!(
        (first.kind, first.result, first.more),
        (Kind::Wake, Ok(0), true)
    );
    driver
        .tick(Some(Duration::from_millis(20)))
        .expect("post-coalesce tick");
    assert!(driver.next_completion().is_none(), "extra coalesced wake");

    // Each producer waits until a wake made the consumer look at its item, so one lost
    // wake stops it for good.
    let made: Arc<[AtomicUsize; PRODUCERS]> = Arc::default();
    let seen: Arc<[AtomicUsize; PRODUCERS]> = Arc::default();
    let gave_up = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(PRODUCERS + 1));
    let mut threads = Vec::with_capacity(PRODUCERS);
    for lane in 0..PRODUCERS {
        let producer_waker = waker.clone();
        let (made, seen) = (Arc::clone(&made), Arc::clone(&seen));
        let gave_up = Arc::clone(&gave_up);
        let start_barrier = Arc::clone(&barrier);
        threads.push(thread::spawn(move || {
            start_barrier.wait();
            for item in 1..=ITEMS_PER_PRODUCER {
                made[lane].store(item, Ordering::Release);
                producer_waker.wake();
                while seen[lane].load(Ordering::Acquire) < item {
                    if gave_up.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::yield_now();
                }
            }
        }));
    }

    barrier.wait();
    let mut total_seen = 0;
    let mut last_wake = Instant::now();
    while total_seen < TOTAL_ITEMS {
        driver.tick(Some(DEADLINE)).expect("consumer tick");
        let mut woken = false;
        while let Some(completion) = driver.next_completion() {
            assert_eq!(completion.kind, Kind::Wake);
            assert_eq!(completion.result, Ok(0));
            woken = true;
        }
        if !woken {
            // A tick may return with nothing, but not for this long.
            if last_wake.elapsed() < DEADLINE {
                continue;
            }
            gave_up.store(true, Ordering::Relaxed);
            panic!("{kind:?} lost a wake at {total_seen}/{TOTAL_ITEMS}");
        }
        last_wake = Instant::now();
        total_seen = 0;
        for (made, seen) in made.iter().zip(seen.iter()) {
            let item = made.load(Ordering::Acquire);
            seen.store(item, Ordering::Release);
            total_seen += item;
        }
    }
    for handle in threads {
        handle.join().expect("producer thread");
    }
    check_waker_sleep_and_drop(driver, waker);
}

#[test]
fn waker_coalescing_clones_sleeping_and_dropped_driver() {
    for kind in available_kinds() {
        check_waker_stress(kind);
    }
}

fn hold_fds_below(target_fd: RawFd) -> Vec<OwnedFd> {
    let mut held = Vec::new();
    loop {
        let file = rustix::fs::open("/dev/null", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
            .expect("open /dev/null");
        if file.as_raw_fd() >= target_fd {
            return held;
        }
        held.push(file);
    }
}

fn try_reuse_peer_fd(sender_kind: DriverKind, target_kind: DriverKind) -> bool {
    let mut sender = start_driver(sender_kind, 16);
    let mut target_one = start_driver(target_kind, 16);
    let mut target_two = start_driver(target_kind, 16);
    drop(target_two.mailbox().expect("warm target two"));

    let old_peer = sender.peer(target_one.mailbox().expect("mailbox one"));
    let old_fd = old_peer.fd();
    assert!(sender.close(old_fd));
    assert!(!sender.close(old_fd));
    sender.tick(Some(Duration::ZERO)).expect("flush close");
    while sender.next_completion().is_some() {}

    let _held = hold_fds_below(old_fd);
    let new_peer = sender.peer(target_two.mailbox().expect("mailbox two"));
    if new_peer.fd() != old_fd {
        return false;
    }
    assert_ne!(
        old_peer, new_peer,
        "reused fd must have distinct peer stamp"
    );
    let stale_err = sender.post(old_peer, 0x1111);
    assert!(
        matches!(stale_err, Err(IoError::Kernel(Errno::BADF))),
        "stale peer posted after fd reuse: {stale_err:?}"
    );
    let expected_ok = !(sender_kind == DriverKind::Epoll && new_peer.is_ring());
    let post_res = post_sync(&mut sender, new_peer, 0x2222);
    if expected_ok {
        assert_eq!(post_res, Ok(0));
        assert_eq!(take_messages(&mut target_two, 1), [0x2222]);
    } else {
        assert_eq!(post_res, Err(Errno::OPNOTSUPP));
    }
    target_one
        .tick(Some(Duration::from_millis(10)))
        .expect("check target one");
    assert!(target_one.next_completion().is_none());
    assert!(sender.close(new_peer.fd()));
    true
}

#[test]
fn closed_peer_and_fd_reuse_stamp_reject_stale_posts() {
    let kinds = available_kinds();
    for &sender_kind in &kinds {
        for &target_kind in &kinds {
            let verified = (0..25).any(|_| try_reuse_peer_fd(sender_kind, target_kind));
            assert!(
                verified,
                "could not observe fd reuse for {sender_kind:?} -> {target_kind:?}"
            );
        }
    }
}

#[test]
fn post_to_dropped_target_driver_both_backends() {
    let kinds = available_kinds();
    for &sender_kind in &kinds {
        for &target_kind in &kinds {
            let (box_tx, box_rx) = mpsc::channel::<Mailbox>();
            let target_thread = thread::spawn(move || {
                let mut target = start_driver(target_kind, 16);
                box_tx
                    .send(target.mailbox().expect("mailbox"))
                    .expect("box");
                drop(target);
            });
            let mailbox = box_rx.recv().expect("mailbox");
            target_thread.join().expect("target dropped");

            let mut sender = start_driver(sender_kind, 16);
            let peer = sender.peer(mailbox);
            for value in 0..8u64 {
                let result = post_sync(&mut sender, peer, value);
                if !peer.is_ring() {
                    assert_eq!(
                        result,
                        Err(Errno::PIPE),
                        "{sender_kind:?} -> dropped {target_kind:?}"
                    );
                } else if sender_kind == DriverKind::Epoll {
                    assert_eq!(result, Err(Errno::OPNOTSUPP));
                } else {
                    assert_eq!(result, Ok(0), "{sender_kind:?} -> dropped {target_kind:?}");
                }
            }
            assert!(sender.close(peer.fd()));
        }
    }
}

fn check_chained_ring_post(sender: &mut Io) {
    let mut ring_target = start_driver(DriverKind::Uring, 16);
    let ring_peer = sender.peer(ring_target.mailbox().expect("ring mailbox"));

    let (gate_read, gate_write) = sender.pipe().expect("gate pipe");
    sender.chain();
    let head = sender.ready(gate_read, false).expect("gate ready");
    let chained_post = sender.post(ring_peer, 111).expect("chained ring post");
    sender.flush().expect("flush chain");

    ring_target
        .tick(Some(Duration::from_millis(30)))
        .expect("check gated");
    assert!(
        ring_target.next_completion().is_none(),
        "chained ring post fired before gate opened"
    );
    rustix::io::write(sender.fd(gate_write).expect("gate write"), b"x").expect("open gate");
    assert_eq!(take_messages(&mut ring_target, 1), [111]);
    let (mut seen_head, mut seen_post) = (false, false);
    while !seen_head || !seen_post {
        let completion = pump(sender).expect("sender chain completion");
        if completion.op == head {
            assert!(completion.result.is_ok());
            seen_head = true;
        } else if completion.op == chained_post {
            assert_eq!(completion.result, Ok(0));
            seen_post = true;
        }
    }

    // Failed chain head cancels chained ring post.
    sender.chain();
    let bad_sync = sender.sync(unused_fd(), true).expect("bad sync");
    let canceled_post = sender.post(ring_peer, 222).expect("chained post");
    let (mut saw_sync, mut saw_cancel) = (false, false);
    while !saw_sync || !saw_cancel {
        let completion = pump(sender).expect("failed chain completion");
        if completion.op == bad_sync {
            assert_eq!(completion.result, Err(Errno::BADF));
            saw_sync = true;
        } else if completion.op == canceled_post {
            assert_eq!(completion.result, Err(Errno::CANCELED));
            saw_cancel = true;
        }
    }
    ring_target
        .tick(Some(Duration::from_millis(20)))
        .expect("check no canceled msg");
    assert!(ring_target.next_completion().is_none());
    assert!(sender.close(ring_peer.fd()));
}

fn check_chained_pipe_and_closed_peer_post(sender: &mut Io) {
    let mut epoll_target = start_driver(DriverKind::Epoll, 16);
    let pipe_peer = sender.peer(epoll_target.mailbox().expect("epoll mailbox"));
    let (block_read, _block_write) = sender.pipe().expect("blocking pipe");
    sender.chain();
    let _blocked_head = sender.ready(block_read, false).expect("blocked head");
    let inline_post = sender.post(pipe_peer, 333).expect("inline pipe post");
    let free_timer = sender
        .timeout(Duration::from_millis(1))
        .expect("post-chain timeout");
    assert_eq!(take_messages(&mut epoll_target, 1), [333]);
    let (mut saw_inline, mut saw_timer) = (false, false);
    while !saw_inline || !saw_timer {
        let completion = pump(sender).expect("inline post / timer completion");
        if completion.op == inline_post {
            assert_eq!(completion.result, Ok(0));
            saw_inline = true;
        } else if completion.op == free_timer {
            assert_eq!(completion.result, Ok(0));
            saw_timer = true;
        }
    }

    // Posting to a closed peer inside an open chain also breaks the chain.
    assert!(sender.close(pipe_peer.fd()));
    let (block_read_two, _block_write_two) = sender.pipe().expect("blocking pipe 2");
    sender.chain();
    let _blocked_two = sender.ready(block_read_two, false).expect("blocked head 2");
    assert!(matches!(
        sender.post(pipe_peer, 444),
        Err(IoError::Kernel(Errno::BADF))
    ));
    let free_timer_two = sender
        .timeout(Duration::from_millis(1))
        .expect("timeout after closed peer");
    loop {
        let completion = pump(sender).expect("timer after broken chain");
        if completion.op == free_timer_two {
            assert_eq!(completion.result, Ok(0));
            break;
        }
    }
}

#[test]
fn post_inside_open_chain_ring_and_pipe() {
    if !available_kinds().contains(&DriverKind::Uring) {
        return;
    }
    let mut sender = start_driver(DriverKind::Uring, 16);
    check_chained_ring_post(&mut sender);
    check_chained_pipe_and_closed_peer_post(&mut sender);
}

#[test]
fn close_ring_peer_while_posts_in_flight_stress() {
    let ring_kinds: Vec<DriverKind> = available_kinds()
        .into_iter()
        .filter(|&kind| kind != DriverKind::Epoll)
        .collect();
    if ring_kinds.is_empty() {
        return;
    }

    for kind in ring_kinds {
        let (box_tx, box_rx) = mpsc::channel::<Mailbox>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let receiver = thread::spawn(move || {
            let mut target = start_driver(kind, 64);
            if kind == DriverKind::SingleIssuer {
                assert_ne!(target.ring_flags(), RingFlags::None);
            }
            box_tx
                .send(target.mailbox().expect("mailbox"))
                .expect("box");
            let mut count = 0usize;
            while stop_rx.try_recv().is_err() {
                target
                    .tick(Some(Duration::from_millis(5)))
                    .expect("target tick");
                while let Some(completion) = target.next_completion() {
                    if completion.kind == Kind::Msg {
                        count += 1;
                    }
                }
            }
            target
                .tick(Some(Duration::from_millis(20)))
                .expect("final target tick");
            while let Some(completion) = target.next_completion() {
                if completion.kind == Kind::Msg {
                    count += 1;
                }
            }
            count
        });

        let base_box = box_rx.recv().expect("base mailbox");
        let mut sender = start_driver(kind, 64);
        let mut target_base = start_driver(kind, 32);

        for round in 0..80u64 {
            let peer = sender.peer(target_base.mailbox().expect("round mailbox"));
            let (gate_read, gate_write) = sender.pipe().expect("gate");
            sender.chain();
            let head = sender.ready(gate_read, false).expect("gate");
            let _chained = sender.post(peer, round).expect("chained post");
            sender.flush().expect("flush");
            assert!(sender.close(peer.fd()));
            rustix::io::write(sender.fd(gate_write).expect("gate write"), b"g")
                .expect("write gate");
            loop {
                let completion = pump(&mut sender).expect("head completion");
                if completion.op == head {
                    break;
                }
            }
            assert!(sender.close(gate_read));
            assert!(sender.close(gate_write));
            let received = take_messages(&mut target_base, 1);
            assert_eq!(received, [round]);
        }

        // A post that went out before the close still arrives, at a target on another thread.
        let remote_peer = sender.peer(base_box);
        let _unchained = sender.post(remote_peer, 777).expect("unchained post");
        sender.flush().expect("flush");
        assert!(sender.close(remote_peer.fd()));
        sender
            .tick(Some(Duration::from_millis(10)))
            .expect("settle close");
        while sender.next_completion().is_some() {}

        stop_tx.send(()).expect("stop receiver");
        assert_eq!(receiver.join().expect("receiver"), 1, "{kind:?}");
    }
}

#[test]
fn waker_and_mailbox_signal_driver_as_fd() {
    use rustix::event::{PollFd, PollFlags, poll};

    for kind in available_kinds() {
        let mut driver = start_driver(kind, 16);
        let waker = driver.waker().expect("waker");
        driver.flush().expect("flush waker");

        let waker_clone = waker.clone();
        let wake_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            waker_clone.wake();
        });
        {
            let driver_fd = driver.as_fd();
            let mut poll_fds = [PollFd::new(&driver_fd, PollFlags::IN)];
            let timeout = rustix::time::Timespec {
                tv_sec: 2,
                tv_nsec: 0,
            };
            let ready = poll(&mut poll_fds, Some(&timeout)).expect("poll driver fd");
            assert_eq!(ready, 1, "{kind:?} driver fd never became readable on wake");
        }
        wake_thread.join().expect("wake thread");
        let completion = pump(&mut driver).expect("wake completion");
        assert_eq!((completion.kind, completion.result), (Kind::Wake, Ok(0)));
    }
}
