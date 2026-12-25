//! What the queue does when the kernel refuses a submit. Current kernels do so only when
//! short of memory, so the refusals are injected into the libc `syscall` the ring goes
//! through. Per thread, so the tests here do not meet each other's.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::ffi::{c_int, c_long, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use stein_io::IoError;
use stein_io::queue::{Op, Owned, Queue, Setup, Want};

thread_local! {
    /// Errno and how many more submits get it.
    static REFUSE: Cell<(c_int, u32)> = const { Cell::new((0, 0)) };
    static ENTERS: Cell<u32> = const { Cell::new(0) };
}

type Syscall =
    unsafe extern "C" fn(c_long, c_long, c_long, c_long, c_long, c_long, c_long) -> c_long;

static REAL: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

/// libc's own `syscall`, with an enter that submits refused while [`REFUSE`] says so.
///
/// # Safety
///
/// As for the system call `num` names.
#[unsafe(no_mangle)]
unsafe extern "C" fn syscall(
    num: c_long,
    arg0: c_long,
    arg1: c_long,
    arg2: c_long,
    arg3: c_long,
    arg4: c_long,
    arg5: c_long,
) -> c_long {
    if num == libc::SYS_io_uring_enter {
        ENTERS.set(ENTERS.get() + 1);
        let (errno, left) = REFUSE.get();
        // `arg1` is how many entries to submit.
        if arg1 > 0 && left > 0 {
            REFUSE.set((errno, left - 1));
            // SAFETY: this thread's errno.
            unsafe { *libc::__errno_location() = errno };
            return -1;
        }
    }
    let mut real = REAL.load(Ordering::Relaxed);
    if real.is_null() {
        // SAFETY: a nul terminated name.
        real = unsafe { libc::dlsym(libc::RTLD_NEXT, c"syscall".as_ptr()) };
        assert!(!real.is_null());
        REAL.store(real, Ordering::Relaxed);
    }
    // SAFETY: libc's `syscall`, which reads as many of the arguments as the call takes.
    let real: Syscall = unsafe { core::mem::transmute(real) };
    // SAFETY: the caller's own arguments.
    unsafe { real(num, arg0, arg1, arg2, arg3, arg4, arg5) }
}

fn refuse(errno: Errno, times: u32) {
    REFUSE.set((errno.raw_os_error(), times));
}

fn ring() -> Option<Queue> {
    let queue = Queue::new(Owned::new(8, 0), Setup::new(Want::Uring)).ok();
    if queue.is_none() {
        eprintln!("skipped, no io_uring");
    }
    queue
}

fn refused(result: Result<(), IoError>, errno: Errno) -> bool {
    matches!(result, Err(IoError::Kernel(got)) if got == errno)
}

const PRESSURE: [Errno; 2] = [Errno::BUSY, Errno::AGAIN];

#[test]
fn a_refused_submit_is_reported_and_loses_nothing() {
    for errno in PRESSURE {
        let Some(mut queue) = ring() else { return };
        queue.push(Op::Nop, 7).unwrap();
        refuse(errno, 1);
        assert!(refused(queue.submit(), errno), "{errno:?} went unsaid");
        assert!(queue.unsubmitted(), "{errno:?}");
        queue.submit().unwrap();
        assert!(!queue.unsubmitted(), "{errno:?}");
        assert_eq!(queue.pop().map(|done| done.user), Some(7), "{errno:?}");
    }
}

/// Seven linked nops named 2, and a cancel that waits behind them.
fn fill_with_a_chain(queue: &mut Queue) {
    let mut head = None;
    for _ in 0..7 {
        queue.link();
        head = head.or(queue.push(Op::Nop, 2).ok());
    }
    assert!(queue.cancel(head.unwrap()));
}

/// With completions to take, taking them is what frees the kernel, so the tick is fine.
/// With none it says why it cannot wait.
#[test]
fn a_refused_tick_fails_only_with_nothing_to_reap() {
    for errno in PRESSURE {
        for chained in [false, true] {
            let Some(mut queue) = ring() else { return };
            queue.push(Op::Nop, 1).unwrap();
            queue.submit().unwrap();
            if chained {
                // Fills the submission queue, so ending the chain has to submit first.
                fill_with_a_chain(&mut queue);
            } else {
                queue.push(Op::Nop, 2).unwrap();
            }
            let wait = Some(Duration::from_millis(1));
            refuse(errno, u32::MAX);
            assert!(queue.tick(wait).is_ok(), "{errno:?} chained {chained}");
            assert_eq!(queue.pop().map(|done| done.user), Some(1));
            assert!(refused(queue.tick(wait), errno), "chained {chained}");
            refuse(errno, 0);
            queue.tick(wait).unwrap();
            assert_eq!(queue.pop().map(|done| done.user), Some(2));
            assert!(queue.quiesce(Duration::from_secs(2)));
        }
    }
}

