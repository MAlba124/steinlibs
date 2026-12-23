#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use super::*;
use crate::op::Kind;

fn op() -> Op {
    Op::new(Kind::Timeout, -1)
}

fn shared_payload(bytes: Vec<u8>) -> (Payload, Weak<dyn AsRef<[u8]> + Send + Sync>) {
    let data: Shared = Arc::new(bytes);
    let weak = Arc::downgrade(&data);
    let ptr = (*data).as_ref().as_ptr();
    (Payload::Shared(Held { data, ptr }), weak)
}

fn assert_invariants(table: &Table) {
    let mut free_set = HashSet::new();
    for &slot_index in &table.free[..table.free_len as usize] {
        let index = slot_index as usize;
        assert!(index < table.slots.len(), "free index out of range");
        assert!(
            free_set.insert(index),
            "duplicate slot {index} in free list"
        );
        let slot = &table.slots[index];
        assert!(
            matches!(slot.state, SlotState::Free),
            "non-free slot {index} on free list"
        );
        assert_eq!(
            slot.generation & 1,
            0,
            "free slot {index} has odd generation"
        );
    }

    let mut active = 0u32;
    let mut quarantined = 0u32;
    let mut retired_done = 0u32;
    let mut wrapped_retired = 0usize;

    for (index, slot) in table.slots.iter().enumerate() {
        match &slot.state {
            SlotState::Free => {
                assert_eq!(
                    slot.generation & 1,
                    0,
                    "Free slot {index} must have even gen"
                );
                if !free_set.contains(&index) {
                    assert_eq!(
                        slot.generation, 0,
                        "Free slot {index} missing from free list must have gen 0"
                    );
                    wrapped_retired += 1;
                }
            }
            SlotState::InFlight { .. }
            | SlotState::InFlightShared { .. }
            | SlotState::WaitingRearm { .. }
            | SlotState::WaitingStat { .. } => {
                assert_eq!(
                    slot.generation & 1,
                    1,
                    "live slot {index} must have odd gen"
                );
                assert!(!free_set.contains(&index), "live slot {index} in free list");
                active += 1;
            }
            SlotState::Retired { .. } => {
                assert_eq!(
                    slot.generation & 1,
                    1,
                    "retired-done slot {index} must have odd gen"
                );
                assert!(
                    !free_set.contains(&index),
                    "retired-done slot {index} in free list"
                );
                active += 1;
                retired_done += 1;
            }
            SlotState::Quarantined { user, .. } => {
                assert_eq!(
                    slot.generation & 1,
                    0,
                    "quarantined slot {index} must have even gen"
                );
                assert!(
                    !free_set.contains(&index),
                    "quarantined slot {index} in free list"
                );
                let expected = id(index, slot.generation.wrapping_sub(1)).to_user_data();
                assert_eq!(*user, expected, "quarantined user mismatch at slot {index}");
                quarantined += 1;
            }
        }
    }

    assert_eq!(table.active, active, "active count drift");
    assert_eq!(table.quarantined, quarantined, "quarantined count drift");
    assert_eq!(table.retired_done, retired_done, "retired_done count drift");
    assert_eq!(
        table.retired(),
        wrapped_retired,
        "wrapped retired count drift"
    );
    assert_eq!(
        table.in_flight(),
        (active - retired_done) as usize,
        "in_flight count drift"
    );
    assert!(table.active <= table.max_live, "active exceeded max_live");
    assert_eq!(
        active as usize + quarantined as usize + table.free_len as usize + wrapped_retired,
        table.slots.len(),
        "slot partition equation broken"
    );
    assert!(table.slots.len() <= table.most as usize, "too many slots");
}

