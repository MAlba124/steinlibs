//! Whole receives and sends that move their bytes in parts, and how long a tick may sleep.
//!
//! A try starts from any progress the ones before left, so what holds for one try holds for
//! any number of them. The `Mem` names no memory, the stubs only look at its range.

use core::mem::MaybeUninit;

use super::super::*;
use crate::fd_table::FdTable;
use crate::queue::MAX_RW_COUNT;
use crate::queue::kani_proofs::{queue_room, ready_queue};
use crate::queue::poller;
use crate::queue::slot::Side;

/// Where the bytes of the stream stand, checked by the stubbed syscalls. Kani runs one
/// thread.
struct Stream {
    base: usize,
    end: usize,
    moved: usize,
    calls: u32,
    last: i32,
}

static mut STREAM: Stream = Stream {
    base: 0,
    end: 0,
    moved: 0,
    calls: 0,
    last: 0,
};

/// Syscalls a try makes at most here. The state of the loop is the progress alone, which
/// starts out as any, so two passes cover every pair of a pass and the next.
const CALLS: u32 = 3;

/// What `recv(2)` and `send(2)` may answer for `mem`. It names exactly the bytes that have
/// not moved yet, so none is skipped and none goes twice.
fn moves_some(_fd: RawFd, mem: Mem) -> i32 {
    // SAFETY: one thread, and no reference to it is held.
    let stream = unsafe { &mut *(&raw mut STREAM) };
    assert!(mem.ptr().addr() == stream.base.wrapping_add(stream.moved));
    assert!(mem.len() == stream.end - stream.moved);
    let res: i32 = kani::any();
    kani::assume(res > -4096 && res != -libc::EINTR);
    kani::assume(res < 0 || res as usize <= mem.len());
    stream.calls += 1;
    kani::assume(stream.calls < CALLS || res <= 0 || res as usize == mem.len());
    if res > 0 {
        stream.moved += res as usize;
    }
    stream.last = res;
    res
}

fn try_whole(op: fn(Fd, Mem) -> Op, whole: bool, most: u32) {
    let mut slots = [Slot::new(); 1];
    let mut sides = [const { MaybeUninit::<Side>::uninit() }; 1];
    let mut queue = queue_room();
    ready_queue(&mut queue, &mut slots, &mut sides, FdTable::new());
    let (base, len): (usize, u32) = (kani::any(), kani::any());
    // Addresses of a process end there, and the solver's own do not go further.
    kani::assume(len <= most && base < 1 << 47);
    // SAFETY: no byte of it is touched, the stubs look at the range only.
    let mem = unsafe { Mem::raw(core::ptr::without_provenance_mut(base), len as usize) };
    let had: u32 = kani::any();
    let end = len.min(i32::MAX as u32);
    // A try ends the op once all moved, so what is left over is short of the end.
    kani::assume(had == 0 || had < end);
    let slot = &mut queue.slots[0];
    slot.op = op(Fd::Raw(3), mem);
    slot.state = State::Flying;
    slot.whole = whole;
    slot.progress = had;
    // SAFETY: one thread, and no reference to it is held.
    unsafe {
        STREAM = Stream {
            base,
            end: end as usize,
            moved: had as usize,
            calls: 0,
            last: 0,
        };
    }

    let outcome = queue.attempt(0);

    let progress = queue.slots[0].progress;
    // SAFETY: as above.
    let stream = unsafe { &*(&raw const STREAM) };
    let moved = stream.moved as u32;
    match outcome {
        // It waits on, and the next try starts at the first byte that did not move.
        Try::Again => {
            assert!(stream.last == -libc::EAGAIN);
            assert!(progress == moved);
            assert!(moved == 0 || moved < end);
        }
        Try::Done(res, flags) => {
            assert!(flags == 0);
            assert!(stream.last != -libc::EAGAIN);
            // Bytes that moved are never hidden behind an error.
            assert!(if moved > 0 {
                res == moved as i32
            } else {
                res == stream.last
            });
            assert!(moved == end || stream.last <= 0);
        }
        Try::More(..) => assert!(false),
    }
    kani::cover!(
        matches!(outcome, Try::Again) && had > 0 && moved > had,
        "waits further on"
    );
    kani::cover!(
        moved == end && stream.calls == CALLS,
        "whole after three parts"
    );
    kani::cover!(
        matches!(outcome, Try::Done(..)) && stream.last < 0 && moved > 0,
        "an error after some bytes gives their count"
    );
    kani::cover!(
        stream.last == 0 && moved > 0 && moved < end,
        "the stream ends early"
    );
    kani::cover!(moved == most.min(i32::MAX as u32), "the longest there is");
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(sys::recv, moves_some)]
fn ready_a_whole_receive_counts_every_part() {
    // `check_shape` refuses a longer one.
    try_whole(|fd, mem| Op::RecvAll { fd, mem }, false, MAX_RW_COUNT);
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(sys::send, moves_some)]
fn ready_a_linked_send_counts_every_part() {
    try_whole(|fd, mem| Op::Send { fd, mem }, true, u32::MAX);
}

/// A clock that stands at any point a boot clock can reach.
static mut NOW: Option<Instant> = None;

