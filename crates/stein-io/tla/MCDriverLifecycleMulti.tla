----------------------- MODULE MCDriverLifecycleMulti -----------------------
EXTENDS DriverLifecycle, TLC

\* Model values for 3-slot, MaxLive=3, 1-free-buf, 1-ring-buf, 2-fd safety verification
CONSTANTS
    Slot1, Slot2, Slot3,
    FreeBuf1,
    RingBuf1,
    Fd1, Fd2

MCSlots == {Slot1, Slot2, Slot3}
MCMaxLive == 3
MCQueueCap == 2
MCFreeBufs == {FreeBuf1}
MCRingBufs == {RingBuf1}
MCFds == {Fd1, Fd2}
MCEnableOwnPolls == TRUE

Symmetry == Permutations(MCSlots) \cup Permutations(MCFds)
=============================================================================
