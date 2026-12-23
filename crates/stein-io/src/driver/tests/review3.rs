//! Regressions for the driver findings of the third unsafe review.

use super::*;
use crate::{Mode, OFlags};
use std::os::unix::net::UnixStream;

/// Tick until a completion is queued, without taking it.
fn queued(io: &mut Io) {
    let start = Instant::now();
    while io.done.is_empty() {
        assert!(start.elapsed() < LIMIT, "nothing completed");
        io.tick(Some(Duration::from_millis(10))).expect("tick");
    }
}

/// Reap queue completions directly until one for `user` comes, so the driver never sees it.
pub(super) fn intercept(io: &mut Io, user: u64) -> Cqe {
    let start = Instant::now();
    loop {
        let mut got = [Cqe::EMPTY; 16];
        let n = io.q.reap(&mut got);
        if let Some(c) = got[..n].iter().find(|c| c.user == user) {
            return *c;
        }
        assert!(start.elapsed() < LIMIT, "{user:#x} never completed");
        io.q.tick(Some(Duration::from_millis(10))).expect("tick");
    }
}

/// Fill every queue slot with a long timeout the driver ignores. Returns their keys.
pub(super) fn fill_queue(io: &mut Io) -> Vec<queue::Key> {
    let mut keys = Vec::new();
    let hour = queue::Op::Timeout {
        after: Duration::from_secs(3600),
    };
    // A close-tagged user, which the driver drops on completion.
    while let Ok(k) = io.q.push(hour, CLOSING | 1) {
        keys.push(k);
    }
    io.q.submit().expect("submit");
    keys
}

/// Cancel the filler timeouts and wait until their slots are free.
pub(super) fn empty_queue(io: &mut Io, keys: Vec<queue::Key>) {
    let n = keys.len();
    for k in keys {
        io.q.cancel(k);
    }
    let mut gone = 0;
    let start = Instant::now();
    while gone < n {
        assert!(start.elapsed() < LIMIT, "fillers never ended");
        io.q.tick(Some(Duration::from_millis(10))).expect("tick");
        let mut got = [Cqe::EMPTY; 64];
        let k = io.q.reap(&mut got);
        gone += got[..k].iter().filter(|c| c.user == CLOSING | 1).count();
    }
}

/// Finding 2, `adopt` gave an open its fd without counting it in `live_on`, so taking
/// the open's completion hid another op on that fd from `close`.
fn check_close_cancels_an_op_on_an_opened_fd(back: Backend) {
    let fifo = std::env::temp_dir().join(format!("stein-io-r3-{}-{back:?}", std::process::id()));
    let _ = std::fs::remove_file(&fifo);
    let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).expect("path");
    // SAFETY: a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "fifo");
    // A writer keeps the read waiting rather than at end of file.
    let writer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("writer");
    driver!(io, back, ops = 16, bufs = 32, size = 4096);
    let path = fifo.as_os_str().as_encoded_bytes();
    let open = io
        .open_with(CWD, path, OFlags::RDONLY, Mode::empty())
        .expect("open");
    queued(&mut io);
    let fd = io.op_fd(open).expect("an fd before the open is taken");
    let read = io.read_stream(fd).expect("read");
    while let Some(c) = io.next_completion() {
        if c.op == open {
            break;
        }
    }
    io.tick(Some(Duration::from_millis(20))).expect("tick");
    while io.next_completion().is_some() {}
    assert!(io.is_live(read), "{back:?} the read ended early");
    assert!(io.close(fd));
    let live = io.is_live(read);
    drop(writer);
    let _ = std::fs::remove_file(&fifo);
    assert!(!live, "{back:?} close left an op on the closed fd live");
}

/// Finding 3, a read at the position on a blocking pipe blocked the epoll loop, and
/// `Io::pipe` makes blocking pipes.
fn check_a_read_on_a_blocking_pipe_waits(back: Backend) {
    driver!(io, back, ops = 8, bufs = 8, size = 64);
    let (r, w) = io.pipe().expect("pipe");
    let read = io.read_stream(r).expect("read");
    io.tick(Some(Duration::from_millis(10))).expect("tick");
    assert!(io.is_live(read), "{back:?} the read ended on an empty pipe");
    let b = io.alloc().expect("buf");
    io.buf_mut(&b)[..3].copy_from_slice(b"abc");
    io.write(w, b, 3, POSITION).expect("write");
    let mut got = None;
    while got.is_none() {
        let c = pump(&mut io).expect("a completion");
        if c.op == read {
            got = Some(c);
        } else if let Some(b) = c.buf {
            io.release(b);
        }
    }
    let c = got.expect("read");
    assert_eq!(c.result, Ok(3), "{back:?}");
    let b = c.buf.expect("buffer");
    assert_eq!(io.filled(&b), b"abc");
    io.release(b);
}

