---------------------------- MODULE MCRingChain3 ----------------------------
EXTENDS RingChain, TLC

Symmetry == Permutations(Slots)

\* Bound orthogonal multiplicities for fast 3-slot safety BFS while preserving
\* 3-slot chains, full-SQ PushOp overflow, and split-chain stale waitNext races
StateConstraint ==
    /\ Len(cq) <= 2
    /\ \A slot \in Slots : slots[slot].opKind \in {"None", "Normal", "Close"}
    /\ Cardinality({slot \in Slots : slots[slot].apart}) <= 1
    /\ Cardinality({slot \in Slots : slots[slot].opKind = "Close"}) <= 1
    /\ Cardinality({slot \in Slots : slots[slot].cancel}) <= 1
=============================================================================
