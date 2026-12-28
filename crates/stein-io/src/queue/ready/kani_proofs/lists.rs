//! The intrusive lists of the readiness backend, one step from any state they can be in.
//!
//! Each proof starts from a well formed state of three slots and two descriptors, runs one real
//! call and checks that the state is well formed again. So what they show holds after any
//! number of calls. Numbers of slots and descriptors are only names to the code, so a call
//! names the first descriptor and most lists are in slot order.
//!
//! Which slots are on a wait list and on the retry list, and in which order, is a constant, see
//! [`Layout`], as a write to a symbolic index costs the solver the whole table. Each proof
//! names the layouts it runs, picked so that a slot leaves each list from its front, middle
//! and end, and as its only one. States, results, what is done already and what a try answers
//! are any.
//!
//! What a try of an op finds is up to the solver, [`attempt_any`] stands for the syscalls.

use core::mem::{ManuallyDrop, MaybeUninit};
use core::ptr::NonNull;

use super::super::*;
use crate::fd_table::FdTable;
use crate::queue::kani_proofs::{queue_room, ready_queue};
use crate::queue::poller;
use crate::queue::slot::Side;
use crate::queue::{Group, Groups, Key};

const SLOTS: usize = 3;
const FDS: usize = 2;
const LAST: u32 = SLOTS as u32;
const SLOT_ORDER: [u32; SLOTS] = [0, 1, 2];
const CANCELED: i32 = -libc::ECANCELED;

/// What a try answered, kept in `Slot::user` with the number of the try. The queue only
/// carries `user` around.
const AGAIN: u64 = 1;
const DONE: u64 = 2;
const MORE: u64 = 3;

fn outcome(user: u64) -> u64 {
    user & 0xff
}

fn tried_at(user: u64) -> u64 {
    user >> 8
}

/// Any answer the op's syscall can give. `Queue::pushes` counts the tries, readiness has no
/// chain that reads it.
fn attempt_any(queue: &mut Queue, slot_idx: u32) -> Try {
    queue.pushes += 1;
    let number = u64::from(queue.pushes) << 8;
    let slot = &mut queue.slots[slot_idx as usize];
    assert!(slot.state == State::Flying);
    assert!(slot.user == 0);
    let multi = matches!(slot.op, Op::RecvMulti { .. } | Op::Poll { multi: true, .. });
    let res: i32 = kani::any();
    let answer: u64 = kani::any();
    kani::assume(answer == AGAIN || answer == DONE || (answer == MORE && multi));
    slot.user = number | answer;
    match answer {
        AGAIN => Try::Again,
        DONE => Try::Done(res, 0),
        _ => Try::More(res, 0),
    }
}

fn add_any(_poll: &poller::Poll, _fd: RawFd) -> Result<(), Errno> {
    if kani::any() {
        Ok(())
    } else {
        Err(Errno::PERM)
    }
}

/// No op here is a timeout, so none is in the heap.
fn no_timer(_queue: &mut Queue, _slot_idx: u32) -> bool {
    assert!(false);
    false
}

/// What it does is `queue_groups_ended_and_drop_index`'s matter.
fn group_ended(_groups: &mut Groups, _op: &Op) {}

/// No completion here names a buffer.
fn no_buffer(_groups: &mut Groups, _op: &Op, _bid: u16) {
    assert!(false);
}

fn remove_any(_poll: &poller::Poll, _fd: RawFd) {}

fn poll_any(_fd: RawFd, _events: u32) -> i32 {
    kani::any()
}

/// What of an op the lists depend on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Kind {
    fd: usize,
    side: Wait,
    multi: bool,
}

impl Kind {
    /// A multishot that retries until its descriptor is empty. A poll reports edges.
    fn retries(self) -> bool {
        self.multi && self.side == Wait::Read
    }
}

const fn kind(fd: usize, side: Wait, multi: bool) -> Kind {
    Kind { fd, side, multi }
}

/// Where a slot stands before the call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stand {
    /// On its wait list, flying or with a delivery to take.
    Waits,
    /// Free, done or a delivery whose descriptor was forgotten.
    Gone,
    /// Just armed, on no list yet.
    Fresh,
}

#[derive(Clone, Copy)]
struct Place {
    kind: Kind,
    stand: Stand,
}

const fn waits(kind: Kind) -> Place {
    let stand = Stand::Waits;
    Place { kind, stand }
}

const fn gone(kind: Kind) -> Place {
    let stand = Stand::Gone;
    Place { kind, stand }
}

const fn fresh(place: Place) -> Place {
    let (kind, stand) = (place.kind, Stand::Fresh);
    Place { kind, stand }
}

const READ: Place = waits(kind(0, Wait::Read, false));
const READS: Place = waits(kind(0, Wait::Read, true));
const WRITE: Place = waits(kind(0, Wait::Write, false));
const POLL: Place = waits(kind(0, Wait::Poll, false));
const POLLS: Place = waits(kind(0, Wait::Poll, true));
/// Waits on the other descriptor.
const AWAY: Place = waits(kind(1, Wait::Read, true));

