//! `stat_opened`, batched close, and `pending`.

use super::*;
use std::os::unix::net::UnixStream;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    Epoll,
    /// Plain ring, closes synchronously.
    Ring,
    /// `SINGLE_ISSUER` and `DEFER_TASKRUN`.
    Core,
}

const BUFS: usize = 16;

fn start(how: Start, ops: usize) -> Io {
    let store = Storage::new(ops, BUFS);
    let io = match how {
        Start::Epoll => Io::with_backend(store, 512, Backend::READINESS),
        Start::Ring => Io::with_backend(store, 512, Backend::Uring),
        Start::Core => Io::single_issuer(store, 512),
    }
    .expect("driver");
    if how == Start::Core {
        assert_eq!(io.ring_flags(), RingFlags::Deferred, "not a deferred ring");
    }
    io
}

fn starts() -> Vec<Start> {
    let mut v = vec![Start::Epoll];
    if backends().contains(&Backend::Uring) {
        v.extend([Start::Ring, Start::Core]);
    }
    v
}

fn scratch(name: &str, how: Start, content: &[u8]) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "stein-io-turn-{}-{name}-{how:?}",
        std::process::id()
    ));
    std::fs::write(&p, content).expect("write scratch");
    p
}

fn free(io: &Io) -> usize {
    io.available()
}

/// Pipe with a driver-owned write end. Nonblocking read end detects its close.
struct Tell {
    w: RawFd,
    r: OwnedFd,
}

impl Tell {
    fn new(io: &mut Io) -> Tell {
        let (r, w) = crate::queue::fds::pipe(true).expect("pipe");
        Tell { w: io.own(w), r }
    }

    fn closed(&self) -> bool {
        let mut b = [0u8; 1];
        match rustix::io::read(&self.r, &mut b) {
            Ok(0) => true,
            Err(Errno::AGAIN) => false,
            other => panic!("the pipe read {other:?}"),
        }
    }
}

fn turn(io: &mut Io) {
    io.tick(Some(Duration::ZERO)).expect("tick");
}

