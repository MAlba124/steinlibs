use core::ptr::NonNull;

use super::*;
use crate::pinned::Pinned;
use crate::queue::kani_proofs::empty_groups;

struct MockDrainState {
    queued: u8,
    taskrun: bool,
    taskrun_checked: bool,
    taskrun_flushed: u8,
    taskrun_eintr: bool,
    taskrun_err: bool,
    drain_progress_calls: u8,
    eintr_budget: u8,
    eintr_retries: u8,
    zero_progress_hit: bool,
    scripted_errno: Option<Errno>,
    scripted_non_os_err: bool,
}

impl MockDrainState {
    fn submit(&mut self) -> std::io::Result<usize> {
        let choice: u8 = kani::any();
        kani::assume(choice < 5);
        match choice {
            0 if self.eintr_budget > 0 => {
                self.eintr_budget -= 1;
                self.eintr_retries += 1;
                if self.taskrun_checked {
                    self.taskrun_eintr = true;
                }
                Err(std::io::Error::from_raw_os_error(libc::EINTR))
            }
            1 => {
                let err_choice: u8 = kani::any();
                kani::assume(err_choice < 4);
                if self.taskrun_checked {
                    self.taskrun_err = true;
                }
                if err_choice == 3 {
                    self.scripted_errno = Some(Errno::IO);
                    self.scripted_non_os_err = true;
                    return Err(std::io::Error::from(std::io::ErrorKind::Other));
                }
                let raw_err = match err_choice {
                    0 => libc::EBUSY,
                    1 => libc::EAGAIN,
                    _ => libc::EBADF,
                };
                self.scripted_errno = Some(Errno::from_raw_os_error(raw_err));
                Err(std::io::Error::from_raw_os_error(raw_err))
            }
            2 => {
                if self.taskrun_checked {
                    self.taskrun_flushed += 1;
                    self.taskrun = false;
                    return Ok(0);
                }
                if self.queued > 0 {
                    self.zero_progress_hit = true;
                }
                Ok(0)
            }
            3 => {
                if self.taskrun_checked {
                    self.taskrun_flushed += 1;
                    self.taskrun = false;
                    return Ok(0);
                }
                let moved = 1u8.min(self.queued);
                self.queued -= moved;
                if moved > 0 {
                    self.drain_progress_calls += 1;
                }
                Ok(moved as usize)
            }
            _ => {
                if self.taskrun_checked {
                    self.taskrun_flushed += 1;
                    self.taskrun = false;
                    return Ok(0);
                }
                let moved = self.queued;
                self.queued = 0;
                if moved > 0 {
                    self.drain_progress_calls += 1;
                }
                Ok(moved as usize)
            }
        }
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn uring_drain_sq_progress_eintr_taskrun_and_errors() {
    let initial_queued: u8 = kani::any();
    kani::assume(initial_queued <= 2);
    let initial_taskrun: bool = kani::any();
    let initial_eintr_budget: u8 = kani::any();
    kani::assume(initial_eintr_budget <= 2);

    let mut mock = MockDrainState {
        queued: initial_queued,
        taskrun: initial_taskrun,
        taskrun_checked: false,
        taskrun_flushed: 0,
        taskrun_eintr: false,
        taskrun_err: false,
        drain_progress_calls: 0,
        eintr_budget: initial_eintr_budget,
        eintr_retries: 0,
        zero_progress_hit: false,
        scripted_errno: None,
        scripted_non_os_err: false,
    };

    let result = drain_sq(
        &mut mock,
        MockDrainState::submit,
        |state| state.queued == 0,
        |state| {
            state.taskrun_checked = true;
            state.taskrun
        },
    );

    match result {
        Ok(()) => {
            assert!(mock.queued == 0);
            assert!(mock.taskrun_checked);
            assert!(!mock.zero_progress_hit);
            assert!(mock.scripted_errno.is_none());
            if initial_taskrun {
                assert!(mock.taskrun_flushed == 1);
                assert!(!mock.taskrun);
            } else {
                assert!(mock.taskrun_flushed == 0);
            }
        }
        Err(IoError::Kernel(errno)) => {
            assert!(errno != Errno::INTR);
            if mock.zero_progress_hit {
                assert!(errno == Errno::AGAIN);
                assert!(mock.queued > 0);
                assert!(!mock.taskrun_checked);
                assert!(mock.taskrun_flushed == 0);
            } else {
                assert!(mock.scripted_errno == Some(errno));
            }
        }
        Err(_) => assert!(false),
    }

    kani::cover!(
        result.is_ok() && initial_queued > 0 && mock.eintr_retries == 2,
        "retried two eintrs and drained"
    );
    kani::cover!(
        result.is_ok() && initial_queued == 2 && mock.drain_progress_calls == 2,
        "partial multi-step drain"
    );
    kani::cover!(
        result.is_ok() && initial_taskrun && mock.taskrun_flushed == 1,
        "flushed taskrun once"
    );
    kani::cover!(
        result.is_ok() && !initial_taskrun && mock.taskrun_flushed == 0,
        "skipped taskrun flush"
    );
    kani::cover!(
        result.is_ok() && mock.taskrun_eintr,
        "retried eintr during taskrun flush"
    );
    kani::cover!(
        result.is_err() && mock.taskrun_err,
        "propagated error during taskrun flush"
    );
    kani::cover!(
        mock.zero_progress_hit && matches!(result, Err(IoError::Kernel(Errno::AGAIN))),
        "zero progress returns eagain"
    );
    kani::cover!(
        mock.scripted_non_os_err && matches!(result, Err(IoError::Kernel(Errno::IO))),
        "non-os error falls back to eio"
    );
    kani::cover!(
        mock.scripted_errno.is_some() && !mock.scripted_non_os_err && result.is_err(),
        "propagated non-eintr os error"
    );
}

#[kani::proof]
fn uring_finish_wait_flush_backpressure_and_errors() {
    let outcome_kind: u8 = kani::any();
    kani::assume(outcome_kind <= 6);
    let other_errno: i32 = kani::any();
    kani::assume(
        other_errno != libc::ETIME
            && other_errno != libc::EINTR
            && other_errno != libc::EBUSY
            && other_errno != libc::EAGAIN,
    );
    let flush_errno_raw: i32 = kani::any();
    kani::assume((1..=133).contains(&flush_errno_raw));
    let flush_errno = Errno::from_raw_os_error(flush_errno_raw);

    let waited: std::io::Result<usize> = match outcome_kind {
        0 => Ok(kani::any()),
        1 => Err(std::io::Error::from_raw_os_error(libc::ETIME)),
        2 => Err(std::io::Error::from_raw_os_error(libc::EINTR)),
        3 => Err(std::io::Error::from_raw_os_error(libc::EBUSY)),
        4 => Err(std::io::Error::from_raw_os_error(libc::EAGAIN)),
        5 => Err(std::io::Error::from_raw_os_error(other_errno)),
        _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
    };

    let sq_empty: bool = kani::any();
    let cq_empty: bool = kani::any();
    let flush_fails: bool = kani::any();

    struct WaitCtx {
        sq_empty: bool,
        cq_empty: bool,
        flush_fails: bool,
        flush_errno: Errno,
        flushes: u8,
    }

    let mut ctx = WaitCtx {
        sq_empty,
        cq_empty,
        flush_fails,
        flush_errno,
        flushes: 0,
    };

    let result = finish_wait(
        &mut ctx,
        waited,
        |state| state.sq_empty,
        |state| state.cq_empty,
        |state| {
            state.flushes += 1;
            if state.flush_fails {
                Err(IoError::Kernel(state.flush_errno))
            } else {
                Ok(())
            }
        },
    );

    let should_flush = matches!(outcome_kind, 0..=2) && !sq_empty;
    assert!(ctx.flushes == u8::from(should_flush));

    match outcome_kind {
        0..=2 => {
            if should_flush && flush_fails {
                assert!(matches!(result, Err(IoError::Kernel(errno)) if errno == flush_errno));
            } else {
                assert!(result.is_ok());
            }
        }
        3 => {
            if cq_empty {
                assert!(matches!(result, Err(IoError::Kernel(Errno::BUSY))));
            } else {
                assert!(result.is_ok());
            }
        }
        4 => {
            if cq_empty {
                assert!(matches!(result, Err(IoError::Kernel(Errno::AGAIN))));
            } else {
                assert!(result.is_ok());
            }
        }
        5 => {
            let expected = if (1..4096).contains(&other_errno) {
                Errno::from_raw_os_error(other_errno)
            } else {
                Errno::IO
            };
            assert!(matches!(result, Err(IoError::Kernel(errno)) if errno == expected));
        }
        _ => {
            assert!(matches!(result, Err(IoError::Kernel(Errno::IO))));
        }
    }

    kani::cover!(should_flush && !flush_fails, "flushed pending sq");
    kani::cover!(should_flush && flush_fails, "flush error propagated");
    kani::cover!(outcome_kind == 1 && sq_empty, "etime with empty sq");
    kani::cover!(outcome_kind == 2 && sq_empty, "eintr with empty sq");
    kani::cover!(outcome_kind == 3 && !cq_empty, "ebusy swallowed with cq");
    kani::cover!(outcome_kind == 4 && !cq_empty, "eagain swallowed with cq");
    kani::cover!(
        outcome_kind == 3 && cq_empty,
        "ebusy propagated on empty cq"
    );
    kani::cover!(
        outcome_kind == 4 && cq_empty,
        "eagain propagated on empty cq"
    );
    kani::cover!(
        outcome_kind == 5 && other_errno < 0,
        "negative raw errno maps to eio"
    );
    kani::cover!(
        outcome_kind == 5 && other_errno >= 4096,
        "out of range positive errno maps to eio"
    );
    kani::cover!(
        outcome_kind == 5 && (1..4096).contains(&other_errno),
        "in-range other errno preserved"
    );
    kani::cover!(outcome_kind == 6, "non-os error falls back to eio");
}

#[kani::proof]
fn uring_reap_cancel_missed_ignores_invalid_targets() {
    let mut slots = [Slot::new(), Slot::new()];
    let state_pick: u8 = kani::any();
    kani::assume(state_pick < 4);
    let target_state = match state_pick {
        0 => State::Free,
        1 => State::Flying,
        2 => State::Queued,
        _ => State::Done,
    };
    let member_pick: u8 = kani::any();
    kani::assume(member_pick < 3);
    let target_member = match member_pick {
        0 => Member::Held,
        1 => Member::HeldMissed,
        _ => Member::Started {
            misses: kani::any(),
        },
    };
    let slot_gen: u32 = kani::any();
    slots[0].state = target_state;
    slots[0].generation = slot_gen;
    slots[0].member = target_member;
    slots[0].behind = Behind::None;

    let sibling_gen: u32 = kani::any();
    slots[1].state = State::Flying;
    slots[1].generation = sibling_gen;
    slots[1].member = Member::Held;
    slots[1].behind = Behind::None;

    let key_slot: u32 = kani::any();
    kani::assume(key_slot <= 2);
    let key_gen: u32 = kani::any();
    let is_invalid = key_slot != 0
        || key_gen != slot_gen
        || target_state != State::Flying
        || target_member == Member::HeldMissed;
    kani::assume(is_invalid);
    // Avoid matching the sibling slot when testing an invalid target for slot 0.
    kani::assume(key_slot != 1 || key_gen != sibling_gen);

    // SAFETY: zero-length view is never dereferenced by `cancel_missed` or `start_member`.
    let sides = unsafe { Pinned::view(NonNull::dangling(), 0) };
    let mut groups = empty_groups();
    let mut free = NONE;
    let mut retired = 0u32;
    let mut behind = 0u32;

    let mut reap = Reap {
        slots: &mut slots,
        sides: &sides,
        groups: &mut groups,
        free: &mut free,
        retired: &mut retired,
        behind: &mut behind,
        draining: false,
    };

    reap.cancel_missed(Key::new(key_slot, key_gen));
    assert!(reap.slots[0].member == target_member);
    assert!(reap.slots[0].behind == Behind::None);
    assert!(reap.slots[1].member == Member::Held);
    assert!(reap.slots[1].behind == Behind::None);
    assert!(*reap.behind == 0);

    // Out-of-bounds `start_member` is also a no-op.
    reap.start_member(Key::new(2, slot_gen));
    assert!(reap.slots[0].member == target_member);
    assert!(reap.slots[1].member == Member::Held);
    assert!(*reap.behind == 0);

    // `start_member` with a stale generation on a flying slot must be a no-op.
    if key_slot == 0 && key_gen != slot_gen {
        reap.start_member(Key::new(0, key_gen));
        assert!(reap.slots[0].state == target_state);
        assert!(reap.slots[0].member == target_member);
        assert!(reap.slots[0].behind == Behind::None);
        assert!(reap.slots[1].member == Member::Held);
        assert!(*reap.behind == 0);
    }

    // `start_member` on a non-flying or already-started slot must be a no-op.
    let start_is_noop =
        target_state != State::Flying || matches!(target_member, Member::Started { .. });
    if start_is_noop {
        reap.start_member(Key::new(0, slot_gen));
        assert!(reap.slots[0].state == target_state);
        assert!(reap.slots[0].member == target_member);
        assert!(reap.slots[0].behind == Behind::None);
        assert!(reap.slots[1].member == Member::Held);
        assert!(*reap.behind == 0);
    }

    kani::cover!(key_slot == 2, "out of bounds slot");
    kani::cover!(key_slot == 0 && key_gen != slot_gen, "stale generation");
    kani::cover!(
        key_slot == 0
            && key_gen != slot_gen
            && target_state == State::Flying
            && target_member == Member::HeldMissed,
        "start_member ignores stale generation on held missed slot"
    );
    kani::cover!(
        key_slot == 0 && key_gen == slot_gen && target_state != State::Flying,
        "non-flying slot"
    );
    kani::cover!(
        key_slot == 0
            && key_gen == slot_gen
            && target_state == State::Flying
            && target_member == Member::HeldMissed,
        "held member missed before"
    );
    kani::cover!(
        start_is_noop && target_state != State::Flying,
        "start_member ignores non-flying slot"
    );
    kani::cover!(
        start_is_noop
            && target_state == State::Flying
            && matches!(target_member, Member::Started { misses } if misses > 0),
        "start_member preserves started misses"
    );
}

#[kani::proof]
#[kani::unwind(8)]
fn uring_reap_cancel_missed_and_start_member_state_machine() {
    let mut slots = [Slot::new()];
    let slot_gen: u32 = kani::any();
    slots[0].state = State::Flying;
    slots[0].generation = slot_gen;
    slots[0].member = Member::Held;
    slots[0].behind = Behind::None;

    // SAFETY: zero-length view is never dereferenced by `cancel_missed` or `start_member`.
    let sides = unsafe { Pinned::view(NonNull::dangling(), 0) };
    let mut groups = empty_groups();
    let mut free = NONE;
    let mut retired = 0u32;
    let mut behind = 0u32;

    let mut reap = Reap {
        slots: &mut slots,
        sides: &sides,
        groups: &mut groups,
        free: &mut free,
        retired: &mut retired,
        behind: &mut behind,
        draining: false,
    };

    // A held member, or one that missed any number of cancels already.
    let mut started: bool = kani::any();
    let mut missed_while_held = false;
    let mut started_misses: u8 = if started { kani::any() } else { 0 };
    if started {
        reap.slots[0].member = Member::Started {
            misses: started_misses,
        };
    }
    let mut cancel_queued = false;
    let mut promoted_held_missed = false;
    let mut saturated = false;
    let mut started_without_miss = false;
    let mut repeated_miss_while_queued = false;
    let mut redundant_start_after_started = false;

    let mut step = 0usize;
    while step < 6 {
        let action: u8 = kani::any();
        kani::assume(action < 5);
        match action {
            0 => {
                // Matching cancel miss.
                reap.cancel_missed(Key::new(0, slot_gen));
                if !started {
                    missed_while_held = true;
                } else {
                    repeated_miss_while_queued |= cancel_queued;
                    saturated |= started_misses == u8::MAX;
                    started_misses = started_misses.saturating_add(1);
                    cancel_queued = true;
                }
            }
            1 => {
                // Calling `start_member` starts once and is a no-op once already started.
                reap.start_member(Key::new(0, slot_gen));
                if !started {
                    if missed_while_held {
                        cancel_queued = true;
                        promoted_held_missed = true;
                    } else {
                        started_without_miss = true;
                    }
                    started = true;
                    missed_while_held = false;
                    started_misses = 0;
                } else if started_misses > 0 {
                    redundant_start_after_started = true;
                }
            }
            2 => {
                // Model `Queue::flush_behind` decrementing `behind` by one per cleared slot.
                if reap.slots[0].behind == Behind::Cancel {
                    reap.slots[0].behind = Behind::None;
                    *reap.behind = reap.behind.saturating_sub(1);
                    cancel_queued = false;
                }
            }
            3 => {
                // Stale generation cancel miss must never change state.
                reap.cancel_missed(Key::new(0, slot_gen.wrapping_add(1)));
            }
            _ => {
                // Stale generation `start_member` must never change state.
                reap.start_member(Key::new(0, slot_gen.wrapping_add(1)));
            }
        }

        let expected_member = if !started {
            if missed_while_held {
                Member::HeldMissed
            } else {
                Member::Held
            }
        } else {
            Member::Started {
                misses: started_misses,
            }
        };
        assert!(reap.slots[0].member == expected_member);
        assert!((reap.slots[0].behind == Behind::Cancel) == cancel_queued);
        assert!(*reap.behind == u32::from(cancel_queued));
        step += 1;
    }

    kani::cover!(
        promoted_held_missed,
        "held missed schedules cancel on start"
    );
    kani::cover!(started_without_miss, "held starts cleanly without cancel");
    kani::cover!(saturated, "misses past the counter still ask again");
    kani::cover!(
        repeated_miss_while_queued,
        "repeated miss does not overcount behind"
    );
    kani::cover!(
        redundant_start_after_started,
        "redundant start_member preserves misses"
    );
}

#[kani::proof]
fn uring_a_timeout_of_any_length_fits_a_kernel_timespec() {
    let nanos: u32 = kani::any();
    kani::assume(nanos < 1_000_000_000);
    let after = Duration::new(kani::any(), nanos);
    let mut side = Side::new();
    assert!(encode(&Op::Timeout { after }, &mut side, Key(0), NO_FLAGS, 0).is_ok());
    // SAFETY: a `struct __kernel_timespec`, two 64-bit words without padding.
    let [secs, rest]: [i64; 2] = unsafe { core::mem::transmute_copy(&side.ts) };
    let expected = after.min(FOREVER);
    assert!((0..=i64::from(u32::MAX)).contains(&secs));
    assert!(secs == expected.as_secs().cast_signed());
    assert!(rest == i64::from(expected.subsec_nanos()));
    kani::cover!(after > FOREVER, "cut to the longest");
    kani::cover!(after == Duration::ZERO, "due at once");
}
