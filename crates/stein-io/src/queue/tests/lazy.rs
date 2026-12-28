//! Slots are made on first use and sides written by the ops that need one, so what a queue
//! touches follows its peak use.

use super::*;

fn start(want: Want, store: Owned) -> Queue {
    Queue::new(store, Setup::new(want)).expect("a queue")
}

fn finish(queue: &mut Queue, users: core::ops::Range<u64>) {
    let mut seen = Vec::new();
    for user in users {
        assert_eq!(wait(queue, user, &mut seen).result(), Ok(0));
    }
    assert_eq!(queue.in_flight(), 0);
}

/// Whether the page of `at` is in memory, `None` if it is not mapped.
#[cfg(target_os = "linux")]
fn page_resident(at: *mut u8) -> Option<bool> {
    let page_start = at.map_addr(|addr| addr & !(page_size() - 1));
    let mut resident = 0u8;
    // SAFETY: only asks about one page, and writes one byte for it.
    let code = unsafe { libc::mincore(page_start.cast(), 1, &mut resident) };
    (code == 0).then_some(resident & 1 == 1)
}

fn a_new_queue_has_made_no_slot_and_offers_them_all(want: Want) {
    let mut queue = start(want, Owned::new(100, 64));
    assert_eq!(queue.slots.len(), 0);
    assert_eq!(queue.room(), 100);
}

fn slots_follow_peak_use_and_not_the_total(want: Want) {
    let mut queue = start(want, Owned::new(100, 64));
    for round in 0..50 {
        for user in 0..3 {
            queue.push(Op::Nop, user).expect("push");
        }
        finish(&mut queue, 0..3);
        assert_eq!(queue.slots.len(), 3, "round {round}");
    }
}

fn the_limit_is_exact_though_the_mapping_holds_more(want: Want) {
    let mut queue = start(want, Owned::new(5, 64));
    assert!(queue.slots.capacity() > 5, "nothing was rounded up");
    for round in 0..2 {
        for user in 0..5 {
            let key = queue.push(Op::Nop, user).expect("push");
            assert!(round > 0 || key.slot() == user as u32, "slots in order");
        }
        assert_eq!(queue.room(), 0);
        assert!(matches!(queue.push(Op::Nop, 9), Err(IoError::OpsFull)));
        finish(&mut queue, 0..5);
        assert_eq!((queue.room(), queue.slots.len()), (5, 5), "round {round}");
    }
}

fn a_key_of_a_slot_never_made_cancels_nothing(want: Want) {
    let mut queue = start(want, Owned::new(8, 64));
    assert!(!queue.cancel(Key::new(0, 0)));
    queue.push(Op::Nop, 0).expect("push");
    for slot in [1, 7, 8, NONE] {
        assert!(!queue.cancel(Key::new(slot, 0)), "slot {slot}");
    }
    finish(&mut queue, 0..1);
}

/// A retired slot takes one from the limit, and the slots not made yet still serve.
fn a_slot_that_retires_leaves_the_unmade_ones(want: Want) {
    let mut queue = start(want, Owned::new(3, 64));
    let first = queue.fresh_slot().expect("a slot");
    queue.slots[first as usize].generation = u32::MAX;
    queue.push(Op::Nop, 0).expect("push");
    finish(&mut queue, 0..1);
    assert_eq!((queue.retired_slots(), queue.room()), (1, 2));
    assert_eq!(queue.slots.len(), 1);
    for round in 0..2 {
        for user in 0..2 {
            let key = queue.push(Op::Nop, user).expect("push");
            assert_ne!(key.slot(), first, "round {round}");
        }
        assert_eq!(queue.room(), 0);
        assert!(matches!(queue.push(Op::Nop, 9), Err(IoError::OpsFull)));
        finish(&mut queue, 0..2);
        assert_eq!((queue.room(), queue.slots.len()), (2, 3), "round {round}");
    }
}

fn a_slot_count_no_key_can_name_is_refused(want: Want) {
    for ops in [0, MAX_SLOTS as usize + 1, usize::MAX] {
        let refused = Queue::new(Owned::with_rings(ops, 7, 1), Setup::new(want))
            .err()
            .expect("started");
        assert!(matches!(refused.error, IoError::TooManySlots(count) if count == ops));
        let store = refused.store;
        assert_eq!((store.ops, store.fds, store.pages), (ops, 7, 1));
    }
}

/// What the kernel may still write stays mapped once a drain gave up.
#[cfg(target_os = "linux")]
fn an_abandoned_queue_leaves_its_kernel_memory_mapped(want: Want) {
    let mut queue = start(want, Owned::with_rings(4, 64, 1));
    let after = Duration::from_secs(60);
    queue.push(Op::Timeout { after }, 1).expect("timeout");
    let views = [queue.rings.at(0), queue.sides.at(0).cast()];
    queue.abandon();
    assert!(queue.taken, "the drop would drain again");
    drop(queue);
    assert!(views.iter().all(|view| page_resident(*view).is_some()));
}