#[test]
fn a_stat_rides_its_open() {
    for how in starts() {
        let p = scratch("ride", how, b"seven b");
        let mut io = start(how, 8);
        let before = free(&io);
        let open = io.open(&path_bytes(&p)).expect("open");
        let stat = io.stat_opened(open).expect("stat");
        // On epoll both already landed.
        assert_eq!(io.in_flight(), 2 * usize::from(how != Start::Epoll));

        let c = pump(&mut io).expect("open completion");
        assert_eq!((c.op, c.kind), (open, Kind::Open), "{how:?}");
        let fd = c.result.expect("the open failed") as RawFd;
        // No tick between.
        let c = io.next_completion().expect("the stat came with the open");
        assert_eq!((c.op, c.kind), (stat, Kind::Stat), "{how:?}");
        assert_eq!(c.result, Ok(crate::file::META_LEN));
        let b = c.buf.expect("a stat delivers a buffer");
        let m = crate::file::meta(io.filled(&b)).expect("meta");
        assert!(m.is_regular());
        assert_eq!(m.size, 7);
        assert!(m.mtime_sec > 0);
        io.release(b);

        assert!(io.close(fd));
        turn(&mut io);
        assert_eq!(io.in_flight(), 0, "{how:?}");
        assert_eq!(free(&io), before, "{how:?} leaked a buffer");
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn a_stat_of_a_directory_says_so() {
    for how in starts() {
        let mut io = start(how, 8);
        let open = io.open(&path_bytes(&std::env::temp_dir())).expect("open");
        let stat = io.stat_opened(open).expect("stat");
        let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;
        let c = io.next_completion().expect("stat");
        assert_eq!(c.op, stat);
        let b = c.buf.expect("buffer");
        assert!(crate::file::meta(io.filled(&b)).expect("meta").is_dir());
        io.release(b);
        assert!(io.close(fd));
    }
}

#[test]
fn a_failed_open_fails_its_stat_the_same_way() {
    for how in starts() {
        let mut io = start(how, 8);
        let before = free(&io);
        let open = io.open(b"/definitely/not/here").expect("open");
        let stat = io.stat_opened(open).expect("stat");
        let c = pump(&mut io).expect("open completion");
        assert_eq!((c.op, c.result), (open, Err(Errno::NOENT)), "{how:?}");
        let c = io.next_completion().expect("the stat came with the open");
        assert_eq!((c.op, c.result), (stat, Err(Errno::NOENT)), "{how:?}");
        assert!(c.buf.is_none());
        assert_eq!(io.in_flight(), 0);
        assert_eq!(free(&io), before, "{how:?} leaked a buffer");
    }
}

#[test]
fn a_stat_is_of_the_file_the_open_got() {
    for how in [Start::Ring, Start::Core] {
        if !starts().contains(&how) {
            continue;
        }
        let p = scratch("swap", how, b"old");
        let next = scratch("swap-next", how, b"the new one");
        let mut io = start(how, 8);
        let open = io.open(&path_bytes(&p)).expect("open");
        io.stat_opened(open).expect("stat");
        // Swap the name before submission.
        std::fs::rename(&next, &p).expect("rename");
        let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;
        let c = io.next_completion().expect("stat");
        let b = c.buf.expect("buffer");
        assert_eq!(crate::file::meta(io.filled(&b)).expect("meta").size, 11);
        io.release(b);
        io.read_at(fd, 0).expect("read");
        let c = pump(&mut io).expect("read");
        let b = c.buf.expect("buffer");
        assert_eq!(io.filled(&b), b"the new one");
        io.release(b);
        assert!(io.close(fd));
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn a_stat_asked_after_the_open_landed_is_answered_at_once() {
    for how in starts() {
        let p = scratch("late", how, b"12345");
        let mut io = start(how, 8);
        // Prime the negative dentry so the next open fails inline.
        io.open(b"/definitely/not/here").expect("open");
        pump(&mut io).expect("open completion");
        let open = io.open(&path_bytes(&p)).expect("open");
        let gone = io.open(b"/definitely/not/here").expect("open");
        turn(&mut io);
        let landed = |id| io.ops.is_retired(id);
        assert!(landed(open) && landed(gone), "{how:?}");
        let stat = io.stat_opened(open).expect("stat");
        let none = io.stat_opened(gone).expect("stat");
        let mut got: Vec<Completion> = (0..4)
            .map(|_| io.next_completion().expect("four completions, no tick"))
            .collect();
        let mut of = |id| {
            let i = got.iter().position(|c| c.op == id).expect("its completion");
            got.swap_remove(i)
        };
        let b = of(stat).buf.expect("buffer");
        let size = crate::file::meta(io.filled(&b)).expect("meta").size;
        io.release(b);
        assert_eq!(size, 5, "{how:?}");
        assert_eq!(of(none).result, Err(Errno::NOENT), "{how:?}");
        assert!(io.close(of(open).result.expect("opens") as RawFd));
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn only_an_open_can_be_waited_for_and_only_once() {
    for how in starts() {
        let p = scratch("once", how, b"x");
        let mut io = start(how, 8);
        let before = free(&io);
        let timer = io.timeout(Duration::from_secs(60)).expect("timer");
        assert!(matches!(io.stat_opened(timer), Err(IoError::NotOpening)));
        assert!(io.cancel(timer));
        assert!(matches!(io.stat_opened(timer), Err(IoError::NotOpening)));

        let open = io.open(&path_bytes(&p)).expect("open");
        io.stat_opened(open).expect("stat");
        assert!(matches!(io.stat_opened(open), Err(IoError::NotOpening)));
        let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;
        let c = io.next_completion().expect("stat");
        io.release(c.buf.expect("buffer"));
        assert!(io.close(fd));
        // Reap the cancelled timer on a ring.
        io.tick(Some(Duration::from_millis(20))).expect("tick");
        assert_eq!(free(&io), before, "{how:?} leaked a buffer");
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn a_full_table_refuses_the_stat_and_keeps_no_buffer() {
    for how in starts() {
        let p = scratch("full", how, b"x");
        let mut io = start(how, 1);
        let open = io.open(&path_bytes(&p)).expect("open");
        let held = free(&io);
        assert!(matches!(io.stat_opened(open), Err(IoError::OpsFull)));
        assert_eq!(free(&io), held, "{how:?} kept the stat's buffer");
        let fd = pump(&mut io).expect("open").result.expect("opens") as RawFd;
        assert!(io.close(fd));
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn a_cancelled_stat_never_reports_and_frees_its_buffer_at_once() {
    for how in [Start::Ring, Start::Core] {
        if !starts().contains(&how) {
            continue;
        }
        let p = scratch("nostat", how, b"x");
        let mut io = start(how, 8);
        let open = io.open(&path_bytes(&p)).expect("open");
        let held = free(&io);
        let stat = io.stat_opened(open).expect("stat");
        assert_eq!(free(&io), held - 1);
        assert!(io.cancel(stat));
        // No entry, freed at once.
        assert_eq!(free(&io), held, "{how:?}");
        assert!(!io.cancel(stat));
        let c = pump(&mut io).expect("open completion");
        assert_eq!(c.op, open);
        let fd = c.result.expect("opens") as RawFd;
        assert!(
            io.next_completion().is_none(),
            "{how:?} a cancelled stat reported"
        );
        assert!(io.close(fd));
        turn(&mut io);
        assert_eq!(io.in_flight(), 0);
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn a_cancelled_open_ends_its_stat() {
    for how in [Start::Ring, Start::Core] {
        if !starts().contains(&how) {
            continue;
        }
        let p = scratch("noopen", how, b"x");
        let mut io = start(how, 8);
        let before = free(&io);
        let open = io.open(&path_bytes(&p)).expect("open");
        let stat = io.stat_opened(open).expect("stat");
        assert!(io.cancel(open));
        let c = io.next_completion().expect("the stat was told");
        assert_eq!((c.op, c.result), (stat, Err(Errno::CANCELED)), "{how:?}");
        // The open still lands and its fd is closed internally.
        for _ in 0..3 {
            io.tick(Some(Duration::from_millis(20))).expect("tick");
        }
        assert!(io.next_completion().is_none(), "{how:?}");
        assert_eq!(io.in_flight(), 0);
        assert_eq!(free(&io), before, "{how:?} leaked a buffer");
        let _ = std::fs::remove_file(&p);
    }
}

#[test]
fn a_closed_descriptor_is_closed_and_nothing_comes_back() {
    for how in starts() {
        let mut io = start(how, 8);
        let tell = Tell::new(&mut io);
        assert!(!tell.closed());
        assert!(io.close(tell.w));
        assert!(!io.close(tell.w), "{how:?} closed twice");
        assert!(io.fd(tell.w).is_none(), "{how:?} still the driver's");
        // Core batches the close, the others closed synchronously.
        assert_eq!(tell.closed(), how != Start::Core, "{how:?}");
        turn(&mut io);
        assert!(tell.closed(), "{how:?} never closed");
        assert!(io.next_completion().is_none(), "{how:?} a close reported");
        assert_eq!(io.in_flight(), 0);
        assert_eq!(io.q.in_flight(), 0, "{how:?} a close still in the queue");
    }
}

#[test]
fn closing_with_operations_in_flight_cancels_them_first() {
    for how in starts() {
        let (l, addr) = listener();
        let mut io = start(how, 8);
        let before = free(&io);
        io.connect(addr).expect("connect");
        let fd = pump(&mut io).expect("connect").fd;
        let mut peer = l.accept().expect("accept").0;
        peer.set_read_timeout(Some(LIMIT)).expect("timeout");
        let recv = io.recv(fd, true).expect("recv");
        turn(&mut io);
        assert!(io.close(fd));
        assert!(!io.is_live(recv), "{how:?}");
        for _ in 0..3 {
            io.tick(Some(Duration::from_millis(20))).expect("tick");
        }
        assert!(
            io.next_completion().is_none(),
            "{how:?} a cancelled op reported"
        );
        let mut b = [0u8; 8];
        assert_eq!(peer.read(&mut b).expect("read"), 0, "{how:?}");
        assert_eq!(io.in_flight(), 0, "{how:?}");
        assert_eq!(free(&io), before, "{how:?} leaked a buffer");
    }
}

/// Closes past the queue's room fall back to a plain close, once the batch before them is
/// submitted.
#[test]
fn closes_past_what_is_remembered_are_made_at_once() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 4);
    let room = io.q.room();
    let tells: Vec<Tell> = (0..room + 3).map(|_| Tell::new(&mut io)).collect();
    for t in &tells {
        assert!(io.close(t.w));
    }
    let past = &tells[room..];
    assert!(
        past.iter().all(Tell::closed),
        "what did not fit was not closed by the call"
    );
    turn(&mut io);
    assert!(tells.iter().all(Tell::closed));
    assert!(io.next_completion().is_none());
    assert_eq!(io.q.in_flight(), 0);
}

/// More closes than the SQ holds.
#[test]
fn many_closes_in_one_turn_all_close() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 64);
    let tells: Vec<Tell> = (0..40).map(|_| Tell::new(&mut io)).collect();
    for round in 0..3 {
        for t in &tells[round * 10..round * 10 + 10] {
            assert!(io.close(t.w));
        }
        turn(&mut io);
    }
    for t in &tells[30..] {
        assert!(io.close(t.w));
    }
    turn(&mut io);
    assert!(tells.iter().all(Tell::closed));
    assert!(io.next_completion().is_none());
}

/// The kernel refuses to close a ring fd via a ring, so a ring peer closes in the call.
#[test]
fn a_descriptor_the_ring_refuses_is_closed_by_the_call() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut other = start(Start::Core, 8);
    let mut io = start(Start::Core, 8);
    let peer = io.peer(other.mailbox().expect("mailbox"));
    assert!(io.close(peer.fd()));
    assert_eq!(io.q.in_flight(), 0, "a ring peer went to the batch");
    turn(&mut io);
    assert!(io.next_completion().is_none());
}

#[test]
fn a_driver_that_goes_settles_its_closes() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    let never_sent = Tell::new(&mut io);
    assert!(io.close(never_sent.w));
    assert!(!never_sent.closed());
    drop(io);
    assert!(
        never_sent.closed(),
        "a queued close was lost with the driver"
    );

    let mut io = start(Start::Core, 8);
    let sent = Tell::new(&mut io);
    let queued = Tell::new(&mut io);
    assert!(io.close(sent.w));
    // Submitted, completion left unreaped.
    io.flush().expect("flush");
    assert!(sent.closed());
    assert!(io.close(queued.w));
    assert_eq!(io.q.in_flight(), 2);
    drop(io);
    assert!(queued.closed());
}

#[test]
fn a_plain_ring_and_the_readiness_backend_close_by_the_call() {
    for how in [Start::Epoll, Start::Ring] {
        if !starts().contains(&how) {
            continue;
        }
        let mut io = start(how, 8);
        let tell = Tell::new(&mut io);
        assert!(io.close(tell.w));
        assert!(tell.closed(), "{how:?}");
    }
}

#[test]
fn a_backend_that_cannot_tell_says_pending() {
    if starts().contains(&Start::Ring) {
        // Only a ring without the deferred-work flag cannot tell.
        let mut io = start(Start::Ring, 8);
        assert_eq!(io.pending(), io.ring_flags() == RingFlags::Plain);
    }
    // Epoll can only tell when nothing is in flight.
    let mut io = start(Start::Epoll, 8);
    assert!(!io.pending());
    let timer = io.timeout(Duration::from_secs(60)).expect("timer");
    assert!(io.pending());
    assert!(io.cancel(timer));
}

#[test]
fn an_idle_ring_has_nothing_pending() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    assert!(!io.pending());
    turn(&mut io);
    assert!(!io.pending());
}

#[test]
fn a_queued_submission_is_pending_until_it_is_submitted() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    let timer = io.timeout(Duration::from_secs(60)).expect("timer");
    assert!(io.pending(), "an entry waits to be submitted");
    turn(&mut io);
    assert!(!io.pending(), "an armed timer is not work");
    assert!(io.cancel(timer));
    assert!(io.pending(), "the cancel is an entry");
}

#[test]
fn a_completion_in_the_ring_or_in_hand_is_pending() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let p = scratch("ready", Start::Core, b"cached");
    let mut io = start(Start::Core, 8);
    io.open(&path_bytes(&p)).expect("open");
    // Completes inline, not reaped.
    io.flush().expect("flush");
    assert!(io.pending(), "a completion sits in the ring");
    turn(&mut io);
    assert!(io.pending(), "a completion waits to be taken");
    let fd = io.next_completion().expect("open").result.expect("opens") as RawFd;
    assert!(!io.pending());
    assert!(io.close(fd));
    let _ = std::fs::remove_file(&p);
}

/// Deferred task work shows only in the flag until an enter runs it.
#[test]
fn work_the_kernel_put_off_is_pending() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    let (r, w) = rustix::pipe::pipe().expect("pipe");
    let r = io.own(r);
    let read = io.read_stream(r).expect("read");
    turn(&mut io);
    assert!(!io.pending(), "a read that waits is not work");
    assert_eq!(rustix::io::write(&w, b"wake"), Ok(4));
    assert!(io.pending(), "the read's wake was put off and not seen");
    assert!(!io.q.ready(), "it was in the queue after all");
    let c = pump(&mut io).expect("read completion");
    assert_eq!((c.op, c.result), (read, Ok(4)));
    io.release(c.buf.expect("buffer"));
    assert!(!io.pending());
    drop(w);
}

/// `Core::doze` relies on this.
#[test]
fn a_wait_after_nothing_pending_returns_for_what_came_since() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    let (r, w) = rustix::pipe::pipe().expect("pipe");
    let r = io.own(r);
    io.read_stream(r).expect("read");
    turn(&mut io);
    for round in 0..50 {
        assert!(!io.pending(), "round {round}");
        // Arrives between `pending` and the wait.
        assert_eq!(rustix::io::write(&w, b"x"), Ok(1));
        let began = Instant::now();
        let n = io.tick(Some(LIMIT)).expect("tick");
        assert_eq!(n, 1, "round {round}");
        assert!(began.elapsed() < LIMIT / 2, "round {round} slept on it");
        let c = io.next_completion().expect("read completion");
        io.release(c.buf.expect("buffer"));
        io.read_stream(r).expect("read");
        turn(&mut io);
    }
}

/// A pause in a chain. The ring counts a timeout that ran out as failed unless asked not to,
/// see io_uring_prep_timeout(3).
#[test]
fn a_timeout_that_ran_out_lets_its_chain_go_on() {
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 4, size = 64);
        let (near, _far) = UnixStream::pair().expect("pair");
        near.set_nonblocking(true).expect("non blocking");
        let fd = io.own(near.into());
        io.chain();
        let pause = io.timeout(Duration::from_millis(2)).expect("timeout");
        let buf = io.alloc().expect("alloc");
        let send = io.send(fd, buf, 5).expect("send");
        let mut ended = [pump(&mut io), pump(&mut io)].map(|done| {
            let done = done.expect("a completion");
            (done.op, done.result)
        });
        // Epoll chains nothing, the send may be first.
        ended.sort_by_key(|end| end.0 != pause);
        assert_eq!(ended, [(pause, Ok(0)), (send, Ok(5))], "{back:?}");
    }
}