/// Three slots before a call.
#[derive(Clone, Copy)]
struct Layout {
    places: [Place; SLOTS],
    /// Order of every wait list.
    wait: [u32; SLOTS],
    /// The retry list, the first `retries` of these.
    retry: [u32; SLOTS],
    retries: usize,
}

impl Layout {
    const fn new(places: [Place; SLOTS]) -> Layout {
        Layout {
            places,
            wait: SLOT_ORDER,
            retry: SLOT_ORDER,
            retries: 0,
        }
    }

    const fn wait(mut self, wait: [u32; SLOTS]) -> Layout {
        self.wait = wait;
        self
    }

    const fn retry(mut self, retry: [u32; SLOTS], retries: usize) -> Layout {
        (self.retry, self.retries) = (retry, retries);
        self
    }
}

/// Run `step` for one of the layouts, picked by the solver and a constant in its branch, and
/// show `seen` what it was like before and after.
macro_rules! one_of {
    ($step:ident, $seen:ident, $($layout:expr $(, $target:literal)?);+ $(;)?) => {
        let picked: u8 = kani::any();
        let mut count = 0;
        $(
            if picked == count {
                let (before, after, tries) = $step($layout $(, $target)?);
                $seen(&before, &after, tries);
            }
            count += 1;
        )+
        assert!(count > 0);
    };
}

/// A layout with nothing on the retry list.
const fn at(places: [Place; SLOTS]) -> Layout {
    Layout::new(places)
}

const THREE: Layout = at([READS, READS, READS]);

fn op_of(kind: Kind) -> Op {
    let (fd, mem) = (Fd::Raw(kind.fd as RawFd), Mem::EMPTY);
    match (kind.side, kind.multi) {
        (Wait::Read, false) => Op::Read {
            fd,
            mem,
            at: POSITION,
        },
        (Wait::Read, true) => Op::RecvMulti {
            fd,
            group: Group(0),
        },
        (Wait::Write, _) => Op::Send { fd, mem },
        (Wait::Poll, multi) => Op::Poll {
            fd,
            events: 1,
            multi,
        },
    }
}

/// A slot at `place` in any state it can have there, on no list yet.
fn any_slot(place: Place, on_retry: bool) -> Slot {
    let mut slot = Slot::new();
    slot.op = op_of(place.kind);
    slot.res = kani::any();
    // Only a multishot has a delivery and goes on.
    let queued = place.kind.multi && place.stand != Stand::Fresh && kani::any();
    // One that has not ended waits. A cancelled one waits only for its delivery to be taken.
    (slot.state, slot.cancel) = match place.stand {
        Stand::Waits if queued => (State::Queued, kani::any()),
        Stand::Waits | Stand::Fresh => (State::Flying, false),
        Stand::Gone if queued => (State::Queued, true),
        Stand::Gone if kani::any() => (State::Free, false),
        Stand::Gone => (State::Done, kani::any()),
    };
    assert!(!on_retry || place.kind.side != Wait::Poll);
    kani::assume(!on_retry || place.stand == Stand::Waits || queued);
    slot.on_retry = on_retry;
    slot
}

/// What the lists depend on of a slot. A copy of three of these costs the solver little next
/// to three whole slots, or reads through the queue.
#[derive(Clone, Copy)]
struct Brief {
    state: State,
    cancel: bool,
    on_retry: bool,
    res: i32,
    generation: u32,
    user: u64,
    next: u32,
    retry_next: u32,
    wait_next: u32,
}

impl Brief {
    fn of(slot: &Slot) -> Brief {
        Brief {
            state: slot.state,
            cancel: slot.cancel,
            on_retry: slot.on_retry,
            res: slot.res,
            generation: slot.generation,
            user: slot.user,
            next: slot.next,
            retry_next: slot.retry_next,
            wait_next: slot.wait_next,
        }
    }

    /// Slots the call did not name keep state, result and flags, and were not tried.
    fn untouched(&self, was: &Brief) -> bool {
        self.state == was.state
            && self.res == was.res
            && self.cancel == was.cancel
            && self.on_retry == was.on_retry
            && self.generation == was.generation
            && self.user == 0
    }

    fn live(&self) -> bool {
        matches!(self.state, State::Flying | State::Queued)
    }

    fn finished(&self) -> bool {
        matches!(self.state, State::Queued | State::Done)
    }
}

/// The state before the call, and each slot's place in the order of each list.
#[derive(Clone, Copy)]
struct Before {
    watches: [Watch; FDS],
    slots: [Brief; SLOTS],
    kinds: [Kind; SLOTS],
    waits: [bool; SLOTS],
    wait_rank: [u32; SLOTS],
    retry_rank: [u32; SLOTS],
    done_rank: [u32; SLOTS],
}

/// A list of the members of `order`, their links put in `links`.
fn chained(order: [u32; SLOTS], member: [bool; SLOTS], links: &mut [u32; SLOTS]) -> List {
    let mut list = List::EMPTY;
    let mut pos = 0;
    while pos < SLOTS {
        let slot_idx = order[pos];
        if member[slot_idx as usize] {
            match list.tail {
                NONE => list.head = slot_idx,
                tail => links[tail as usize] = slot_idx,
            }
            list.tail = slot_idx;
        }
        pos += 1;
    }
    list
}