/// `live` one too high stands for an op the kernel never ends.
#[cfg(target_os = "linux")]
fn stuck(want: Want) -> (Queue, [*mut u8; 2]) {
    let mut queue = start(want, Owned::with_rings(4, 64, 1));
    queue.live += 1;
    let views = [queue.rings.at(0), queue.sides.at(0).cast()];
    (queue, views)
}

#[cfg(target_os = "linux")]
fn a_drop_whose_drain_times_out_leaves_the_mapping(want: Want) {
    let (queue, views) = stuck(want);
    drop(queue);
    assert!(views.iter().all(|view| page_resident(*view).is_some()));
}

#[cfg(target_os = "linux")]
fn a_store_whose_drain_times_out_is_lost_with_the_mapping(want: Want) {
    let (queue, views) = stuck(want);
    assert!(queue.into_store().is_none(), "gave the store back");
    assert!(views.iter().all(|view| page_resident(*view).is_some()));
}

/// Ring pages of 16 TiB, so eight leaked mappings use up the address space.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn huge(fds: usize) -> Owned {
    Owned::with_rings(4, fds, (1 << 44) / page_size())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn a_queue_that_ends_unmaps_its_memory(want: Want) {
    for round in 0..10 {
        drop(start(want, huge(64)));
        let store = start(want, huge(64)).into_store();
        assert!(store.is_some(), "round {round}");
    }
}

#[cfg(target_os = "linux")]
fn a_side_is_touched_only_by_an_op_that_needs_it(want: Want) {
    let mut got = [0u8; 4];
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
    socket.set_nonblocking(true).expect("nonblocking");
    let mut queue = start(want, Owned::new(1000, 64));
    let first = queue.sides.at(0).cast();
    let last = queue.sides.at(999).cast();
    assert_eq!([first, last].map(page_resident), [Some(false), Some(false)]);
    for user in 0..1000 {
        queue.push(Op::Nop, user).expect("push");
    }
    finish(&mut queue, 0..1000);
    assert_eq!([first, last].map(page_resident), [Some(false), Some(false)]);
    let fd = Fd::Raw(socket.as_raw_fd());
    let mem = mem(&mut got);
    let key = queue.push(Op::RecvFrom { fd, mem }, 0).expect("push");
    let used = queue.sides.at(key.slot() as usize).cast();
    assert_eq!(page_resident(used), Some(true));
}

/// `Pinned::at` clamps, so slots past a view cut short would share a side.
fn every_slot_has_a_side_of_its_own(want: Want) {
    let queue = start(want, Owned::new(5, 64));
    let base = queue.sides.at(0).addr();
    for index in 0..=5 {
        let offset = queue.sides.at(index).addr() - base;
        assert_eq!(offset, index * size_of::<Side>());
    }
}

both!(
    a_new_queue_has_made_no_slot_and_offers_them_all,
    slots_follow_peak_use_and_not_the_total,
    the_limit_is_exact_though_the_mapping_holds_more,
    a_key_of_a_slot_never_made_cancels_nothing,
    a_slot_that_retires_leaves_the_unmade_ones,
    a_slot_count_no_key_can_name_is_refused,
    #[cfg(target_os = "linux")]
    an_abandoned_queue_leaves_its_kernel_memory_mapped,
    #[cfg(target_os = "linux")]
    a_drop_whose_drain_times_out_leaves_the_mapping,
    #[cfg(target_os = "linux")]
    a_store_whose_drain_times_out_is_lost_with_the_mapping,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    a_queue_that_ends_unmaps_its_memory,
    #[cfg(target_os = "linux")]
    a_side_is_touched_only_by_an_op_that_needs_it,
    every_slot_has_a_side_of_its_own,
);

#[cfg(all(uring, target_pointer_width = "64"))]
#[test]
fn a_ring_starts_with_the_most_slots_a_key_can_name() {
    let mut queue = start(Want::Uring, Owned::new(MAX_SLOTS as usize, 0));
    assert_eq!(queue.room(), MAX_SLOTS as usize);
}

/// The chain fills the 4096 entry ring, so the nop that ends it has no room and the push
/// fails with its slot just made.
#[cfg(uring)]
#[test]
fn a_push_refused_by_a_broken_chain_leaves_its_fresh_slot_free() {
    let mut queue = start(Want::Uring, Owned::new(4097, 0));
    for user in 0..4096 {
        queue.link();
        queue.push(Op::Nop, user).expect("member");
    }
    queue.break_chain();
    assert_eq!((queue.chain, queue.slots.len()), (Chain::Broken, 4096));
    for _ in 0..2 {
        assert!(matches!(queue.push(Op::Nop, 4096), Err(IoError::OpsFull)));
        assert_eq!((queue.slots.len(), queue.free), (4097, 4096));
        assert_eq!((queue.room(), queue.in_flight()), (1, 4096));
    }
    queue.submit().expect("submit");
    let key = queue.push(Op::Nop, 4096).expect("the slot again");
    assert_eq!((key.slot(), queue.room()), (4096, 0));
}

/// The ring needs no watches or timers, so no `fds` is too many for it, and the number
/// still comes back.
#[cfg(uring)]
#[test]
fn a_ring_makes_no_watches_and_no_timers() {
    let queue = start(Want::Uring, Owned::new(4, usize::MAX));
    assert_eq!(
        (queue.watches.capacity(), queue.timer_heap.capacity()),
        (0, 0)
    );
    let store = queue.into_store().expect("nothing in flight");
    assert_eq!(store.fds, usize::MAX);
}