fn sleeping() -> Option<Queue> {
    let mut queue = ring()?;
    let after = Duration::from_secs(30);
    queue.push(Op::Timeout { after }, 1).unwrap();
    queue.submit().unwrap();
    Some(queue)
}

#[test]
fn a_drain_outlasts_a_few_refusals() {
    for errno in PRESSURE {
        let Some(queue) = sleeping() else { return };
        refuse(errno, 3);
        assert!(queue.into_store().is_some(), "{errno:?} leaked the store");
        assert_eq!(REFUSE.get().1, 0, "{errno:?} was not met");
    }
}

/// Neither gives up early nor spins while the kernel keeps refusing.
#[test]
fn a_drain_that_is_always_refused_ends_at_its_limit() {
    let Some(mut queue) = sleeping() else { return };
    let limit = Duration::from_millis(50);
    refuse(Errno::AGAIN, u32::MAX);
    ENTERS.set(0);
    let start = Instant::now();
    assert!(!queue.quiesce(limit));
    assert!(start.elapsed() >= limit);
    let enters = ENTERS.get();
    refuse(Errno::AGAIN, 0);
    assert!(enters < 400, "{enters} enters in {limit:?}");
    assert!(queue.quiesce(Duration::from_secs(2)));
}

/// The submission queue is full and the submit that would make room is refused, so the
/// cancel has no entry yet. It goes out with a later submit.
#[test]
fn a_cancel_without_room_is_kept_for_the_next_submit() {
    for errno in PRESSURE {
        let Some(mut queue) = ring() else { return };
        let after = Duration::from_secs(30);
        let sleeper = queue.push(Op::Timeout { after }, 1).unwrap();
        queue.submit().unwrap();
        let nops: Vec<_> = (2..9)
            .map(|user| queue.push(Op::Nop, user).unwrap())
            .collect();
        assert!(queue.cancel(nops[0]));
        refuse(errno, 1);
        assert!(queue.cancel(sleeper), "{errno:?}");
        assert_eq!(REFUSE.get().1, 0, "{errno:?} was not met");
        assert!(!queue.cancel(sleeper), "asked twice");
        let (mut ended, start) = (None, Instant::now());
        while ended.is_none() && start.elapsed() < Duration::from_secs(2) {
            queue.tick(Some(Duration::from_millis(5))).unwrap();
            while let Some(done) = queue.pop() {
                ended = ended.or((done.user == 1).then_some(done.res));
            }
        }
        assert_eq!(ended, Some(-libc::ECANCELED), "{errno:?}");
    }
}

/// A close cancels the receive on its connection. With that cancel lost the receive keeps
/// the file, and the peer never sees the end.
#[cfg(feature = "driver")]
#[test]
fn a_close_without_room_still_ends_the_connection() {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use stein_io::{Io, Storage};
    let Ok(mut io) = Io::single_issuer(Storage::new(2, 4), 64) else {
        return;
    };
    let (near, mut far) = UnixStream::pair().unwrap();
    near.set_nonblocking(true).unwrap();
    let fd = io.own(near.into());
    io.recv(fd, false).unwrap();
    io.flush().unwrap();
    // 20 queue slots, so 32 submission entries, all taken by timeouts and their cancels.
    for _ in 0..16 {
        let timer = io.timeout(Duration::from_secs(30)).unwrap();
        assert!(io.cancel(timer));
    }
    refuse(Errno::AGAIN, 1);
    assert!(io.close(fd));
    assert_eq!(REFUSE.get().1, 0, "the refusal was not met");
    for _ in 0..20 {
        io.tick(Some(Duration::from_millis(5))).unwrap();
    }
    far.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert_eq!(far.read(&mut [0; 8]).unwrap(), 0, "the peer sees the end");
}