/// Finding 4, a connect whose op could not be inserted kept its socket in `owned`, a
/// number the caller never saw, so it leaked until the driver dropped.
fn check_a_refused_connect_closes_its_socket(back: Backend) {
    let (_l, addr) = listener();
    driver!(io, back, ops = 1, bufs = 4, size = 64);
    let _t = io.timeout(Duration::from_secs(60)).expect("timeout");
    let before = io.owned.iter().flatten().count();
    let r = io.connect(addr);
    assert!(matches!(r, Err(IoError::OpsFull)), "{back:?} {r:?}");
    let after = io.owned.iter().flatten().count();
    assert_eq!(after, before, "{back:?} the socket stayed owned");
}

/// Finding 4, `Peer` had public fields and a copy outlived its close, so a post wrote
/// eight bytes to whatever took the number next. Posts go only to adopted peers now.
#[test]
fn a_post_to_a_closed_peer_reaches_no_other_descriptor() {
    driver!(target, Backend::READINESS, ops = 4, bufs = 4, size = 64);
    driver!(io, Backend::READINESS, ops = 8, bufs = 4, size = 64);
    let p = io.peer(target.mailbox().expect("mailbox"));
    assert!(!p.is_ring());
    let fd = p.fd();
    assert!(io.close(fd));
    let (a, mut b) = UnixStream::pair().expect("pair");
    b.set_nonblocking(true).expect("nonblocking");
    // Lowest free number from `fd` up, so another thread's descriptor is never replaced.
    let dup = rustix::io::fcntl_dupfd_cloexec(&a, fd).expect("dup");
    let reused = dup.as_raw_fd() == fd;
    io.own(dup);
    let r = io.post(p, 7);
    assert!(
        matches!(r, Err(IoError::Kernel(Errno::BADF))),
        "a stale peer was posted to, {r:?}"
    );
    let mut got = [0u8; 8];
    let reached = b.read(&mut got).is_ok();
    assert!(!(reused && reached), "eight bytes reached another socket");
}

/// Finding 4, a waker poll that could not be pushed again was ignored, so every later
/// wake was lost. It waits for room instead, and asking for another waker needs none.
fn check_a_waker_poll_waits_for_room(back: Backend) {
    driver!(io, back, ops = 4, bufs = 4, size = 64);
    let waker = io.waker().expect("waker");
    waker.wake();
    let entry = intercept(&mut io, WAKE);
    let fillers = fill_queue(&mut io);
    io.complete(&entry);
    let woke = io.next_completion().expect("the wake that came");
    assert_eq!((woke.kind, woke.result), (Kind::Wake, Ok(0)), "{back:?}");
    let descriptor = io.wake.as_ref().map(AsRawFd::as_raw_fd);
    let another = io.waker().expect("a waker while the queue is full");
    assert!(io.wake_rearm, "{back:?} the poll does not wait for room");
    assert_eq!(io.wake.as_ref().map(AsRawFd::as_raw_fd), descriptor);
    // Woken while nothing polls, which must not be lost once there is room.
    another.wake();
    empty_queue(&mut io, fillers);
    while io.next_completion().is_some() {}
    assert!(io.pending(), "{back:?} pending missed the waiting poll");
    for waker in [&waker, &another] {
        let woke = pump(&mut io).expect("a wake");
        assert_eq!((woke.kind, woke.result), (Kind::Wake, Ok(0)), "{back:?}");
        assert!(!io.wake_rearm, "{back:?} the poll still waits");
        waker.wake();
    }
}

/// Finding 4, a failed waker poll dropped its eventfd without `forget`, so epoll kept the
/// number's stale watch and a new descriptor on it was never registered.
#[test]
fn a_failed_waker_poll_forgets_its_number() {
    driver!(io, Backend::READINESS, ops = 8, bufs = 8, size = 64);
    let w = io.waker().expect("waker");
    let fd = io.wake.as_ref().expect("eventfd").as_raw_fd();
    w.wake();
    let mut c = intercept(&mut io, WAKE);
    c.res = -Errno::BADF.raw_os_error();
    io.complete(&c);
    let got = io.next_completion().expect("the failure");
    assert!(got.result.is_err());
    assert!(!io.q.is_watched(fd), "epoll kept the closed number's watch");
    let (r, mut wr) = UnixStream::pair().expect("pair");
    // Lowest free number from `fd` up, so another thread's descriptor is never replaced.
    let dup = rustix::io::fcntl_dupfd_cloexec(&r, fd).expect("dup");
    let fd = io.own(dup);
    let read = io.read_stream(fd).expect("read");
    wr.write_all(b"x").expect("write");
    let c = pump(&mut io).expect("the read on the reused number");
    assert_eq!((c.op, c.result), (read, Ok(1)));
    if let Some(b) = c.buf {
        io.release(b);
    }
}

#[test]
fn close_cancels_an_op_on_an_opened_fd() {
    for b in backends() {
        check_close_cancels_an_op_on_an_opened_fd(b);
    }
}