fn ranks(order: [u32; SLOTS]) -> [u32; SLOTS] {
    let mut rank = [0; SLOTS];
    let mut pos = 0;
    while pos < SLOTS {
        rank[order[pos] as usize] = pos as u32;
        pos += 1;
    }
    rank
}

const SIDES: [Wait; 3] = [Wait::Read, Wait::Write, Wait::Poll];

/// Any well formed state of slots in `layout`. What the call finds done is any, in the
/// order of `done_order`. An append looks at nothing but the tail.
fn any_state(
    slots: &mut [Slot; SLOTS],
    layout: Layout,
    done_order: [u32; SLOTS],
) -> (List, List, Before) {
    let places = layout.places;
    let kinds = [places[0].kind, places[1].kind, places[2].kind];
    let on = |place: Place| place.stand == Stand::Waits;
    let waits = [on(places[0]), on(places[1]), on(places[2])];
    let retry_rank = ranks(layout.retry);
    let on_retry = |at: usize| (retry_rank[at] as usize) < layout.retries;
    let retries = [on_retry(0), on_retry(1), on_retry(2)];
    let mut made = [
        any_slot(places[0], retries[0]),
        any_slot(places[1], retries[1]),
        any_slot(places[2], retries[2]),
    ];
    let done = |slot: &Slot| matches!(slot.state, State::Queued | State::Done);
    let dones = [done(&made[0]), done(&made[1]), done(&made[2])];
    let (mut wait_links, mut retry_links) = ([NONE; SLOTS], [NONE; SLOTS]);
    let mut done_links = [NONE; SLOTS];
    let mut watches = [Watch::EMPTY; FDS];
    let mut fd = 0;
    while fd < FDS {
        let mut list_of = |side| {
            let on = |at: usize| waits[at] && kinds[at].fd == fd && kinds[at].side == side;
            let member = [on(0), on(1), on(2)];
            chained(layout.wait, member, &mut wait_links)
        };
        let (read, write, poll) = (
            list_of(Wait::Read),
            list_of(Wait::Write),
            list_of(Wait::Poll),
        );
        let added: bool = kani::any();
        kani::assume(added || (read.is_empty() && write.is_empty() && poll.is_empty()));
        watches[fd] = Watch {
            added,
            blocks: Blocks::Unknown,
            read: Kept::of(read),
            write: Kept::of(write),
            poll: Kept::of(poll),
        };
        fd += 1;
    }
    let retry = chained(layout.retry, retries, &mut retry_links);
    let done = chained(done_order, dones, &mut done_links);
    let mut slot_idx = 0;
    while slot_idx < SLOTS {
        let slot = &mut made[slot_idx];
        slot.wait_next = wait_links[slot_idx];
        slot.retry_next = retry_links[slot_idx];
        slot.next = done_links[slot_idx];
        slot_idx += 1;
    }
    let before = Before {
        watches,
        slots: [
            Brief::of(&made[0]),
            Brief::of(&made[1]),
            Brief::of(&made[2]),
        ],
        kinds,
        waits,
        wait_rank: ranks(layout.wait),
        retry_rank,
        done_rank: ranks(done_order),
    };
    *slots = made;
    (retry, done, before)
}

/// Walk `list` by `links` and note each slot's place in it. Fails on a cycle, a slot met
/// twice here or on another list with this `place`, a tail that is not the last or a last
/// with a next.
fn places(list: List, links: [u32; SLOTS], place: &mut [u32; SLOTS]) {
    let (mut last, mut at, mut count) = (NONE, list.head, 0);
    while count < LAST && at != NONE {
        assert!(at < LAST);
        assert!(place[at as usize] == NONE);
        place[at as usize] = count;
        last = at;
        at = links[at as usize];
        count += 1;
    }
    assert!(at == NONE);
    assert!(list.tail == last);
}

/// Members of both `place` and `rank` stand in the order of `rank`.
fn in_order(place: [u32; SLOTS], rank: [u32; SLOTS]) {
    let pair = |first: usize, second: usize| {
        let both = place[first] != NONE && place[second] != NONE;
        assert!(!both || (rank[first] < rank[second]) == (place[first] < place[second]));
    };
    pair(0, 1);
    pair(0, 2);
    pair(1, 2);
}

/// The state after the call, and where each slot stands on its wait list and on the retry and
/// done lists.
struct After {
    slots: [Brief; SLOTS],
    wait: [u32; SLOTS],
    retry: [u32; SLOTS],
    done: [u32; SLOTS],
}

