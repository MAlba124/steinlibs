-------------------- MODULE MCDriverLifecycleQuarantine --------------------
EXTENDS DriverLifecycle

\* Exhaustive 2-slot, MaxLive=1 quarantine headroom safety and liveness model
CONSTANTS
    Slot1, Slot2,
    FreeBuf1,
    RingBuf1,
    Fd1

MCSlots == {Slot1, Slot2}
MCMaxLive == 1
MCQueueCap == 2
MCFreeBufs == {FreeBuf1}
MCRingBufs == {RingBuf1}
MCFds == {Fd1}
MCEnableOwnPolls == TRUE

\* Symmetry-representative slot liveness (Slot1 and Slot2 are identical in Init and Next)
MCQuarantineEventuallyDrains ==
    (slots[Slot1].state = "Quarantined") ~> (slots[Slot1].state = "Free")

MCWaitingRearmRecvProgresses ==
    ([]<>(HasFreeBuf /\ QueueUsed < QueueCap
          /\ wakeState # "Deferred" /\ mailState # "Deferred")) =>
        ((slots[Slot1].state = "WaitingRearm" /\ slots[Slot1].kind = "Recv")
            ~> (slots[Slot1].state # "WaitingRearm"))

MCWaitingRearmMultiProgresses ==
    ([]<>(HasRingBuf /\ QueueUsed < QueueCap
          /\ wakeState # "Deferred" /\ mailState # "Deferred")) =>
        ((slots[Slot1].state = "WaitingRearm" /\ slots[Slot1].kind = "RecvMulti")
            ~> (slots[Slot1].state # "WaitingRearm"))
=============================================================================