#[test]
fn a_store_keeps_its_sizes_and_a_grown_watch_table_across_backends() {
    let mut queue = start(Want::READINESS, Owned::with_rings(6, 16, 2));
    assert_eq!(queue.watches.len(), 16);
    let (rx, _tx) = crate::queue::fds::pipe(true).expect("pipe");
    let high = rustix::io::fcntl_dupfd_cloexec(&rx, 100).expect("dup");
    let readable = Op::Poll {
        fd: Fd::Raw(high.as_raw_fd()),
        events: libc::POLLIN as u32,
        multi: false,
    };
    queue.push(readable, 1).expect("poll");
    let grown = queue.watches.len();
    assert!(grown > 100);
    let mut store = queue.into_store().expect("cancelled");
    for &want in WANTS.iter().chain(WANTS) {
        assert_eq!((store.ops, store.fds, store.pages), (6, grown, 2));
        let mut queue = start(want, store);
        let watched = if want == Want::READINESS { grown } else { 0 };
        assert_eq!(queue.watches.len(), watched, "{want:?}");
        assert!(queue.watches.iter().all(|watch| *watch == Watch::EMPTY));
        assert_eq!((queue.slots.len(), queue.room()), (0, 6));
        queue.push(Op::Nop, 0).expect("push");
        finish(&mut queue, 0..1);
        store = queue.into_store().expect("nothing in flight");
    }
}

#[test]
fn the_timer_heap_has_room_for_a_timer_a_slot_and_never_moves() {
    let mut queue = start(Want::READINESS, Owned::new(9, 0));
    assert!(queue.timer_heap.capacity() >= 9);
    let place = queue.timer_heap.as_ptr();
    for user in 0..9 {
        let after = Duration::from_secs(60);
        queue.push(Op::Timeout { after }, user).expect("timeout");
    }
    assert_eq!(queue.timer_heap.len(), 9);
    assert_eq!(queue.timer_heap.as_ptr(), place, "the heap moved");
}

/// A side starts as zeros, so the fields of another crate's types must be zeros when new.
#[cfg(uring)]
#[test]
fn the_ring_types_of_a_new_side_are_zeros() {
    fn is_zeros<T>(value: &T) -> bool {
        let start: *const T = value;
        // SAFETY: both types are integers without padding.
        let bytes = unsafe { core::slice::from_raw_parts(start.cast::<u8>(), size_of::<T>()) };
        bytes.iter().all(|byte| *byte == 0)
    }
    let side = Side::new();
    assert!(is_zeros(&side.ts) && is_zeros(&side.how));
}

#[test]
fn a_queue_made_for_no_descriptors_still_refuses_to_wait_on_one() {
    let mut queue = start(Want::READINESS, Owned::new(2, 0));
    let (rx, _tx) = crate::queue::fds::pipe(true).expect("pipe");
    let readable = Op::Poll {
        fd: Fd::Raw(rx.as_raw_fd()),
        events: libc::POLLIN as u32,
        multi: false,
    };
    assert_eq!(one(&mut queue, readable, 1).result(), Err(Errno::MFILE));
    assert_eq!(queue.watches.len(), 0);
}

/// The watch table comes last, so this fails with the kernel memory and slots mapped.
#[test]
fn a_watch_table_that_cannot_be_had_is_refused_and_the_store_comes_back() {
    // The allocator refuses the first, no layout holds the second.
    for fds in [isize::MAX as usize / size_of::<Watch>(), usize::MAX] {
        let refused = Queue::new(Owned::with_rings(6, fds, 1), Setup::new(Want::READINESS))
            .err()
            .expect("started");
        assert!(matches!(refused.error, IoError::Kernel(Errno::NOMEM)));
        let store = refused.store;
        assert_eq!((store.ops, store.fds, store.pages), (6, fds, 1));
    }
}

/// The kernel memory is mapped by then, and a refusal gives it back.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn a_refused_watch_table_unmaps_the_rest() {
    for _ in 0..10 {
        assert!(Queue::new(huge(usize::MAX), Setup::new(Want::READINESS)).is_err());
    }
    drop(start(Want::READINESS, huge(64)));
}

/// The products first and then the sums. A wrapped product would come out small and map.
#[test]
fn a_kernel_mapping_whose_size_overflows_is_refused() {
    let page_bytes = page_size();
    let side_bytes = size_of::<Side>();
    let sizes = [
        (1, usize::MAX / page_bytes + 1),
        (usize::MAX / side_bytes + 1, 1),
        (usize::MAX / side_bytes, usize::MAX / page_bytes),
        (usize::MAX / side_bytes, 0),
    ];
    for (ops, pages) in sizes {
        let refused = slot::reserve_kernel(ops, pages, page_bytes).err();
        assert!(
            matches!(refused, Some(IoError::Kernel(Errno::NOMEM))),
            "{ops} sides and {pages} pages"
        );
    }
}