/// Every list is a list, holds exactly the slots whose state says so, and the wait lists keep
/// their order. `named` is how many descriptors the call can reach. Of the others it may
/// touch nothing.
fn check(queue: &Queue, named: usize, before: &Before, forgot: Option<usize>) -> After {
    let slots = [
        Brief::of(&queue.slots[0]),
        Brief::of(&queue.slots[1]),
        Brief::of(&queue.slots[2]),
    ];
    let watches = [queue.watches[0], queue.watches[1]];
    let kinds = &before.kinds;
    let (mut wait, mut retry, mut done) = ([NONE; SLOTS], [NONE; SLOTS], [NONE; SLOTS]);
    let links = [slots[0].wait_next, slots[1].wait_next, slots[2].wait_next];
    let mut fd = 0;
    while fd < named {
        let watch = watches[fd];
        let mut side = 0;
        while side < SIDES.len() {
            let list = [watch.read, watch.write, watch.poll][side].list();
            assert!(list.is_empty() || watch.added);
            let mut place = [NONE; SLOTS];
            places(list, links, &mut place);
            in_order(place, before.wait_rank);
            let mut slot_idx = 0;
            while slot_idx < SLOTS {
                if place[slot_idx] != NONE {
                    assert!(kinds[slot_idx].fd == fd && kinds[slot_idx].side == SIDES[side]);
                    wait[slot_idx] = place[slot_idx];
                }
                slot_idx += 1;
            }
            side += 1;
        }
        fd += 1;
    }
    assert!(named == FDS || watches[1] == before.watches[1]);
    let links = [
        slots[0].retry_next,
        slots[1].retry_next,
        slots[2].retry_next,
    ];
    places(queue.retry, links, &mut retry);
    places(
        queue.done,
        [slots[0].next, slots[1].next, slots[2].next],
        &mut done,
    );
    let mut slot_idx = 0;
    while slot_idx < SLOTS {
        let (slot, was, kind) = (&slots[slot_idx], &before.slots[slot_idx], kinds[slot_idx]);
        if kind.fd >= named {
            // Its lists are as they were, so its place on them is too.
            assert!(slot.untouched(was) || !before.waits[slot_idx]);
            assert!(slot.wait_next == was.wait_next || !before.waits[slot_idx]);
            wait[slot_idx] = if before.waits[slot_idx] { 0 } else { NONE };
        }
        let was_forgotten = was.state == State::Queued && !before.waits[slot_idx];
        let forgotten = slot.state == State::Queued
            && slot.cancel
            && (was_forgotten || forgot == Some(kind.fd));
        assert!((wait[slot_idx] != NONE) == (slot.live() && !forgotten));
        assert!((retry[slot_idx] != NONE) == slot.on_retry);
        assert!(!slot.on_retry || (slot.live() && kind.side != Wait::Poll));
        assert!((done[slot_idx] != NONE) == slot.finished());
        assert!(slot.state != State::Flying || !slot.cancel);
        assert!(slot.state != State::Queued || kind.multi);
        // A multishot off the retry list has seen its socket empty, no edge is owed to it. A
        // new one behind another waiter was never tried.
        if slot.state == State::Flying && kind.retries() {
            let waited = was.state == State::Flying && !was.on_retry && slot.user == 0;
            assert!(slot.on_retry || waited || outcome(slot.user) == AGAIN);
        }
        slot_idx += 1;
    }
    After {
        slots,
        wait,
        retry,
        done,
    }
}

