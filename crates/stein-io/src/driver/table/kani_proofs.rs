use super::*;
use crate::op::Kind;
use std::sync::Arc;

fn check_table_invariants(table: &Table) {
    let total = table.slots.len();
    assert!(total <= table.most as usize);
    assert!(table.free_len as usize <= total);
    assert!(table.active <= table.max_live);
    assert!(table.retired_done <= table.active);

    let mut in_free = [false; 4];
    let mut free_idx = 0usize;
    while free_idx < table.free_len as usize {
        let slot_index = table.free[free_idx] as usize;
        assert!(slot_index < total);
        assert!(!in_free[slot_index]);
        in_free[slot_index] = true;
        assert!(matches!(table.slots[slot_index].state, SlotState::Free));
        assert!(table.slots[slot_index].generation & 1 == 0);
        free_idx += 1;
    }

    let mut active = 0u32;
    let mut quarantined = 0u32;
    let mut retired_done = 0u32;
    let mut wrapped_retired = 0usize;

    let mut index = 0usize;
    while index < total {
        let slot = &table.slots[index];
        match &slot.state {
            SlotState::Free => {
                assert!(slot.generation & 1 == 0);
                if !in_free[index] {
                    assert!(slot.generation == 0);
                    wrapped_retired += 1;
                }
            }
            SlotState::InFlight { .. }
            | SlotState::InFlightShared { .. }
            | SlotState::WaitingRearm { .. }
            | SlotState::WaitingStat { .. } => {
                assert!(slot.generation & 1 == 1);
                assert!(!in_free[index]);
                active += 1;
            }
            SlotState::Retired { .. } => {
                assert!(slot.generation & 1 == 1);
                assert!(!in_free[index]);
                active += 1;
                retired_done += 1;
            }
            SlotState::Quarantined { user, .. } => {
                assert!(slot.generation & 1 == 0);
                assert!(!in_free[index]);
                let expected_user = id(index, slot.generation.wrapping_sub(1)).to_user_data();
                assert!(*user == expected_user);
                quarantined += 1;
            }
        }
        index += 1;
    }

    assert!(table.active == active);
    assert!(table.quarantined == quarantined);
    assert!(table.retired_done == retired_done);
    assert!(table.in_flight() == (active - retired_done) as usize);
    assert!(table.retired() == wrapped_retired);
    assert!(
        active as usize + quarantined as usize + table.free_len as usize + wrapped_retired == total
    );
}

/// A table with every slot made and free, slot 0 next. The solver then never follows a
/// `Vec` that grows, which takes it tens of gigabytes. The proofs of a lifecycle and of a
/// shared payload start from an empty table instead.
fn made_table(max_live: usize, quarantine_room: usize) -> Table {
    let mut table = Table::with_quarantine(max_live, quarantine_room);
    while table.add_slot().is_some() {}
    let mut slot_index = table.most;
    while slot_index > 0 {
        slot_index -= 1;
        table.push_free(slot_index);
    }
    table
}

/// Spelled out, as `==` on arrays goes byte by byte.
fn same_fds(left: [RawFd; 2], right: [RawFd; 2]) -> bool {
    left[0] == right[0] && left[1] == right[1]
}

