use super::*;

fn check_invariants(holds: &Holds, model: &[Option<(u16, usize, u32)>]) {
    let cap = holds.mask + 1;
    assert!(cap >= 2 && cap.is_power_of_two());
    assert!(holds.table.len() >= cap);
    assert!((holds.len as usize) * 2 <= cap);

    let mut used_count = 0usize;
    let mut index = 0usize;
    while index < cap {
        let entry = holds.table[index];
        if entry.used {
            used_count += 1;

            // Uniqueness across all used slots.
            let mut other = index + 1;
            while other < cap {
                if holds.table[other].used {
                    assert!(holds.table[other].bid != entry.bid);
                }
                other += 1;
            }

            // Every slot cyclically in [home(bid), index) must be used.
            let mut cursor = holds.home(entry.bid);
            while cursor != index {
                assert!(holds.table[cursor].used);
                cursor = (cursor + 1) & holds.mask;
            }

            // Present in reference model with matching addr and len.
            let mut found = false;
            let mut model_idx = 0usize;
            while model_idx < model.len() {
                if let Some((bid, addr, len)) = model[model_idx]
                    && bid == entry.bid
                {
                    assert!(addr == entry.addr && len == entry.len);
                    found = true;
                }
                model_idx += 1;
            }
            assert!(found);
        }
        index += 1;
    }

    assert!(used_count == holds.len as usize);

    let mut model_count = 0usize;
    let mut model_idx = 0usize;
    while model_idx < model.len() {
        if model[model_idx].is_some() {
            model_count += 1;
        }
        model_idx += 1;
    }
    assert!(model_count == used_count);
}

fn model_insert(
    model: &mut [Option<(u16, usize, u32)>],
    max_entries: usize,
    bid: u16,
    addr: usize,
    len: u32,
) -> bool {
    let mut count = 0usize;
    let mut empty_slot = None;
    let mut idx = 0usize;
    while idx < model.len() {
        if let Some((existing_bid, _, _)) = model[idx] {
            if existing_bid == bid {
                return false;
            }
            count += 1;
        } else if empty_slot.is_none() {
            empty_slot = Some(idx);
        }
        idx += 1;
    }
    if count >= max_entries {
        return false;
    }
    if let Some(slot) = empty_slot {
        model[slot] = Some((bid, addr, len));
        true
    } else {
        false
    }
}

fn model_remove(model: &mut [Option<(u16, usize, u32)>], bid: u16) -> bool {
    let mut idx = 0usize;
    while idx < model.len() {
        if let Some((existing_bid, _, _)) = model[idx]
            && existing_bid == bid
        {
            model[idx] = None;
            return true;
        }
        idx += 1;
    }
    false
}

fn verify_holds_sequence<const CAP: usize, const STEPS: usize>(entries: u16, bid_bound: u16) {
    let mut holds = Holds::new();
    holds.reset(entries);
    let max_entries = (holds.mask + 1) / 2;
    let mut model: [Option<(u16, usize, u32)>; CAP] = [None; CAP];

    let mut step = 0usize;
    while step < STEPS {
        let action: u8 = kani::any();
        let bid: u16 = kani::any();
        kani::assume(bid < bid_bound);
        match action % 3 {
            0 => {
                // Arbitrary addr/len values are proved in `holds_hit_overlap_soundness`.
                let addr = (bid as usize) + 1;
                let len = 8u32;
                let got = holds.insert(bid, addr, len);
                let expected = model_insert(&mut model, max_entries, bid, addr, len);
                assert!(got == expected);
            }
            1 => {
                let got = holds.remove(bid);
                let expected = model_remove(&mut model, bid);
                assert!(got == expected);
            }
            _ => {
                holds.clear();
                model = [None; CAP];
            }
        }
        step += 1;
    }
    kani::cover!(holds.len as usize == max_entries, "full");
    check_invariants(&holds, &model);
}

#[kani::proof]
#[kani::unwind(6)]
fn holds_functional_equivalence_cap4() {
    verify_holds_sequence::<2, 4>(2, 8);
}

