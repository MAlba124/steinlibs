-------------------------- MODULE DriverLifecycle --------------------------
EXTENDS Naturals, FiniteSets

\* System parameters
CONSTANTS
    Slots,          \* Operation table slot identifiers
    MaxLive,        \* Maximum user-visible active operations
    QueueCap,       \* Bounded submission and in-flight queue slot capacity
    FreeBufs,       \* Free-list arena buffer identifiers
    RingBufs,       \* Provided-ring buffer identifiers
    Fds             \* Descriptor identifiers

\* Auxiliary modeling switch (TRUE matches the implementation, FALSE disables own-poll deferral)
CONSTANTS
    EnableOwnPolls

ASSUME SlotsAssumption == IsFiniteSet(Slots) /\ Slots # {}
ASSUME MaxLiveAssumption == MaxLive \in Nat /\ MaxLive >= 1 /\ MaxLive <= Cardinality(Slots)
ASSUME QueueCapAssumption == QueueCap \in Nat /\ QueueCap >= 1
ASSUME FreeBufsAssumption == IsFiniteSet(FreeBufs) /\ FreeBufs # {}
ASSUME RingBufsAssumption == IsFiniteSet(RingBufs) /\ (FreeBufs \cap RingBufs = {})
ASSUME FdsAssumption == IsFiniteSet(Fds) /\ Fds # {}
ASSUME EnableOwnPollsAssumption == EnableOwnPolls \in BOOLEAN

Bufs == FreeBufs \cup RingBufs

\* Sentinel values
NoSlot == "NoSlot"
NoBuf == "NoBuf"
NoFd == "NoFd"

\* Value domains
SlotStates == {"Free", "InFlight", "WaitingRearm", "WaitingStat", "Quarantined", "Retired"}
ActiveStates == {"InFlight", "WaitingRearm", "WaitingStat", "Retired"}
OpKinds == {"None", "Send", "Recv", "RecvMulti", "Open", "StatOpened"}
BufStates == {"Free", "Caller", "Kernel", "InCqe", "InDone"}
FdStates == {"Closed", "Owned", "Parked", "BatchQueued", "BatchRunning", "Orphan"}
KOpStages == {"None", "Queued", "Running", "CqeMore", "CqeFinal"}
CqeResults == {"None", "Ok", "Enobufs", "Err"}
OwnPollStates == {"Idle", "Armed", "Deferred"}

\* System state variables
VARIABLES
    slots,          \* Function from Slots to slot lifecycle record
    active,         \* Count of user-visible active slots
    quarantined,    \* Count of quarantined slots awaiting final CQE
    retiredDone,    \* Count of retired slots awaiting next_completion
    rearmHead,      \* Head of WaitingRearm FIFO list or NoSlot
    rearmTail,      \* Tail of WaitingRearm FIFO list or NoSlot
    bufState,       \* Per-buffer ownership state
    fdState,        \* Per-descriptor lifecycle state
    fdCounts,       \* Per-descriptor live and chained op counts
    kOp,            \* Per-slot kernel queue and CQE state
    staleQueued,    \* Unsubmitted cancelled unchained RecvMulti count
    staleRunning,   \* In-kernel cancelled unchained RecvMulti count
    staleCqeBufs,   \* Ring buffers in unharvested stale RecvMulti CQEs
    wakeState,      \* Wake poll lifecycle state
    mailState       \* Mailbox poll lifecycle state

vars == << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
           bufState, fdState, fdCounts, kOp, staleQueued, staleRunning,
           staleCqeBufs, wakeState, mailState >>

\* Default empty records
EmptySlot ==
    [state        |-> "Free",
     kind         |-> "None",
     fd           |-> NoFd,
     buf          |-> NoBuf,
     chained      |-> FALSE,
     stopping     |-> FALSE,
     rearmPrev    |-> NoSlot,
     rearmNext    |-> NoSlot,
     statChild    |-> NoSlot,
     statAttached |-> FALSE]

RetiredPlainSlot ==
    [EmptySlot EXCEPT !.state = "Retired"]

EmptyKOp ==
    [stage  |-> "None",
     opFd   |-> NoFd,
     opBuf  |-> NoBuf,
     cqeRes |-> "None",
     cqeBuf |-> NoBuf,
     cqeFd  |-> NoFd]

EmptyFdCount ==
    [live |-> 0, chained |-> 0]

\* Bundle mutable state for helper threading
CurState ==
    [slots        |-> slots,
     active       |-> active,
     quarantined  |-> quarantined,
     retiredDone  |-> retiredDone,
     rearmHead    |-> rearmHead,
     rearmTail    |-> rearmTail,
     bufState     |-> bufState,
     fdState      |-> fdState,
     fdCounts     |-> fdCounts,
     kOp          |-> kOp,
     staleQueued  |-> staleQueued,
     staleRunning |-> staleRunning,
     staleCqeBufs |-> staleCqeBufs,
     wakeState    |-> wakeState,
     mailState    |-> mailState]