/// Review 2 finding 7, a slot whose generation wraps would hand a stale id its op back.
#[test]
fn a_slot_whose_generation_would_wrap_is_retired() {
    let mut table = Table::new(1);
    let first = table.insert_in_flight(op(), Payload::None).expect("slot");
    table.free_active(first).expect("live");
    table.slots[0].generation = u32::MAX - 1;
    let last = table.insert_in_flight(op(), Payload::None).expect("slot");
    assert_eq!(table.retired(), 0, "a live slot is not retired");
    assert!(table.free_active(last).is_some());
    assert_eq!(table.retired(), 1, "the retired slot is counted");
    assert!(
        table.insert_in_flight(op(), Payload::None).is_none(),
        "a wrapped slot came back"
    );
    assert!(table.get(first).is_none(), "a stale id named a live op");
    assert_eq!(table.len(), 0);
    assert_invariants(&table);
}

#[test]
fn slots_are_reused_before_the_wrap() {
    let mut table = Table::new(2);
    let first = table.insert_in_flight(op(), Payload::None).expect("slot");
    table.free_active(first).expect("live");
    let second = table.insert_in_flight(op(), Payload::None).expect("slot");
    assert_eq!(first.slot(), second.slot());
    assert!(table.get(first).is_none());
    assert!(table.get(second).is_some());
    assert_invariants(&table);
}

#[test]
fn quarantine_holds_slot_until_reap_and_respects_wrap_retirement() {
    let mut table = Table::with_quarantine(1, 1);
    let (payload, weak) = shared_payload(vec![1, 2, 3, 4]);
    let mut send_op = Op::new(Kind::SendShared, 5);
    send_op.len = 4;
    let first = table.insert_in_flight(send_op, payload).expect("slot");
    table.mark_submitted(first, queue::Key(77), true);
    assert!(table.slot_pins_fd(first, 5));
    assert_invariants(&table);

    // Seed generation at u32::MAX so cancelling wraps generation to 0.
    table.slots[first.slot() as usize].generation = u32::MAX;
    let wrapped = id(first.slot() as usize, u32::MAX);
    let cancelled = table.cancel_in_flight(wrapped).expect("cancel");
    assert_eq!(cancelled.key, queue::Key(77));
    assert!(!table.is_live(wrapped));
    assert_eq!(table.in_flight(), 0);
    assert_eq!(
        table.retired(),
        0,
        "quarantined slot is not permanently retired yet"
    );
    assert!(
        weak.upgrade().is_some(),
        "shared backing must stay alive while quarantined"
    );
    assert!(table.slot_pins_fd(wrapped, 5));
    assert_invariants(&table);

    // A second op can still allocate into the quarantine headroom slot while slot 0 is quarantined.
    let second = table
        .insert_in_flight(op(), Payload::None)
        .expect("headroom slot");
    assert_ne!(second.slot(), wrapped.slot());
    assert!(
        table.insert_in_flight(op(), Payload::None).is_none(),
        "max_live cap must still be enforced"
    );
    assert_invariants(&table);

    // Wrong user data does not reap the quarantined slot.
    assert!(table.reap_quarantined(wrapped.to_user_data() ^ 1).is_none());
    assert!(weak.upgrade().is_some());

    // Matching final CQE reaps the slot, drops the shared payload, and permanently retires slot 0.
    let (kind, chained_fds, reaped_payload) = table
        .reap_quarantined(wrapped.to_user_data())
        .expect("reap");
    assert_eq!(kind, Kind::SendShared);
    assert_eq!(chained_fds, [5, -1]);
    drop(reaped_payload);
    assert!(
        weak.upgrade().is_none(),
        "shared backing must drop after reap"
    );
    assert_eq!(
        table.retired(),
        1,
        "wrapped slot must retire permanently on reap"
    );
    assert_invariants(&table);

    table.free_active(second).expect("free second");
    assert_invariants(&table);
}

#[test]
fn non_quarantining_cancel_reuses_slot_immediately() {
    let mut table = Table::with_quarantine(2, 4);
    let first = table.insert_in_flight(op(), Payload::None).expect("slot");
    table.mark_submitted(first, queue::Key(11), false);
    let cancelled = table.cancel_in_flight(first).expect("cancel");
    assert_eq!(cancelled.key, queue::Key(11));
    assert_eq!(table.quarantined, 0);
    let reused = table.insert_in_flight(op(), Payload::None).expect("reused");
    assert_eq!(reused.slot(), first.slot());
    assert_ne!(reused, first);
    assert_invariants(&table);
}