macro_rules! queue_in_any_state {
    ($queue:ident, $before:ident, $layout:expr, $done_order:expr) => {
        let mut slots = [Slot::new(); SLOTS];
        let mut sides = [const { MaybeUninit::<Side>::uninit() }; SLOTS];
        let (retry, done, $before) = any_state(&mut slots, $layout, $done_order);
        let mut watches = ManuallyDrop::new($before.watches);
        // SAFETY: written, and reached only through the table. Every descriptor is below its
        // length, so it never grows.
        let watches = unsafe { FdTable::lent(NonNull::from(&mut *watches).cast(), FDS) };
        let mut $queue = queue_room();
        ready_queue(&mut $queue, &mut slots, &mut sides, watches);
        ($queue.retry, $queue.done) = (retry, done);
    };
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
#[kani::stub(poller::Poll::add, add_any)]
fn ready_a_push_is_tried_or_joins_the_tail() {
    let seen = |_: &Before, after: &After, tries| {
        let slot = &after.slots[2];
        kani::cover!(
            tries == 0 && after.wait[2] == 2,
            "joined behind two waiters"
        );
        kani::cover!(tries == 1 && after.wait[2] == 0, "first waiter");
        kani::cover!(
            after.wait[2] == 2 && slot.state == State::Queued,
            "a poll delivered behind two others"
        );
        kani::cover!(
            tries == 0 && slot.res == -libc::EAGAIN && slot.state == State::Done,
            "a nowait read behind a waiter"
        );
        kani::cover!(
            slot.res == -libc::EPERM && slot.state == State::Done && outcome(slot.user) == AGAIN,
            "the poller refused the descriptor"
        );
    };
    one_of!(push_last, seen,
        at([READS, READS, fresh(READ)]);
        at([READ, AWAY, fresh(READS)]);
        at([gone(READS.kind), AWAY, fresh(READ)]);
        at([READS, AWAY, fresh(WRITE)]);
        at([POLL, POLLS, fresh(POLLS)]);
    );
}

fn push_last(layout: Layout) -> (Before, After, u64) {
    queue_in_any_state!(queue, before, layout, SLOT_ORDER);
    let kind = before.kinds[2];
    let nowait: bool = kani::any();
    if nowait {
        queue.slots[2].mode = PushMode::Nowait;
    }
    let empty = queue.list(0, kind.side).is_empty();
    queue.stream(2);

    let after = check(&queue, 1, &before, None);
    in_order(after.retry, before.retry_rank);
    // Its rank is the last already.
    in_order(after.done, before.done_rank);
    assert!(
        after.slots[0].untouched(&before.slots[0]) && after.slots[1].untouched(&before.slots[1])
    );
    let slot = &after.slots[2];
    let tried = slot.user != 0;
    assert!(tried == (empty || kind.side == Wait::Poll));
    assert!(!tried || outcome(slot.user) != DONE || slot.state == State::Done);
    let nowait = nowait && kind.side == Wait::Read && !kind.multi;
    if nowait {
        assert!(slot.state == State::Done);
        assert!(outcome(slot.user) == DONE || slot.res == -libc::EAGAIN);
    }

    (before, after, u64::from(tried))
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::timer_remove, no_timer)]
fn ready_a_cancel_of_a_retried_receive_leaves_both_lists() {
    let seen = |before: &Before, after: &After, _| {
        let ended = |at: usize| {
            before.slots[at].state == State::Flying && after.slots[at].state == State::Done
        };
        kani::cover!(
            ended(1) && after.wait[0] == 0 && after.wait[2] == 1 && after.retry[2] == 1,
            "cut from the middle of its wait list"
        );
        kani::cover!(
            ended(2) && after.wait[1] == 1 && after.retry[1] == 1,
            "cut from the end of both lists"
        );
        kani::cover!(
            after.slots[1].cancel && !before.slots[1].cancel && after.wait[1] == 1,
            "cancelled with a delivery to take"
        );
        kani::cover!(
            ended(1) && after.slots[1].res > 0,
            "ended with what it moved"
        );
        kani::cover!(before.slots[1].cancel && before.waits[1], "a second cancel");
    };
    one_of!(cancel_target, seen,
        THREE.retry([1, 0, 2], 3), 1;
        THREE.retry([0, 1, 2], 3), 1;
        THREE.retry([0, 1, 2], 3), 2;
        at([READS, READS, AWAY]).retry([1, 0, 2], 2), 0;
        at([READS, AWAY, AWAY]).retry([0, 1, 2], 1), 0;
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::timer_remove, no_timer)]
fn ready_a_cancel_of_any_other_leaves_its_list() {
    let seen = |before: &Before, after: &After, _| {
        let ended = |at: usize| {
            before.slots[at].state == State::Flying && after.slots[at].state == State::Done
        };
        kani::cover!(
            ended(1) && after.wait[0] == 0 && after.wait[2] == 1,
            "cut from the middle of its wait list"
        );
        kani::cover!(
            ended(2) && after.wait[1] == 1 && after.done[2] == 1,
            "cut from the end of its wait list"
        );
        kani::cover!(
            before.slots[0].state == State::Free && after.slots[0].state == State::Free,
            "a slot in no use"
        );
    };
    one_of!(cancel_target, seen,
        at([READ, READS, READ]), 2;
        THREE.retry([0, 2, 1], 2), 1;
        at([WRITE, WRITE, WRITE]), 1;
        at([POLLS, POLL, POLLS]), 0;
        at([gone(READS.kind), READS, READS]).retry([1, 2, 0], 2), 0;
    );
}

