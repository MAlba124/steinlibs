---------------------------- MODULE RingChain ----------------------------
EXTENDS Naturals, Sequences, FiniteSets

\* System parameters
CONSTANTS
    Slots,          \* Set of slot identifiers
    SqCap,          \* Bounded submission queue capacity
    MaxMisses       \* Cancel miss threshold for ReadWrite ops

ASSUME SlotsAssumption == IsFiniteSet(Slots) /\ Slots # {}
ASSUME SqCapAssumption == SqCap \in Nat /\ SqCap >= 2
ASSUME MaxMissesAssumption == MaxMisses \in Nat /\ MaxMisses >= 1

\* Sentinel for NONE slot index
NoSlot == "NoSlot"

\* Generation domain for stale-cancel detection without wraparound
Gens == {0, 1}

\* Value domains
SlotStates == {"Free", "Flying"}
OpKinds == {"None", "Normal", "ReadWrite", "Blocking", "Close"}
NonCloseOpKinds == {"Normal", "ReadWrite", "Blocking"}
BehindKinds == {"None", "Op", "Cancel"}
MemberKinds == {"Held", "HeldMissed", "Started"}
ChainStates == {"Closed", "Open", "Broken"}
SqKinds == {"Op", "Close", "Nop", "OwnNop", "Cancel"}
KernelStages == {"None", "Held", "TaskWork", "Running"}
KernelOpKinds == {"None", "Normal", "ReadWrite", "Blocking", "Close", "Nop"}
CqeKinds == {"Op", "CancelMiss", "CancelAlready"}
AheadKinds == {"Clear", "Runs", "Landed"}

\* System state variables
VARIABLES
    slots,          \* Function from Slots to slot bookkeeping record
    link,           \* Queue link flag for next non-apart push
    chain,          \* Queue chain state Closed, Open, or Broken
    chainTail,      \* Slot of open chain tail or NoSlot
    behindCount,    \* Exact count of slots waiting behind a chain
    sq,             \* Bounded sequence of unsubmitted SQEs
    ringChained,    \* Count of open-chain SQEs at the tail of sq
    kOp,            \* Per-slot kernel request state
    cq              \* FIFO sequence of completion queue entries

\* Auxiliary modeling variable tracking unclosed Close fds per slot
VARIABLE
    fdPending       \* Function from Slots to BOOLEAN for NoLostClose

vars == << slots, link, chain, chainTail, behindCount, sq, ringChained, kOp, cq, fdPending >>

\* Default empty records and constructors
EmptySlot ==
    [state       |-> "Free",
     gen         |-> 0,
     opKind      |-> "None",
     cancel      |-> FALSE,
     behind      |-> "None",
     member      |-> "Started",
     misses      |-> 0,
     afterChain  |-> FALSE,
     void        |-> FALSE,
     apart       |-> FALSE,
     ahead       |-> "Clear",
     earlier     |-> {},          \* Members before it in its chain not reaped yet, checks only
     waitNext    |-> NoSlot,
     waitNextGen |-> 0]

ArmedSlot(curGen, opKind, behind, member, afterChain, apart) ==
    [EmptySlot EXCEPT
        !.state      = "Flying",
        !.gen        = curGen,
        !.opKind     = opKind,
        !.behind     = behind,
        !.member     = member,
        !.afterChain = afterChain,
        !.apart      = apart]

EmptyKOp ==
    [stage   |-> "None",
     next    |-> NoSlot,
     opKind  |-> "None",
     gen     |-> 0,
     polled  |-> FALSE,          \* A worker missed the cancel and left the op to a poll
     chained |-> FALSE]

OwnNopSqe ==
    [kind   |-> "OwnNop",
     slot   |-> NoSlot,
     gen    |-> 0,
     linked |-> FALSE]

\* Helper predicates
TaskRun(curKOp) ==
    \E slot \in Slots : curKOp[slot].stage = "TaskWork"