fn now_is() -> Instant {
    // SAFETY: one thread.
    match unsafe { NOW } {
        Some(now) => now,
        None => {
            kani::assume(false);
            loop {}
        }
    }
}

fn any_clock() -> Instant {
    let (secs, nanos): (u64, u32) = (kani::any(), kani::any());
    // `CLOCK_MONOTONIC` counts from boot, 2^40 seconds are 34,000 years.
    kani::assume(secs < 1 << 40 && nanos < 1_000_000_000);
    // SAFETY: on Linux seconds and nanoseconds, for which zero is a value.
    let boot: Instant = unsafe { core::mem::zeroed() };
    boot + Duration::new(secs, nanos)
}

fn any_duration() -> Duration {
    let nanos: u32 = kani::any();
    kani::assume(nanos < 1_000_000_000);
    Duration::new(kani::any(), nanos)
}

fn arm_nothing(_poll: &poller::Poll, _at: Option<Instant>) {}

#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(Instant::now, now_is)]
#[kani::stub(poller::Poll::arm, arm_nothing)]
fn ready_a_timeout_of_any_length_gets_a_deadline() {
    let mut slots = [Slot::new(); 1];
    let mut sides = [const { MaybeUninit::<Side>::uninit() }; 1];
    let mut queue = queue_room();
    ready_queue(&mut queue, &mut slots, &mut sides, FdTable::new());
    queue.timer_heap = Vec::with_capacity(1);
    let now = any_clock();
    // SAFETY: one thread.
    unsafe { NOW = Some(now) };
    let after = any_duration();
    queue.slots[0].op = Op::Timeout { after };
    queue.slots[0].state = State::Flying;
    queue.start_ready(0);

    assert!(queue.done.is_empty());
    let deadline = queue.earliest();
    assert!(deadline.is_some());
    if let Some(deadline) = deadline {
        let left = deadline.duration_since(now);
        assert!(left == if after < FOREVER { after } else { FOREVER });
        assert!(left.as_secs() <= u64::from(u32::MAX));
    }
    kani::cover!(after == Duration::MAX, "the longest there is");
    kani::cover!(after == Duration::ZERO, "due at once");
    core::mem::forget(core::mem::take(&mut queue.timer_heap));
}

static mut SLEPT: Option<Option<Duration>> = None;

fn sleeps(
    _poll: &poller::Poll,
    timeout: Option<Duration>,
    _out: &mut [Event; EVENTS],
) -> Result<(usize, bool), Errno> {
    // SAFETY: one thread.
    unsafe {
        let before = SLEPT;
        assert!(before.is_none());
        SLEPT = Some(timeout);
    }
    // Ends the tick there, what follows is other proofs' matter.
    Err(Errno::INVAL)
}

#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(Instant::now, now_is)]
#[kani::stub(poller::Poll::wait, sleeps)]
fn ready_a_tick_sleeps_no_longer_than_it_may() {
    let mut slots = [Slot::new(); 1];
    let mut sides = [const { MaybeUninit::<Side>::uninit() }; 1];
    let mut queue = queue_room();
    ready_queue(&mut queue, &mut slots, &mut sides, FdTable::new());
    let now = any_clock();
    // SAFETY: one thread.
    unsafe { NOW = Some(now) };
    let deadline: Option<Instant> = kani::any::<bool>().then(any_clock);
    let mut heap = [TimerEntry { at: now, slot: 0 }];
    if let Some(at) = deadline {
        heap[0].at = at;
        // SAFETY: forgotten below, never grown.
        queue.timer_heap = unsafe { Vec::from_raw_parts(heap.as_mut_ptr(), 1, 1) };
    }
    if kani::any() {
        (queue.done.head, queue.done.tail) = (0, 0);
    }
    let waiting = !queue.done.is_empty();
    let asked = kani::any::<bool>().then(any_duration);
    let ticked = queue.tick_ready(asked);

    assert!(matches!(ticked, Err(IoError::Kernel(Errno::INVAL))));
    // SAFETY: one thread.
    let slept = unsafe { SLEPT };
    if let Some(slept) = slept {
        let left = deadline.map(|at| at.saturating_duration_since(now));
        // Forever only with nothing to wake for.
        assert!(slept.is_none() == (asked.is_none() && deadline.is_none() && !waiting));
        if let Some(slept) = slept {
            assert!(!waiting || slept == Duration::ZERO);
            assert!(asked.is_none_or(|asked| slept <= asked));
            assert!(left.is_none_or(|left| slept <= left));
            assert!(slept.as_secs() <= u64::from(u32::MAX));
            // No shorter than need be, a tick that returns early with nothing would spin.
            let exact = waiting || Some(slept) == asked || Some(slept) == left;
            assert!(exact || slept == FOREVER);
        }
    } else {
        assert!(false);
    }
    kani::cover!(slept == Some(None), "sleeps until an event");
    kani::cover!(
        slept == Some(Some(Duration::ZERO)) && !waiting && asked.is_none(),
        "a deadline already past"
    );
    kani::cover!(slept == Some(Some(FOREVER)), "cut to the longest");
    core::mem::forget(core::mem::take(&mut queue.timer_heap));
}