#[test]
fn span_packing_and_position_updates_survive_quarantine() {
    let mut table = Table::with_quarantine(2, 2);
    for region in 0..REGIONS as u16 {
        for writes in [false, true] {
            let mut span = Span::new(region, writes, 12345, 4096, 42);
            assert_eq!(span.region(), region);
            assert_eq!(span.writes(), writes);
            assert_eq!(span.at, 12345);
            assert_eq!(span.len, 4096);
            assert_eq!(span.end(), 12345 + 4096);
            assert_eq!(span.pos(), 42);
            span.set_pos(999);
            assert_eq!(span.pos(), 999);
            assert_eq!(span.region(), region);
            assert_eq!(span.writes(), writes);
        }
    }

    let span = Span::new(3, true, 100, 200, 7);
    let handle = table
        .insert_in_flight(Op::new(Kind::ReadMem, 9), Payload::Region(span))
        .expect("slot");
    table.set_span_pos(handle.slot(), 2);
    assert_eq!(table.slot_span(handle.slot()).expect("span").pos(), 2);

    table.cancel_in_flight(handle).expect("quarantine");
    table.set_span_pos(handle.slot(), 0);
    let quarantined_span = table.slot_span(handle.slot()).expect("quarantined span");
    assert_eq!(quarantined_span.pos(), 0);
    assert_eq!(quarantined_span.region(), 3);
    assert!(quarantined_span.writes());
    assert_invariants(&table);

    let (_, _, payload) = table.reap_quarantined(handle.to_user_data()).expect("reap");
    assert!(matches!(payload, Payload::Region(reaped) if reaped.pos() == 0));
    assert!(table.slot_span(handle.slot()).is_none());
    assert_invariants(&table);
}

#[test]
fn waiting_rearm_waiting_stat_and_retired_transitions() {
    let mut table = Table::with_quarantine(4, 4);

    // InFlight -> WaitingRearm -> InFlight -> Retired -> Free.
    let recv = table
        .insert_in_flight(Op::new(Kind::Recv, 10), Payload::None)
        .expect("recv");
    table.mark_submitted(recv, queue::Key(42), false);
    assert!(table.park_rearm(recv));
    assert!(table.is_live(recv));
    assert_eq!(table.op_fd(recv), Some(10));
    let unparked_op = table.unpark_rearm(recv).expect("unpark");
    assert_eq!(unparked_op.fd, 10);
    assert_eq!(table.first_rearm(), None);
    assert!(table.retire_slot(recv).is_some());
    assert!(!table.is_live(recv));
    assert!(table.is_retired(recv));
    assert_eq!(table.op_fd(recv), Some(10));
    assert_eq!(table.in_flight(), 0);
    assert!(table.free_retired(recv));
    assert_invariants(&table);

    // Open + WaitingStat attachment, cancel open returns waiting_stat and quarantines open.
    let open = table
        .insert_in_flight(
            Op::new(Kind::Open, 4),
            Payload::ArenaBuf { bid: 1, extra: 0 },
        )
        .expect("open");
    assert_eq!(table.open_for_stat(open), Some(OpenForStat::Pending));
    let stat = table.insert_waiting_stat(2).expect("stat");
    table.attach_stat(open, stat);
    assert_eq!(table.open_for_stat(open), None);
    assert_eq!(table.waiting_stat(open), Some(stat));
    assert_eq!(table.in_flight(), 2);

    let cancelled = table.cancel_in_flight(open).expect("cancel open");
    assert_eq!(cancelled.waiting_stat, Some(stat));
    assert_eq!(table.in_flight(), 1);
    assert!(table.retire_slot(stat).is_some());
    assert_eq!(table.in_flight(), 0);
    assert!(table.free_retired(stat));
    assert!(table.reap_quarantined(open.to_user_data()).is_some());
    assert_invariants(&table);

    // Retired Open still answers open_for_stat once, then refuses a second stat.
    let landed_open = table
        .insert_in_flight(
            Op::new(Kind::Open2, 12),
            Payload::ArenaBuf { bid: 3, extra: 0 },
        )
        .expect("open2");
    assert!(table.retire_slot(landed_open).is_some());
    assert_eq!(
        table.open_for_stat(landed_open),
        Some(OpenForStat::Landed(12))
    );
    let late_stat = table.insert_waiting_stat(4).expect("late stat");
    table.attach_stat(landed_open, late_stat);
    assert_eq!(table.open_for_stat(landed_open), None);
    assert!(table.free_active(late_stat).is_some());
    assert!(table.free_retired(landed_open));
    assert_invariants(&table);
}