HasStaleEntry(targetSlot, targetGen, curSlots, curSq, curKOp, curCq) ==
    \/ \E other \in Slots :
        curSlots[other].state = "Flying"
        /\ curSlots[other].waitNext = targetSlot
        /\ curSlots[other].waitNextGen = targetGen
    \/ \E idx \in 1..Len(curSq) : curSq[idx].slot = targetSlot /\ curSq[idx].gen = targetGen
    \/ (curKOp[targetSlot].stage # "None" /\ curKOp[targetSlot].gen = targetGen)
    \/ \E idx \in 1..Len(curCq) : curCq[idx].slot = targetSlot /\ curCq[idx].gen = targetGen

SlotInSq(targetSlot) ==
    \E idx \in 1..Len(sq) :
        sq[idx].kind \in {"Op", "Close", "Nop"} /\ sq[idx].slot = targetSlot

SlotHasOpCqe(targetSlot) ==
    \E idx \in 1..Len(cq) :
        cq[idx].kind = "Op" /\ cq[idx].slot = targetSlot

\* Canonical fresh generation for arming a Free slot (0 when clean, else 1)
FreshGen(targetSlot) ==
    IF ~HasStaleEntry(targetSlot, 0, slots, sq, kOp, cq) THEN 0 ELSE 1

\* Ops a cancel may fail to stop though they run, a ReadWrite one at the device, and a Blocking
\* one that a worker is about to leave to a poll (EALREADY, before Linux 7.3.3)
Missable == {"ReadWrite", "Blocking"}

\* Allow cancel miss nondeterminism whenever a submitted batch cancels a Missable op
RwMissForSubmit(shouldSubmit, entries) ==
    IF shouldSubmit /\ \E idx \in 1..Len(entries) :
        entries[idx].kind = "Cancel"
        /\ (kOp[entries[idx].slot].opKind \in Missable
            \/ (slots[entries[idx].slot].state = "Flying"
                /\ slots[entries[idx].slot].opKind \in Missable))
    THEN BOOLEAN
    ELSE {FALSE}

\* ---- Type Invariant ----

SlotOk(rec) ==
    /\ rec.state \in SlotStates
    /\ rec.gen \in Gens
    /\ rec.opKind \in OpKinds
    /\ rec.cancel \in BOOLEAN
    /\ rec.behind \in BehindKinds
    /\ rec.member \in MemberKinds
    /\ rec.misses \in 0..(MaxMisses + 1)
    /\ rec.afterChain \in BOOLEAN
    /\ rec.void \in BOOLEAN
    /\ rec.apart \in BOOLEAN
    /\ rec.ahead \in AheadKinds
    /\ rec.earlier \subseteq Slots
    /\ rec.waitNext \in Slots \cup {NoSlot}
    /\ rec.waitNextGen \in Gens

SqeOk(entry) ==
    /\ entry.kind \in SqKinds
    /\ entry.slot \in Slots \cup {NoSlot}
    /\ entry.gen \in Gens
    /\ entry.linked \in BOOLEAN

KOpOk(req) ==
    /\ req.stage \in KernelStages
    /\ req.next \in Slots \cup {NoSlot}
    /\ req.opKind \in KernelOpKinds
    /\ req.gen \in Gens
    /\ req.polled \in BOOLEAN
    /\ req.chained \in BOOLEAN

CqeOk(cqe) ==
    /\ cqe.kind \in CqeKinds
    /\ cqe.slot \in Slots
    /\ cqe.gen \in Gens

TypeOk ==
    /\ DOMAIN slots = Slots
    /\ \A slot \in Slots : SlotOk(slots[slot])
    /\ link \in BOOLEAN
    /\ chain \in ChainStates
    /\ chainTail \in Slots \cup {NoSlot}
    /\ behindCount \in 0..Cardinality(Slots)
    /\ Len(sq) <= SqCap
    /\ \A idx \in 1..Len(sq) : SqeOk(sq[idx])
    /\ ringChained \in 0..SqCap
    /\ DOMAIN kOp = Slots
    /\ \A slot \in Slots : KOpOk(kOp[slot])
    /\ \A idx \in 1..Len(cq) : CqeOk(cq[idx])
    /\ fdPending \in [Slots -> BOOLEAN]

\* ---- Kernel and SQ Helpers ----

\* Bundle mutable fields for linear helper threading
CurState ==
    [slots       |-> slots,
     chain       |-> chain,
     ringChained |-> ringChained,
     sq          |-> sq,
     kOp         |-> kOp,
     cq          |-> cq]

\* Cancel all remaining Held members of a failed or cancelled kernel chain
RECURSIVE FailChain(_, _, _)
FailChain(curSlot, st, fuel) ==
    IF curSlot = NoSlot \/ fuel = 0 THEN st
    ELSE FailChain(
        st.kOp[curSlot].next,
        [st EXCEPT !.kOp[curSlot] = EmptyKOp,
                   !.cq = Append(@, [kind |-> "Op", slot |-> curSlot, gen |-> st.kOp[curSlot].gen])],
        fuel - 1)

\* Submit a sequence of SQEs to kernel state in order (AsyncCancel runs inline on enter)
RECURSIVE ApplySubmitBatch(_, _, _, _, _, _)
ApplySubmitBatch(entries, idx, inChain, prevSlot, st, rwMiss) ==
    IF idx > Len(entries) THEN st
    ELSE LET entry == entries[idx]
         IN IF entry.kind = "Cancel" THEN
                IF /\ rwMiss
                   /\ st.kOp[entry.slot].stage = "Running"
                   /\ st.kOp[entry.slot].gen = entry.gen
                   /\ st.kOp[entry.slot].opKind = "Blocking"
                   /\ ~st.kOp[entry.slot].polled
                THEN ApplySubmitBatch(
                        entries, idx + 1, FALSE, NoSlot,
                        [st EXCEPT !.kOp[entry.slot].polled = TRUE,
                                   !.cq = Append(@, [kind |-> "CancelAlready", slot |-> entry.slot, gen |-> entry.gen])],
                        rwMiss)
                ELSE IF /\ st.kOp[entry.slot].stage = "Running"
                   /\ st.kOp[entry.slot].gen = entry.gen
                   /\ st.kOp[entry.slot].opKind # "Close"
                   /\ ~(rwMiss /\ st.kOp[entry.slot].opKind = "ReadWrite")
                THEN ApplySubmitBatch(
                        entries, idx + 1, FALSE, NoSlot,
                        FailChain(
                            st.kOp[entry.slot].next,
                            [st EXCEPT !.kOp[entry.slot] = EmptyKOp,
                                       !.cq = Append(@, [kind |-> "Op", slot |-> entry.slot, gen |-> entry.gen])],
                            Cardinality(Slots)),
                        rwMiss)
                ELSE ApplySubmitBatch(
                        entries, idx + 1, FALSE, NoSlot,
                        [st EXCEPT !.cq = Append(@, [kind |-> "CancelMiss", slot |-> entry.slot, gen |-> entry.gen])],
                        rwMiss)
            ELSE IF entry.kind = "OwnNop" THEN
                ApplySubmitBatch(entries, idx + 1, FALSE, NoSlot, st, rwMiss)
            ELSE
                LET kKind ==
                        IF entry.kind = "Close" THEN "Close"
                        ELSE IF entry.kind = "Nop" THEN "Nop"
                        ELSE st.slots[entry.slot].opKind
                    initStage == IF inChain THEN "Held" ELSE "Running"
                    newKOp ==
                        [stage   |-> initStage,
                         next    |-> NoSlot,
                         opKind  |-> kKind,
                         gen     |-> entry.gen,
                         polled  |-> FALSE,
                         chained |-> (inChain \/ entry.linked)]
                    nextSt ==
                        IF inChain THEN
                            [st EXCEPT !.kOp[prevSlot].next = entry.slot,
                                       !.kOp[prevSlot].chained = TRUE,
                                       !.kOp[entry.slot] = newKOp]
                        ELSE
                            [st EXCEPT !.kOp[entry.slot] = newKOp]
                IN ApplySubmitBatch(
                    entries, idx + 1, entry.linked,
                    IF entry.linked THEN entry.slot ELSE NoSlot,
                    nextSt, rwMiss)

\* A submit that stopped short leaves rest. A member at its head lost the one before it, so
\* the kernel starts it on its own, beside those before the cut (Ring.cuts and Reap.start_cut)
StartCut(rest, curSlots) ==
    LET entry == Head(rest)
    IN IF entry.kind \in {"Op", "Nop"} /\ curSlots[entry.slot].member = "Held"
       THEN [curSlots EXCEPT ![entry.slot].member = "Started", ![entry.slot].ahead = "Runs"]
       ELSE curSlots

\* Push one non-linked SQE into sq, submitting full sq first when ringChained = 0
PushUnlinkedSqe(entry, st, rwMiss) ==
    IF Len(st.sq) < SqCap THEN
        [st EXCEPT !.sq = Append(@, entry)]
    ELSE
        [ApplySubmitBatch(st.sq, 1, FALSE, NoSlot, st, rwMiss) EXCEPT !.sq = << entry >>]

\* Flush all kernel TaskWork ops to Running on submit
FlushTaskWork(curKOp) ==
    [slot \in Slots |->
        IF curKOp[slot].stage = "TaskWork" THEN [curKOp[slot] EXCEPT !.stage = "Running"]
        ELSE curKOp[slot]]

\* Try to end a broken chain with an OwnNop (Queue.end_broken_chain and Ring.end_chain)
TryEndBrokenChain(st, rwMiss) ==
    IF Len(st.sq) < SqCap THEN
        [st EXCEPT !.sq = Append(@, OwnNopSqe), !.ringChained = 0, !.chain = "Closed"]
    ELSE IF st.ringChained < SqCap THEN
        LET ahead == Len(st.sq) - st.ringChained
            prefix == SubSeq(st.sq, 1, ahead)
            tailSeq == SubSeq(st.sq, ahead + 1, Len(st.sq))
        IN [ApplySubmitBatch(prefix, 1, FALSE, NoSlot, st, rwMiss) EXCEPT
                !.sq = Append(tailSeq, OwnNopSqe),
                !.ringChained = 0,
                !.chain = "Closed"]
    ELSE st

\* ---- Initial State ----

Init ==
    /\ slots = [slot \in Slots |-> EmptySlot]
    /\ link = FALSE
    /\ chain = "Closed"
    /\ chainTail = NoSlot
    /\ behindCount = 0
    /\ sq = << >>
    /\ ringChained = 0
    /\ kOp = [slot \in Slots |-> EmptyKOp]
    /\ cq = << >>
    /\ fdPending = [slot \in Slots |-> FALSE]

\* ---- Actions ----

\* Queue.link sets pending link flag for the next non-apart push
SetLink ==
    /\ ~link
    /\ link' = TRUE
    /\ UNCHANGED << slots, chain, chainTail, behindCount, sq, ringChained, kOp, cq, fdPending >>

\* Queue.push and Queue.close (non-apart push)
PushOp(slot, opKind) ==
    /\ slots[slot].state = "Free"
    /\ LET armGen == FreshGen(slot)
       IN /\ ~HasStaleEntry(slot, armGen, slots, sq, kOp, cq)
          /\ opKind \in {"Normal", "ReadWrite", "Blocking", "Close"}
          /\ \E rwMiss \in RwMissForSubmit(Len(sq) = SqCap \/ (chain = "Broken" /\ Len(sq) = SqCap - 1), sq) :
              IF chain = "Closed" /\ ~link THEN
                  LET closes == (opKind = "Close")
                      entry == [kind |-> IF closes THEN "Close" ELSE "Op", slot |-> slot, gen |-> armGen, linked |-> FALSE]
                      armedSt ==
                          [CurState EXCEPT !.slots[slot] =
                              ArmedSlot(armGen, opKind, "None", "Started", FALSE, FALSE)]
                      res == PushUnlinkedSqe(entry, armedSt, rwMiss)
                  IN /\ slots' = res.slots
                     /\ sq' = res.sq
                     /\ kOp' = res.kOp
                     /\ cq' = res.cq
                     /\ fdPending' = [fdPending EXCEPT ![slot] = closes]
                     /\ UNCHANGED << link, chain, chainTail, behindCount, ringChained >>
              ELSE
                  LET wantLink == link
                      mended == IF chain = "Broken" THEN TryEndBrokenChain(CurState, rwMiss) ELSE CurState
                  IN IF mended.chain = "Broken" THEN
                      /\ link' = FALSE
                      /\ UNCHANGED << slots, chain, chainTail, behindCount, sq, ringChained, kOp, cq, fdPending >>
                     ELSE IF Len(mended.sq) = SqCap /\ mended.ringChained = SqCap THEN
                      \* Open chain fills SQ so push fails with OpsFull and breaks chain
                      /\ link' = FALSE
                      /\ chain' = "Broken"
                      /\ chainTail' = NoSlot
                      /\ slots' = mended.slots
                      /\ sq' = mended.sq
                      /\ ringChained' = mended.ringChained
                      /\ kOp' = mended.kOp
                      /\ cq' = mended.cq
                      /\ UNCHANGED << behindCount, fdPending >>
                     ELSE
                      LET linked == (mended.chain # "Closed")
                          closes == (opKind = "Close")
                          after == (linked /\ closes)
                          doLink == (wantLink /\ (linked \/ ~closes))
                          entryKind == IF after THEN "Nop" ELSE IF closes THEN "Close" ELSE "Op"
                          entry == [kind |-> entryKind, slot |-> slot, gen |-> armGen, linked |-> doLink]
                          armedBase ==
                              [mended EXCEPT !.slots[slot] =
                                  ArmedSlot(armGen, opKind, "None",
                                            IF linked THEN "Held" ELSE "Started", after, FALSE)]
                          armedSt ==
                              IF linked THEN
                                  [armedBase EXCEPT !.slots[slot].earlier =
                                                        mended.slots[chainTail].earlier \cup {chainTail},
                                                    !.slots[chainTail].waitNext = slot,
                                                    !.slots[chainTail].waitNextGen = armGen]
                              ELSE armedBase
                          pushedSt ==
                              IF Len(armedSt.sq) < SqCap THEN
                                  [armedSt EXCEPT !.sq = Append(@, entry)]
                              ELSE IF armedSt.ringChained = 0 THEN
                                  [ApplySubmitBatch(armedSt.sq, 1, FALSE, NoSlot, armedSt, rwMiss) EXCEPT !.sq = << entry >>]
                              ELSE
                                  LET ahead == Len(armedSt.sq) - armedSt.ringChained
                                      prefix == SubSeq(armedSt.sq, 1, ahead)
                                      tailSeq == SubSeq(armedSt.sq, ahead + 1, Len(armedSt.sq))
                                  IN [ApplySubmitBatch(prefix, 1, FALSE, NoSlot, armedSt, rwMiss) EXCEPT
                                          !.sq = Append(tailSeq, entry)]
                          nextChain == IF doLink THEN "Open" ELSE "Closed"
                          nextChained == IF doLink THEN pushedSt.ringChained + 1 ELSE 0
                      IN /\ link' = FALSE
                         /\ chain' = nextChain
                         /\ chainTail' = IF nextChain = "Open" THEN slot ELSE NoSlot
                         /\ ringChained' = nextChained
                         /\ slots' = pushedSt.slots
                         /\ sq' = pushedSt.sq
                         /\ kOp' = pushedSt.kOp
                         /\ cq' = pushedSt.cq
                         /\ fdPending' = [fdPending EXCEPT ![slot] = closes]
                         /\ UNCHANGED behindCount

\* Queue.push_apart never joins a chain and preserves pending link
PushApart(slot, opKind) ==
    /\ slots[slot].state = "Free"
    /\ LET armGen == FreshGen(slot)
       IN /\ ~HasStaleEntry(slot, armGen, slots, sq, kOp, cq)
          /\ opKind \in NonCloseOpKinds
          /\ \E rwMiss \in RwMissForSubmit(Len(sq) = SqCap \/ (chain = "Broken" /\ Len(sq) = SqCap - 1), sq) :
              LET mended == IF chain = "Broken" THEN TryEndBrokenChain(CurState, rwMiss) ELSE CurState
              IN IF mended.chain # "Closed" THEN
                  /\ slots' =
                      [mended.slots EXCEPT ![slot] =
                          ArmedSlot(armGen, opKind, "Op", "Started", FALSE, TRUE)]
                  /\ chain' = mended.chain
                  /\ sq' = mended.sq
                  /\ ringChained' = mended.ringChained
                  /\ kOp' = mended.kOp
                  /\ cq' = mended.cq
                  /\ behindCount' = behindCount + 1
                  /\ UNCHANGED << link, chainTail, fdPending >>
                 ELSE
                  LET entry == [kind |-> "Op", slot |-> slot, gen |-> armGen, linked |-> FALSE]
                      armedSt ==
                          [mended EXCEPT !.slots[slot] =
                              ArmedSlot(armGen, opKind, "None", "Started", FALSE, TRUE)]
                      res == PushUnlinkedSqe(entry, armedSt, rwMiss)
                  IN /\ slots' = res.slots
                     /\ chain' = res.chain
                     /\ sq' = res.sq
                     /\ ringChained' = res.ringChained
                     /\ kOp' = res.kOp
                     /\ cq' = res.cq
                     /\ UNCHANGED << link, chainTail, behindCount, fdPending >>

\* Queue.push_apart hitting transient backpressure on full SQ (Queue.keep_apart)
PushApartBackpressure(slot, opKind) ==
    /\ slots[slot].state = "Free"
    /\ LET armGen == FreshGen(slot)
       IN /\ ~HasStaleEntry(slot, armGen, slots, sq, kOp, cq)
          /\ opKind \in NonCloseOpKinds
          /\ chain = "Closed"
          /\ Len(sq) = SqCap
          /\ slots' =
              [slots EXCEPT ![slot] =
                  ArmedSlot(armGen, opKind, "Op", "Started", FALSE, TRUE)]
          /\ behindCount' = behindCount + 1
          /\ UNCHANGED << link, chain, chainTail, sq, ringChained, kOp, cq, fdPending >>

\* Queue.break_chain drops link and ends open chain with OwnNop when room exists
BreakChain ==
    /\ (link \/ chain = "Open")
    /\ \E rwMiss \in RwMissForSubmit(
            chain \in {"Open", "Broken"} /\ Len(sq) = SqCap /\ ringChained < SqCap,
            SubSeq(sq, 1, Len(sq) - ringChained)) :
        LET brokeSt == IF chain = "Open" THEN [CurState EXCEPT !.chain = "Broken"] ELSE CurState
            res == IF brokeSt.chain = "Broken" THEN TryEndBrokenChain(brokeSt, rwMiss) ELSE brokeSt
        IN /\ link' = FALSE
           /\ chain' = res.chain
           /\ chainTail' = NoSlot
           /\ ringChained' = res.ringChained
           /\ sq' = res.sq
           /\ kOp' = res.kOp
           /\ cq' = res.cq
           /\ UNCHANGED << slots, behindCount, fdPending >>

\* Queue.cancel marks slot cancelled and queues void, Behind.Cancel, or AsyncCancel SQE
Cancel(slot) ==
    /\ slots[slot].state = "Flying"
    /\ ~slots[slot].cancel
    /\ slots[slot].opKind # "Close"
    /\ IF slots[slot].behind = "Op" THEN
        /\ slots' = [slots EXCEPT ![slot].cancel = TRUE, ![slot].void = TRUE]
        /\ UNCHANGED << link, chain, chainTail, behindCount, sq, ringChained, kOp, cq, fdPending >>
       ELSE IF chain # "Closed" THEN
        /\ slots' = [slots EXCEPT ![slot].cancel = TRUE, ![slot].behind = "Cancel"]
        /\ behindCount' = behindCount + 1
        /\ UNCHANGED << link, chain, chainTail, sq, ringChained, kOp, cq, fdPending >>
       ELSE
        \E rwMiss \in RwMissForSubmit(Len(sq) = SqCap, sq) :
            LET cancelEntry == [kind |-> "Cancel", slot |-> slot, gen |-> slots[slot].gen, linked |-> FALSE]
                res == PushUnlinkedSqe(cancelEntry, [CurState EXCEPT !.slots[slot].cancel = TRUE], rwMiss)
            IN /\ slots' = res.slots
               /\ sq' = res.sq
               /\ kOp' = res.kOp
               /\ cq' = res.cq
               /\ UNCHANGED << link, chain, chainTail, behindCount, ringChained, fdPending >>

\* Queue.cancel hitting transient backpressure on full SQ falls back to Behind.Cancel
CancelBackpressure(slot) ==
    /\ slots[slot].state = "Flying"
    /\ ~slots[slot].cancel
    /\ slots[slot].opKind # "Close"
    /\ slots[slot].behind = "None"
    /\ chain = "Closed"
    /\ Len(sq) = SqCap
    /\ slots' = [slots EXCEPT ![slot].cancel = TRUE, ![slot].behind = "Cancel"]
    /\ behindCount' = behindCount + 1
    /\ UNCHANGED << link, chain, chainTail, sq, ringChained, kOp, cq, fdPending >>

\* Queue.close_chain ends any open or broken chain (using OwnNop or full-SQ chain submit)
CloseChain ==
    /\ (chain # "Closed" \/ link)
    /\ link' = FALSE
    /\ chain' = "Closed"
    /\ chainTail' = NoSlot
    /\ ringChained' = 0
    /\ UNCHANGED << slots, behindCount, fdPending >>
    /\ IF chain \in {"Open", "Broken"} THEN
        IF Len(sq) = SqCap /\ ringChained = SqCap THEN
            /\ sq' = << >>
            /\ \E rwMiss \in RwMissForSubmit(TRUE, sq) :
                LET submitted == ApplySubmitBatch(sq, 1, FALSE, NoSlot, CurState, rwMiss)
                IN /\ kOp' = FlushTaskWork(submitted.kOp)
                   /\ cq' = submitted.cq
        ELSE
            \E rwMiss \in RwMissForSubmit(Len(sq) = SqCap, SubSeq(sq, 1, Len(sq) - ringChained)) :
                LET res == TryEndBrokenChain(CurState, rwMiss)
                IN /\ sq' = res.sq
                   /\ kOp' = res.kOp
                   /\ cq' = res.cq
       ELSE
        /\ UNCHANGED << sq, kOp, cq >>

\* Queue.close_chain full-SQ submit stopping partway with EAGAIN or EBUSY (sync_chained)
CloseChainPartial ==
    /\ chain \in {"Open", "Broken"}
    /\ Len(sq) = SqCap
    /\ ringChained = SqCap
    /\ \E cut \in 1..(Len(sq) - 1) :
        LET prefix == SubSeq(sq, 1, cut)
            rest == SubSeq(sq, cut + 1, Len(sq))
        IN \E rwMiss \in RwMissForSubmit(TRUE, prefix) :
            LET submitted == ApplySubmitBatch(prefix, 1, FALSE, NoSlot, CurState, rwMiss)
            IN /\ link' = FALSE
               /\ chain' = "Broken"
               /\ chainTail' = NoSlot
               /\ ringChained' = Len(rest)
               /\ sq' = rest
               /\ kOp' = submitted.kOp
               /\ cq' = submitted.cq
               /\ slots' = StartCut(rest, slots)
               /\ UNCHANGED << behindCount, fdPending >>

\* Queue.flush_behind flushes one Behind slot once chain is closed
FlushBehindSlot(slot) ==
    /\ chain = "Closed"
    /\ behindCount > 0
    /\ slots[slot].behind # "None"
    /\ behindCount' = behindCount - 1
    /\ UNCHANGED << link, chain, chainTail, ringChained, fdPending >>
    /\ LET rec == slots[slot]
       IN IF rec.behind = "Op" THEN
            \E rwMiss \in RwMissForSubmit(Len(sq) = SqCap, sq) :
                LET entry == [kind |-> IF rec.void \/ rec.afterChain THEN "Nop" ELSE "Op", slot |-> slot, gen |-> rec.gen, linked |-> FALSE]
                    res == PushUnlinkedSqe(entry, [CurState EXCEPT !.slots[slot].behind = "None"], rwMiss)
                IN /\ slots' = res.slots
                   /\ sq' = res.sq
                   /\ kOp' = res.kOp
                   /\ cq' = res.cq
          ELSE
            LET adjMisses == IF rec.member = "Started" /\ TaskRun(kOp) THEN 0 ELSE rec.misses
                skipRetry == (rec.member = "Started" /\ adjMisses > MaxMisses /\ rec.opKind = "ReadWrite")
                nextSlots == [slots EXCEPT ![slot].behind = "None", ![slot].misses = adjMisses]
            IN IF skipRetry THEN
                /\ slots' = nextSlots
                /\ UNCHANGED << sq, kOp, cq >>
               ELSE
                \E rwMiss \in RwMissForSubmit(Len(sq) = SqCap, sq) :
                    LET cancelEntry == [kind |-> "Cancel", slot |-> slot, gen |-> rec.gen, linked |-> FALSE]
                        res == PushUnlinkedSqe(cancelEntry, [CurState EXCEPT !.slots = nextSlots], rwMiss)
                    IN /\ slots' = res.slots
                       /\ sq' = res.sq
                       /\ kOp' = res.kOp
                       /\ cq' = res.cq

\* Ring.submit drains SQ to kernel and flushes deferred task work
SubmitSq ==
    /\ chain = "Closed"
    /\ behindCount = 0
    /\ (Len(sq) > 0 \/ TaskRun(kOp))
    /\ sq' = << >>
    /\ UNCHANGED << slots, link, chain, chainTail, behindCount, ringChained, fdPending >>
    /\ \E rwMiss \in RwMissForSubmit(TRUE, sq) :
        LET submitted == ApplySubmitBatch(sq, 1, FALSE, NoSlot, CurState, rwMiss)
        IN /\ kOp' = FlushTaskWork(submitted.kOp)
           /\ cq' = submitted.cq

\* Ring.submit partial SQ drain (drain_sq loop submitting a non-empty prefix, splitting any IO_LINK)
SubmitSqPartial ==
    /\ chain = "Closed"
    /\ behindCount = 0
    /\ Len(sq) >= 2
    /\ \E cut \in 1..(Len(sq) - 1) :
        LET prefix == SubSeq(sq, 1, cut)
            rest == SubSeq(sq, cut + 1, Len(sq))
        IN \E rwMiss \in RwMissForSubmit(TRUE, prefix) :
            LET submitted == ApplySubmitBatch(prefix, 1, FALSE, NoSlot, CurState, rwMiss)
            IN /\ sq' = rest
               /\ kOp' = submitted.kOp
               /\ cq' = submitted.cq
               /\ slots' = StartCut(rest, slots)
               /\ UNCHANGED << link, chain, chainTail, behindCount, ringChained, fdPending >>

\* Kernel runs deferred task work for one op
KernelRunTaskWork(slot) ==
    /\ kOp[slot].stage = "TaskWork"
    /\ kOp' = [kOp EXCEPT ![slot].stage = "Running"]
    /\ UNCHANGED << slots, link, chain, chainTail, behindCount, sq, ringChained, cq, fdPending >>

\* A Blocking op's poll fires in vain, so it stands in task work, where a cancel misses it,
\* and then waits again. Not once cancelled, or the race could win forever
KernelEnterTaskWork(slot) ==
    /\ kOp[slot].stage = "Running"
    /\ kOp[slot].opKind = "Blocking"
    /\ ~slots[slot].cancel
    /\ kOp' = [kOp EXCEPT ![slot].stage = "TaskWork"]
    /\ UNCHANGED << slots, link, chain, chainTail, behindCount, sq, ringChained, cq, fdPending >>

\* Kernel completes a non-blocking running op and starts or cancels linked successors
KernelCompleteOp(slot, outcome, nextInTaskWork) ==
    /\ kOp[slot].stage = "Running"
    /\ kOp[slot].opKind # "Blocking"
    /\ UNCHANGED << slots, link, chain, chainTail, behindCount, sq, ringChained >>
    /\ outcome \in IF kOp[slot].opKind = "Nop" \/ kOp[slot].next = NoSlot THEN {"Ok"} ELSE {"Ok", "Error"}
    /\ (nextInTaskWork => (kOp[slot].next # NoSlot /\ outcome = "Ok" /\ kOp[kOp[slot].next].opKind \in NonCloseOpKinds))
    /\ LET req == kOp[slot]
           baseSt ==
               [CurState EXCEPT !.kOp[slot] = EmptyKOp,
                                !.cq = Append(@, [kind |-> "Op", slot |-> slot, gen |-> req.gen])]
           res ==
               IF req.next = NoSlot THEN baseSt
               ELSE IF outcome = "Ok" THEN
                   [baseSt EXCEPT !.kOp[req.next].stage = IF nextInTaskWork THEN "TaskWork" ELSE "Running"]
               ELSE
                   FailChain(req.next, baseSt, Cardinality(Slots))
       IN /\ kOp' = res.kOp
          /\ cq' = res.cq
          /\ fdPending' = IF req.opKind = "Close" THEN [fdPending EXCEPT ![slot] = FALSE] ELSE fdPending

\* The kernel started nextSlot, with others before it still there if beside (Reap.start_member,
\* start_beside and member_ended)
Promote(curSlots, curBehind, nextSlot, beside) ==
    LET old == curSlots[nextSlot]
        asks == old.member = "HeldMissed"
        again == ~beside /\ old.ahead = "Landed"
        next ==
            [old EXCEPT
                !.misses = IF old.member \in {"Held", "HeldMissed"} THEN 0 ELSE @,
                !.member = "Started",
                !.behind = IF asks THEN "Cancel" ELSE IF again THEN "Op" ELSE @,
                !.ahead = IF ~beside THEN "Clear" ELSE IF old.ahead = "Clear" THEN "Runs" ELSE @]
        added == IF old.behind = "None" /\ next.behind # "None" THEN 1 ELSE 0
    IN [slots |-> [curSlots EXCEPT ![nextSlot] = next], behindCount |-> curBehind + added]

\* Free slot, whose member had rec, and promote the one behind it (Reap.member_ended). With
\* members before the cut still there, that one takes its place behind them (Reap.relink), else
\* a close whose nop landed early sends the nop again
EndMember(slot, rec) ==
    LET nextSlot == rec.waitNext
        nextGen == rec.waitNextGen
        freed ==
            [other \in Slots |->
                IF other = slot THEN EmptySlot ELSE [slots[other] EXCEPT !.earlier = @ \ {slot}]]
        baseBehind == IF rec.behind # "None" THEN behindCount - 1 ELSE behindCount
        before == {other \in Slots :
            /\ slots[other].state = "Flying"
            /\ slots[other].waitNext = slot
            /\ slots[other].waitNextGen = rec.gen}
        nextLives ==
            /\ nextSlot # NoSlot
            /\ freed[nextSlot].state = "Flying"
            /\ freed[nextSlot].gen = nextGen
        runs == rec.ahead = "Runs" /\ before # {}
        linked ==
            [other \in Slots |->
                IF runs /\ other \in before
                THEN [freed[other] EXCEPT !.waitNext = nextSlot, !.waitNextGen = nextGen]
                ELSE freed[other]]
    IN IF ~nextLives THEN [slots |-> freed, behindCount |-> baseBehind]
       ELSE Promote(linked, baseBehind, nextSlot, runs)

\* Queue.reap and Ring.reap consume head CQE, run close_after, free slot, and call member_ended
Reap ==
    /\ Len(cq) > 0
    /\ cq' = Tail(cq)
    /\ UNCHANGED << link, chain, chainTail, sq, ringChained, kOp >>
    /\ LET cqe == Head(cq)
           slot == cqe.slot
           rec == slots[slot]
       IN IF cqe.kind \in {"CancelMiss", "CancelAlready"} THEN
            /\ UNCHANGED fdPending
            /\ IF rec.gen = cqe.gen /\ rec.state = "Flying" /\ rec.member # "HeldMissed" THEN
                IF rec.member = "Held" THEN
                    /\ slots' = [slots EXCEPT ![slot].member = "HeldMissed"]
                    /\ UNCHANGED behindCount
                ELSE
                    LET nextMisses ==
                            IF rec.opKind = "ReadWrite" /\ rec.misses <= MaxMisses THEN rec.misses + 1
                            ELSE rec.misses
                    IN /\ slots' = [slots EXCEPT ![slot].misses = nextMisses, ![slot].behind = "Cancel"]
                       /\ behindCount' = IF rec.behind # "Cancel" THEN behindCount + 1 ELSE behindCount
               ELSE
                /\ UNCHANGED << slots, behindCount >>
          ELSE
            /\ rec.gen = cqe.gen
            /\ rec.state = "Flying"
            /\ IF rec.afterChain /\ rec.ahead # "Clear" THEN
                /\ LET landed == [slots EXCEPT ![slot].ahead = "Landed"]
                       res ==
                           IF rec.waitNext # NoSlot
                              /\ slots[rec.waitNext].state = "Flying"
                              /\ slots[rec.waitNext].gen = rec.waitNextGen
                           THEN Promote(landed, behindCount, rec.waitNext, TRUE)
                           ELSE [slots |-> landed, behindCount |-> behindCount]
                   IN /\ slots' = res.slots
                      /\ behindCount' = res.behindCount
                /\ UNCHANGED fdPending
               ELSE
                /\ slots' = EndMember(slot, rec).slots
                /\ behindCount' = EndMember(slot, rec).behindCount
                /\ fdPending' = IF rec.afterChain THEN [fdPending EXCEPT ![slot] = FALSE] ELSE fdPending

\* ---- Next-State Relation and Fairness ----

KernelAdvanceSlot(slot) ==
    \/ KernelRunTaskWork(slot)
    \/ \E outcome \in {"Ok", "Error"} :
        \E nextInTaskWork \in BOOLEAN :
            KernelCompleteOp(slot, outcome, nextInTaskWork)

Next ==
    \/ SetLink
    \/ \E slot \in Slots : \E opKind \in {"Normal", "ReadWrite", "Blocking", "Close"} : PushOp(slot, opKind)
    \/ \E slot \in Slots : \E opKind \in NonCloseOpKinds : PushApart(slot, opKind)
    \/ \E slot \in Slots : \E opKind \in NonCloseOpKinds : PushApartBackpressure(slot, opKind)
    \/ BreakChain
    \/ \E slot \in Slots : Cancel(slot)
    \/ \E slot \in Slots : CancelBackpressure(slot)
    \/ CloseChain
    \/ CloseChainPartial
    \/ \E slot \in Slots : FlushBehindSlot(slot)
    \/ SubmitSq
    \/ SubmitSqPartial
    \/ \E slot \in Slots : KernelAdvanceSlot(slot)
    \/ \E slot \in Slots : KernelEnterTaskWork(slot)
    \/ Reap

\* SF is required on FlushBehindSlot and SubmitSq because PushOp and BreakChain cycles toggle chain
Fairness ==
    /\ WF_vars(CloseChain)
    /\ \A slot \in Slots : SF_vars(FlushBehindSlot(slot))
    /\ SF_vars(SubmitSq)
    /\ WF_vars(Reap)
    /\ \A slot \in Slots : WF_vars(KernelAdvanceSlot(slot))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety Invariants ----

\* Op.Close never carries IO_LINK, never joins a kernel chain, and is never cancelled
CloseNeverCancelledInChain ==
    /\ \A idx \in 1..Len(sq) :
        sq[idx].kind = "Close" =>
            /\ ~sq[idx].linked
            /\ (idx > 1 => ~sq[idx - 1].linked)
    /\ \A slot \in Slots :
        kOp[slot].opKind = "Close" =>
            /\ ~kOp[slot].chained
            /\ kOp[slot].stage # "Held"
    /\ \A slot \in Slots :
        slots[slot].opKind = "Close" =>
            /\ ~slots[slot].cancel
            /\ ~slots[slot].void

\* push_apart entries never carry IO_LINK, never follow IO_LINK, and never join a chain
ApartNeverJoinsChain ==
    /\ \A idx \in 1..Len(sq) :
        (sq[idx].kind \in {"Op", "Nop"} /\ slots[sq[idx].slot].apart) =>
            /\ ~sq[idx].linked
            /\ (idx > 1 => ~sq[idx - 1].linked)
    /\ \A slot \in Slots :
        slots[slot].apart =>
            /\ ~kOp[slot].chained
            /\ slots[slot].member = "Started"
            /\ slots[slot].waitNext = NoSlot
            /\ ~\E other \in Slots :
                /\ slots[other].state = "Flying"
                /\ slots[other].waitNext = slot
                /\ slots[other].waitNextGen = slots[slot].gen

\* behindCount exactly tracks slots waiting behind a chain
BehindCountSound ==
    /\ behindCount = Cardinality({slot \in Slots : slots[slot].behind # "None"})
    /\ \A slot \in Slots :
        slots[slot].behind = "Op" =>
            /\ slots[slot].state = "Flying"
            /\ slots[slot].apart \/ slots[slot].afterChain
            /\ ~SlotInSq(slot)
            /\ kOp[slot].stage = "None"
            /\ ~SlotHasOpCqe(slot)
    /\ \A slot \in Slots :
        slots[slot].behind = "Cancel" =>
            /\ slots[slot].state = "Flying"
            /\ slots[slot].cancel
            /\ slots[slot].opKind # "Close"

\* Every Held member in queue or kernel has a live predecessor with matching generation
NoStrandedChainMember ==
    /\ \A slot \in Slots :
        kOp[slot].stage = "Held" =>
            \E pred \in Slots :
                kOp[pred].stage # "None" /\ kOp[pred].next = slot
    /\ \A slot \in Slots :
        (slots[slot].state = "Flying" /\ slots[slot].member \in {"Held", "HeldMissed"}) =>
            \E pred \in Slots :
                /\ slots[pred].state = "Flying"
                /\ slots[pred].waitNext = slot
                /\ slots[pred].waitNextGen = slots[slot].gen
    /\ \A slot \in Slots :
        slots[slot].state = "Flying" =>
            \/ slots[slot].behind = "Op"
            \/ SlotInSq(slot)
            \/ kOp[slot].stage # "None"
            \/ SlotHasOpCqe(slot)
            \/ /\ slots[slot].ahead = "Landed"
               /\ \E pred \in Slots :
                    /\ slots[pred].state = "Flying"
                    /\ slots[pred].waitNext = slot
                    /\ slots[pred].waitNextGen = slots[slot].gen

\* Every kernel-Held op is still tracked as Held or HeldMissed by the queue
KernelHeldMeansQueueHeld ==
    \A slot \in Slots :
        kOp[slot].stage = "Held" =>
            /\ slots[slot].state = "Flying"
            /\ slots[slot].member \in {"Held", "HeldMissed"}

\* A missed cancel waits for the member before only while the kernel does too, or until that
\* member's completion is reaped, else nothing asks again
MissedCancelNotForgotten ==
    \A slot \in Slots :
        (slots[slot].state = "Flying" /\ slots[slot].member = "HeldMissed") =>
            \/ kOp[slot].stage \in {"None", "Held"}
            \/ \E pred \in Slots :
                /\ slots[pred].waitNext = slot
                /\ slots[pred].waitNextGen = slots[slot].gen
                /\ SlotHasOpCqe(pred)

\* A Blocking op that runs once cancelled has a cancel on its way, or a word that one missed it
\* or that the member before it ended, whose reap asks again
CancelStillAsked ==
    \A slot \in Slots :
        (/\ slots[slot].state = "Flying"
         /\ slots[slot].cancel
         /\ kOp[slot].stage = "Running"
         /\ kOp[slot].opKind = "Blocking") =>
            \/ slots[slot].behind = "Cancel"
            \/ \E idx \in 1..Len(sq) :
                sq[idx].kind = "Cancel" /\ sq[idx].slot = slot /\ sq[idx].gen = slots[slot].gen
            \/ \E idx \in 1..Len(cq) :
                cq[idx].kind # "Op" /\ cq[idx].slot = slot /\ cq[idx].gen = slots[slot].gen
            \/ /\ slots[slot].member = "HeldMissed"
               /\ \E pred \in Slots :
                    /\ slots[pred].waitNext = slot
                    /\ slots[pred].waitNextGen = slots[slot].gen
                    /\ SlotHasOpCqe(pred)

\* A close behind a chain runs only once every member before it is reaped, so none looks its
\* number up after another file took it. A cut lets the nop land first
CloseWaitsForEarlier ==
    LET rec == slots[Head(cq).slot]
    IN (/\ Len(cq) > 0
        /\ Head(cq).kind = "Op"
        /\ rec.gen = Head(cq).gen
        /\ rec.afterChain
        /\ rec.ahead = "Clear") => rec.earlier = {}

\* Queue chain state, chainTail, ringChained, and SQ link flags stay consistent
ChainLinkConsistency ==
    /\ (chain = "Open" =>
        /\ chainTail \in Slots
        /\ slots[chainTail].state = "Flying"
        /\ slots[chainTail].waitNext = NoSlot
        /\ ringChained >= 1
        /\ ringChained <= Len(sq)
        /\ sq[Len(sq)].slot = chainTail
        /\ sq[Len(sq)].gen = slots[chainTail].gen
        /\ \A idx \in (Len(sq) - ringChained + 1)..Len(sq) :
            sq[idx].linked /\ sq[idx].kind \in {"Op", "Nop"}
        /\ (Len(sq) > ringChained => ~sq[Len(sq) - ringChained].linked))
    /\ (chain = "Closed" =>
        /\ chainTail = NoSlot
        /\ ringChained = 0
        /\ (Len(sq) > 0 => ~sq[Len(sq)].linked))
    /\ (chain = "Broken" =>
        /\ chainTail = NoSlot
        /\ ringChained >= 1
        /\ ringChained <= Len(sq)
        /\ \A idx \in (Len(sq) - ringChained + 1)..Len(sq) :
            sq[idx].linked /\ sq[idx].kind \in {"Op", "Nop"})
    /\ \A slot \in Slots : ~(slots[slot].afterChain /\ slots[slot].void)

\* Every accepted Close keeps its fd until closed by kernel or close_after in Reap
NoLostClose ==
    /\ \A slot \in Slots :
        slots[slot].state = "Free" => ~fdPending[slot]
    /\ \A slot \in Slots :
        (slots[slot].state = "Flying" /\ slots[slot].afterChain) => fdPending[slot]

\* ---- Liveness Properties ----

\* Slots that the kernel starts only after slot ended
RECURSIVE LinkedBehind(_, _)
LinkedBehind(slot, fuel) ==
    IF fuel = 0 \/ kOp[slot].next = NoSlot THEN {}
    ELSE {kOp[slot].next} \cup LinkedBehind(kOp[slot].next, fuel - 1)

\* Held in the kernel behind a Blocking op nobody cancelled, which may never end, or a close
\* the queue holds behind one
WaitsOnBlocking(slot) ==
    \/ \E pred \in Slots :
        /\ kOp[pred].opKind = "Blocking"
        /\ ~slots[pred].cancel
        /\ slot \in LinkedBehind(pred, Cardinality(Slots))
    \/ /\ slots[slot].afterChain
       /\ \E pred \in slots[slot].earlier :
            slots[pred].opKind = "Blocking" /\ ~slots[pred].cancel

\* Every non-blocking op eventually completes and frees its slot, unless it waits on a Blocking one
OpsEventuallyComplete ==
    \A slot \in Slots :
        (slots[slot].state = "Flying" /\ slots[slot].opKind # "Blocking")
            ~> (slots[slot].state = "Free" \/ WaitsOnBlocking(slot))

\* Every op or cancel waiting behind a chain eventually flushes
BehindEventuallyFlushes ==
    \A slot \in Slots :
        (slots[slot].behind # "None") ~> (slots[slot].behind = "None")

\* Every cancelled op, a Blocking one too, eventually completes unless it waits on a Blocking one
CancelledOpsEventuallyComplete ==
    \A slot \in Slots :
        (slots[slot].state = "Flying" /\ slots[slot].cancel)
            ~> (slots[slot].state = "Free" \/ WaitsOnBlocking(slot))

\* Every accepted Close eventually closes its descriptor, unless it waits on a Blocking op
CloseEventuallyRuns ==
    \A slot \in Slots :
        fdPending[slot] ~> (~fdPending[slot] \/ WaitsOnBlocking(slot))

\* ---- Theorems ----

THEOREM Spec => []TypeOk
THEOREM Spec => []CloseNeverCancelledInChain
THEOREM Spec => []ApartNeverJoinsChain
THEOREM Spec => []BehindCountSound
THEOREM Spec => []NoStrandedChainMember
THEOREM Spec => []KernelHeldMeansQueueHeld
THEOREM Spec => []MissedCancelNotForgotten
THEOREM Spec => []CancelStillAsked
THEOREM Spec => []CloseWaitsForEarlier
THEOREM Spec => []ChainLinkConsistency
THEOREM Spec => []NoLostClose
THEOREM Spec => OpsEventuallyComplete
THEOREM Spec => BehindEventuallyFlushes
THEOREM Spec => CancelledOpsEventuallyComplete
THEOREM Spec => CloseEventuallyRuns

=============================================================================