/// A chained parked close does not spin `pending()`, closes once its chain ends, and an
/// unchained parked close shows up in `pending()` and actually closes its fd on `tick()`.
#[test]
fn parked_close_pending_and_drains_on_tick() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    let chained_tell = Tell::new(&mut io);

    // Link a write on `chained_tell.w` behind a long timeout, then close while chained.
    io.chain();
    let gate = io.timeout(Duration::from_secs(10)).expect("timeout");
    let buf = io.alloc().expect("alloc");
    io.buf_mut(&buf)[..2].copy_from_slice(b"hi");
    let _write = io.write(chained_tell.w, buf, 2, POSITION).expect("write");
    io.flush().expect("flush chain");

    assert!(io.close(chained_tell.w));
    assert!(!chained_tell.closed(), "close must wait while chained");
    assert!(!io.parked.is_empty());

    // Submit and reap the cancel miss on the held write while parked close stays chained.
    io.flush().expect("flush cancel");
    turn(&mut io);
    assert!(!chained_tell.closed(), "still chained behind gate");
    assert!(!io.pending(), "chained parked close must not spin");

    // Cancel the gate so the chain ends, unparking and closing `chained_tell`.
    assert!(io.cancel(gate));
    let deadline = Instant::now() + LIMIT;
    while !chained_tell.closed() || io.q.in_flight() > 0 || io.pending() {
        assert!(Instant::now() < deadline, "chained close did not drain");
        io.tick(Some(Duration::from_millis(20))).expect("tick");
    }
    assert!(io.next_completion().is_none());
    assert!(io.parked.is_empty());
    assert!(chained_tell.closed(), "chained fd did not close");
    assert_eq!(io.q.in_flight(), 0);
    assert!(!io.pending());

    // White-box setup synthesizing an unchained close re-parked during harvest under submit pressure.
    let (read_end, write_end) = crate::queue::fds::pipe(true).expect("pipe");
    let raw_fd = write_end.as_raw_fd();
    let unchained_tell = Tell {
        w: raw_fd,
        r: read_end,
    };
    io.grow_fd_counts(raw_fd as usize + 1);
    io.parked.push((raw_fd, write_end, false));

    assert!(!unchained_tell.closed());
    assert!(io.pending(), "unchained parked close must be pending");
    turn(&mut io);
    assert!(io.parked.is_empty(), "parked close did not drain");
    assert!(unchained_tell.closed(), "unchained fd did not close");
    assert_eq!(io.q.in_flight(), 0);
    assert!(!io.pending());
}