\* Helper predicates
QueueUsedIn(bundle) ==
    Cardinality({slot \in Slots : bundle.kOp[slot].stage # "None"})
    + bundle.staleQueued
    + bundle.staleRunning
    + Cardinality({fd \in Fds : bundle.fdState[fd] \in {"BatchQueued", "BatchRunning"}})
    + (IF bundle.wakeState = "Armed" THEN 1 ELSE 0)
    + (IF bundle.mailState = "Armed" THEN 1 ELSE 0)

QueueUsed ==
    Cardinality({slot \in Slots : kOp[slot].stage # "None"})
    + staleQueued
    + staleRunning
    + Cardinality({fd \in Fds : fdState[fd] \in {"BatchQueued", "BatchRunning"}})
    + (IF wakeState = "Armed" THEN 1 ELSE 0)
    + (IF mailState = "Armed" THEN 1 ELSE 0)

HasUnsubmittedIn(bundle) ==
    \/ (\E slot \in Slots : bundle.kOp[slot].stage = "Queued")
    \/ bundle.staleQueued > 0
    \/ (\E fd \in Fds : bundle.fdState[fd] = "BatchQueued")

HasUnsubmitted ==
    \/ (\E slot \in Slots : kOp[slot].stage = "Queued")
    \/ staleQueued > 0
    \/ (\E fd \in Fds : fdState[fd] = "BatchQueued")

HasFreeBuf ==
    \E freeBuf \in FreeBufs : bufState[freeBuf] = "Free"

HasRingBuf ==
    \E ringBuf \in RingBufs : bufState[ringBuf] = "Free"

CanRearm(slot) ==
    /\ slots[slot].state = "WaitingRearm"
    /\ IF slots[slot].kind = "RecvMulti" THEN HasRingBuf ELSE HasFreeBuf

\* Reachable set along WaitingRearm next links
RECURSIVE RearmReachable(_, _)
RearmReachable(curSlot, fuel) ==
    IF curSlot = NoSlot \/ fuel = 0 THEN {}
    ELSE {curSlot} \cup RearmReachable(slots[curSlot].rearmNext, fuel - 1)

\* Oldest WaitingRearm slot whose buffer pool currently has a free buffer
RECURSIVE FirstReadyRearm(_, _)
FirstReadyRearm(curSlot, fuel) ==
    IF curSlot = NoSlot \/ fuel = 0 THEN NoSlot
    ELSE IF CanRearm(curSlot) THEN curSlot
    ELSE FirstReadyRearm(slots[curSlot].rearmNext, fuel - 1)

\* Mirrors Io.pending without a syscall
DriverPending ==
    \/ retiredDone > 0
    \/ (\E buf \in Bufs : bufState[buf] = "InDone")
    \/ ((wakeState = "Deferred" \/ mailState = "Deferred") /\ QueueUsed < QueueCap)
    \/ (\E fd \in Fds : fdState[fd] = "Parked" /\ fdCounts[fd].chained = 0)
    \/ (QueueUsed < QueueCap /\ (\E slot \in Slots : CanRearm(slot)))
    \/ HasUnsubmitted
    \/ (\E slot \in Slots : kOp[slot].stage \in {"CqeMore", "CqeFinal"})
    \/ staleCqeBufs # {}

\* == Type Invariant ==

SlotOk(rec) ==
    /\ rec.state \in SlotStates
    /\ rec.kind \in OpKinds
    /\ rec.fd \in Fds \cup {NoFd}
    /\ rec.buf \in FreeBufs \cup {NoBuf}
    /\ rec.chained \in BOOLEAN
    /\ rec.stopping \in BOOLEAN
    /\ rec.rearmPrev \in Slots \cup {NoSlot}
    /\ rec.rearmNext \in Slots \cup {NoSlot}
    /\ rec.statChild \in Slots \cup {NoSlot}
    /\ rec.statAttached \in BOOLEAN

KOpOk(req) ==
    /\ req.stage \in KOpStages
    /\ req.opFd \in Fds \cup {NoFd}
    /\ req.opBuf \in FreeBufs \cup {NoBuf}
    /\ req.cqeRes \in CqeResults
    /\ req.cqeBuf \in RingBufs \cup {NoBuf}
    /\ req.cqeFd \in Fds \cup {NoFd}

FdCountOk(cnt) ==
    /\ cnt.live \in 0..MaxLive
    /\ cnt.chained \in 0..Cardinality(Slots)

TypeOk ==
    /\ DOMAIN slots = Slots
    /\ \A slot \in Slots : SlotOk(slots[slot])
    /\ active \in 0..MaxLive
    /\ quarantined \in 0..Cardinality(Slots)
    /\ retiredDone \in 0..MaxLive
    /\ rearmHead \in Slots \cup {NoSlot}
    /\ rearmTail \in Slots \cup {NoSlot}
    /\ bufState \in [Bufs -> BufStates]
    /\ fdState \in [Fds -> FdStates]
    /\ DOMAIN fdCounts = Fds
    /\ \A fd \in Fds : FdCountOk(fdCounts[fd])
    /\ DOMAIN kOp = Slots
    /\ \A slot \in Slots : KOpOk(kOp[slot])
    /\ staleQueued \in 0..QueueCap
    /\ staleRunning \in 0..QueueCap
    /\ staleCqeBufs \subseteq RingBufs
    /\ wakeState \in OwnPollStates
    /\ mailState \in OwnPollStates

\* == Table and Rearm Helpers ==

\* Unlink a WaitingRearm slot from the doubly linked FIFO list
UnlinkRearm(targetSlot, bundle) ==
    LET prevSlot == bundle.slots[targetSlot].rearmPrev
        nextSlot == bundle.slots[targetSlot].rearmNext
        bundle1 ==
            IF prevSlot # NoSlot THEN
                [bundle EXCEPT !.slots[prevSlot].rearmNext = nextSlot]
            ELSE
                [bundle EXCEPT !.rearmHead = nextSlot]
        bundle2 ==
            IF nextSlot # NoSlot THEN
                [bundle1 EXCEPT !.slots[nextSlot].rearmPrev = prevSlot]
            ELSE
                [bundle1 EXCEPT !.rearmTail = prevSlot]
    IN bundle2

\* Append a slot to the tail of the WaitingRearm FIFO list
AppendRearm(targetSlot, opKind, opFd, bundle) ==
    LET oldTail == bundle.rearmTail
        bundle1 ==
            [bundle EXCEPT !.slots[targetSlot] =
                [EmptySlot EXCEPT
                    !.state = "WaitingRearm",
                    !.kind = opKind,
                    !.fd = opFd,
                    !.rearmPrev = oldTail]]
        bundle2 ==
            IF oldTail # NoSlot THEN
                [bundle1 EXCEPT !.slots[oldTail].rearmNext = targetSlot,
                                !.rearmTail = targetSlot]
            ELSE
                [bundle1 EXCEPT !.rearmHead = targetSlot,
                                !.rearmTail = targetSlot]
    IN bundle2

\* Cancel a single active slot (Io.cancel and Table.cancel_in_flight)
CancelOneSlot(targetSlot, bundle) ==
    LET rec == bundle.slots[targetSlot]
    IN IF rec.state = "Retired" THEN
           [bundle EXCEPT !.slots[targetSlot] = EmptySlot,
                          !.active = @ - 1,
                          !.retiredDone = @ - 1]
       ELSE IF rec.state = "WaitingRearm" THEN
           LET unlinked == UnlinkRearm(targetSlot, bundle)
           IN [unlinked EXCEPT
                   !.slots[targetSlot] = EmptySlot,
                   !.active = @ - 1,
                   !.fdCounts[rec.fd].live = @ - 1]
       ELSE IF rec.state = "WaitingStat" THEN
           LET clearedSlots ==
                   [other \in Slots |->
                       IF other = targetSlot THEN EmptySlot
                       ELSE IF bundle.slots[other].statChild = targetSlot THEN
                           [bundle.slots[other] EXCEPT !.statChild = NoSlot]
                       ELSE bundle.slots[other]]
           IN [bundle EXCEPT !.slots = clearedSlots,
                             !.active = @ - 1,
                             !.bufState[rec.buf] = "Free"]
       ELSE
           \* InFlight slot
           LET baseFdCounts ==
                   IF rec.fd # NoFd THEN
                       [bundle.fdCounts EXCEPT ![rec.fd].live = @ - 1]
                   ELSE bundle.fdCounts
               \* Retire any WaitingStat attached to this Open slot
               afterStat ==
                   IF rec.statChild # NoSlot THEN
                       LET childSlot == rec.statChild
                           childBuf == bundle.slots[childSlot].buf
                       IN [bundle EXCEPT
                               !.slots[childSlot] = RetiredPlainSlot,
                               !.retiredDone = @ + 1,
                               !.bufState[childBuf] = "Free"]
                   ELSE bundle
               needsQuarantine ==
                   (rec.buf # NoBuf) \/ (rec.kind = "Open") \/ rec.chained
           IN IF needsQuarantine THEN
                  [afterStat EXCEPT
                      !.slots[targetSlot] =
                          [EmptySlot EXCEPT
                              !.state = "Quarantined",
                              !.kind = rec.kind,
                              !.fd = IF rec.chained THEN rec.fd ELSE NoFd,
                              !.buf = rec.buf,
                              !.chained = rec.chained],
                      !.active = @ - 1,
                      !.quarantined = @ + 1,
                      !.fdCounts = baseFdCounts]
              ELSE
                  \* Unchained bufferless RecvMulti frees slot while kernel entry drains
                  LET req == afterStat.kOp[targetSlot]
                  IN [afterStat EXCEPT
                         !.slots[targetSlot] = EmptySlot,
                         !.active = @ - 1,
                         !.fdCounts = baseFdCounts,
                         !.kOp[targetSlot] = EmptyKOp,
                         !.staleQueued =
                             IF req.stage = "Queued" THEN @ + 1 ELSE @,
                         !.staleRunning =
                             IF req.stage \in {"Running", "CqeMore", "CqeFinal"} THEN @ + 1 ELSE @,
                         !.staleCqeBufs =
                             IF req.stage = "CqeMore" THEN @ \cup {req.cqeBuf} ELSE @]

\* Cancel every live slot referencing targetFd (Io.cancel_ops_on)
RECURSIVE CancelAllOnFd(_, _, _)
CancelAllOnFd(targetFd, remSlots, bundle) ==
    IF remSlots = {} THEN bundle
    ELSE LET pick == CHOOSE chosen \in remSlots : TRUE
             rec == bundle.slots[pick]
             nextBundle ==
                 IF rec.state \in {"InFlight", "WaitingRearm"} /\ rec.fd = targetFd THEN
                     CancelOneSlot(pick, bundle)
                 ELSE bundle
         IN CancelAllOnFd(targetFd, remSlots \ {pick}, nextBundle)

\* Apply threaded state bundle back to primed variables
ApplyState(bundle) ==
    /\ slots' = bundle.slots
    /\ active' = bundle.active
    /\ quarantined' = bundle.quarantined
    /\ retiredDone' = bundle.retiredDone
    /\ rearmHead' = bundle.rearmHead
    /\ rearmTail' = bundle.rearmTail
    /\ bufState' = bundle.bufState
    /\ fdState' = bundle.fdState
    /\ fdCounts' = bundle.fdCounts
    /\ kOp' = bundle.kOp
    /\ staleQueued' = bundle.staleQueued
    /\ staleRunning' = bundle.staleRunning
    /\ staleCqeBufs' = bundle.staleCqeBufs
    /\ wakeState' = bundle.wakeState
    /\ mailState' = bundle.mailState

\* == Initial State ==

Init ==
    /\ slots = [slot \in Slots |-> EmptySlot]
    /\ active = 0
    /\ quarantined = 0
    /\ retiredDone = 0
    /\ rearmHead = NoSlot
    /\ rearmTail = NoSlot
    /\ bufState = [buf \in Bufs |-> "Free"]
    /\ fdState = [fd \in Fds |-> "Closed"]
    /\ fdCounts = [fd \in Fds |-> EmptyFdCount]
    /\ kOp = [slot \in Slots |-> EmptyKOp]
    /\ staleQueued = 0
    /\ staleRunning = 0
    /\ staleCqeBufs = {}
    /\ wakeState = "Idle"
    /\ mailState = "Idle"

\* == Actions ==

\* Io.alloc claims a free-list buffer for the caller
CallerAlloc(buf) ==
    /\ buf \in FreeBufs
    /\ bufState[buf] = "Free"
    /\ bufState' = [bufState EXCEPT ![buf] = "Caller"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    fdState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs, wakeState, mailState >>

\* Io.release returns a caller buffer to its free list or provided ring
CallerRelease(buf) ==
    /\ bufState[buf] = "Caller"
    /\ bufState' = [bufState EXCEPT ![buf] = "Free"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    fdState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs, wakeState, mailState >>

\* Io.own adopts an externally opened descriptor
OwnFd(fd) ==
    /\ fdState[fd] = "Closed"
    /\ fdState' = [fdState EXCEPT ![fd] = "Owned"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs, wakeState, mailState >>

\* Io.close cancels live ops on fd and closes, batch-queues, or parks fd
CloseFd(fd, useBatch) ==
    /\ fdState[fd] = "Owned"
    /\ LET cancelled == CancelAllOnFd(fd, Slots, CurState)
           stillChained == cancelled.fdCounts[fd].chained > 0
           unsub == HasUnsubmittedIn(cancelled)
       IN IF stillChained THEN
              /\ ~useBatch
              /\ ApplyState([cancelled EXCEPT !.fdState[fd] = "Parked"])
          ELSE IF useBatch THEN
              \* Models both batching behind unsubmitted SQEs and single_issuer ring_close
              /\ QueueUsedIn(cancelled) < QueueCap
              /\ ApplyState([cancelled EXCEPT !.fdState[fd] = "BatchQueued"])
          ELSE IF unsub THEN
              /\ ApplyState([cancelled EXCEPT !.fdState[fd] = "Parked"])
          ELSE
              /\ ApplyState([cancelled EXCEPT !.fdState[fd] = "Closed"])

\* Io.close_parked closes or batch-queues a parked fd once chained reaches 0
CloseParked(fd, useBatch) ==
    /\ fdState[fd] = "Parked"
    /\ fdCounts[fd].chained = 0
    /\ IF useBatch THEN
           /\ QueueUsed < QueueCap
           /\ fdState' = [fdState EXCEPT ![fd] = "BatchQueued"]
       ELSE
           /\ ~HasUnsubmitted
           /\ fdState' = [fdState EXCEPT ![fd] = "Closed"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs, wakeState, mailState >>

\* Kernel completes an already-submitted batched close independently of new queued SQEs
CompleteBatchClose(fd) ==
    /\ fdState[fd] = "BatchRunning"
    /\ fdState' = [fdState EXCEPT ![fd] = "Closed"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs, wakeState, mailState >>

\* Io.send lends a caller buffer to an InFlight op
SubmitSend(slot, fd, buf, isChained) ==
    /\ slots[slot].state = "Free"
    /\ active < MaxLive
    /\ QueueUsed < QueueCap
    /\ fdState[fd] = "Owned"
    /\ buf \in FreeBufs
    /\ bufState[buf] = "Caller"
    /\ slots' = [slots EXCEPT ![slot] =
           [EmptySlot EXCEPT
               !.state = "InFlight",
               !.kind = "Send",
               !.fd = fd,
               !.buf = buf,
               !.chained = isChained]]
    /\ active' = active + 1
    /\ bufState' = [bufState EXCEPT ![buf] = "Kernel"]
    /\ fdCounts' = [fdCounts EXCEPT ![fd].live = @ + 1,
                                    ![fd].chained = IF isChained THEN @ + 1 ELSE @]
    /\ kOp' = [kOp EXCEPT ![slot] =
           [EmptyKOp EXCEPT !.stage = "Queued", !.opFd = fd, !.opBuf = buf]]
    /\ UNCHANGED << quarantined, retiredDone, rearmHead, rearmTail, fdState,
                    staleQueued, staleRunning, staleCqeBufs, wakeState, mailState >>

\* Non-ring Io.recv lends a free-list buffer at submission
SubmitRecv(slot, fd, buf) ==
    /\ slots[slot].state = "Free"
    /\ active < MaxLive
    /\ QueueUsed < QueueCap
    /\ fdState[fd] = "Owned"
    /\ buf \in FreeBufs
    /\ bufState[buf] = "Free"
    /\ slots' = [slots EXCEPT ![slot] =
           [EmptySlot EXCEPT
               !.state = "InFlight",
               !.kind = "Recv",
               !.fd = fd,
               !.buf = buf]]
    /\ active' = active + 1
    /\ bufState' = [bufState EXCEPT ![buf] = "Kernel"]
    /\ fdCounts' = [fdCounts EXCEPT ![fd].live = @ + 1]
    /\ kOp' = [kOp EXCEPT ![slot] =
           [EmptyKOp EXCEPT !.stage = "Queued", !.opFd = fd, !.opBuf = buf]]
    /\ UNCHANGED << quarantined, retiredDone, rearmHead, rearmTail, fdState,
                    staleQueued, staleRunning, staleCqeBufs, wakeState, mailState >>

