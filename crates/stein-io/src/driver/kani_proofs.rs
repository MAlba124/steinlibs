use super::*;
use crate::driver::sock::{Sent, sent_so_far};

#[kani::proof]
fn driver_ring_size_bounds_and_power_of_two() {
    let count: usize = kani::any();
    let size = ring_size(count);

    if count < 8 {
        assert!(size == 0);
    } else {
        assert!(size >= 4);
        assert!(size.is_power_of_two());
        assert!(size <= 1 << 15);
        assert!((size as usize) <= count / 2);
        assert!((size as usize) <= count);
        if size < (1 << 15) {
            assert!((size as usize) * 2 > count / 2);
        }
    }

    kani::cover!(count < 8 && size == 0, "below minimum");
    kani::cover!(count >= 8 && size == 4, "minimum non-zero ring");
    kani::cover!(size == (1 << 15), "capped at 32768");
    kani::cover!(count == usize::MAX, "usize max count");
}

#[kani::proof]
fn driver_sent_so_far_progress_stopping_and_overflows() {
    let mut op = Op::new(Kind::Send, 3);
    op.sent = kani::any();
    op.len = kani::any();
    let stopping: bool = kani::any();
    let res: i32 = kani::any();

    let outcome = sent_so_far(&op, stopping, res);

    if res < 0 {
        let expected_err = res
            .checked_neg()
            .filter(|code| (1..4096).contains(code))
            .map_or(Errno::IO, Errno::from_raw_os_error);
        let halted = stopping && matches!(expected_err, Errno::CANCELED | Errno::INTR);
        if halted && op.sent > 0 {
            assert!(outcome == Sent::Ended(Ok(op.sent)));
        } else {
            assert!(outcome == Sent::Ended(Err(expected_err)));
        }
    } else {
        let expected_sent = op.sent.saturating_add(res as u32);
        if expected_sent >= op.len || res == 0 || stopping {
            assert!(outcome == Sent::Ended(Ok(expected_sent)));
        } else {
            assert!(outcome == Sent::Short(expected_sent));
            assert!(res > 0);
            assert!(!stopping);
            assert!(expected_sent > op.sent);
            assert!(expected_sent < op.len);
        }
    }

    kani::cover!(res == i32::MIN, "i32 min maps to eio");
    kani::cover!(res == -4096, "out of range negative maps to eio");
    kani::cover!(
        res < 0 && stopping && op.sent > 0 && matches!(outcome, Sent::Ended(Ok(_))),
        "stopping with partial bytes returns sent"
    );
    kani::cover!(res == 0 && op.sent < op.len, "zero bytes ends short send");
    kani::cover!(
        res > 0 && stopping && op.sent.saturating_add(res as u32) < op.len,
        "stopping on partial progress ends send"
    );
    kani::cover!(
        res > 0 && op.sent.checked_add(res as u32).is_none(),
        "u32 saturation ends cleanly"
    );
    kani::cover!(
        matches!(outcome, Sent::Short(_)),
        "short progress continues"
    );
}

fn check_span_bijection(ops: &Table, span_slots: &[u32], total_slots: usize) {
    assert!(span_slots.len() <= total_slots);

    let mut seen = [false; 4];
    let mut pos = 0usize;
    while pos < span_slots.len() {
        let slot_index = span_slots[pos] as usize;
        assert!(slot_index < total_slots);
        assert!(!seen[slot_index]);
        seen[slot_index] = true;
        let span = ops.slot_span(slot_index as u32);
        assert!(span.is_some());
        if let Some(span) = span {
            assert!(span.pos() == pos as u32);
        }
        pos += 1;
    }

    let mut slot_index = 0usize;
    while slot_index < total_slots {
        match ops.slot_span(slot_index as u32) {
            Some(span) => {
                assert!(seen[slot_index]);
                let pos = span.pos() as usize;
                assert!(pos < span_slots.len());
                assert!(span_slots[pos] == slot_index as u32);
            }
            None => {
                assert!(!seen[slot_index]);
            }
        }
        slot_index += 1;
    }
}

