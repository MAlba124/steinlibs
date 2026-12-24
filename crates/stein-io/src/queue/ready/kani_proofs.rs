use super::*;

mod lists;
mod progress;

struct FixedHeap<const CAP: usize> {
    items: [TimerEntry<u8>; CAP],
    len: usize,
}

impl<const CAP: usize> FixedHeap<CAP> {
    fn new() -> Self {
        Self {
            items: [TimerEntry { at: 0, slot: 0 }; CAP],
            len: 0,
        }
    }

    fn as_slice(&self) -> &[TimerEntry<u8>] {
        &self.items[..self.len]
    }
}

impl<const CAP: usize> TimerStorage<u8> for FixedHeap<CAP> {
    fn len(&self) -> usize {
        self.len
    }

    fn first(&self) -> Option<&TimerEntry<u8>> {
        self.as_slice().first()
    }

    fn push(&mut self, entry: TimerEntry<u8>) {
        assert!(self.len < CAP);
        self.items[self.len] = entry;
        self.len += 1;
    }

    fn swap_remove(&mut self, index: usize) {
        assert!(index < self.len);
        self.len -= 1;
        if index < self.len {
            self.items[index] = self.items[self.len];
        }
    }

    fn as_mut_slice(&mut self) -> &mut [TimerEntry<u8>] {
        &mut self.items[..self.len]
    }
}

fn check_timer_heap_invariants<const SLOTS: usize>(
    positions: &[u32; SLOTS],
    heap: &[TimerEntry<u8>],
    model: &[Option<u8>; SLOTS],
) {
    assert!(heap.len() <= SLOTS);

    let mut seen = [false; SLOTS];
    let mut pos = 0usize;
    while pos < heap.len() {
        let entry = heap[pos];
        let slot_idx = entry.slot as usize;
        assert!(slot_idx < SLOTS);
        assert!(!seen[slot_idx]);
        seen[slot_idx] = true;
        assert!(positions[slot_idx] == pos as u32);
        assert!(model[slot_idx] == Some(entry.at));
        if pos > 0 {
            let parent = heap[(pos - 1) / 2];
            assert!(parent < entry);
        }
        pos += 1;
    }

    let mut model_count = 0usize;
    let mut expected_min: Option<TimerEntry<u8>> = None;
    let mut slot_idx = 0usize;
    while slot_idx < SLOTS {
        match model[slot_idx] {
            Some(deadline) => {
                assert!(seen[slot_idx]);
                assert!(positions[slot_idx] != NONE);
                model_count += 1;
                let candidate = TimerEntry {
                    at: deadline,
                    slot: slot_idx as u32,
                };
                if expected_min.is_none_or(|best| candidate < best) {
                    expected_min = Some(candidate);
                }
            }
            None => {
                assert!(!seen[slot_idx]);
                assert!(positions[slot_idx] == NONE);
            }
        }
        slot_idx += 1;
    }

    assert!(heap.len() == model_count);
    assert!(heap.first().copied() == expected_min);
}

fn model_pop_min<const SLOTS: usize>(model: &mut [Option<u8>; SLOTS]) -> Option<u32> {
    let mut best: Option<TimerEntry<u8>> = None;
    let mut slot_idx = 0usize;
    while slot_idx < SLOTS {
        if let Some(deadline) = model[slot_idx] {
            let candidate = TimerEntry {
                at: deadline,
                slot: slot_idx as u32,
            };
            if best.is_none_or(|current| candidate < current) {
                best = Some(candidate);
            }
        }
        slot_idx += 1;
    }
    if let Some(winner) = best {
        model[winner.slot as usize] = None;
        Some(winner.slot)
    } else {
        None
    }
}

#[kani::proof]
#[kani::unwind(5)]
fn timer_heap_functional_equivalence_4_slots() {
    let mut positions = [NONE; 4];
    let mut heap = FixedHeap::<4>::new();
    let mut model: [Option<u8>; 4] = [None; 4];

    let mut hit_full = false;
    let mut hit_absent_remove = false;
    let mut hit_empty_pop = false;
    let mut hit_tie_break_sift = false;

    // Four ranks cover every total order and tie pattern across 4 slots.
    let mut step = 0usize;
    while step < 4 {
        let action: u8 = kani::any();
        kani::assume(action < 3);
        match action {
            0 => {
                let slot_idx: u32 = (kani::any::<u8>() & 3) as u32;
                let deadline: u8 = kani::any::<u8>() & 3;
                if model[slot_idx as usize].is_none() {
                    let beat_larger_tied_root = heap
                        .first()
                        .is_some_and(|root| root.at == deadline && slot_idx < root.slot);
                    model[slot_idx as usize] = Some(deadline);
                    timer_heap_push(&mut positions, &mut heap, slot_idx, deadline);
                    if beat_larger_tied_root {
                        assert!(heap.first().is_some_and(|root| root.slot == slot_idx));
                        hit_tie_break_sift = true;
                    }
                    if heap.len() == 4 {
                        hit_full = true;
                    }
                }
            }
            1 => {
                let slot_idx: u32 = (kani::any::<u8>() & 3) as u32;
                let removed = timer_heap_remove(&mut positions, &mut heap, slot_idx);
                let expected = model[slot_idx as usize].take().is_some();
                assert!(removed == expected);
                if !removed {
                    hit_absent_remove = true;
                }
            }
            _ => {
                let popped = timer_heap_pop_root(&mut positions, &mut heap);
                let expected = model_pop_min(&mut model);
                assert!(popped == expected);
                if popped.is_none() {
                    hit_empty_pop = true;
                }
            }
        }
        check_timer_heap_invariants(&positions, heap.as_slice(), &model);
        step += 1;
    }

    kani::cover!(hit_full, "filled all four slots");
    kani::cover!(hit_absent_remove, "removed absent slot");
    kani::cover!(hit_empty_pop, "popped empty heap");
    kani::cover!(hit_tie_break_sift, "smaller slot sifted past tied root");
}