\* Non-ring Io.recv parks in WaitingRearm when no free-list buffer is available
ParkRecv(slot, fd) ==
    /\ slots[slot].state = "Free"
    /\ active < MaxLive
    /\ fdState[fd] = "Owned"
    /\ ~HasFreeBuf
    /\ ApplyState(
           AppendRearm(slot, "Recv", fd,
               [CurState EXCEPT
                   !.active = @ + 1,
                   !.fdCounts[fd].live = @ + 1]))

\* Provided-ring Io.recv multishot submits bufferless and picks ring buffers on arrival
SubmitRecvMulti(slot, fd, isChained) ==
    /\ RingBufs # {}
    /\ slots[slot].state = "Free"
    /\ active < MaxLive
    /\ QueueUsed < QueueCap
    /\ fdState[fd] = "Owned"
    /\ slots' = [slots EXCEPT ![slot] =
           [EmptySlot EXCEPT
               !.state = "InFlight",
               !.kind = "RecvMulti",
               !.fd = fd,
               !.chained = isChained]]
    /\ active' = active + 1
    /\ fdCounts' = [fdCounts EXCEPT ![fd].live = @ + 1,
                                    ![fd].chained = IF isChained THEN @ + 1 ELSE @]
    /\ kOp' = [kOp EXCEPT ![slot] = [EmptyKOp EXCEPT !.stage = "Queued", !.opFd = fd]]
    /\ UNCHANGED << quarantined, retiredDone, rearmHead, rearmTail, bufState, fdState,
                    staleQueued, staleRunning, staleCqeBufs, wakeState, mailState >>