#[kani::proof]
#[kani::unwind(5)]
fn driver_span_slots_swap_remove_bijection() {
    let mut ops = Table::prefilled(3, 0);
    let mut span_slots: Vec<u32> = Vec::with_capacity(3);
    let mut handles: [Option<OpId>; 3] = [None; 3];
    let mut quarantined: [Option<u64>; 3] = [None; 3];

    let mut idx = 0usize;
    while idx < 3 {
        let pos = span_slots.len() as u32;
        let span = Span::new(0, idx % 2 == 0, idx * 16, 8, pos);
        let kind = if idx % 2 == 0 {
            Kind::ReadMem
        } else {
            Kind::WriteMem
        };
        let id = ops.insert_in_flight(Op::new(kind, 4), Payload::Region(span));
        assert!(id.is_some());
        if let Some(id) = id {
            span_slots.push(id.slot());
            handles[idx] = Some(id);
        }
        idx += 1;
    }

    // Cancel head or tail into Quarantine so its span stays pinned in `span_slots`.
    let cancel_pick: usize = if kani::any() { 0 } else { 2 };
    if let Some(id) = handles[cancel_pick].take() {
        assert!(ops.cancel_in_flight(id).is_some());
        quarantined[cancel_pick] = Some(id.to_user_data());
    }

    // Retire and detach a different symbolic op, possibly swap-moving the quarantined slot.
    let drop_pick: usize = kani::any();
    kani::assume(drop_pick < 3);
    let mut detached_middle = false;
    if let Some(id) = handles[drop_pick].take()
        && let Some(ended) = ops.retire_plain(id)
        && let Payload::Region(span) = ended.payload
    {
        assert!(ops.free_retired(id));
        detached_middle = (span.pos() as usize) + 1 < span_slots.len();
        detach_span(&mut ops, &mut span_slots, span);
    }
    check_span_bijection(&ops, &span_slots, 3);

    // Reap the quarantined op and verify `detach_span` uses its updated `pos`.
    if let Some(user) = quarantined[cancel_pick].take() {
        let reaped = ops.reap_quarantined(user);
        assert!(reaped.is_some());
        if let Some((_, _, Payload::Region(span))) = reaped {
            detach_span(&mut ops, &mut span_slots, span);
        }
    }
    check_span_bijection(&ops, &span_slots, 3);

    kani::cover!(
        detached_middle,
        "swap-removed non-tail span with quarantined entry"
    );
    kani::cover!(drop_pick == cancel_pick, "skipped already-quarantined slot");
}

#[kani::proof]
#[kani::unwind(4)]
fn driver_range_conflicts_overlap_soundness() {
    let mut ops = Table::prefilled(2, 0);
    let mut span_slots: Vec<u32> = Vec::with_capacity(2);

    let region_a: u16 = kani::any();
    kani::assume((region_a as usize) < REGIONS);
    let writes_a: bool = kani::any();
    let at_a: usize = kani::any();
    let len_a: u32 = kani::any();
    kani::assume(at_a.checked_add(len_a as usize).is_some());

    let region_b: u16 = kani::any();
    kani::assume((region_b as usize) < REGIONS);
    let writes_b: bool = kani::any();
    let at_b: usize = kani::any();
    let len_b: u32 = kani::any();
    kani::assume(at_b.checked_add(len_b as usize).is_some());

    let span_a = Span::new(region_a, writes_a, at_a, len_a, 0);
    let kind_a = if writes_a {
        Kind::ReadMem
    } else {
        Kind::WriteMem
    };
    let id_a = ops.insert_in_flight(Op::new(kind_a, 4), Payload::Region(span_a));
    assert!(id_a.is_some());
    if let Some(id_a) = id_a {
        span_slots.push(id_a.slot());
        if kani::any() {
            // Cancelled span remains quarantined and must still block conflicting ranges.
            assert!(ops.cancel_in_flight(id_a).is_some());
        }
    }

    let span_b = Span::new(region_b, writes_b, at_b, len_b, 1);
    let kind_b = if writes_b {
        Kind::ReadMem
    } else {
        Kind::WriteMem
    };
    let id_b = ops.insert_in_flight(Op::new(kind_b, 5), Payload::Region(span_b));
    assert!(id_b.is_some());
    if let Some(id_b) = id_b {
        span_slots.push(id_b.slot());
    }

    let query_region: u16 = kani::any();
    kani::assume((query_region as usize) < REGIONS);
    let query_at: usize = kani::any();
    let query_end: usize = kani::any();
    kani::assume(query_at <= query_end);
    let query_write: bool = kani::any();

    let got = range_conflicts(
        &ops,
        &span_slots,
        query_region,
        query_at,
        query_end,
        query_write,
    );

    let conflict_a = region_a == query_region
        && at_a < query_end
        && query_at < at_a + len_a as usize
        && (query_write || writes_a);
    let conflict_b = region_b == query_region
        && at_b < query_end
        && query_at < at_b + len_b as usize
        && (query_write || writes_b);
    let expected = conflict_a || conflict_b;
    assert!(got == expected);

    kani::cover!(got && !query_write, "read view blocked by ReadMem");
    kani::cover!(
        !got && !query_write && region_a == query_region && !writes_a,
        "read view allowed over overlapping WriteMem"
    );
    kani::cover!(
        got && query_write && !writes_a && !writes_b,
        "write view blocked by WriteMem"
    );
    kani::cover!(!got && query_write, "write view allowed on disjoint range");
}
