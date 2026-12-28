//! The driver's operation table. Generational per-slot state machine, sized once.
//!
//! Odd generations are active (`InFlight`, `WaitingRearm`, `WaitingStat`, `Retired`).
//! Even generations are either `Free` (on the free stack, or retired at generation 0)
//! or `Quarantined` (holding kernel-referenced resources until the final CQE lands).

use std::os::fd::RawFd;

use crate::op::{Kind, Op, OpId};
use crate::queue;

use super::{NO_KEY, REGIONS, STAT_WAITS, Shared, fds_of, gives_fd};

/// Memory a [`Kind::SendShared`] reads, clamped once at submission so resubmits read the same bytes.
pub(super) struct Held {
    /// Keeps the allocation behind `ptr` alive until completion or quarantine reap.
    #[expect(dead_code)]
    pub(super) data: Shared,
    pub(super) ptr: *const u8,
}

/// Active region byte range pinned by an in-flight or quarantined op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) at: usize,
    pub(super) len: u32,
    /// Low 28 bits hold `span_slots` index, bits 28..31 hold region id, bit 31 holds writes flag.
    meta: u32,
}

pub(super) const SPAN_POS_MASK: u32 = (1 << 28) - 1;
const SPAN_REGION_SHIFT: u32 = 28;
const SPAN_REGION_MASK: u32 = 0x7;
const SPAN_WRITES_BIT: u32 = 1 << 31;

const _: () = assert!(REGIONS <= 8);

impl Span {
    pub(super) fn new(region: u16, writes: bool, at: usize, len: u32, pos: u32) -> Span {
        debug_assert!(usize::from(region) < REGIONS);
        debug_assert!(pos <= SPAN_POS_MASK);
        let meta = (pos & SPAN_POS_MASK)
            | ((u32::from(region) & SPAN_REGION_MASK) << SPAN_REGION_SHIFT)
            | (if writes { SPAN_WRITES_BIT } else { 0 });
        Span { at, len, meta }
    }

    pub(super) fn region(self) -> u16 {
        ((self.meta >> SPAN_REGION_SHIFT) & SPAN_REGION_MASK) as u16
    }

    pub(super) fn writes(self) -> bool {
        (self.meta & SPAN_WRITES_BIT) != 0
    }

    pub(super) fn pos(self) -> u32 {
        self.meta & SPAN_POS_MASK
    }

    pub(super) fn set_pos(&mut self, pos: u32) {
        debug_assert!(pos <= SPAN_POS_MASK);
        self.meta = (self.meta & !SPAN_POS_MASK) | (pos & SPAN_POS_MASK);
    }

    pub(super) fn end(self) -> usize {
        self.at + self.len as usize
    }
}

/// Per-slot owned resource that must survive until completion or quarantine drain.
pub(super) enum Payload {
    None,
    /// Arena buffer index plus per-kind auxiliary (write offset or waiting stat user data).
    ArenaBuf {
        bid: u16,
        extra: u64,
    },
    /// Pinned `Shared` slice for `Kind::SendShared`.
    Shared(Held),
    /// Active region byte range for `Kind::ReadMem` or `Kind::WriteMem`.
    Region(Span),
}

impl Payload {
    pub(super) fn is_none(&self) -> bool {
        matches!(self, Payload::None)
    }
}

/// Compact non-shared payload stored inline in `SlotState::InFlight` so `Slot` fits one 64-byte cache line.
pub(super) enum SmallPayload {
    None,
    ArenaBuf { bid: u16, extra: u64 },
    Region(Span),
}

impl SmallPayload {
    fn is_none(&self) -> bool {
        matches!(self, SmallPayload::None)
    }

    /// Read through the reference, a copy of the whole first would stall on narrow stores.
    #[inline(always)]
    pub(super) fn as_payload(&self) -> Payload {
        match self {
            SmallPayload::None => Payload::None,
            SmallPayload::ArenaBuf { bid, extra } => Payload::ArenaBuf {
                bid: *bid,
                extra: *extra,
            },
            SmallPayload::Region(span) => Payload::Region(*span),
        }
    }
}