\* Io.open_with lends a free path buffer and submits late when dirFd is owned
SubmitOpen(slot, dirFd, buf) ==
    /\ slots[slot].state = "Free"
    /\ active < MaxLive
    /\ QueueUsed < QueueCap
    /\ dirFd \in Fds \cup {NoFd}
    /\ dirFd # NoFd => fdState[dirFd] = "Owned"
    /\ buf \in FreeBufs
    /\ bufState[buf] = "Free"
    /\ LET isChained == (dirFd # NoFd)
       IN /\ slots' = [slots EXCEPT ![slot] =
                 [EmptySlot EXCEPT
                     !.state = "InFlight",
                     !.kind = "Open",
                     !.fd = dirFd,
                     !.buf = buf,
                     !.chained = isChained]]
          /\ active' = active + 1
          /\ bufState' = [bufState EXCEPT ![buf] = "Kernel"]
          /\ fdCounts' =
                 IF isChained THEN
                     [fdCounts EXCEPT ![dirFd].live = @ + 1, ![dirFd].chained = @ + 1]
                 ELSE fdCounts
          /\ kOp' = [kOp EXCEPT ![slot] =
                 [EmptyKOp EXCEPT !.stage = "Queued", !.opFd = dirFd, !.opBuf = buf]]
          /\ UNCHANGED << quarantined, retiredDone, rearmHead, rearmTail, fdState,
                          staleQueued, staleRunning, staleCqeBufs, wakeState, mailState >>

\* Io.stat_opened attaches WaitingStat to pending Open or resolves immediately on landed Open
SubmitStatOpened(statSlot, openSlot, buf) ==
    /\ slots[statSlot].state = "Free"
    /\ active < MaxLive
    /\ openSlot # statSlot
    /\ slots[openSlot].kind = "Open"
    /\ ~slots[openSlot].statAttached
    /\ slots[openSlot].state \in {"InFlight", "Retired"}
    /\ buf \in FreeBufs
    /\ bufState[buf] = "Free"
    /\ IF slots[openSlot].state = "InFlight" THEN
           /\ slots' = [slots EXCEPT
                  ![openSlot].statAttached = TRUE,
                  ![openSlot].statChild = statSlot,
                  ![statSlot] =
                      [EmptySlot EXCEPT
                          !.state = "WaitingStat",
                          !.kind = "StatOpened",
                          !.buf = buf]]
           /\ active' = active + 1
           /\ bufState' = [bufState EXCEPT ![buf] = "Kernel"]
           /\ UNCHANGED << quarantined, retiredDone, rearmHead, rearmTail, fdState,
                           fdCounts, kOp, staleQueued, staleRunning, staleCqeBufs,
                           wakeState, mailState >>
       ELSE
           LET landedOk ==
                   /\ slots[openSlot].fd # NoFd
                   /\ fdState[slots[openSlot].fd] = "Owned"
           IN /\ slots' = [slots EXCEPT
                     ![openSlot].statAttached = TRUE,
                     ![statSlot] = RetiredPlainSlot]
              /\ active' = active + 1
              /\ retiredDone' = retiredDone + 1
              /\ bufState' = IF landedOk THEN [bufState EXCEPT ![buf] = "InDone"] ELSE bufState
              /\ UNCHANGED << quarantined, rearmHead, rearmTail, fdState, fdCounts, kOp,
                              staleQueued, staleRunning, staleCqeBufs, wakeState, mailState >>

\* Io.cancel cancels an active or retired slot
CancelOp(slot) ==
    /\ slots[slot].state \in ActiveStates
    /\ ApplyState(CancelOneSlot(slot, CurState))

\* Io.stop marks an InFlight RecvMulti stopping or retires a WaitingRearm receive immediately
StopOp(slot) ==
    /\ ~slots[slot].stopping
    /\ IF slots[slot].state = "WaitingRearm" THEN
           LET rec == slots[slot]
               unlinked == UnlinkRearm(slot, CurState)
           IN ApplyState(
                  [unlinked EXCEPT
                      !.slots[slot] = RetiredPlainSlot,
                      !.retiredDone = @ + 1,
                      !.fdCounts[rec.fd].live = @ - 1])
       ELSE
           /\ slots[slot].state = "InFlight"
           /\ slots[slot].kind = "RecvMulti"
           /\ slots' = [slots EXCEPT ![slot].stopping = TRUE]
           /\ UNCHANGED << active, quarantined, retiredDone, rearmHead, rearmTail,
                           bufState, fdState, fdCounts, kOp, staleQueued, staleRunning,
                           staleCqeBufs, wakeState, mailState >>

\* Queue.submit flushes all queued op SQEs and batched closes to the kernel
SubmitQueue ==
    /\ HasUnsubmitted
    /\ kOp' = [slot \in Slots |->
           IF kOp[slot].stage = "Queued" THEN
               [kOp[slot] EXCEPT !.stage = "Running", !.opFd = NoFd]
           ELSE kOp[slot]]
    /\ fdState' = [fd \in Fds |->
           IF fdState[fd] = "BatchQueued" THEN "BatchRunning"
           ELSE fdState[fd]]
    /\ staleRunning' = staleRunning + staleQueued
    /\ staleQueued' = 0
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdCounts, staleCqeBufs, wakeState, mailState >>

