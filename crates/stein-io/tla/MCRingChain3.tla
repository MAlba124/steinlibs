---------------------------- MODULE MCRingChain3 ----------------------------
EXTENDS RingChain, TLC

Symmetry == Permutations(Slots)

\* Bound orthogonal multiplicities for fast 3-slot safety BFS while preserving full-SQ
\* PushOp overflow and split-chain stale waitNext races, and with SqCap = 3 chains of three
StateConstraint ==
    /\ Len(cq) <= 2
    /\ \A slot \in Slots : slots[slot].opKind \in {"None", "Normal", "Close"}
    /\ Cardinality({slot \in Slots : slots[slot].apart}) <= 1
    /\ Cardinality({slot \in Slots : slots[slot].opKind = "Close"}) <= 1
    /\ Cardinality({slot \in Slots : slots[slot].cancel}) <= 1
=============================================================================