#[test]
fn a_read_on_a_blocking_pipe_waits() {
    for b in backends() {
        check_a_read_on_a_blocking_pipe_waits(b);
    }
}

#[test]
fn a_refused_connect_closes_its_socket() {
    for b in backends() {
        check_a_refused_connect_closes_its_socket(b);
    }
}

#[test]
fn a_waker_poll_waits_for_room() {
    for back in backends() {
        check_a_waker_poll_waits_for_room(back);
    }
}

#[test]
fn existing_mailbox_and_buffered_values_survive_transient_full_queue_rearm() {
    driver!(io, Backend::READINESS, ops = 4, bufs = 4, size = 64);
    driver!(sender, Backend::READINESS, ops = 128, bufs = 4, size = 64);
    let peer = sender.peer(io.mailbox().expect("mailbox"));
    for value in 0..100u64 {
        let post_id = sender.post(peer, value).expect("post");
        let completion = pump(&mut sender).expect("post completion");
        assert_eq!((completion.op, completion.result), (post_id, Ok(0)));
    }
    let entry = intercept(&mut io, MAIL);
    let fillers = fill_queue(&mut io);
    io.complete(&entry);
    let mut received = Vec::new();
    while let Some(completion) = io.next_completion() {
        assert_eq!((completion.kind, completion.result), (Kind::Msg, Ok(0)));
        received.push(completion.value().expect("a posted value"));
    }
    assert!(
        !received.is_empty() && received.len() < 100,
        "expected partial read leaving buffered values in pipe, got {}",
        received.len()
    );
    assert!(io.mail.is_some(), "dropped mailbox pipe on full queue");
    assert!(io.mail_rearm, "did not mark mailbox for rearm");
    drop(io.mailbox().expect("a mailbox while the queue is full"));
    // Original peer still works while target poll is deferred.
    let extra_id = sender.post(peer, 100).expect("post while unarmed");
    let extra_done = pump(&mut sender).expect("extra post completion");
    assert_eq!((extra_done.op, extra_done.result), (extra_id, Ok(0)));
    empty_queue(&mut io, fillers);
    assert!(io.pending(), "pending missed deferred mailbox rearm");
    while received.len() < 101 {
        let completion = pump(&mut io).expect("buffered mail lost after rearm");
        assert_eq!(completion.kind, Kind::Msg);
        received.push(completion.value().expect("expected message value"));
    }
    assert!(!io.mail_rearm, "mailbox rearm stayed pending");
    let expected: Vec<u64> = (0..=100u64).collect();
    assert_eq!(received, expected);
}

/// A deferred poll goes out again on a flush, not only on a tick. A caller that waits on
/// the fd itself never ticks first.
#[test]
fn deferred_polls_rearm_on_a_flush() {
    for back in backends() {
        driver!(io, back, ops = 4, bufs = 4, size = 64);
        let waker = io.waker().expect("waker");
        drop(io.mailbox().expect("mailbox"));
        waker.wake();
        let entry = intercept(&mut io, WAKE);
        let fillers = fill_queue(&mut io);
        io.complete(&entry);
        empty_queue(&mut io, fillers);
        while io.next_completion().is_some() {}
        assert!(io.wake_rearm, "{back:?} was not deferred");
        // As a mailbox poll refused by the same full queue would leave it.
        io.mail_rearm = io.mail.is_some();
        io.flush().expect("flush");
        assert!(!io.wake_rearm && !io.mail_rearm, "{back:?} still deferred");
        waker.wake();
        let done = pump(&mut io).expect("the wake");
        assert_eq!((done.kind, done.result), (Kind::Wake, Ok(0)), "{back:?}");
    }
}

/// Bytes whose buffer cannot be claimed are lost, which is not the end of the stream.
#[test]
fn a_message_without_its_buffer_is_an_error() {
    let head = crate::msg::HEAD as i32;
    for (stopping, flags, res, want) in [
        (false, 0, head + 40, Err(Errno::IO)),
        (false, 0, head, Ok(0)),
        (false, 0, 0, Ok(0)),
        (true, 0, head + 40, Err(Errno::CANCELED)),
        (false, queue::F_MORE, head + 40, Ok(40)),
    ] {
        driver!(io, Backend::READINESS, ops = 4, bufs = 4, size = 512);
        let mut op = Op::new(Kind::RecvMsg, -1);
        op.multishot = true;
        let id = io.insert(op).expect("slot");
        let entry = Cqe {
            user: id.to_user_data(),
            res,
            flags,
            ..Cqe::EMPTY
        };
        io.done_recvmsg(id, op, stopping, &entry);
        let done = io.next_completion().expect("a completion");
        assert_eq!(done.is_final(), flags == 0);
        assert!(done.buf.is_none());
        assert_eq!(done.result, want, "{stopping} {flags} {res}");
        assert_eq!(io.ops.is_live(id), flags != 0);
    }
}
