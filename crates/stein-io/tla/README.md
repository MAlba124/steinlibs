# stein-io TLA+ Specifications

Formal specifications for `stein-io` queue chaining (`RingChain`) and driver lifecycle, quarantine, parked and batched closes, free-list and provided-ring buffer ownership, `Io::pending()`, and rearm queues (`DriverLifecycle`).

## Files

### RingChain

- `RingChain.tla`: Pure specification (`Spec`, safety invariants, liveness properties).
- `MCRingChain.tla` / `MCRingChain.cfg`: 2-slot exhaustive safety and liveness model (`Slots = {Slot1, Slot2}`, `SqCap = 2`, `MaxMisses = 1`).
- `MCRingChain3.tla` / `MCRingChain3.cfg`: 3-slot safety model with slot symmetry (`Slots = {Slot1, Slot2, Slot3}`, `SqCap = 2`, `MaxMisses = 1`) covering full-SQ `PushOp` chain overflow and split-chain stale `waitNext` slot reuse races.

### DriverLifecycle

- `DriverLifecycle.tla`: Pure specification for `Table` slot states (`Free`, `InFlight`, `WaitingRearm`, `WaitingStat`, `Quarantined`, `Retired`), disjoint `FreeBufs` (free-list) vs `RingBufs` (provided-ring) buffer pools, separate non-ring `Recv` and provided-ring `RecvMulti` ops, `fd_counts` and `Parked` / `BatchQueued` / `BatchRunning` close lifecycle, orphan fd cleanup on cancelled `Open`, FIFO `WaitingRearm` with per-pool readiness, `WaitingStat` races, `wakeState` / `mailState` own-poll deferral with queue-slot accounting, and `DriverPending` (`Io::pending()`).
- `MCDriverLifecycle.tla` / `MCDriverLifecycle.cfg`: Exhaustive safety and liveness model (`Slots = {Slot1, Slot2}`, `MaxLive = 2`, `QueueCap = 2`, `FreeBufs = {FreeBuf1}`, `RingBufs = {RingBuf1}`, `Fds = {Fd1}`, `EnableOwnPolls = TRUE`).
- `MCDriverLifecycleQuarantine.tla` / `MCDriverLifecycleQuarantine.cfg`: Exhaustive quarantine-headroom safety and liveness model (`Slots = {Slot1, Slot2}`, `MaxLive = 1`, `QueueCap = 2`, `FreeBufs = {FreeBuf1}`, `RingBufs = {RingBuf1}`, `Fds = {Fd1}`, `EnableOwnPolls = TRUE`) exercising `active = MaxLive < |Slots|`.
- `MCDriverLifecycleOpen.tla` / `MCDriverLifecycleOpen.cfg`: Exhaustive 2-fd safety and liveness model (`Slots = {Slot1, Slot2}`, `MaxLive = 2`, `QueueCap = 2`, `FreeBufs = {FreeBuf1, FreeBuf2}`, `RingBufs = {}`, `Fds = {Fd1, Fd2}`, `EnableOwnPolls = FALSE`) covering chained `Open(dirFd) -> newFd`, orphan fd reap, and `WaitingStat` liveness.
- `MCDriverLifecycleMulti.tla` / `MCDriverLifecycleMulti.cfg`: 3-slot, `MaxLive = 3`, 2-fd symmetry-reduced safety model (`Slots = {Slot1, Slot2, Slot3}`, `MaxLive = 3`, `QueueCap = 2`, `FreeBufs = {FreeBuf1}`, `RingBufs = {RingBuf1}`, `Fds = {Fd1, Fd2}`, `EnableOwnPolls = TRUE`) covering 3-node `WaitingRearm` middle-node unlinking (`prevSlot # NoSlot /\ nextSlot # NoSlot`) and multi-fd races.

## Commands

Run from `crates/stein-io/tla/`:

```sh
# Parse all RingChain modules
tlasany RingChain.tla MCRingChain.tla MCRingChain3.tla

# RingChain 2-slot exhaustive safety and liveness
tlc -config MCRingChain.cfg -lncheck final -coverage 1 -workers 8 -cleanup MCRingChain.tla

# RingChain 3-slot safety with symmetry
tlc -config MCRingChain3.cfg -coverage 1 -workers 8 -cleanup MCRingChain3.tla

# Parse all DriverLifecycle modules
tlasany DriverLifecycle.tla MCDriverLifecycle.tla MCDriverLifecycleQuarantine.tla MCDriverLifecycleOpen.tla MCDriverLifecycleMulti.tla

# DriverLifecycle exhaustive safety and liveness (free-list + provided-ring + own polls)
tlc -config MCDriverLifecycle.cfg -lncheck final -coverage 1 -workers 8 -cleanup MCDriverLifecycle.tla

# DriverLifecycle quarantine headroom exhaustive safety and liveness (MaxLive < |Slots|)
tlc -config MCDriverLifecycleQuarantine.cfg -lncheck final -coverage 1 -workers 8 -cleanup MCDriverLifecycleQuarantine.tla

# DriverLifecycle 2-fd exhaustive safety and liveness (chained Open + orphan fd + WaitingStat)
tlc -config MCDriverLifecycleOpen.cfg -lncheck final -coverage 1 -workers 8 -cleanup MCDriverLifecycleOpen.tla

# DriverLifecycle 3-slot, MaxLive=3, 2-fd safety with symmetry (3-node WaitingRearm unlink)
tlc -config MCDriverLifecycleMulti.cfg -coverage 1 -workers 8 -cleanup MCDriverLifecycleMulti.tla
```
