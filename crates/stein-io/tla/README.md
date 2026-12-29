# stein-io TLA+ Specifications

## Commands

Run from `crates/stein-io/tla/`:

```sh
# Parse all RingChain modules
tlasany RingChain.tla MCRingChain.tla MCRingChain3.tla

# RingChain 2-slot exhaustive safety and liveness
tlc -config MCRingChain.cfg -lncheck final -coverage 1 -workers 8 -cleanup MCRingChain.tla

# RingChain 3-slot safety with symmetry
tlc -config MCRingChain3.cfg -coverage 1 -workers 8 -cleanup MCRingChain3.tla

# RingChain 3-slot safety with chains of three
tlc -config MCRingChain3Long.cfg -coverage 1 -workers 8 -cleanup MCRingChain3.tla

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