fn pick_wrap_bid() -> u16 {
    // Bids whose Fibonacci homes on cap=8 cluster around the wrap boundary (6, 7, 0).
    const WRAP_BIDS: [u16; 6] = [3, 11, 8, 16, 0, 5];
    let pick: usize = kani::any();
    kani::assume(pick < WRAP_BIDS.len());
    WRAP_BIDS[pick]
}

#[kani::proof]
#[kani::unwind(9)]
fn holds_shift_back_wraparound_cap8() {
    let mut holds = Holds::new();
    holds.reset(4);
    let mut model: [Option<(u16, usize, u32)>; 3] = [None; 3];

    // Insert 3 symbolic wrap-boundary bids to force multi-slot wrap-around probe chains.
    let mut step = 0usize;
    while step < 3 {
        let bid = pick_wrap_bid();
        let addr = (bid as usize) + 1;
        let got = holds.insert(bid, addr, 8);
        let expected = model_insert(&mut model, 3, bid, addr, 8);
        assert!(got == expected);
        step += 1;
    }

    // Remove a symbolic bid and verify backward-shift wrap-around preserves all invariants.
    let drop_bid = pick_wrap_bid();
    let at_zero = holds.table[0];
    let removed = holds.remove(drop_bid);
    let expected_removed = model_remove(&mut model, drop_bid);
    assert!(removed == expected_removed);
    let moved = at_zero.used && at_zero.bid != drop_bid && holds.table[0].bid != at_zero.bid;
    kani::cover!(moved, "an entry moved back across the wrap");
    kani::cover!(!removed, "a bid that is not held");

    check_invariants(&holds, &model);
}

#[kani::proof]
#[kani::unwind(6)]
fn holds_hit_overlap_soundness() {
    let mut holds = Holds::new();
    holds.reset(2);

    let bid_a: u16 = kani::any();
    let addr_a: usize = kani::any();
    let len_a: u32 = kani::any();
    let use_a: bool = kani::any();

    let bid_b: u16 = kani::any();
    let addr_b: usize = kani::any();
    let len_b: u32 = kani::any();
    let use_b: bool = kani::any();

    let mut model: [Option<(u16, usize, u32)>; 2] = [None; 2];
    if use_a && holds.insert(bid_a, addr_a, len_a) {
        model[0] = Some((bid_a, addr_a, len_a));
    }
    if use_b && holds.insert(bid_b, addr_b, len_b) {
        model[1] = Some((bid_b, addr_b, len_b));
    }

    let lo: usize = kani::any();
    let hi: usize = kani::any();
    let result = holds.hit(lo, hi);

    let mut expected_any = false;
    let mut is_an_entry = false;
    let mut idx = 0usize;
    while idx < model.len() {
        if let Some((_, addr, len)) = model[idx] {
            // The bytes in both ranges, in numbers too wide to wrap.
            let first = lo.max(addr) as u128;
            let end = (hi as u128).min(addr as u128 + u128::from(len));
            expected_any |= first < end;
            is_an_entry |= result == Some((addr, len as usize));
        }
        idx += 1;
    }

    assert!(result.is_some() == expected_any);
    if let Some((hit_addr, hit_len)) = result {
        assert!(is_an_entry);
        assert!(hit_len > 0);
        assert!(hit_addr < hi && lo as u128 <= hit_addr as u128 + hit_len as u128 - 1);
    }
    kani::cover!(result.is_some() && model[1].is_some(), "a hit among two");
    kani::cover!(result.is_none() && model[1].is_some(), "two missed");
}

#[kani::proof]
#[kani::unwind(10)]
fn holds_reset_power_of_two_for_non_pow2_entries() {
    let bid: u16 = kani::any();
    kani::assume(bid < 16);
    let addr: usize = kani::any();
    let len: u32 = kani::any();

    for entries in [0u16, 1, 3] {
        let mut holds = Holds::new();
        holds.reset(entries);
        let cap = holds.mask + 1;
        assert!(cap >= 2 && cap.is_power_of_two());
        assert!(cap >= (entries as usize) * 2);
        assert!(holds.insert(bid, addr, len));
        assert!(holds.remove(bid));
        assert!(holds.len() == 0);
    }
}