\* Kernel delivers a non-final more=TRUE CQE picking a provided-ring buffer
KernelEmitMore(slot, buf) ==
    /\ slots[slot].state \in {"InFlight", "Quarantined"}
    /\ slots[slot].kind = "RecvMulti"
    /\ kOp[slot].stage = "Running"
    /\ buf \in RingBufs
    /\ bufState[buf] = "Free"
    /\ kOp' = [kOp EXCEPT ![slot].stage = "CqeMore", ![slot].cqeBuf = buf]
    /\ bufState' = [bufState EXCEPT ![buf] = "InCqe"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    fdState, fdCounts, staleQueued, staleRunning, staleCqeBufs,
                    wakeState, mailState >>

\* Kernel delivers the final !more CQE for a running op
KernelCompleteFinal(slot, outcome, newFd) ==
    /\ kOp[slot].stage = "Running"
    /\ slots[slot].state \in {"InFlight", "Quarantined"}
    /\ LET kind == slots[slot].kind
       IN /\ (kind = "Send" => outcome = "Ok" /\ newFd = NoFd)
          /\ (kind = "Recv" => outcome = "Ok" /\ newFd = NoFd)
          /\ (kind = "RecvMulti" =>
                 /\ newFd = NoFd
                 /\ (outcome = "Ok" \/ (outcome = "Enobufs" /\ ~HasRingBuf)))
          /\ (kind = "Open" =>
                 \/ (outcome = "Err" /\ newFd = NoFd)
                 \/ (outcome = "Ok" /\ newFd \in Fds /\ fdState[newFd] = "Closed"))
          /\ kOp' = [kOp EXCEPT
                 ![slot].stage = "CqeFinal",
                 ![slot].cqeRes = outcome,
                 ![slot].cqeFd = newFd]
          /\ fdState' =
                 IF newFd # NoFd THEN [fdState EXCEPT ![newFd] = "Orphan"]
                 ELSE fdState
          /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                          bufState, fdCounts, staleQueued, staleRunning, staleCqeBufs,
                          wakeState, mailState >>

\* Kernel emits a stale more=TRUE CQE picking a ring buffer for a cancelled RecvMulti
KernelStaleEmitMore(buf) ==
    /\ staleRunning > 0
    /\ buf \in RingBufs
    /\ bufState[buf] = "Free"
    /\ bufState' = [bufState EXCEPT ![buf] = "InCqe"]
    /\ staleCqeBufs' = staleCqeBufs \cup {buf}
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    fdState, fdCounts, kOp, staleQueued, staleRunning,
                    wakeState, mailState >>

\* Io.harvest processes one CQE for slot (Io.complete and Io.reap_stale)
HarvestCqe(slot) ==
    /\ kOp[slot].stage \in {"CqeMore", "CqeFinal"}
    /\ LET req == kOp[slot]
           rec == slots[slot]
       IN IF req.stage = "CqeMore" THEN
              /\ kOp' = [kOp EXCEPT ![slot].stage = "Running", ![slot].cqeBuf = NoBuf]
              /\ bufState' =
                     IF rec.state = "InFlight" THEN
                         [bufState EXCEPT ![req.cqeBuf] = "InDone"]
                     ELSE
                         [bufState EXCEPT ![req.cqeBuf] = "Free"]
              /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                              fdState, fdCounts, staleQueued, staleRunning, staleCqeBufs,
                              wakeState, mailState >>
          ELSE IF rec.state = "Quarantined" THEN
              \* Io.reap_stale releases quarantined payload, chained fds, and orphan fd
              /\ slots' = [slots EXCEPT ![slot] = EmptySlot]
              /\ quarantined' = quarantined - 1
              /\ kOp' = [kOp EXCEPT ![slot] = EmptyKOp]
              /\ bufState' =
                     IF rec.buf # NoBuf THEN [bufState EXCEPT ![rec.buf] = "Free"]
                     ELSE bufState
              /\ fdCounts' =
                     IF rec.chained THEN [fdCounts EXCEPT ![rec.fd].chained = @ - 1]
                     ELSE fdCounts
              /\ fdState' =
                     IF req.cqeFd # NoFd THEN [fdState EXCEPT ![req.cqeFd] = "Closed"]
                     ELSE fdState
              /\ UNCHANGED << active, retiredDone, rearmHead, rearmTail, staleQueued,
                              staleRunning, staleCqeBufs, wakeState, mailState >>
          ELSE
              \* InFlight final CQE
              LET unchainedCounts ==
                      IF rec.chained THEN [fdCounts EXCEPT ![rec.fd].chained = @ - 1]
                      ELSE fdCounts
                  baseBundle == [CurState EXCEPT !.kOp[slot] = EmptyKOp,
                                                 !.fdCounts = unchainedCounts]
              IN IF rec.kind = "Send" THEN
                     ApplyState(
                         [baseBundle EXCEPT
                             !.slots[slot] = RetiredPlainSlot,
                             !.retiredDone = @ + 1,
                             !.bufState[rec.buf] = "Free",
                             !.fdCounts[rec.fd].live = @ - 1])
                 ELSE IF rec.kind = "Recv" THEN
                     ApplyState(
                         [baseBundle EXCEPT
                             !.slots[slot] = RetiredPlainSlot,
                             !.retiredDone = @ + 1,
                             !.bufState[rec.buf] = "InDone",
                             !.fdCounts[rec.fd].live = @ - 1])
                 ELSE IF rec.kind = "RecvMulti" THEN
                     IF req.cqeRes = "Enobufs" /\ ~rec.stopping THEN
                         ApplyState(AppendRearm(slot, "RecvMulti", rec.fd, baseBundle))
                     ELSE
                         ApplyState(
                             [baseBundle EXCEPT
                                 !.slots[slot] = RetiredPlainSlot,
                                 !.retiredDone = @ + 1,
                                 !.fdCounts[rec.fd].live = @ - 1])
                 ELSE
                     \* Kind Open
                     LET openCounts ==
                             IF rec.fd # NoFd THEN
                                 [baseBundle.fdCounts EXCEPT ![rec.fd].live = @ - 1]
                             ELSE baseBundle.fdCounts
                         adoptedFdState ==
                             IF req.cqeRes = "Ok" THEN
                                 [baseBundle.fdState EXCEPT ![req.cqeFd] = "Owned"]
                             ELSE baseBundle.fdState
                         retiredOpen ==
                             [EmptySlot EXCEPT
                                 !.state = "Retired",
                                 !.kind = "Open",
                                 !.fd = IF req.cqeRes = "Ok" THEN req.cqeFd ELSE NoFd,
                                 !.statAttached = rec.statAttached]
                         afterOpen ==
                             [baseBundle EXCEPT
                                 !.slots[slot] = retiredOpen,
                                 !.retiredDone = @ + 1,
                                 !.bufState[rec.buf] = "Free",
                                 !.fdState = adoptedFdState,
                                 !.fdCounts = openCounts]
                         finalBundle ==
                             IF rec.statChild # NoSlot THEN
                                 LET childSlot == rec.statChild
                                     childBuf == afterOpen.slots[childSlot].buf
                                 IN [afterOpen EXCEPT
                                         !.slots[childSlot] = RetiredPlainSlot,
                                         !.retiredDone = @ + 1,
                                         !.bufState[childBuf] =
                                             IF req.cqeRes = "Ok" THEN "InDone" ELSE "Free"]
                             ELSE afterOpen
                     IN ApplyState(finalBundle)