#[test]
fn leak_payloads_forgets_shared_in_flight_and_quarantined() {
    let mut table = Table::with_quarantine(4, 4);
    let (live_payload, live_weak) = shared_payload(vec![10; 16]);
    let (quar_payload, quar_weak) = shared_payload(vec![20; 16]);

    let live_id = table
        .insert_in_flight(Op::new(Kind::SendShared, 3), live_payload)
        .expect("live");
    let quar_id = table
        .insert_in_flight(Op::new(Kind::SendShared, 4), quar_payload)
        .expect("quar");
    table.cancel_in_flight(quar_id).expect("cancel");

    assert!(live_weak.upgrade().is_some());
    assert!(quar_weak.upgrade().is_some());
    assert!(table.is_live(live_id));

    table.leak_payloads();
    drop(table);

    // Both Arcs were intentionally leaked rather than freed while the kernel could read them.
    for weak in [live_weak, quar_weak] {
        let leaked = Arc::into_raw(weak.upgrade().expect("leaked"));
        // SAFETY: the table leaked one count and `upgrade` added one, both end here.
        unsafe {
            Arc::decrement_strong_count(leaked);
            Arc::decrement_strong_count(leaked);
        }
        assert!(weak.upgrade().is_none());
    }
}

fn next_rand(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn insert_random_op(table: &mut Table, rng: &mut u64, step: u32) -> Option<OpId> {
    let variant = (next_rand(rng) % 5) as u32;
    let fd = (next_rand(rng) % 16) as RawFd;
    let inserted = match variant {
        0 => table.insert_in_flight(Op::new(Kind::Timeout, -1), Payload::None),
        1 => table.insert_in_flight(
            Op::new(Kind::Read, fd),
            Payload::ArenaBuf { bid: 1, extra: 0 },
        ),
        2 => {
            let (payload, _) = shared_payload(vec![step as u8; 8]);
            table.insert_in_flight(Op::new(Kind::SendShared, fd), payload)
        }
        3 => table.insert_in_flight(
            Op::new(Kind::ReadMem, fd),
            Payload::Region(Span::new(0, true, 0, 64, 0)),
        ),
        _ => table.insert_waiting_stat(2),
    };
    if let Some(handle) = inserted
        && variant < 4
    {
        let chained = (next_rand(rng) & 1) == 1;
        table.mark_submitted(handle, queue::Key(u64::from(step)), chained);
    }
    inserted
}

fn rearm_order(table: &Table) -> Vec<OpId> {
    let order: Vec<OpId> =
        std::iter::successors(table.first_rearm(), |id| table.next_rearm(*id)).collect();
    assert_eq!(order.last().copied(), table.last_rearm());
    order
}

#[test]
fn randomized_state_machine_transitions_preserve_all_invariants() {
    let mut table = Table::with_quarantine(8, 16);
    let mut live_ids: Vec<OpId> = Vec::new();
    let mut retired_ids: Vec<OpId> = Vec::new();
    let mut quarantined_users: HashMap<u64, Kind> = HashMap::new();
    // Slots waiting for a buffer, in the order they began to.
    let mut waiting: Vec<OpId> = Vec::new();
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;

    let steps = if cfg!(miri) { 100 } else { 2000 };
    for step in 0..steps {
        let roll = (next_rand(&mut rng) % 100) as u32;
        match roll {
            0..=34 => {
                if let Some(handle) = insert_random_op(&mut table, &mut rng, step) {
                    live_ids.push(handle);
                } else {
                    assert_eq!(table.len(), table.capacity());
                }
            }
            35..=49 if !live_ids.is_empty() => {
                let idx = (next_rand(&mut rng) as usize) % live_ids.len();
                let handle = live_ids[idx];
                match table.get(handle) {
                    Some(SlotState::InFlight { payload, .. }) if payload.is_none() => {
                        assert!(table.park_rearm(handle));
                        waiting.push(handle);
                    }
                    Some(SlotState::WaitingRearm { .. }) => {
                        assert!(table.unpark_rearm(handle).is_some());
                        waiting.retain(|other| *other != handle);
                    }
                    _ => {}
                }
            }
            50..=69 if !live_ids.is_empty() => {
                let idx = (next_rand(&mut rng) as usize) % live_ids.len();
                let handle = live_ids.swap_remove(idx);
                assert!(table.retire_slot(handle).is_some());
                retired_ids.push(handle);
            }
            70..=84 if !live_ids.is_empty() => {
                let idx = (next_rand(&mut rng) as usize) % live_ids.len();
                let handle = live_ids.swap_remove(idx);
                match table.get(handle) {
                    Some(SlotState::InFlight { op, .. } | SlotState::InFlightShared { op, .. }) => {
                        let kind = op.kind;
                        let before_q = table.quarantined;
                        assert!(table.cancel_in_flight(handle).is_some());
                        if table.quarantined > before_q {
                            quarantined_users.insert(handle.to_user_data(), kind);
                        }
                    }
                    _ => {
                        assert!(table.free_active(handle).is_some());
                    }
                }
                assert!(!table.is_live(handle));
            }
            85..=92 if !retired_ids.is_empty() => {
                let idx = (next_rand(&mut rng) as usize) % retired_ids.len();
                let handle = retired_ids.swap_remove(idx);
                assert!(table.is_retired(handle));
                assert!(
                    table.free_active(handle).is_none(),
                    "a retired slot holds nothing"
                );
                assert!(table.free_retired(handle));
            }
            _ if !quarantined_users.is_empty() => {
                let (&user, &expected_kind) = quarantined_users.iter().next().unwrap();
                quarantined_users.remove(&user);
                let (kind, _, _) = table.reap_quarantined(user).expect("reap");
                assert_eq!(kind, expected_kind);
            }
            _ => {}
        }
        waiting.retain(|handle| table.is_live(*handle));
        assert_eq!(rearm_order(&table), waiting, "step {step}");
        assert_invariants(&table);
    }

    for handle in live_ids.drain(..) {
        assert!(table.free_active(handle).is_some());
    }
    for handle in retired_ids.drain(..) {
        assert!(table.free_retired(handle));
    }
    for user in quarantined_users.keys().copied() {
        assert!(table.reap_quarantined(user).is_some());
    }
    assert_eq!(table.len(), 0);
    assert_eq!(table.in_flight(), 0);
    assert_eq!(table.quarantined, 0);
    assert_invariants(&table);
}

/// Slots are made as they are first needed and never move, so a large table costs what is
/// used of it.
#[test]
fn slots_are_made_on_first_use_and_stay_put() {
    let mut table = Table::with_quarantine(64, 32);
    assert!(table.slots.is_empty());
    let first = table.insert_in_flight(op(), Payload::None).expect("slot");
    let place = table.slots.as_ptr();
    table.free_active(first).expect("live");
    for _ in 0..10 {
        let again = table.insert_in_flight(op(), Payload::None).expect("slot");
        assert_eq!(again.slot(), first.slot());
        table.free_active(again).expect("live");
    }
    assert_eq!(table.slots.len(), 1);
    // Fill it past `max_live` with ops the kernel still holds.
    for _ in 0..32 {
        let read = Payload::ArenaBuf { bid: 1, extra: 0 };
        let held = table.insert_in_flight(Op::new(Kind::Read, 1), read);
        table.cancel_in_flight(held.expect("slot")).expect("cancel");
    }
    while table.insert_in_flight(op(), Payload::None).is_some() {}
    assert_eq!((table.len(), table.slots.len()), (64, 96));
    assert_eq!(table.slots.as_ptr(), place, "the table moved");
    assert_invariants(&table);
}
