use super::*;
use crate::op::Kind;

fn check_table_invariants(table: &Table) {
    let total = table.slots.len();
    assert!(table.free_len as usize <= total);
    assert!(table.active <= table.max_live);
    assert!(table.retired_done <= table.active);
    assert!(table.high_water as usize <= total);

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

#[kani::proof]
#[kani::unwind(4)]
fn table_lifecycle_cancel_quarantine_reap_invariants() {
    let mut table = Table::with_quarantine(2, 1);
    check_table_invariants(&table);

    let kind_a = match kani::any::<u8>() % 3 {
        0 => Kind::Timeout,
        1 => Kind::Read,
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
    let _ = table.mark_submitted(handle_a, queue::Key(10), chained_a);
    check_table_invariants(&table);

    let cancel_a: bool = kani::any();
    if cancel_a {
        let before_q = table.quarantined;
        assert!(table.cancel_in_flight(handle_a).is_some());
        check_table_invariants(&table);

        // Second op can still be inserted while handle_a is quarantined or freed.
        let handle_b = table.insert_in_flight(
            Op::new(Kind::ReadMem, 5),
            Payload::Region(Span::new(0, true, 0, 16, 0)),
        );
        assert!(handle_b.is_some());
        check_table_invariants(&table);

        if table.quarantined > before_q {
            assert!(table.reap_quarantined(handle_a.to_user_data()).is_some());
            check_table_invariants(&table);
        }
        if let Some(handle_b) = handle_b {
            assert!(table.retire_slot(handle_b).is_some());
            assert!(table.free_active(handle_b).is_some());
            check_table_invariants(&table);
        }
    } else {
        assert!(table.retire_slot(handle_a).is_some());
        check_table_invariants(&table);
        assert!(table.free_active(handle_a).is_some());
        check_table_invariants(&table);
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn table_rearm_and_waiting_stat_invariants() {
    let mut table = Table::with_quarantine(2, 1);

    // WaitingRearm lifecycle through unpark, stop, or cancel.
    let recv = table.insert_in_flight(Op::new(Kind::Recv, 4), Payload::None);
    assert!(recv.is_some());
    let Some(recv) = recv else { return };
    assert!(table.park_rearm(recv, 0));
    check_table_invariants(&table);

    let mode: u8 = kani::any();
    match mode % 3 {
        0 => {
            assert!(table.unpark_rearm(recv).is_some());
            assert!(table.retire_slot(recv).is_some());
            assert!(table.free_active(recv).is_some());
        }
        1 => {
            assert!(table.retire_slot(recv).is_some());
            assert!(table.free_active(recv).is_some());
        }
        _ => {
            assert!(table.free_active(recv).is_some());
        }
    }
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
        assert!(table.free_active(stat).is_some());
        assert!(table.reap_quarantined(open.to_user_data()).is_some());
    } else {
        assert!(table.free_active(stat).is_some());
        assert!(table.retire_slot(open).is_some());
        assert!(table.free_active(open).is_some());
    }
    check_table_invariants(&table);
}

#[kani::proof]
#[kani::unwind(6)]
fn table_aba_prevention_and_wrap_to_zero_retirement() {
    let via_quarantine: bool = kani::any();
    let mut table = Table::with_quarantine(1, 1);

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
    let mut table = Table::with_quarantine(3, 1);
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