\* Io.reap_stale returns a ring buffer picked for a cancelled unchained RecvMulti
HarvestStaleMore(buf) ==
    /\ buf \in staleCqeBufs
    /\ bufState' = [bufState EXCEPT ![buf] = "Free"]
    /\ staleCqeBufs' = staleCqeBufs \ {buf}
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    fdState, fdCounts, kOp, staleQueued, staleRunning,
                    wakeState, mailState >>

\* Io.reap_stale reaps the final !more CQE of a cancelled unchained RecvMulti
HarvestStaleFinal ==
    /\ staleRunning > 0
    /\ staleRunning = 1 => staleCqeBufs = {}
    /\ staleRunning' = staleRunning - 1
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdState, fdCounts, kOp, staleQueued, staleCqeBufs,
                    wakeState, mailState >>

\* Io.next_completion frees a retired slot on popping its final completion
NextCompletionPopRetired(slot) ==
    /\ slots[slot].state = "Retired"
    /\ slots' = [slots EXCEPT ![slot] = EmptySlot]
    /\ active' = active - 1
    /\ retiredDone' = retiredDone - 1
    /\ UNCHANGED << quarantined, rearmHead, rearmTail, bufState, fdState, fdCounts,
                    kOp, staleQueued, staleRunning, staleCqeBufs, wakeState, mailState >>

\* Io.next_completion hands a completed buffer from done to the caller
NextCompletionPopBuf(buf) ==
    /\ bufState[buf] = "InDone"
    /\ bufState' = [bufState EXCEPT ![buf] = "Caller"]
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    fdState, fdCounts, kOp, staleQueued, staleRunning, staleCqeBufs,
                    wakeState, mailState >>

\* Io.retry_rearms unparks the oldest ready WaitingRearm Recv slot
RetryRearmRecv(buf) ==
    /\ wakeState # "Deferred"
    /\ mailState # "Deferred"
    /\ QueueUsed < QueueCap
    /\ buf \in FreeBufs
    /\ bufState[buf] = "Free"
    /\ LET targetSlot == FirstReadyRearm(rearmHead, Cardinality(Slots))
       IN /\ targetSlot # NoSlot
          /\ slots[targetSlot].kind = "Recv"
          /\ LET targetFd == slots[targetSlot].fd
                 unlinked == UnlinkRearm(targetSlot, CurState)
             IN ApplyState(
                    [unlinked EXCEPT
                        !.slots[targetSlot] =
                            [EmptySlot EXCEPT
                                !.state = "InFlight",
                                !.kind = "Recv",
                                !.fd = targetFd,
                                !.buf = buf],
                        !.bufState[buf] = "Kernel",
                        !.kOp[targetSlot] =
                            [EmptyKOp EXCEPT
                                !.stage = "Queued",
                                !.opFd = targetFd,
                                !.opBuf = buf]])

\* Io.retry_rearms unparks the oldest ready WaitingRearm RecvMulti slot
RetryRearmMulti ==
    /\ wakeState # "Deferred"
    /\ mailState # "Deferred"
    /\ QueueUsed < QueueCap
    /\ HasRingBuf
    /\ LET targetSlot == FirstReadyRearm(rearmHead, Cardinality(Slots))
       IN /\ targetSlot # NoSlot
          /\ slots[targetSlot].kind = "RecvMulti"
          /\ LET targetFd == slots[targetSlot].fd
                 unlinked == UnlinkRearm(targetSlot, CurState)
             IN ApplyState(
                    [unlinked EXCEPT
                        !.slots[targetSlot] =
                            [EmptySlot EXCEPT
                                !.state = "InFlight",
                                !.kind = "RecvMulti",
                                !.fd = targetFd],
                        !.kOp[targetSlot] =
                            [EmptyKOp EXCEPT
                                !.stage = "Queued",
                                !.opFd = targetFd]])

\* Io.woken or Io.own_entry defers own poll rearm when queue is transiently full
DeferOwnRearm(which) ==
    /\ EnableOwnPolls
    /\ QueueUsed = QueueCap
    /\ IF which = "Wake" THEN
           /\ wakeState = "Idle"
           /\ wakeState' = "Deferred"
           /\ UNCHANGED mailState
       ELSE
           /\ mailState = "Idle"
           /\ mailState' = "Deferred"
           /\ UNCHANGED wakeState
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs >>

\* Io.retry_own_rearms consumes available queue room, arming wake before mail
RetryOwnRearms ==
    /\ (wakeState = "Deferred" \/ mailState = "Deferred")
    /\ QueueUsed < QueueCap
    /\ LET freeSlots == QueueCap - QueueUsed
       IN IF wakeState = "Deferred" /\ mailState = "Deferred" THEN
              IF freeSlots >= 2 THEN
                  /\ wakeState' = "Armed"
                  /\ mailState' = "Armed"
              ELSE
                  /\ wakeState' = "Armed"
                  /\ UNCHANGED mailState
          ELSE IF wakeState = "Deferred" THEN
              /\ wakeState' = "Armed"
              /\ UNCHANGED mailState
          ELSE
              /\ mailState' = "Armed"
              /\ UNCHANGED wakeState
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs >>

\* An armed wake or mail poll completes and releases its queue slot
CompleteOwnPoll(which) ==
    /\ IF which = "Wake" THEN
           /\ wakeState = "Armed"
           /\ wakeState' = "Idle"
           /\ UNCHANGED mailState
       ELSE
           /\ mailState = "Armed"
           /\ mailState' = "Idle"
           /\ UNCHANGED wakeState
    /\ UNCHANGED << slots, active, quarantined, retiredDone, rearmHead, rearmTail,
                    bufState, fdState, fdCounts, kOp, staleQueued, staleRunning,
                    staleCqeBufs >>

\* == Next-State Relation and Fairness ==

KernelFinishSlot(slot) ==
    \E outcome \in {"Ok", "Enobufs", "Err"} :
        \E newFd \in Fds \cup {NoFd} :
            KernelCompleteFinal(slot, outcome, newFd)

Next ==
    \/ \E buf \in FreeBufs : CallerAlloc(buf)
    \/ \E buf \in Bufs : CallerRelease(buf)
    \/ \E fd \in Fds : OwnFd(fd)
    \/ \E fd \in Fds : \E useBatch \in BOOLEAN : CloseFd(fd, useBatch)
    \/ \E fd \in Fds : \E useBatch \in BOOLEAN : CloseParked(fd, useBatch)
    \/ \E fd \in Fds : CompleteBatchClose(fd)
    \/ \E slot \in Slots : \E fd \in Fds : \E buf \in FreeBufs : \E isChained \in BOOLEAN :
           SubmitSend(slot, fd, buf, isChained)
    \/ \E slot \in Slots : \E fd \in Fds : \E buf \in FreeBufs :
           SubmitRecv(slot, fd, buf)
    \/ \E slot \in Slots : \E fd \in Fds : ParkRecv(slot, fd)
    \/ \E slot \in Slots : \E fd \in Fds : \E isChained \in BOOLEAN :
           SubmitRecvMulti(slot, fd, isChained)
    \/ \E slot \in Slots : \E dirFd \in Fds \cup {NoFd} : \E buf \in FreeBufs :
           SubmitOpen(slot, dirFd, buf)
    \/ \E statSlot \in Slots : \E openSlot \in Slots : \E buf \in FreeBufs :
           SubmitStatOpened(statSlot, openSlot, buf)
    \/ \E slot \in Slots : CancelOp(slot)
    \/ \E slot \in Slots : StopOp(slot)
    \/ SubmitQueue
    \/ \E slot \in Slots : \E buf \in RingBufs : KernelEmitMore(slot, buf)
    \/ \E slot \in Slots : KernelFinishSlot(slot)
    \/ \E buf \in RingBufs : KernelStaleEmitMore(buf)
    \/ \E slot \in Slots : HarvestCqe(slot)
    \/ \E buf \in RingBufs : HarvestStaleMore(buf)
    \/ HarvestStaleFinal
    \/ \E slot \in Slots : NextCompletionPopRetired(slot)
    \/ \E buf \in Bufs : NextCompletionPopBuf(buf)
    \/ \E buf \in FreeBufs : RetryRearmRecv(buf)
    \/ RetryRearmMulti
    \/ \E which \in {"Wake", "Mail"} : DeferOwnRearm(which)
    \/ RetryOwnRearms
    \/ \E which \in {"Wake", "Mail"} : CompleteOwnPoll(which)