/// Lifecycle state of a single driver operation slot.
pub(super) enum SlotState {
    Free,
    /// Submitted to the queue and awaiting one or more CQEs (non-shared payload).
    InFlight {
        op: Op,
        key: queue::Key,
        payload: SmallPayload,
        stopping: bool,
        chained: bool,
    },
    /// Submitted `Kind::SendShared` awaiting one or more CQEs.
    InFlightShared {
        op: Op,
        key: queue::Key,
        held: Held,
        stopping: bool,
        chained: bool,
    },
    /// Receive waiting for arena or ring buffer capacity before submitting, linked to the
    /// slots that began waiting before and after it.
    WaitingRearm {
        op: Op,
        prev: u32,
        next: u32,
    },
    /// Stat waiting on an in-flight `Open` or `Open2`, never submitted to the queue.
    WaitingStat {
        bid: u16,
    },
    /// Cancelled op holding kernel-referenced resources, fd-creating kind, or chained fds
    /// until the final `!c.more()` CQE for `user` arrives.
    Quarantined {
        user: u64,
        kind: Kind,
        chained_fds: [RawFd; 2],
        payload: Payload,
    },
    /// Completed op holding its slot until `next_completion` pops its final completion.
    Retired {
        kind: Kind,
        fd: RawFd,
        aux: u32,
    },
}

/// Result of inspecting an `Open` or `Open2` slot for `stat_opened`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenForStat {
    Pending,
    Landed(RawFd),
}

/// What `Table::complete_in_flight` returns on a CQE hit.
pub(super) struct InFlightHit {
    pub(super) op: Op,
    pub(super) stopping: bool,
    pub(super) unchained_fds: Option<[RawFd; 2]>,
}

/// What `Table::cancel_in_flight` returns after moving a slot to `Free` or `Quarantined`.
pub(super) struct CancelledInFlight {
    pub(super) op: Op,
    pub(super) key: queue::Key,
    pub(super) waiting_stat: Option<OpId>,
}

/// What an op that ended still held, for the driver to give back.
pub(super) struct Ended {
    pub(super) kind: Kind,
    /// Descriptors it was counted on, -1 for none.
    pub(super) fds: [RawFd; 2],
    pub(super) chained: bool,
    pub(super) payload: Payload,
}

/// No slot, the end of the waiting list.
const NO_SLOT: u32 = u32::MAX;

/// One generational slot record, alone on a 64-byte cache line.
#[repr(align(64))]
pub(super) struct Slot {
    pub(super) generation: u32,
    pub(super) state: SlotState,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Slot>() == 64 && align_of::<Slot>() == 64);

pub(super) struct Table {
    /// Slots used so far. One is added when none is free, so the rest of the reserved room
    /// stays untouched. Never past `most`, so it never moves.
    slots: Vec<Slot>,
    most: u32,
    /// Stack of free slot indices, with room for `most`. Live entries are `free[..free_len]`,
    /// the rest is zeroed memory nothing touched.
    free: Box<[u32]>,
    free_len: u32,
    /// Maximum user-visible active ops (`InFlight` + `WaitingRearm` + `WaitingStat` + `Retired`).
    max_live: u32,
    /// User-visible active ops.
    active: u32,
    /// Quarantined slots waiting on a final CQE before returning to `free`.
    quarantined: u32,
    /// `Retired` slots whose completion is still queued in `done`.
    retired_done: u32,
    /// Ends of the list through `WaitingRearm` slots, oldest first.
    rearm_head: u32,
    rearm_tail: u32,
}

impl Table {
    /// Fixed-capacity table without extra quarantine headroom (for unit tests).
    #[cfg(test)]
    pub(super) fn new(max_live: usize) -> Table {
        Table::with_quarantine(max_live, 0)
    }

    /// Table with every slot pre-allocated and free, avoiding `Vec` growth in Kani proofs.
    #[cfg(kani)]
    pub(super) fn prefilled(max_live: usize, quarantine_room: usize) -> Table {
        let mut table = Table::with_quarantine(max_live, quarantine_room);
        while table.add_slot().is_some() {}
        let mut slot_index = table.most;
        while slot_index > 0 {
            slot_index -= 1;
            table.push_free(slot_index);
        }
        table
    }