#[kani::proof]
#[kani::unwind(5)]
fn timer_heap_full_4_slots_pop_remove_and_reuse() {
    let mut positions = [NONE; 4];
    let mut heap = FixedHeap::<4>::new();
    let mut model: [Option<u8>; 4] = [None; 4];

    let mut slot_idx = 0u32;
    while slot_idx < 4 {
        let deadline: u8 = kani::any::<u8>() & 3;
        model[slot_idx as usize] = Some(deadline);
        timer_heap_push(&mut positions, &mut heap, slot_idx, deadline);
        slot_idx += 1;
    }
    check_timer_heap_invariants(&positions, heap.as_slice(), &model);

    // Free one slot from a full 4-slot heap by pop or targeted remove.
    let use_pop: bool = kani::any();
    let freed_slot = if use_pop {
        let popped = timer_heap_pop_root(&mut positions, &mut heap);
        let expected = model_pop_min(&mut model);
        assert!(popped == expected);
        assert!(popped.is_some());
        popped.unwrap_or(0)
    } else {
        let target: u32 = (kani::any::<u8>() & 3) as u32;
        assert!(timer_heap_remove(&mut positions, &mut heap, target));
        assert!(model[target as usize].take().is_some());
        target
    };
    check_timer_heap_invariants(&positions, heap.as_slice(), &model);

    // Re-push the freed slot with a fresh deadline and pop root.
    let new_deadline: u8 = kani::any::<u8>() & 3;
    model[freed_slot as usize] = Some(new_deadline);
    timer_heap_push(&mut positions, &mut heap, freed_slot, new_deadline);
    check_timer_heap_invariants(&positions, heap.as_slice(), &model);

    let popped_after = timer_heap_pop_root(&mut positions, &mut heap);
    assert!(popped_after == model_pop_min(&mut model));
    check_timer_heap_invariants(&positions, heap.as_slice(), &model);

    kani::cover!(
        use_pop && popped_after == Some(freed_slot),
        "reused popped slot won next min"
    );
    kani::cover!(
        !use_pop && popped_after != Some(freed_slot),
        "reused removed slot stayed behind min"
    );
}

#[kani::proof]
#[kani::unwind(7)]
fn timer_heap_remove_sift_up_and_sift_down_6_slots() {
    let mut positions = [NONE; 6];
    let mut heap = FixedHeap::<6>::new();
    let mut model: [Option<u8>; 6] = [None; 6];

    // Six ranks cover every total order and tie pattern across 6 slots.
    let mut slot_idx = 0u32;
    while slot_idx < 6 {
        let deadline: u8 = kani::any();
        kani::assume(deadline < 6);
        model[slot_idx as usize] = Some(deadline);
        timer_heap_push(&mut positions, &mut heap, slot_idx, deadline);
        slot_idx += 1;
    }

    let remove_slot: u32 = kani::any();
    kani::assume(remove_slot < 6);
    let removed_pos = positions[remove_slot as usize] as usize;
    let tail_slot = heap.as_slice()[5].slot as usize;

    let removed = timer_heap_remove(&mut positions, &mut heap, remove_slot);
    assert!(removed);
    assert!(model[remove_slot as usize].take().is_some());
    check_timer_heap_invariants(&positions, heap.as_slice(), &model);

    let tail_moved_up =
        tail_slot != remove_slot as usize && (positions[tail_slot] as usize) < removed_pos;
    let tail_moved_down =
        tail_slot != remove_slot as usize && (positions[tail_slot] as usize) > removed_pos;

    let popped = timer_heap_pop_root(&mut positions, &mut heap);
    assert!(popped == model_pop_min(&mut model));
    check_timer_heap_invariants(&positions, heap.as_slice(), &model);

    kani::cover!(tail_moved_up, "remove sifted swapped tail up");
    kani::cover!(tail_moved_down, "remove sifted swapped tail down");
    kani::cover!(tail_slot == remove_slot as usize, "removed tail directly");
}