#[kani::proof]
#[kani::unwind(4)]
fn table_lifecycle_cancel_quarantine_reap_invariants() {
    let mut table = Table::with_quarantine(2, 1);
    check_table_invariants(&table);

    let kind_a = match kani::any::<u8>() % 4 {
        0 => Kind::Timeout,
        1 => Kind::Read,
        2 => Kind::Accept,
        _ => Kind::Open,
    };
    let payload_a = match kind_a {
        Kind::Read | Kind::Open => Payload::ArenaBuf { bid: 1, extra: 0 },
        _ => Payload::None,
    };
    let chained_a: bool = kani::any();
    let fd_a: RawFd = if kani::any() { 3 } else { -1 };

    let handle_a = table.insert_in_flight(Op::new(kind_a, fd_a), payload_a);
    assert!(handle_a.is_some());
    let Some(handle_a) = handle_a else { return };
    // Only a chained op that names a descriptor pins it.
    let pins = chained_a && fd_a >= 0;
    let pinned = table.mark_submitted(handle_a, queue::Key(10), chained_a);
    assert!(pinned.is_some() == pins);
    assert!(pinned.is_none_or(|fds| same_fds(fds, [fd_a, -1])));
    check_table_invariants(&table);

    let cancel_a: bool = kani::any();
    if cancel_a {
        // What the kernel may still write, land in or look up stays until its last word.
        let creates_fd = matches!(kind_a, Kind::Accept | Kind::Open);
        let has_payload = matches!(kind_a, Kind::Read | Kind::Open);
        let must_wait = has_payload || creates_fd || pins;
        let cancelled = table.cancel_in_flight(handle_a);
        assert!(cancelled.is_some_and(|hit| hit.key == queue::Key(10) && hit.op.kind == kind_a));
        assert!(table.quarantined == u32::from(must_wait));
        kani::cover!(!must_wait, "freed at once");
        kani::cover!(
            pins && !has_payload && !creates_fd,
            "held for its descriptor alone"
        );
        assert!(!table.is_live(handle_a));
        check_table_invariants(&table);

        // Second op can still be inserted while handle_a is quarantined or freed.
        let handle_b = table.insert_in_flight(
            Op::new(Kind::ReadMem, 5),
            Payload::Region(Span::new(0, true, 0, 16, 0)),
        );
        assert!(handle_b.is_some());
        check_table_invariants(&table);

        let reaped = table.reap_quarantined(handle_a.to_user_data());
        assert!(reaped.is_some() == must_wait);
        if let Some((kind, chained_fds, payload)) = reaped {
            assert!(kind == kind_a);
            let pinned_fd = if pins { fd_a } else { -1 };
            assert!(same_fds(chained_fds, [pinned_fd, -1]));
            assert!(payload.is_none() == !has_payload);
        }
        check_table_invariants(&table);
        if let Some(handle_b) = handle_b {
            assert!(table.retire_slot(handle_b).is_some());
            assert!(table.free_retired(handle_b));
            check_table_invariants(&table);
        }
    } else {
        let ended = table.retire_slot(handle_a);
        assert!(ended.is_some_and(|ended| ended.kind == kind_a && ended.chained == pins));
        check_table_invariants(&table);
        assert!(table.retire_slot(handle_a).is_none());
        assert!(table.free_active(handle_a).is_none());
        assert!(table.free_retired(handle_a));
        assert!(!table.free_retired(handle_a));
        check_table_invariants(&table);
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn table_rearm_and_waiting_stat_invariants() {
    let mut table = made_table(2, 1);

    // WaitingRearm lifecycle through unpark, stop, or cancel.
    let recv = table.insert_in_flight(Op::new(Kind::Recv, 4), Payload::None);
    assert!(recv.is_some());
    let Some(recv) = recv else { return };
    assert!(table.park_rearm(recv));
    check_table_invariants(&table);

    let mode: u8 = kani::any();
    match mode % 3 {
        0 => {
            assert!(table.unpark_rearm(recv).is_some());
            assert!(table.first_rearm().is_none());
            assert!(table.retire_slot(recv).is_some());
            assert!(table.free_retired(recv));
        }
        1 => {
            assert!(table.retire_slot(recv).is_some());
            assert!(table.free_retired(recv));
        }
        _ => {
            assert!(table.free_active(recv).is_some());
        }
    }
    assert!(table.first_rearm().is_none() && table.last_rearm().is_none());
    check_table_invariants(&table);

    // Open + WaitingStat attachment path.
    let open = table.insert_in_flight(
        Op::new(Kind::Open, 7),
        Payload::ArenaBuf { bid: 1, extra: 0 },
    );
    assert!(open.is_some());
    let Some(open) = open else { return };
    let stat = table.insert_waiting_stat(2);
    assert!(stat.is_some());
    let Some(stat) = stat else { return };
    table.attach_stat(open, stat);
    assert!(table.waiting_stat(open) == Some(stat));
    check_table_invariants(&table);

    if kani::any() {
        let cancelled = table.cancel_in_flight(open);
        assert!(cancelled.is_some());
        if let Some(cancelled) = cancelled {
            assert!(cancelled.waiting_stat == Some(stat));
        }
        assert!(table.retire_slot(stat).is_some());
        assert!(table.free_retired(stat));
        assert!(table.reap_quarantined(open.to_user_data()).is_some());
    } else {
        assert!(table.free_active(stat).is_some());
        assert!(table.retire_slot(open).is_some());
        assert!(table.free_retired(open));
    }
    check_table_invariants(&table);
}

/// Three waiting receives leave in any order, and the rest keep theirs.
#[kani::proof]
#[kani::unwind(5)]
fn table_waiting_receives_stay_in_order() {
    let mut table = made_table(3, 0);
    let mut waiting = [None; 3];
    for entry in &mut waiting {
        let recv = table.insert_in_flight(Op::new(Kind::Recv, 4), Payload::None);
        assert!(recv.is_some_and(|recv| table.park_rearm(recv)));
        *entry = recv;
    }
    for _ in 0..2 {
        let leaves: usize = kani::any();
        kani::assume(leaves < 3);
        if let Some(recv) = waiting[leaves].take() {
            match kani::any() {
                true => assert!(table.unpark_rearm(recv).is_some()),
                false => assert!(table.free_active(recv).is_some()),
            }
        }
        let mut at = table.first_rearm();
        let mut last = None;
        for recv in waiting.iter().flatten() {
            assert!(at == Some(*recv));
            last = at;
            at = table.next_rearm(*recv);
        }
        assert!(at.is_none());
        assert!(table.last_rearm() == last);
    }
}

// Two proofs and not one symbolic choice, which takes the solver tens of gigabytes.
#[kani::proof]
#[kani::unwind(6)]
fn table_generation_wrap_retires_a_freed_slot() {
    check_generation_wrap(false);
}

#[kani::proof]
#[kani::unwind(6)]
fn table_generation_wrap_retires_a_quarantined_slot() {
    check_generation_wrap(true);
}

fn check_generation_wrap(via_quarantine: bool) {
    let mut table = made_table(1, 1);

    // Seed slot 0 near u32::MAX so the second lifecycle wraps generation to 0.
    table.slots[0].generation = u32::MAX - 3;

    let first = table.insert_in_flight(Op::new(Kind::Timeout, -1), Payload::None);
    assert!(first.is_some());
    let Some(first) = first else { return };
    assert!(first.slot() == 0 && first.generation() == u32::MAX - 2);
    assert!(table.free_active(first).is_some());

    // Stale first handle must never match again.
    assert!(table.get(first).is_none());
    assert!(table.get_mut(first).is_none());
    assert!(table.free_active(first).is_none());

    let payload = if via_quarantine {
        Payload::ArenaBuf { bid: 7, extra: 0 }
    } else {
        Payload::None
    };
    let last = table.insert_in_flight(Op::new(Kind::Read, 4), payload);
    assert!(last.is_some());
    let Some(last) = last else { return };
    assert!(last.slot() == 0 && last.generation() == u32::MAX);
    assert!(table.retired() == 0);

    if via_quarantine {
        assert!(table.cancel_in_flight(last).is_some());
        assert!(table.get(last).is_none());
        assert!(table.get(first).is_none());
        assert!(!table.is_live(last));
        assert!(table.retired() == 0);
        assert!(table.reap_quarantined(last.to_user_data()).is_some());
    } else {
        assert!(table.free_active(last).is_some());
    }

    assert!(table.retired() == 1);
    assert!(table.get(first).is_none());
    assert!(table.get(last).is_none());
    assert!(table.free_active(last).is_none());
    assert!(table.reap_quarantined(last.to_user_data()).is_none());

    // Slot 0 must never be handed out again. Only headroom slot 1 remains available.
    let next = table.insert_in_flight(Op::new(Kind::Timeout, -1), Payload::None);
    assert!(next.is_some());
    if let Some(next) = next {
        assert!(next.slot() == 1);
    }
    check_table_invariants(&table);
}

#[kani::proof]
fn table_span_bitpacking_roundtrip() {
    let region: u16 = kani::any();
    kani::assume((region as usize) < REGIONS);
    let writes: bool = kani::any();
    let at: usize = kani::any();
    let len: u32 = kani::any();
    kani::assume(at.checked_add(len as usize).is_some());
    let pos: u32 = kani::any();
    kani::assume(pos <= SPAN_POS_MASK);
    let new_pos: u32 = kani::any();
    kani::assume(new_pos <= SPAN_POS_MASK);

    let mut span = Span::new(region, writes, at, len, pos);
    assert!(span.region() == region);
    assert!(span.writes() == writes);
    assert!(span.pos() == pos);
    assert!(span.end() == at + len as usize);
    span.set_pos(new_pos);
    assert!(span.region() == region);
    assert!(span.writes() == writes);
    assert!(span.pos() == new_pos);
}

#[kani::proof]
#[kani::unwind(6)]
fn table_next_live_yields_smallest_live_slot() {
    let mut table = made_table(3, 1);
    let mut is_slot_live = [false; 4];
    let mut idx = 0usize;
    while idx < 3 {
        let mode: u8 = kani::any();
        match mode % 4 {
            0 => {
                if let Some(handle) =
                    table.insert_in_flight(Op::new(Kind::Timeout, -1), Payload::None)
                {
                    is_slot_live[handle.slot() as usize] = true;
                }
            }
            1 => {
                if let Some(handle) = table.insert_waiting_stat(1) {
                    is_slot_live[handle.slot() as usize] = true;
                }
            }
            2 => {
                if let Some(handle) =
                    table.insert_in_flight(Op::new(Kind::Timeout, -1), Payload::None)
                {
                    let _ = table.retire_slot(handle);
                }
            }
            _ => {
                if let Some(handle) = table.insert_in_flight(
                    Op::new(Kind::Read, 2),
                    Payload::ArenaBuf { bid: 0, extra: 0 },
                ) {
                    let _ = table.cancel_in_flight(handle);
                }
            }
        }
        idx += 1;
    }

    let from: u32 = kani::any();
    kani::assume(from <= 5);
    let got = table.next_live(from);

    let mut expected_slot = None;
    let mut scan = from as usize;
    while scan < 4 {
        if is_slot_live[scan] {
            expected_slot = Some(scan as u32);
            break;
        }
        scan += 1;
    }

    assert!(got.is_some() == expected_slot.is_some());
    if let (Some(handle), Some(exp)) = (got, expected_slot) {
        assert!(handle.slot() == exp);
        assert!(handle.generation() == table.slots[exp as usize].generation);
        assert!(table.is_live(handle));
    }
}

/// The kernel reads a shared payload through a raw pointer, so the allocation stays until
/// it is done, also past a cancel.
#[kani::proof]
#[kani::unwind(5)]
fn table_shared_payload_outlives_the_kernels_use() {
    const LEN: u32 = 4;
    let mut table = Table::with_quarantine(1, 1);
    let data: Shared = Arc::new([1u8, 2, 3, 4]);
    let ptr = (*data).as_ref().as_ptr();
    let mut op = Op::new(Kind::SendShared, 5);
    op.len = LEN;
    let held = Held {
        data: Arc::clone(&data),
        ptr,
    };
    let send = table.insert_in_flight(op, Payload::Shared(held));
    assert!(send.is_some());
    let Some(send) = send else { return };
    let chained: bool = kani::any();
    let pinned = table.mark_submitted(send, queue::Key(10), chained);
    assert!(pinned.is_some() == chained);

    // A short send resumes where it ended, inside the same bytes.
    let sent: u32 = kani::any();
    match table.advance_send_shared(send, sent) {
        Some(rest) => {
            assert!(sent <= LEN);
            assert!(rest.ptr().cast_const() == ptr.wrapping_add(sent as usize));
            assert!(rest.len() == (LEN - sent) as usize);
        }
        None => assert!(sent > LEN),
    }
    if kani::any() {
        assert!(table.mark_stopping(send) == Some(queue::Key(10)));
    }
    assert!(Arc::strong_count(&data) == 2);
    check_table_invariants(&table);

    let cancel: bool = kani::any();
    if cancel {
        drop(table.cancel_in_flight(send));
        assert!(table.quarantined == 1);
        assert!(Arc::strong_count(&data) == 2);
        assert!(table.advance_send_shared(send, 0).is_none());
        check_table_invariants(&table);
        let reaped = table.reap_quarantined(send.to_user_data());
        assert!(reaped.is_some_and(|(kind, _, _)| kind == Kind::SendShared));
    } else {
        assert!(table.retire_slot(send).is_some());
        assert!(table.free_retired(send));
    }
    assert!(Arc::strong_count(&data) == 1);
    check_table_invariants(&table);
    kani::cover!(cancel && sent == 2, "cancelled halfway");
}

/// What the script of the other proofs leaves out, one op through any three changes.
#[kani::proof]
#[kani::unwind(5)]
fn table_any_three_changes_keep_the_invariants() {
    let mut table = made_table(1, 1);
    let read = table.insert_in_flight(Op::new(Kind::Read, 4), Payload::None);
    assert!(read.is_some());
    let Some(read) = read else { return };
    // Without a key, as before its push, there is nothing to stop.
    let submitted: bool = kani::any();
    if submitted {
        assert!(table.mark_submitted(read, queue::Key(10), false).is_none());
    }
    let mut waiting = false;
    let mut unparked = false;
    let mut buffer = None;
    let mut live = true;
    let mut step = 0usize;
    while step < 3 {
        match kani::any::<u8>() % 7 {
            0 if buffer.is_none() => {
                assert!(table.park_rearm(read) == (live && !waiting));
                waiting = live;
            }
            1 => {
                assert!(table.unpark_rearm(read).is_some() == (live && waiting));
                // It goes out again under a new key.
                unparked |= live && waiting;
                waiting = false;
            }
            2 if buffer.is_none() => {
                let bid: u16 = kani::any();
                table.set_arena_buf(read, bid);
                buffer = (live && !waiting).then_some(bid);
            }
            3 => {
                assert!(table.take_arena_buf(read) == buffer.take());
            }
            4 => {
                assert!(
                    table.mark_stopping(read).is_some()
                        == (live && !waiting && submitted && !unparked)
                );
            }
            5 => {
                let must_wait = buffer.is_some();
                let hit = table.cancel_in_flight(read).is_some();
                assert!(hit == (live && !waiting));
                if hit {
                    assert!(table.quarantined == u32::from(must_wait));
                    kani::cover!(must_wait, "cancelled with a buffer");
                    (live, buffer) = (false, None);
                }
            }
            _ => {
                assert!(table.free_active(read).is_some() == live);
                (live, waiting, buffer) = (false, false, None);
            }
        }
        assert!(table.is_live(read) == live);
        assert!(table.first_rearm() == (live && waiting).then_some(read));
        check_table_invariants(&table);
        step += 1;
    }
    kani::cover!(live && waiting, "ends waiting");
    kani::cover!(live && buffer.is_some(), "ends with a buffer");
}