    /// Table supporting `max_live` active ops plus `quarantine_room` quarantined slots.
    pub(super) fn with_quarantine(max_live: usize, quarantine_room: usize) -> Table {
        let max_live = max_live.min(u32::MAX as usize) as u32;
        let most = max_live.saturating_add(quarantine_room.min(u32::MAX as usize) as u32);
        Table {
            slots: Vec::with_capacity(most as usize),
            most,
            free: vec![0; most as usize].into_boxed_slice(),
            free_len: 0,
            max_live,
            active: 0,
            quarantined: 0,
            retired_done: 0,
            rearm_head: NO_SLOT,
            rearm_tail: NO_SLOT,
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.active as usize
    }

    #[cfg(test)]
    pub(super) fn quarantined(&self) -> usize {
        self.quarantined as usize
    }

    pub(super) fn in_flight(&self) -> usize {
        (self.active - self.retired_done) as usize
    }

    pub(super) fn capacity(&self) -> usize {
        self.max_live as usize
    }

    /// Slots whose generation ran out, neither active, quarantined, nor free.
    pub(super) fn retired(&self) -> usize {
        self.slots.len() - self.free_len as usize - self.active as usize - self.quarantined as usize
    }

    /// Insert an op into a free slot as `InFlight` with `NO_KEY`. `None` when full.
    ///
    /// Inline so the fields are stored straight into the slot. Building the state elsewhere
    /// and copying it over stalls on the narrow stores behind it (measured).
    #[inline(always)]
    pub(super) fn insert_in_flight(&mut self, op: Op, payload: Payload) -> Option<OpId> {
        let payload = match payload {
            Payload::None => SmallPayload::None,
            Payload::ArenaBuf { bid, extra } => SmallPayload::ArenaBuf { bid, extra },
            Payload::Region(span) => SmallPayload::Region(span),
            Payload::Shared(held) => return self.insert_shared(op, held),
        };
        let (handle, state) = self.claim()?;
        *state = SlotState::InFlight {
            op,
            key: queue::Key(NO_KEY),
            payload,
            stopping: false,
            chained: false,
        };
        Some(handle)
    }

    fn insert_shared(&mut self, op: Op, held: Held) -> Option<OpId> {
        let (handle, state) = self.claim()?;
        *state = SlotState::InFlightShared {
            op,
            key: queue::Key(NO_KEY),
            held,
            stopping: false,
            chained: false,
        };
        Some(handle)
    }

    /// Insert a waiting stat op. `None` when full.
    pub(super) fn insert_waiting_stat(&mut self, bid: u16) -> Option<OpId> {
        let (handle, state) = self.claim()?;
        *state = SlotState::WaitingStat { bid };
        Some(handle)
    }

    /// Take a free slot, its state for the caller to write.
    #[inline(always)]
    fn claim(&mut self) -> Option<(OpId, &mut SlotState)> {
        if self.active >= self.max_live {
            return None;
        }
        let slot_index = match self.free_len {
            0 => self.add_slot()?,
            _ => {
                self.free_len -= 1;
                self.free[self.free_len as usize]
            }
        };
        let slot = &mut self.slots[slot_index as usize];
        // Odd is active.
        slot.generation = slot.generation.wrapping_add(1);
        self.active += 1;
        Some((id(slot_index as usize, slot.generation), &mut slot.state))
    }

    /// The first slot never used, `None` once all are.
    #[cold]
    fn add_slot(&mut self) -> Option<u32> {
        let slot_index = self.slots.len() as u32;
        if slot_index >= self.most {
            return None;
        }
        self.slots.push(Slot {
            generation: 0,
            state: SlotState::Free,
        });
        Some(slot_index)
    }

    fn contains(&self, handle: OpId) -> bool {
        let slot_index = handle.slot() as usize;
        let generation = handle.generation();
        slot_index < self.slots.len()
            && generation & 1 == 1
            && self.slots[slot_index].generation == generation
    }

    pub(super) fn get(&self, handle: OpId) -> Option<&SlotState> {
        if !self.contains(handle) {
            return None;
        }
        Some(&self.slots[handle.slot() as usize].state)
    }

    pub(super) fn get_mut(&mut self, handle: OpId) -> Option<&mut SlotState> {
        if !self.contains(handle) {
            return None;
        }
        Some(&mut self.slots[handle.slot() as usize].state)
    }

    pub(super) fn is_live(&self, handle: OpId) -> bool {
        matches!(
            self.get(handle),
            Some(
                SlotState::InFlight { .. }
                    | SlotState::InFlightShared { .. }
                    | SlotState::WaitingRearm { .. }
                    | SlotState::WaitingStat { .. }
            )
        )
    }

    #[cfg(test)]
    pub(super) fn is_retired(&self, handle: OpId) -> bool {
        matches!(self.get(handle), Some(SlotState::Retired { .. }))
    }

    pub(super) fn op_fd(&self, handle: OpId) -> Option<RawFd> {
        let fd = match self.get(handle)? {
            SlotState::InFlight { op, .. }
            | SlotState::InFlightShared { op, .. }
            | SlotState::WaitingRearm { op, .. } => op.fd,
            SlotState::Retired { fd, .. } => *fd,
            SlotState::WaitingStat { .. } | SlotState::Free | SlotState::Quarantined { .. } => -1,
        };
        (fd >= 0).then_some(fd)
    }

    /// Record queue key and chain bit after a successful push. Returns the pinned fds if chained.
    pub(super) fn mark_submitted(
        &mut self,
        handle: OpId,
        key: queue::Key,
        chained: bool,
    ) -> Option<[RawFd; 2]> {
        let (op, slot_key, slot_chained) = match self.get_mut(handle)? {
            SlotState::InFlight {
                op,
                key: slot_key,
                chained: slot_chained,
                ..
            }
            | SlotState::InFlightShared {
                op,
                key: slot_key,
                chained: slot_chained,
                ..
            } => (op, slot_key, slot_chained),
            _ => return None,
        };
        *slot_key = key;
        if chained {
            let fds = fds_of(op);
            if fds[0] >= 0 || fds[1] >= 0 {
                *slot_chained = true;
                return Some(fds);
            }
        }
        None
    }

    /// Look up an `InFlight` slot for an incoming CQE. Clears `chained` on a final CQE.
    pub(super) fn inspect_in_flight(
        &mut self,
        handle: OpId,
        is_final: bool,
    ) -> Option<InFlightHit> {
        let (op, stopping, chained) = match self.get_mut(handle)? {
            SlotState::InFlight {
                op,
                stopping,
                chained,
                ..
            }
            | SlotState::InFlightShared {
                op,
                stopping,
                chained,
                ..
            } => (op, stopping, chained),
            _ => return None,
        };
        let unchained_fds = if is_final && *chained {
            *chained = false;
            Some(fds_of(op))
        } else {
            None
        };
        Some(InFlightHit {
            op: *op,
            stopping: *stopping,
            unchained_fds,
        })
    }

    /// Read `(bid, extra)` from an `InFlight` slot carrying `Payload::ArenaBuf`.
    pub(super) fn arena_buf(&self, handle: OpId) -> Option<(u16, u64)> {
        match self.get(handle) {
            Some(SlotState::InFlight {
                payload: SmallPayload::ArenaBuf { bid, extra },
                ..
            }) => Some((*bid, *extra)),
            _ => None,
        }
    }

    /// Attach a freshly lent arena buffer to an `InFlight` slot (for receive rearm).
    pub(super) fn set_arena_buf(&mut self, handle: OpId, bid: u16) {
        if let Some(SlotState::InFlight { payload, .. }) = self.get_mut(handle) {
            debug_assert!(payload.is_none());
            *payload = SmallPayload::ArenaBuf { bid, extra: 0 };
        }
    }

    /// Move an arena buffer index out of an `InFlight` slot to hand to the caller.
    pub(super) fn take_arena_buf(&mut self, handle: OpId) -> Option<u16> {
        let Some(SlotState::InFlight { payload, .. }) = self.get_mut(handle) else {
            return None;
        };
        match core::mem::replace(payload, SmallPayload::None) {
            SmallPayload::ArenaBuf { bid, .. } => Some(bid),
            other => {
                *payload = other;
                None
            }
        }
    }

    /// Update `sent` on an `InFlight` `Send` or `Write`.
    pub(super) fn set_sent(&mut self, handle: OpId, sent: u32) {
        if let Some(SlotState::InFlight { op, .. }) = self.get_mut(handle) {
            op.sent = sent;
        }
    }

    /// Advance `sent` on an `InFlightShared` `SendShared` and return the rest of its bytes.
    /// `None` for a count past its length.
    pub(super) fn advance_send_shared(&mut self, handle: OpId, sent: u32) -> Option<queue::Mem> {
        let Some(SlotState::InFlightShared { op, held, .. }) = self.get_mut(handle) else {
            return None;
        };
        let rest = op.len.checked_sub(sent)?;
        op.sent = sent;
        // SAFETY: `held.ptr` points to `op.len` bytes, of which `rest` begin at `sent`.
        // `held.data` stays alive in this slot or in `Quarantined` until the final completion.
        Some(unsafe {
            queue::Mem::raw(
                held.ptr.wrapping_add(sent as usize).cast_mut(),
                rest as usize,
            )
        })
    }

    /// Transition `InFlight` to `WaitingRearm` at the end of the waiting list.
    pub(super) fn park_rearm(&mut self, handle: OpId) -> bool {
        let tail = self.rearm_tail;
        let Some(state) = self.get_mut(handle) else {
            return false;
        };
        let SlotState::InFlight { op, payload, .. } = state else {
            return false;
        };
        debug_assert!(payload.is_none());
        *state = SlotState::WaitingRearm {
            op: *op,
            prev: tail,
            next: NO_SLOT,
        };
        match self.rearm_links(tail) {
            Some((_, next)) => *next = handle.slot(),
            None => self.rearm_head = handle.slot(),
        }
        self.rearm_tail = handle.slot();
        true
    }

    /// Transition `WaitingRearm` back to `InFlight` with `NO_KEY`, returning the op.
    pub(super) fn unpark_rearm(&mut self, handle: OpId) -> Option<Op> {
        let state = self.get_mut(handle)?;
        let SlotState::WaitingRearm { op, prev, next } = *state else {
            return None;
        };
        *state = SlotState::InFlight {
            op,
            key: queue::Key(NO_KEY),
            payload: SmallPayload::None,
            stopping: false,
            chained: false,
        };
        self.unlink_rearm(prev, next);
        Some(op)
    }

    /// The links of the waiting slot at `slot_index`.
    fn rearm_links(&mut self, slot_index: u32) -> Option<(&mut u32, &mut u32)> {
        match &mut self.slots.get_mut(slot_index as usize)?.state {
            SlotState::WaitingRearm { prev, next, .. } => Some((prev, next)),
            _ => None,
        }
    }

    /// Join the neighbours of a slot that left the waiting list.
    fn unlink_rearm(&mut self, prev: u32, next: u32) {
        match self.rearm_links(prev) {
            Some((_, after)) => *after = next,
            None => self.rearm_head = next,
        }
        match self.rearm_links(next) {
            Some((before, _)) => *before = prev,
            None => self.rearm_tail = prev,
        }
    }

    fn waiting_at(&self, slot_index: u32) -> Option<OpId> {
        let slot = self.slots.get(slot_index as usize)?;
        Some(id(slot_index as usize, slot.generation))
    }

    /// The op that waited longest for a buffer.
    pub(super) fn first_rearm(&self) -> Option<OpId> {
        self.waiting_at(self.rearm_head)
    }

    /// The op that began to wait last.
    pub(super) fn last_rearm(&self) -> Option<OpId> {
        self.waiting_at(self.rearm_tail)
    }

    /// The op that began to wait after `handle`. `None` once `handle` waits no more.
    pub(super) fn next_rearm(&self, handle: OpId) -> Option<OpId> {
        match self.get(handle)? {
            SlotState::WaitingRearm { next, .. } => self.waiting_at(*next),
            _ => None,
        }
    }

    /// Update `Span::pos` on a slot (either `InFlight` or `Quarantined`) after `span_slots` swap-remove.
    pub(super) fn set_span_pos(&mut self, slot_index: u32, pos: u32) {
        let Some(slot) = self.slots.get_mut(slot_index as usize) else {
            return;
        };
        match &mut slot.state {
            SlotState::InFlight {
                payload: SmallPayload::Region(span),
                ..
            }
            | SlotState::Quarantined {
                payload: Payload::Region(span),
                ..
            } => span.set_pos(pos),
            _ => {}
        }
    }

    /// Read `Span` of an `InFlight` or `Quarantined` slot at `slot_index`.
    pub(super) fn slot_span(&self, slot_index: u32) -> Option<Span> {
        let slot = self.slots.get(slot_index as usize)?;
        match &slot.state {
            SlotState::InFlight {
                payload: SmallPayload::Region(span),
                ..
            }
            | SlotState::Quarantined {
                payload: Payload::Region(span),
                ..
            } => Some(*span),
            _ => None,
        }
    }

    /// Check whether `open` is an `Open` or `Open2` eligible for `stat_opened`.
    pub(super) fn open_for_stat(&self, open: OpId) -> Option<OpenForStat> {
        match self.get(open)? {
            SlotState::InFlight { op, .. }
                if matches!(op.kind, Kind::Open | Kind::Open2) && op.aux == 0 =>
            {
                Some(OpenForStat::Pending)
            }
            SlotState::Retired { kind, fd, aux }
                if matches!(kind, Kind::Open | Kind::Open2) && *aux == 0 =>
            {
                Some(OpenForStat::Landed(*fd))
            }
            _ => None,
        }
    }

    /// Link a waiting `stat_id` onto `open`.
    pub(super) fn attach_stat(&mut self, open: OpId, stat_id: OpId) {
        match self.get_mut(open) {
            Some(SlotState::InFlight { op, payload, .. }) => {
                op.aux = STAT_WAITS;
                if let SmallPayload::ArenaBuf { extra, .. } = payload {
                    *extra = stat_id.to_user_data();
                }
            }
            Some(SlotState::Retired { aux, .. }) => {
                *aux = STAT_WAITS;
            }
            _ => {}
        }
    }

    /// Extract the waiting stat `OpId` from an `InFlight` `Open`/`Open2`, if attached.
    pub(super) fn waiting_stat(&self, open: OpId) -> Option<OpId> {
        match self.get(open) {
            Some(SlotState::InFlight {
                op,
                payload: SmallPayload::ArenaBuf { extra, .. },
                ..
            }) if matches!(op.kind, Kind::Open | Kind::Open2) && op.aux == STAT_WAITS => {
                Some(OpId::from_user_data(*extra))
            }
            _ => None,
        }
    }

    /// Mark an `InFlight` or `InFlightShared` op as stopping and return its queue key.
    pub(super) fn mark_stopping(&mut self, handle: OpId) -> Option<queue::Key> {
        let (key, stopping) = match self.get_mut(handle)? {
            SlotState::InFlight { key, stopping, .. }
            | SlotState::InFlightShared { key, stopping, .. } => (key, stopping),
            _ => return None,
        };
        if key.0 == NO_KEY {
            return None;
        }
        *stopping = true;
        Some(*key)
    }

    /// Transition a live slot to `Retired`, returning what it held.
    pub(super) fn retire_slot(&mut self, handle: OpId) -> Option<Ended> {
        match self.retire_plain(handle) {
            Some(ended) => Some(ended),
            None => self.retire_other(handle),
        }
    }

    /// [`Table::retire_slot`] of an `InFlight` slot, `None` for any other.
    ///
    /// Inline and field by field for the reason [`Table::insert_in_flight`] is.
    #[inline(always)]
    pub(super) fn retire_plain(&mut self, handle: OpId) -> Option<Ended> {
        let state = self.get_mut(handle)?;
        let SlotState::InFlight {
            op,
            payload,
            chained,
            ..
        } = state
        else {
            return None;
        };
        let ended = Ended {
            kind: op.kind,
            fds: fds_of(op),
            chained: *chained,
            payload: payload.as_payload(),
        };
        *state = SlotState::Retired {
            kind: op.kind,
            fd: op.fd,
            aux: op.aux,
        };
        self.retired_done += 1;
        Some(ended)
    }

    /// [`Table::retire_slot`] of any slot but an `InFlight` one.
    #[inline(never)]
    pub(super) fn retire_other(&mut self, handle: OpId) -> Option<Ended> {
        if !self.contains(handle) {
            return None;
        }
        let state = &mut self.slots[handle.slot() as usize].state;
        let (kind, fd, aux) = match state {
            SlotState::InFlightShared { op, .. } | SlotState::WaitingRearm { op, .. } => {
                (op.kind, op.fd, op.aux)
            }
            SlotState::WaitingStat { .. } => (Kind::Stat, -1, STAT_WAITS),
            _ => return None,
        };
        let ended = match core::mem::replace(state, SlotState::Retired { kind, fd, aux }) {
            SlotState::InFlightShared {
                op, held, chained, ..
            } => Ended {
                kind,
                fds: fds_of(&op),
                chained,
                payload: Payload::Shared(held),
            },
            SlotState::WaitingRearm { op, prev, next } => {
                self.unlink_rearm(prev, next);
                Ended {
                    kind,
                    fds: fds_of(&op),
                    chained: false,
                    payload: Payload::None,
                }
            }
            SlotState::WaitingStat { bid } => Ended {
                kind,
                fds: [-1, -1],
                chained: false,
                payload: Payload::ArenaBuf { bid, extra: 0 },
            },
            _ => return None,
        };
        self.retired_done += 1;
        Some(ended)
    }

    /// Free a `Retired` slot. False for any other.
    pub(super) fn free_retired(&mut self, handle: OpId) -> bool {
        let generation = handle.generation();
        let Some(slot) = self.slots.get_mut(handle.slot() as usize) else {
            return false;
        };
        // An odd generation is active, so a match on it alone is a live handle.
        if generation & 1 == 0
            || slot.generation != generation
            || !matches!(slot.state, SlotState::Retired { .. })
        {
            return false;
        }
        slot.state = SlotState::Free;
        // Wrapping to 0 retires the slot for good, so no stale handle names it.
        slot.generation = generation.wrapping_add(1);
        let reusable = slot.generation != 0;
        self.retired_done -= 1;
        self.active -= 1;
        if reusable {
            self.push_free(handle.slot());
        }
        true
    }

    /// Free a live slot, returning what it held.
    pub(super) fn free_active(&mut self, handle: OpId) -> Option<Ended> {
        let ended = self.retire_slot(handle)?;
        self.free_retired(handle);
        Some(ended)
    }

    fn push_free(&mut self, slot_index: u32) {
        self.free[self.free_len as usize] = slot_index;
        self.free_len += 1;
    }

    /// Atomically cancel an active `InFlight` or `InFlightShared` slot, moving it to
    /// `Quarantined` if it still holds kernel-referenced resources, creates an fd, or
    /// pins chained fds, else `Free`.
    pub(super) fn cancel_in_flight(&mut self, handle: OpId) -> Option<CancelledInFlight> {
        if !self.contains(handle) {
            return None;
        }
        let slot_index = handle.slot() as usize;
        let slot = &mut self.slots[slot_index];
        if !matches!(
            slot.state,
            SlotState::InFlight { .. } | SlotState::InFlightShared { .. }
        ) {
            return None;
        }
        let (op, key, payload, chained) = match core::mem::replace(&mut slot.state, SlotState::Free)
        {
            SlotState::InFlight {
                op,
                key,
                payload,
                chained,
                ..
            } => (op, key, payload.as_payload(), chained),
            SlotState::InFlightShared {
                op,
                key,
                held,
                chained,
                ..
            } => (op, key, Payload::Shared(held), chained),
            _ => return None,
        };
        let waiting_stat = match &payload {
            Payload::ArenaBuf { extra, .. }
                if matches!(op.kind, Kind::Open | Kind::Open2) && op.aux == STAT_WAITS =>
            {
                Some(OpId::from_user_data(*extra))
            }
            _ => None,
        };
        let needs_quarantine = !payload.is_none() || gives_fd(op.kind) || chained;
        slot.generation = slot.generation.wrapping_add(1);
        self.active -= 1;
        if needs_quarantine {
            let chained_fds = if chained { fds_of(&op) } else { [-1, -1] };
            slot.state = SlotState::Quarantined {
                user: handle.to_user_data(),
                kind: op.kind,
                chained_fds,
                payload,
            };
            self.quarantined += 1;
        } else if slot.generation != 0 {
            self.push_free(slot_index as u32);
        }
        Some(CancelledInFlight {
            op,
            key,
            waiting_stat,
        })
    }

    /// Release a `Quarantined` slot matching `user` on its final `!c.more()` CQE.
    pub(super) fn reap_quarantined(&mut self, user: u64) -> Option<(Kind, [RawFd; 2], Payload)> {
        let slot_index = OpId::from_user_data(user).slot() as usize;
        let slot = self.slots.get_mut(slot_index)?;
        let matches_user = matches!(
            slot.state,
            SlotState::Quarantined { user: q_user, .. } if q_user == user
        );
        if !matches_user {
            return None;
        }
        let SlotState::Quarantined {
            kind,
            chained_fds,
            payload,
            ..
        } = core::mem::replace(&mut slot.state, SlotState::Free)
        else {
            return None;
        };
        self.quarantined -= 1;
        if slot.generation != 0 {
            self.push_free(slot_index as u32);
        }
        Some((kind, chained_fds, payload))
    }

    /// First live handle at or after `from`.
    pub(super) fn next_live(&self, from: u32) -> Option<OpId> {
        let start = from as usize;
        for (offset, slot) in self.slots.get(start..)?.iter().enumerate() {
            if matches!(
                slot.state,
                SlotState::InFlight { .. }
                    | SlotState::InFlightShared { .. }
                    | SlotState::WaitingRearm { .. }
                    | SlotState::WaitingStat { .. }
            ) {
                return Some(id(start + offset, slot.generation));
            }
        }
        None
    }

    /// Visit the slot and fd of all live and chained fds in the table (for table growth).
    pub(super) fn visit_fds(&self, mut visit: impl FnMut(u32, RawFd, bool)) {
        for (index, slot) in (0u32..).zip(&self.slots) {
            match &slot.state {
                SlotState::InFlight { op, chained, .. }
                | SlotState::InFlightShared { op, chained, .. } => {
                    for fd in fds_of(op) {
                        if fd >= 0 {
                            visit(index, fd, false);
                            if *chained {
                                visit(index, fd, true);
                            }
                        }
                    }
                }
                SlotState::WaitingRearm { op, .. } => {
                    for fd in fds_of(op) {
                        if fd >= 0 {
                            visit(index, fd, false);
                        }
                    }
                }
                SlotState::Quarantined { chained_fds, .. } => {
                    for &fd in chained_fds {
                        if fd >= 0 {
                            visit(index, fd, true);
                        }
                    }
                }
                SlotState::Free | SlotState::WaitingStat { .. } | SlotState::Retired { .. } => {}
            }
        }
    }

    /// Whether a slot matching `handle` (live or quarantined) pins `fd` in a chain.
    #[cfg(test)]
    pub(super) fn slot_pins_fd(&self, handle: OpId, fd: RawFd) -> bool {
        let Some(slot) = self.slots.get(handle.slot() as usize) else {
            return false;
        };
        match &slot.state {
            SlotState::InFlight {
                op, chained: true, ..
            }
            | SlotState::InFlightShared {
                op, chained: true, ..
            } if slot.generation == handle.generation() => fds_of(op).contains(&fd),
            SlotState::Quarantined {
                user, chained_fds, ..
            } if *user == handle.to_user_data() => chained_fds.contains(&fd),
            _ => false,
        }
    }

    /// Leak every kernel-referenced `Shared` payload when drop quiesce times out.
    pub(super) fn leak_payloads(&mut self) {
        for slot in &mut self.slots {
            match core::mem::replace(&mut slot.state, SlotState::Free) {
                SlotState::InFlightShared { held, .. } => core::mem::forget(held),
                SlotState::Quarantined {
                    payload: Payload::Shared(held),
                    ..
                } => core::mem::forget(held),
                other => slot.state = other,
            }
        }
    }
}

fn id(slot: usize, generation: u32) -> OpId {
    OpId::from_parts(slot as u32, generation)
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
