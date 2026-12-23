use super::*;
use crate::driver::sock::{Sent, next_write_offset, sent_so_far};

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
        if size < (1 << 15) {
            assert!((size as usize) * 2 > count / 2);
        }
    }

    kani::cover!(count == 7 && size == 0, "just below minimum");
    kani::cover!(count == 8 && size == 4, "exact minimum non-zero ring");
    kani::cover!(
        count == (1 << 16) - 1 && size == (1 << 14),
        "just below max cap"
    );
    kani::cover!(count == (1 << 16) && size == (1 << 15), "exact max cap");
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
        res == -libc::EINTR && stopping && op.sent > 0,
        "stopping eintr with partial bytes returns sent"
    );
    kani::cover!(
        res == -libc::ECANCELED && stopping && op.sent > 0,
        "stopping ecanceled with partial bytes returns sent"
    );
    kani::cover!(
        res == -libc::ECANCELED && stopping && op.sent == 0,
        "stopping ecanceled with zero sent returns error"
    );
    kani::cover!(
        res == -libc::ECANCELED && !stopping && op.sent > 0,
        "non-stopping ecanceled returns error"
    );
    kani::cover!(
        res < 0 && stopping && op.sent > 0 && matches!(outcome, Sent::Ended(Err(_))),
        "stopping non-cancel error returns error"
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

#[kani::proof]
fn driver_next_write_offset_bounds() {
    let offset: u64 = kani::any();
    let sent: u32 = kani::any();
    let next = next_write_offset(offset, sent);

    if offset == POSITION {
        assert!(next == Some(POSITION));
    } else {
        let wide = u128::from(offset) + u128::from(sent);
        if wide >= u128::from(POSITION) {
            assert!(next.is_none());
        } else {
            assert!(next == Some(wide as u64));
            if let Some(advanced) = next {
                assert!(advanced != POSITION);
                assert!(advanced >= offset);
            }
        }
    }

    kani::cover!(
        offset == POSITION && sent > 0,
        "position sentinel preserved"
    );
    kani::cover!(
        offset != POSITION && sent > 0 && next.is_some(),
        "offset advances cleanly"
    );
    kani::cover!(
        offset != POSITION && offset.checked_add(u64::from(sent)) == Some(POSITION),
        "sum aliasing position rejected"
    );
    kani::cover!(
        offset != POSITION && offset.checked_add(u64::from(sent)).is_none(),
        "u64 overflow rejected"
    );
}

fn check_span_bijection(
    ops: &Table,
    span_slots: &[u32],
    total_slots: usize,
    expected_spans: &[Option<(u16, bool, usize, u32)>; 3],
) {
    assert!(span_slots.len() <= total_slots);

    let mut seen = [false; 3];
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
            if let Some((exp_region, exp_writes, exp_at, exp_len)) = expected_spans[slot_index] {
                assert!(span.region() == exp_region);
                assert!(span.writes() == exp_writes);
                assert!(span.at == exp_at);
                assert!(span.len == exp_len);
            } else {
                assert!(false);
            }
        }
        pos += 1;
    }

    let mut slot_index = 0usize;
    while slot_index < total_slots {
        match ops.slot_span(slot_index as u32) {
            Some(span) => {
                assert!(seen[slot_index]);
                assert!(expected_spans[slot_index].is_some());
                let pos = span.pos() as usize;
                assert!(pos < span_slots.len());
                assert!(span_slots[pos] == slot_index as u32);
            }
            None => {
                assert!(!seen[slot_index]);
                assert!(expected_spans[slot_index].is_none());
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
    let mut expected_spans: [Option<(u16, bool, usize, u32)>; 3] = [None; 3];

    let region_base: u16 = kani::any();
    kani::assume((region_base as usize) < REGIONS);
    let mut idx = 0usize;
    while idx < 3 {
        let region = (region_base + idx as u16) & ((REGIONS as u16) - 1);
        let writes: bool = idx % 2 == 0;
        let offset = idx * 16;
        let len = 8u32;
        let pos = span_slots.len() as u32;
        let span = Span::new(region, writes, offset, len, pos);
        let kind = if writes {
            Kind::ReadMem
        } else {
            Kind::WriteMem
        };
        let id = ops.insert_in_flight(Op::new(kind, 4), Payload::Region(span));
        assert!(id.is_some());
        if let Some(id) = id {
            let slot_idx = id.slot();
            span_slots.push(slot_idx);
            handles[idx] = Some(id);
            expected_spans[slot_idx as usize] = Some((region, writes, offset, len));
        }
        idx += 1;
    }
    check_span_bijection(&ops, &span_slots, 3, &expected_spans);

    // Detaching with a mismatched slot index must be a no-op.
    let mut stale_noop = false;
    if let Some(first_id) = handles[0]
        && let Some(first_span) = ops.slot_span(first_id.slot())
    {
        let wrong_slot = if first_id.slot() == 0 { 1 } else { 0 };
        let prev_len = span_slots.len();
        detach_span(&mut ops, &mut span_slots, wrong_slot, first_span);
        assert!(span_slots.len() == prev_len);
        stale_noop = true;
    }
    check_span_bijection(&ops, &span_slots, 3, &expected_spans);

    // Cancel any slot into Quarantine so its span stays pinned in `span_slots`.
    let cancel_pick: usize = kani::any();
    kani::assume(cancel_pick < 3);
    let mut quarantined_slot = u32::MAX;
    if let Some(id) = handles[cancel_pick].take() {
        assert!(ops.cancel_in_flight(id).is_some());
        quarantined[cancel_pick] = Some(id.to_user_data());
        quarantined_slot = id.slot();
    }

    // Retire and detach a symbolic op, checking both middle swap-remove and tail removal.
    let drop_pick: usize = kani::any();
    kani::assume(drop_pick < 3);
    let mut moved_quarantined = false;
    let mut detached_tail_directly = false;
    if let Some(id) = handles[drop_pick].take()
        && let Some(ended) = ops.retire_plain(id)
        && let Payload::Region(span) = ended.payload
    {
        assert!(ops.free_retired(id));
        let prev_pos = ops.slot_span(quarantined_slot).map(Span::pos);
        detached_tail_directly = (span.pos() as usize) + 1 == span_slots.len();
        detach_span(&mut ops, &mut span_slots, id.slot(), span);
        expected_spans[id.slot() as usize] = None;
        let next_pos = ops.slot_span(quarantined_slot).map(Span::pos);
        moved_quarantined = prev_pos != next_pos;
    }
    check_span_bijection(&ops, &span_slots, 3, &expected_spans);

    // Reap the quarantined op and verify `detach_span` uses its updated `pos`.
    if let Some(user) = quarantined[cancel_pick].take() {
        let reaped = ops.reap_quarantined(user);
        assert!(reaped.is_some());
        if let Some((_, _, Payload::Region(span))) = reaped {
            let slot_idx = OpId::from_user_data(user).slot();
            detach_span(&mut ops, &mut span_slots, slot_idx, span);
            expected_spans[slot_idx as usize] = None;
        }
    }
    check_span_bijection(&ops, &span_slots, 3, &expected_spans);

    // Drain every remaining live span down to `len == 0`.
    let mut drain_idx = 0usize;
    while drain_idx < 3 {
        if let Some(id) = handles[drain_idx].take()
            && let Some(ended) = ops.retire_plain(id)
            && let Payload::Region(span) = ended.payload
        {
            assert!(ops.free_retired(id));
            detach_span(&mut ops, &mut span_slots, id.slot(), span);
            expected_spans[id.slot() as usize] = None;
        }
        drain_idx += 1;
    }
    check_span_bijection(&ops, &span_slots, 3, &expected_spans);
    assert!(span_slots.is_empty());

    kani::cover!(
        moved_quarantined,
        "swap-removed non-tail span moved quarantined entry"
    );
    kani::cover!(detached_tail_directly, "removed tail span directly");
    kani::cover!(drop_pick == cancel_pick, "skipped already-quarantined slot");
    kani::cover!(
        stale_noop && span_slots.is_empty(),
        "drained all spans to zero"
    );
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
    let quarantined_a: bool = kani::any();
    if let Some(id_a) = id_a {
        span_slots.push(id_a.slot());
        if quarantined_a {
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

    let end_a = at_a + len_a as usize;
    let end_b = at_b + len_b as usize;
    let conflict_a = region_a == query_region
        && (query_write || writes_a)
        && query_at < query_end
        && len_a > 0
        && at_a.max(query_at) < end_a.min(query_end);
    let conflict_b = region_b == query_region
        && (query_write || writes_b)
        && query_at < query_end
        && len_b > 0
        && at_b.max(query_at) < end_b.min(query_end);
    let expected = conflict_a || conflict_b;
    assert!(got == expected);

    // Byte-level witness check independent of endpoint inequalities.
    let probe_byte: usize = kani::any();
    let probe_in_query = query_at <= probe_byte && probe_byte < query_end;
    let probe_hits_a = probe_in_query
        && region_a == query_region
        && (query_write || writes_a)
        && at_a <= probe_byte
        && probe_byte < end_a;
    let probe_hits_b = probe_in_query
        && region_b == query_region
        && (query_write || writes_b)
        && at_b <= probe_byte
        && probe_byte < end_b;
    if probe_hits_a || probe_hits_b {
        assert!(got);
    }
    if !got {
        assert!(!probe_hits_a && !probe_hits_b);
    }

    kani::cover!(got && !query_write, "read view blocked by ReadMem");
    kani::cover!(
        !got && !query_write
            && region_a == query_region
            && !writes_a
            && len_a > 0
            && query_at < query_end
            && at_a.max(query_at) < end_a.min(query_end),
        "read view allowed over overlapping WriteMem"
    );
    kani::cover!(
        got && query_write && !writes_a && !writes_b,
        "write view blocked by WriteMem"
    );
    kani::cover!(
        !got && query_write && region_a == query_region && len_a > 0 && query_at < query_end,
        "write view allowed on disjoint same-region range"
    );
    kani::cover!(
        !got && len_a == 0
            && region_a == query_region
            && query_write
            && query_at < at_a
            && at_a < query_end,
        "zero-length span inside non-empty query ignored"
    );
    kani::cover!(
        !got && query_at == query_end
            && len_a > 0
            && region_a == query_region
            && query_write
            && at_a < query_at
            && query_at < end_a,
        "zero-length query inside non-empty span ignored"
    );
    kani::cover!(
        !got && len_a > 0
            && query_at < query_end
            && region_a == query_region
            && query_write
            && (end_a == query_at || query_end == at_a),
        "adjacent ranges do not conflict"
    );
    kani::cover!(
        got && quarantined_a && !conflict_b,
        "quarantined span alone blocks conflicting range"
    );
}