fn cancel_target(layout: Layout, target: usize) -> (Before, After, u64) {
    queue_in_any_state!(queue, before, layout, SLOT_ORDER);
    let was = before.slots[target];
    let progress: u32 = kani::any();
    // What `RecvAll` and a linked send are cut to, see `progress`.
    kani::assume(progress <= i32::MAX as u32);
    queue.slots[target].progress = progress;
    let stale: bool = kani::any();
    let took = queue.cancel(Key::new(target as u32, u32::from(stale)));

    let after = check(&queue, 1, &before, None);
    in_order(after.retry, before.retry_rank);
    let mut done_rank = before.done_rank;
    if was.state == State::Flying {
        done_rank[target] = LAST;
    }
    in_order(after.done, done_rank);
    let mut slot_idx = 0;
    while slot_idx < SLOTS {
        assert!(
            (slot_idx == target && took)
                || after.slots[slot_idx].untouched(&before.slots[slot_idx])
        );
        slot_idx += 1;
    }
    let live = matches!(was.state, State::Flying | State::Queued);
    assert!(took == (live && !was.cancel && !stale));
    let now = &after.slots[target];
    if took {
        assert!(now.cancel);
        if was.state == State::Flying {
            assert!(now.state == State::Done);
            let moved = progress as i32;
            assert!(now.res == if progress == 0 { CANCELED } else { moved });
        } else {
            // The delivery stays to be taken, the final one comes after it.
            assert!(now.state == State::Queued && now.res == was.res);
        }
    }

    (before, after, 0)
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(poller::Poll::remove, remove_any)]
fn ready_a_forget_ends_every_waiter_of_its_descriptor() {
    let (before, after, _) = forget_first(THREE.retry([2, 0, 1], 3));
    let was = |at: usize| before.slots[at].state;
    kani::cover!(
        after.done[0] == 0 && after.done[1] == 1 && after.done[2] == 2 && was(0) == State::Flying,
        "three waiters ended"
    );
    kani::cover!(
        was(0) == State::Queued && was(1) == State::Flying && after.wait[0] == NONE,
        "a delivery outlives its descriptor"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(poller::Poll::remove, remove_any)]
fn ready_a_forget_ends_the_waiters_of_every_side() {
    let (before, after, _) = forget_first(at([READS, WRITE, POLLS]).retry([0, 1, 2], 1));
    let was = |at: usize| before.slots[at].state;
    kani::cover!(
        was(0) == State::Flying && was(2) == State::Flying && after.done[2] == 2,
        "a reader, a writer and a poll ended"
    );
    kani::cover!(
        was(2) == State::Queued && after.done[2] == 0 && after.slots[2].cancel,
        "a poll with a delivery to take"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(poller::Poll::remove, remove_any)]
fn ready_a_forget_leaves_the_other_descriptor() {
    let seen = |before: &Before, after: &After, _| {
        let ended = |at: usize| before.slots[at].state == State::Flying && after.done[at] != NONE;
        kani::cover!(
            ended(0) && ended(2) && after.wait[1] != NONE && after.retry[1] == 0,
            "a waiter of the other descriptor stays between them"
        );
        kani::cover!(
            ended(0) && ended(1) && before.kinds[1].side == Wait::Write && after.wait[2] != NONE,
            "two writers ended"
        );
    };
    one_of!(forget_first, seen,
        at([READS, AWAY, READS]).retry([0, 1, 2], 3);
        at([WRITE, WRITE, AWAY]);
    );
}

fn forget_first(layout: Layout) -> (Before, After, u64) {
    queue_in_any_state!(queue, before, layout, SLOT_ORDER);
    queue.forget(0);

    assert!(queue.watches[0] == Watch::EMPTY);
    let after = check(&queue, 1, &before, Some(0));
    in_order(after.retry, before.retry_rank);
    let mut slot_idx = 0;
    while slot_idx < SLOTS {
        let (now, was) = (&after.slots[slot_idx], &before.slots[slot_idx]);
        if !before.waits[slot_idx] || before.kinds[slot_idx].fd != 0 {
            assert!(after.slots[slot_idx].untouched(&before.slots[slot_idx]));
        } else if was.state == State::Flying {
            assert!(now.state == State::Done && now.res == CANCELED);
            // Behind every completion older than the call.
            let mut other = 0;
            while other < SLOTS {
                if before.slots[other].state != State::Flying && after.done[other] != NONE {
                    assert!(after.done[other] < after.done[slot_idx]);
                }
                other += 1;
            }
        } else {
            assert!(now.state == State::Queued && now.cancel && now.res == was.res);
        }
        slot_idx += 1;
    }
    (before, after, 0)
}

fn edge_on(layout: Layout) -> (Before, After, u64) {
    let side = layout.places[0].kind.side;
    queue_in_any_state!(queue, before, layout, SLOT_ORDER);
    queue.run(0, side, 0);

    let after = check(&queue, 1, &before, None);
    in_order(after.retry, before.retry_rank);
    // The slot order is the wait order, so the waiters are met in it.
    let (mut blocked, mut tries) = (false, 0);
    let mut slot_idx = 0;
    while slot_idx < SLOTS {
        let (now, was) = (&after.slots[slot_idx], &before.slots[slot_idx]);
        let kind = before.kinds[slot_idx];
        let waited = before.waits[slot_idx] && kind.fd == 0 && kind.side == side;
        let turn = waited && was.state == State::Flying && !blocked;
        assert!((now.user != 0) == turn);
        if turn {
            tries += 1;
            assert!(tried_at(now.user) == tries);
            blocked = outcome(now.user) == AGAIN && side != Wait::Poll;
            let state = match outcome(now.user) {
                AGAIN => State::Flying,
                DONE => State::Done,
                _ => State::Queued,
            };
            assert!(now.state == state);
        } else {
            assert!(now.state == was.state && now.cancel == was.cancel);
            assert!(now.res == was.res || (waited && side == Wait::Poll));
        }
        slot_idx += 1;
    }
    (before, after, tries)
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_a_readable_edge_runs_in_order_until_one_blocks() {
    let (before, after, tries) = edge_on(at([READ, READS, READ]));
    let state = |at: usize| after.slots[at].state;
    kani::cover!(tries == 3 && after.done[2] == 2, "three ended by one edge");
    kani::cover!(
        tries == 2 && state(0) == State::Done && after.wait[1] == 0 && after.wait[2] == 1,
        "the second blocks the third"
    );
    kani::cover!(
        before.slots[1].state == State::Queued && state(0) == State::Done && after.wait[2] == 1,
        "one ends in front of a delivery not taken and one behind it blocks"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_a_readable_edge_takes_what_ends_off_the_retry_list() {
    let (_, after, tries) = edge_on(THREE.retry([2, 0, 1], 3));
    kani::cover!(
        tries == 3 && after.retry[2] == 0 && after.retry[0] == NONE && after.retry[1] == 1,
        "cut from the middle of the retry list"
    );
    kani::cover!(
        tries == 3 && after.retry[0] == 1 && after.retry[1] == NONE,
        "cut from the end of the retry list"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_a_writable_edge_runs_in_order_until_one_blocks() {
    let (_, after, tries) = edge_on(at([WRITE, WRITE, WRITE]));
    kani::cover!(tries == 3 && after.done[2] == 2, "three ended by one edge");
    kani::cover!(
        tries == 2 && after.wait[0] == NONE && after.wait[1] == 0 && after.wait[2] == 1,
        "the second blocks the third"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_an_edge_leaves_the_other_sides() {
    let seen = |before: &Before, after: &After, tries| {
        kani::cover!(
            tries == 1 && after.wait[0] == NONE && after.wait[1] == 0 && after.wait[2] == 0,
            "the last writer ends beside a reader and a poll"
        );
        kani::cover!(
            tries == 1 && before.slots[2].state == State::Queued && after.done[0] == 1,
            "ends behind a delivery whose descriptor was forgotten"
        );
    };
    one_of!(edge_on, seen,
        at([WRITE, READS, POLL]).retry([1, 0, 2], 1);
        at([READS, AWAY, gone(READS.kind)]).retry([0, 1, 2], 1);
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
#[kani::stub(sys::poll, poll_any)]
fn ready_an_edge_runs_every_poll() {
    let (before, after, tries) = edge_on(at([POLLS, POLL, POLLS]));
    kani::cover!(
        tries == 3 && after.wait[0] == 0 && after.wait[1] == NONE && after.wait[2] == 1,
        "the middle one ends"
    );
    kani::cover!(
        before.slots[0].state == State::Queued && tries == 2,
        "an edge joins a delivery not taken"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_a_retry_runs_each_armed_multishot_once() {
    let (before, after, tries) = retry_all(THREE.wait([1, 0, 2]).retry(SLOT_ORDER, 3));
    kani::cover!(tries == 3 && after.done[2] == 2, "three retried and ended");
    kani::cover!(
        tries == 3 && after.wait[0] == NONE && after.wait[1] == 0 && after.wait[2] == 1,
        "one ends in the middle of its wait list"
    );
    kani::cover!(
        before.slots[0].state == State::Queued && tries == 2,
        "dropped while its delivery waits, taking that puts it back"
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_a_retry_leaves_the_other_waiters() {
    let seen = |before: &Before, after: &After, tries| {
        kani::cover!(
            tries == 2 && after.wait[2] == 0 && after.wait[1] == NONE && after.wait[0] == NONE,
            "two end behind a receive that waits on"
        );
        kani::cover!(
            !before.waits[2] && before.slots[2].on_retry && tries == 1,
            "a forgotten delivery drops off untried"
        );
    };
    one_of!(retry_all, seen,
        at([READS, READS, READ]).wait([2, 1, 0]).retry(SLOT_ORDER, 2);
        at([READS, AWAY, gone(READS.kind)]).retry([0, 2, 1], 2);
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::attempt, attempt_any)]
fn ready_a_retry_that_ends_the_first_owes_the_next_a_try() {
    let (before, after, tries) = retry_all(at([READS, READ, READ]).retry(SLOT_ORDER, 1));
    kani::cover!(
        tries == 1 && after.retry[1] == 0 && after.retry[2] == NONE,
        "the receive behind it is next"
    );
    kani::cover!(
        before.slots[0].state == State::Flying && after.retry[1] == NONE,
        "it goes on, so nobody is owed one"
    );
}

/// The first of a wait list is tried after the last of those before it ended, or stands on
/// the retry list for that. Nothing else stands there.
fn owed_a_try(before: &Before, after: &After, first: usize) {
    let now = &after.slots[first];
    if after.wait[first] != 0 || before.kinds[first].side == Wait::Poll {
        assert!(!now.on_retry);
        return;
    }
    let (mut slot_idx, mut last_end) = (0, 0);
    while slot_idx < SLOTS {
        let ahead = before.waits[slot_idx]
            && before.kinds[slot_idx].fd == before.kinds[first].fd
            && before.kinds[slot_idx].side == before.kinds[first].side
            && before.wait_rank[slot_idx] < before.wait_rank[first];
        if ahead {
            // It is gone, as this one is first.
            assert!(after.slots[slot_idx].state == State::Done);
            last_end = last_end.max(tried_at(after.slots[slot_idx].user));
        }
        slot_idx += 1;
    }
    let tried = tried_at(now.user);
    let owed = last_end > tried;
    // With a delivery not taken it may have dropped off, taking that puts it back.
    assert!(now.on_retry == owed || (owed && now.state == State::Queued));
}

fn retry_all(layout: Layout) -> (Before, After, u64) {
    queue_in_any_state!(queue, before, layout, SLOT_ORDER);
    queue.run_retries();

    let after = check(&queue, FDS, &before, None);
    let (mut slot_idx, mut tries) = (0, 0);
    while slot_idx < SLOTS {
        let (now, was) = (&after.slots[slot_idx], &before.slots[slot_idx]);
        assert!((now.user != 0) == (was.on_retry && was.state == State::Flying));
        owed_a_try(&before, &after, slot_idx);
        if now.user == 0 {
            assert!(now.state == was.state && now.res == was.res && now.cancel == was.cancel);
        } else {
            // In the order of the retry list.
            tries += 1;
            assert!(tried_at(now.user) == tries);
        }
        slot_idx += 1;
    }
    (before, after, tries)
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::timer_remove, no_timer)]
#[kani::stub(Groups::ended, group_ended)]
#[kani::stub(Groups::handed_back, no_buffer)]
fn ready_a_reap_of_a_receive_rearms_or_ends_it() {
    let seen = |before: &Before, after: &After, _| {
        let (was, now) = (&before.slots[1], &after.slots[1]);
        // Only the first of the completions was taken, and any but the target may be done.
        kani::cover!(
            !was.on_retry && was.finished() && after.retry[1] == 2 && after.done[1] == NONE,
            "rearmed behind two retries"
        );
        kani::cover!(
            was.cancel && now.state == State::Done && after.wait[0] == 0 && after.wait[2] == 1,
            "a cancelled one leaves the middle of its wait list"
        );
        kani::cover!(
            was.on_retry && was.finished() && now.state == State::Flying,
            "rearmed while still on the retry list"
        );
    };
    one_of!(reap_target, seen,
        THREE.retry([0, 2, 1], 2), 1;
        THREE.retry([0, 1, 2], 3), 1;
        THREE.retry([2, 1, 0], 2), 2;
        at([READS, READS, AWAY]).retry([1, 0, 2], 1), 0;
        at([READS, AWAY, gone(READ.kind)]), 0;
    );
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Queue::timer_remove, no_timer)]
#[kani::stub(Groups::ended, group_ended)]
#[kani::stub(Groups::handed_back, no_buffer)]
fn ready_a_reap_of_any_other_frees_or_ends_it() {
    // The third and fourth were forgotten, with new waiters on the number they had.
    let seen = |before: &Before, after: &After, _| {
        let (was, now) = (&before.slots[1], &after.slots[1]);
        kani::cover!(
            was.cancel && now.state == State::Done && after.wait[0] == 0 && after.wait[2] == 1,
            "a cancelled one leaves the middle of its wait list"
        );
        kani::cover!(
            !before.waits[1] && was.state == State::Queued && now.state == State::Done,
            "a delivery that outlived its descriptor"
        );
        kani::cover!(after.slots[0].state == State::Free, "freed");
    };
    one_of!(reap_target, seen,
        at([POLLS, POLLS, POLL]), 1;
        at([gone(WRITE.kind), READS, READ]), 0;
        at([READS, gone(READS.kind), READS]), 1;
        at([READS, gone(READS.kind), READS]).retry([0, 1, 2], 3), 1;
    );
}

/// One completion, a longer reap takes one after the other.
fn reap_target(layout: Layout, target: usize) -> (Before, After, u64) {
    let others = [[1, 2], [0, 2], [0, 1]][target];
    let done_order = [target as u32, others[0], others[1]];
    queue_in_any_state!(queue, before, layout, done_order);
    kani::assume(queue.done.head == target as u32);
    // The same number, as a constant.
    queue.done.head = target as u32;
    let mut out = [Cqe::EMPTY];
    assert!(queue.reap_done(&mut out, 0) == 1);

    let after = check(&queue, 1, &before, None);
    let (mut retry_rank, mut done_rank) = (before.retry_rank, before.done_rank);
    let (now, was) = (&after.slots[target], &before.slots[target]);
    if !was.on_retry {
        retry_rank[target] = LAST;
    }
    done_rank[target] = LAST;
    in_order(after.retry, retry_rank);
    in_order(after.done, done_rank);
    let mut slot_idx = 0;
    while slot_idx < SLOTS {
        assert!(target == slot_idx || after.slots[slot_idx].untouched(&before.slots[slot_idx]));
        slot_idx += 1;
    }
    assert!(out[0].res == was.res && out[0].addr.is_none());
    match was.state {
        State::Done => {
            assert!(now.state == State::Free && queue.free == target as u32);
            assert!(now.generation == 1 && queue.live == LAST - 1);
        }
        // The end a cancel left for after the delivery, last in line.
        _ if was.cancel => {
            assert!(now.state == State::Done && now.res == CANCELED);
            assert!(queue.done.tail == target as u32);
        }
        _ => {
            assert!(now.state == State::Flying && now.generation == 0);
            assert!(now.on_retry == before.kinds[target].retries());
        }
    }
    (before, after, 0)
}