\* Weak fairness for continuously enabled drains, strong fairness where new submissions compete
Fairness ==
    /\ WF_vars(SubmitQueue)
    /\ \A slot \in Slots : WF_vars(HarvestCqe(slot))
    /\ \A buf \in RingBufs : WF_vars(HarvestStaleMore(buf))
    /\ WF_vars(HarvestStaleFinal)
    /\ \A fd \in Fds : WF_vars(CompleteBatchClose(fd))
    /\ \A slot \in Slots :
           SF_vars(
               /\ slots[slot].state \in {"InFlight", "Quarantined"}
               /\ (slots[slot].state = "Quarantined"
                   \/ slots[slot].kind # "RecvMulti"
                   \/ slots[slot].stopping)
               /\ KernelFinishSlot(slot)
           )
    \* CloseParked needs SF because a new submit can briefly set QueueUsed = QueueCap /\ HasUnsubmitted
    /\ \A fd \in Fds : SF_vars(\E useBatch \in BOOLEAN : CloseParked(fd, useBatch))
    /\ SF_vars(\E buf \in FreeBufs : RetryRearmRecv(buf))
    /\ SF_vars(RetryRearmMulti)
    /\ SF_vars(RetryOwnRearms /\ wakeState' = "Armed")
    /\ SF_vars(RetryOwnRearms /\ mailState' = "Armed")

Spec == Init /\ [][Next]_vars /\ Fairness

\* == Safety Invariants ==

\* Active, quarantined, retiredDone, and free slots partition Slots with active <= MaxLive
SlotPartitionExact ==
    /\ active = Cardinality({slot \in Slots : slots[slot].state \in ActiveStates})
    /\ quarantined = Cardinality({slot \in Slots : slots[slot].state = "Quarantined"})
    /\ retiredDone = Cardinality({slot \in Slots : slots[slot].state = "Retired"})
    /\ active + quarantined + Cardinality({slot \in Slots : slots[slot].state = "Free"})
           = Cardinality(Slots)
    /\ active <= MaxLive
    /\ retiredDone <= active

\* Queue usage never exceeds QueueCap
QueueCapacityRespected ==
    QueueUsed <= QueueCap

\* No buffer is freed or caller-owned while referenced by kernel or unsubmitted SQE
NoBufferUseAfterFree ==
    /\ \A slot \in Slots :
           (kOp[slot].stage # "None" /\ kOp[slot].opBuf # NoBuf) =>
               bufState[kOp[slot].opBuf] = "Kernel"
    /\ \A slot \in Slots :
           (kOp[slot].stage # "None" /\ slots[slot].buf # NoBuf) =>
               bufState[slots[slot].buf] = "Kernel"
    /\ \A slot \in Slots :
           kOp[slot].stage = "CqeMore" =>
               /\ kOp[slot].cqeBuf \in RingBufs
               /\ bufState[kOp[slot].cqeBuf] = "InCqe"
    /\ \A buf \in staleCqeBufs : bufState[buf] = "InCqe"
    /\ \A slot \in Slots :
           (slots[slot].state \in {"InFlight", "WaitingStat", "Quarantined"}
            /\ slots[slot].buf # NoBuf) =>
               bufState[slots[slot].buf] = "Kernel"

\* No descriptor closes while referenced by a live op, chained op, or unsubmitted SQE
NoFdUseAfterFree ==
    /\ \A fd \in Fds :
           fdCounts[fd].chained > 0 => fdState[fd] \in {"Owned", "Parked"}
    /\ \A slot \in Slots :
           (kOp[slot].stage = "Queued" /\ kOp[slot].opFd # NoFd) =>
               fdState[kOp[slot].opFd] \in {"Owned", "Parked", "BatchQueued"}
    /\ \A slot \in Slots :
           (slots[slot].state \in {"InFlight", "WaitingRearm"} /\ slots[slot].fd # NoFd) =>
               fdState[slots[slot].fd] = "Owned"

BufSlotOwners(targetBuf) ==
    {slot \in Slots :
        slots[slot].state \in {"InFlight", "WaitingStat", "Quarantined"}
        /\ slots[slot].buf = targetBuf}

BufCqeOwners(targetBuf) ==
    {slot \in Slots : kOp[slot].stage = "CqeMore" /\ kOp[slot].cqeBuf = targetBuf}

OrphanFdHolders(targetFd) ==
    {slot \in Slots :
        kOp[slot].stage = "CqeFinal"
        /\ kOp[slot].cqeFd = targetFd
        /\ slots[slot].kind = "Open"
        /\ slots[slot].state \in {"InFlight", "Quarantined"}}

\* Every buffer has a unique owner and stays within its pool roles
BufferOwnershipUnique ==
    /\ \A buf \in FreeBufs : bufState[buf] # "InCqe"
    /\ \A buf \in RingBufs : bufState[buf] # "Kernel"
    /\ \A buf \in Bufs :
           /\ (bufState[buf] = "Kernel" =>
                  Cardinality(BufSlotOwners(buf)) = 1
                  /\ BufCqeOwners(buf) = {}
                  /\ buf \notin staleCqeBufs)
           /\ (bufState[buf] = "InCqe" =>
                  BufSlotOwners(buf) = {}
                  /\ (Cardinality(BufCqeOwners(buf))
                      + (IF buf \in staleCqeBufs THEN 1 ELSE 0)) = 1)
           /\ (bufState[buf] \in {"Free", "Caller", "InDone"} =>
                  BufSlotOwners(buf) = {}
                  /\ BufCqeOwners(buf) = {}
                  /\ buf \notin staleCqeBufs)
    /\ staleRunning = 0 => staleCqeBufs = {}

\* Every orphan fd from Open is uniquely held by an unharvested final CQE
OrphanFdTracked ==
    /\ \A fd \in Fds :
           fdState[fd] = "Orphan" => Cardinality(OrphanFdHolders(fd)) = 1
    /\ \A slot \in Slots :
           (kOp[slot].stage = "CqeFinal" /\ kOp[slot].cqeFd # NoFd) =>
               fdState[kOp[slot].cqeFd] = "Orphan"

\* Per-descriptor live and chained counts match active and quarantined slots
FdCountsExact ==
    \A fd \in Fds :
        /\ fdCounts[fd].live =
               Cardinality({slot \in Slots :
                   slots[slot].state \in {"InFlight", "WaitingRearm"}
                   /\ slots[slot].fd = fd})
        /\ fdCounts[fd].chained =
               Cardinality({slot \in Slots :
                   slots[slot].state \in {"InFlight", "Quarantined"}
                   /\ slots[slot].chained
                   /\ slots[slot].fd = fd})

\* Parked, batch-closing, and closed fds hold no conflicting op counts
FdCloseStatesClean ==
    \A fd \in Fds :
        /\ fdState[fd] = "Parked" => fdCounts[fd].live = 0
        /\ fdState[fd] \in {"Closed", "BatchQueued", "BatchRunning"} =>
               fdCounts[fd].live = 0 /\ fdCounts[fd].chained = 0

\* WaitingRearm doubly linked FIFO list is acyclic and exact
RearmListConsistent ==
    LET rearmSet == {slot \in Slots : slots[slot].state = "WaitingRearm"}
    IN /\ (rearmSet = {} => rearmHead = NoSlot /\ rearmTail = NoSlot)
       /\ (rearmSet # {} =>
              /\ rearmHead \in rearmSet
              /\ rearmTail \in rearmSet
              /\ slots[rearmHead].rearmPrev = NoSlot
              /\ slots[rearmTail].rearmNext = NoSlot
              /\ RearmReachable(rearmHead, Cardinality(Slots)) = rearmSet
              /\ \A slot \in rearmSet :
                     /\ (slots[slot].rearmNext # NoSlot =>
                            slots[slot].rearmNext \in rearmSet
                            /\ slots[slots[slot].rearmNext].rearmPrev = slot)
                     /\ (slots[slot].rearmPrev # NoSlot =>
                            slots[slot].rearmPrev \in rearmSet
                            /\ slots[slots[slot].rearmPrev].rearmNext = slot)
                     /\ (slots[slot].rearmNext = NoSlot <=> slot = rearmTail)
                     /\ (slots[slot].rearmPrev = NoSlot <=> slot = rearmHead)
                     /\ slots[slot].kind \in {"Recv", "RecvMulti"}
                     /\ slots[slot].buf = NoBuf
                     /\ ~slots[slot].chained
                     /\ ~slots[slot].stopping
                     /\ kOp[slot].stage = "None")
       /\ \A slot \in Slots \ rearmSet :
              slots[slot].rearmPrev = NoSlot /\ slots[slot].rearmNext = NoSlot

\* Every WaitingStat has a unique InFlight Open parent and vice versa
WaitingStatConsistent ==
    /\ \A statSlot \in Slots :
           slots[statSlot].state = "WaitingStat" =>
               /\ slots[statSlot].kind = "StatOpened"
               /\ slots[statSlot].buf \in FreeBufs
               /\ kOp[statSlot].stage = "None"
               /\ Cardinality({openSlot \in Slots :
                      slots[openSlot].state = "InFlight"
                      /\ slots[openSlot].kind = "Open"
                      /\ slots[openSlot].statAttached
                      /\ slots[openSlot].statChild = statSlot}) = 1
    /\ \A openSlot \in Slots :
           slots[openSlot].statChild # NoSlot =>
               /\ slots[openSlot].state = "InFlight"
               /\ slots[openSlot].kind = "Open"
               /\ slots[openSlot].statAttached
               /\ slots[slots[openSlot].statChild].state = "WaitingStat"

\* Non-blocking driver actions that Io.tick or next_completion can run without waiting
NonBlockingDriverWork ==
    \/ (\E slot \in Slots : ENABLED NextCompletionPopRetired(slot))
    \/ (\E buf \in Bufs : ENABLED NextCompletionPopBuf(buf))
    \/ ENABLED RetryOwnRearms
    \/ (\E fd \in Fds : \E useBatch \in BOOLEAN : ENABLED CloseParked(fd, useBatch))
    \/ (\E buf \in FreeBufs : ENABLED RetryRearmRecv(buf))
    \/ ENABLED RetryRearmMulti
    \/ ENABLED SubmitQueue
    \/ (\E slot \in Slots : ENABLED HarvestCqe(slot))
    \/ (\E buf \in RingBufs : ENABLED HarvestStaleMore(buf))

\* Io.pending matches whether any non-blocking driver action is enabled (no missed wakeups or spins)
PendingCapturesReadyWork ==
    DriverPending <=> NonBlockingDriverWork

\* == Liveness Properties ==

\* Every Quarantined slot eventually returns to Free once its final CQE completes
QuarantineEventuallyDrains ==
    \A slot \in Slots :
        (slots[slot].state = "Quarantined") ~> (slots[slot].state = "Free")

\* Every parked or batched descriptor eventually reaches Closed
ParkedClosesEventuallyFinish ==
    \A fd \in Fds :
        (fdState[fd] \in {"Parked", "BatchQueued", "BatchRunning"})
            ~> (fdState[fd] = "Closed")

\* Every WaitingRearm Recv slot eventually unparks once free buffers and queue room are ready
WaitingRearmRecvProgresses ==
    ([]<>(HasFreeBuf /\ QueueUsed < QueueCap
          /\ wakeState # "Deferred" /\ mailState # "Deferred")) =>
        \A slot \in Slots :
            (slots[slot].state = "WaitingRearm" /\ slots[slot].kind = "Recv")
                ~> (slots[slot].state # "WaitingRearm")

\* Every WaitingRearm RecvMulti slot eventually unparks once ring buffers and queue room are ready
WaitingRearmMultiProgresses ==
    ([]<>(HasRingBuf /\ QueueUsed < QueueCap
          /\ wakeState # "Deferred" /\ mailState # "Deferred")) =>
        \A slot \in Slots :
            (slots[slot].state = "WaitingRearm" /\ slots[slot].kind = "RecvMulti")
                ~> (slots[slot].state # "WaitingRearm")

\* Deferred wake and mail rearms clear once queue room reaches their priority
DeferredOwnRearmsEventuallyClear ==
    /\ (([]<>(QueueUsed < QueueCap)) =>
            (wakeState = "Deferred" ~> wakeState # "Deferred"))
    /\ (([]<>(QueueUsed < QueueCap
              /\ (wakeState # "Deferred" \/ QueueUsed + 1 < QueueCap))) =>
            (mailState = "Deferred" ~> mailState # "Deferred"))

\* Every WaitingStat eventually resolves once its parent Open finishes or cancels
WaitingStatEventuallyResolves ==
    \A slot \in Slots :
        (slots[slot].state = "WaitingStat") ~> (slots[slot].state # "WaitingStat")

\* == Theorems ==

THEOREM Spec => []TypeOk
THEOREM Spec => []SlotPartitionExact
THEOREM Spec => []QueueCapacityRespected
THEOREM Spec => []NoBufferUseAfterFree
THEOREM Spec => []NoFdUseAfterFree
THEOREM Spec => []BufferOwnershipUnique
THEOREM Spec => []OrphanFdTracked
THEOREM Spec => []FdCountsExact
THEOREM Spec => []FdCloseStatesClean
THEOREM Spec => []RearmListConsistent
THEOREM Spec => []WaitingStatConsistent
THEOREM Spec => []PendingCapturesReadyWork
THEOREM Spec => QuarantineEventuallyDrains
THEOREM Spec => ParkedClosesEventuallyFinish
THEOREM Spec => WaitingRearmRecvProgresses
THEOREM Spec => WaitingRearmMultiProgresses
THEOREM Spec => DeferredOwnRearmsEventuallyClear
THEOREM Spec => WaitingStatEventuallyResolves
=============================================================================