/// A tick ends an open chain though completions not taken yet keep it from submitting.
#[test]
fn a_tick_with_completions_left_ends_the_chain() {
    for how in starts() {
        let mut io = start(how, 8);
        io.timeout(Duration::ZERO).expect("first");
        while io.done.is_empty() {
            io.tick(Some(Duration::from_millis(5))).expect("tick");
        }
        let (near, _far) = UnixStream::pair().expect("pair");
        let near = io.own(near.into());
        io.chain();
        let head = io.ready(near, false).expect("head");
        assert_eq!(io.tick(Some(Duration::ZERO)).expect("tick"), 1);
        let apart = io.timeout(Duration::from_millis(1)).expect("apart");
        while io.next_completion().is_some() {}
        turn(&mut io);
        assert!(io.stop(head));
        let mut ends = [None; 2];
        while ends.contains(&None) {
            let done = pump(&mut io).expect("completion");
            ends[usize::from(done.op == apart)] = Some(done.result);
        }
        let want = [Some(Err(Errno::CANCELED)), Some(Ok(0))];
        assert_eq!(ends, want, "{how:?}");
    }
}

/// A stop says `ECANCELED` also where it reaches a worker, whose call ends with `EINTR`.
#[test]
fn a_stopped_receive_in_a_worker_is_cancelled() {
    for how in starts() {
        let mut io = start(how, 8);
        let (near, _far) = UnixStream::pair().expect("pair");
        let near = io.own(near.into());
        for round in 0..30 {
            io.chain();
            let stat = io.stat(b"/proc/self/exe").expect("stat");
            let receive = io.recv(near, false).expect("receive");
            let first = pump(&mut io).expect("stat");
            assert_eq!(first.op, stat);
            first.result.expect("stat");
            if let Some(buf) = first.buf {
                io.release(buf);
            }
            turn(&mut io);
            assert!(io.stop(receive));
            let last = pump(&mut io).expect("receive");
            assert_eq!((last.op, last.result), (receive, Err(Errno::CANCELED)));
            assert!(last.buf.is_none(), "{how:?} round {round}");
        }
    }
}

/// A close that waits for a chain runs in the tick that ends the chain, not one later.
#[test]
fn a_close_runs_in_the_tick_that_ends_the_chain() {
    if !starts().contains(&Start::Core) {
        return;
    }
    let mut io = start(Start::Core, 8);
    let tell = Tell::new(&mut io);
    io.chain();
    io.timeout(Duration::from_millis(5)).expect("timeout");
    let buf = io.alloc().expect("alloc");
    io.write(tell.w, buf, 2, POSITION).expect("write");
    assert!(io.close(tell.w));
    assert!(!io.parked.is_empty(), "the close did not wait");
    let deadline = Instant::now() + LIMIT;
    while !io.parked.is_empty() {
        assert!(Instant::now() < deadline);
        io.tick(Some(Duration::from_millis(20))).expect("tick");
        while io.next_completion().is_some() {}
        assert!(!io.has_ready_parked_close(), "the close was left ready");
    }
}
