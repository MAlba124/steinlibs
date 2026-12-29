----------------------- MODULE MCDriverLifecycleOpen -----------------------
EXTENDS DriverLifecycle

\* Exhaustive 2-slot, 2-free-buf, 0-ring-buf, 2-fd safety and liveness model
\* Covers chained Open(dirFd) -> newFd, orphan fd reap, and WaitingStat liveness
CONSTANTS
    Slot1, Slot2,
    FreeBuf1, FreeBuf2,
    Fd1, Fd2

MCSlots == {Slot1, Slot2}
MCMaxLive == 2
MCQueueCap == 2
MCFreeBufs == {FreeBuf1, FreeBuf2}
MCRingBufs == {}
MCFds == {Fd1, Fd2}
MCEnableOwnPolls == FALSE

\* Symmetry-representative slot and fd liveness (slots and fds are symmetric in Init and Next)
MCQuarantineEventuallyDrains ==
    (slots[Slot1].state = "Quarantined") ~> (slots[Slot1].state = "Free")

MCParkedClosesEventuallyFinish ==
    (fdState[Fd1] \in {"Parked", "BatchQueued", "BatchRunning"})
        ~> (fdState[Fd1] = "Closed")

MCWaitingRearmRecvProgresses ==
    ([]<>(HasFreeBuf /\ QueueUsed < QueueCap)) =>
        ((slots[Slot1].state = "WaitingRearm" /\ slots[Slot1].kind = "Recv")
            ~> (slots[Slot1].state # "WaitingRearm"))

MCWaitingStatEventuallyResolves ==
    (slots[Slot1].state = "WaitingStat") ~> (slots[Slot1].state # "WaitingStat")
=============================================================================
