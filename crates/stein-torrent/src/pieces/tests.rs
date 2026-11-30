#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::vec::Vec;

fn none(_: u32, _: u32) -> bool {
    false
}

struct Store {
    have: Vec<u8>,
    wanted: Vec<u8>,
    state: Vec<PieceState>,
    avail: Vec<u16>,
    active: Vec<Active>,
}

fn store(count: u32, slots: usize) -> Store {
    Store {
        have: std::vec![0; bits::len_for(count)],
        wanted: std::vec![0; bits::len_for(count)],
        state: std::vec![PieceState::Missing; count as usize],
        avail: std::vec![0; count as usize],
        active: std::vec![Active::EMPTY; slots],
    }
}

fn pieces<'a>(s: &'a mut Store, count: u32, piece_len: u32, total: u64) -> Pieces<'a> {
    Pieces::new(
        count,
        piece_len,
        total,
        &mut s.have,
        &mut s.wanted,
        &mut s.state,
        &mut s.avail,
        &mut s.active,
    )
    .unwrap()
}

#[test]
fn sizes() {
    let mut s = store(3, 2);
    let p = pieces(&mut s, 3, 2 * BLOCK, 5 * BLOCK as u64 - 100);
    assert_eq!(p.blocks_in(0), 2);
    assert_eq!(p.blocks_in(2), 1);
    assert_eq!(p.block_len(0, 1), BLOCK);
    assert_eq!(p.block_len(2, 0), BLOCK - 100);
    assert_eq!(p.block_len(2, 1), 0);
    assert_eq!(p.block_len(9, 0), 0);
}

#[test]
fn rarest_first_then_active_first() {
    let mut s = store(4, 4);
    let mut p = pieces(&mut s, 4, 2 * BLOCK, 8 * BLOCK as u64);
    // Two peers have everything, a third has only piece 2.
    let all = [0xf0u8];
    p.avail_add(&all);
    p.avail_add(&all);
    p.avail_add(&[0x20]);
    // Piece 2 is the most common, so 0 goes first for a peer with all.
    let a = p.pick(&all, none).unwrap();
    assert_eq!((a.piece, a.block, a.duplicate), (0, 0, false));
    // The other block of the active piece before a new piece.
    let b = p.pick(&all, none).unwrap();
    assert_eq!((b.piece, b.block), (0, 1));
    let c = p.pick(&all, none).unwrap();
    assert_eq!(c.piece, 1);
    // A peer with only piece 2 starts it even though it is common.
    let d = p.pick(&[0x20], none).unwrap();
    assert_eq!((d.piece, d.block), (2, 0));
    assert_eq!(p.slot_of(2), Some(d.slot));
    assert!(!p.endgame());
}

#[test]
fn receive_verify_release() {
    let mut s = store(2, 1);
    let mut p = pieces(&mut s, 2, BLOCK, 2 * BLOCK as u64);
    let all = [0xc0u8];
    let a = p.pick(&all, none).unwrap();
    // One slot, so the second piece cannot start yet, and the same peer is
    // not asked twice.
    let mine = |piece: u32, block: u32| (piece, block) == (a.piece, 0);
    assert!(p.pick(&all, mine).is_none());
    // A second peer gets a duplicate rather than nothing.
    assert!(p.pick(&all, none).unwrap().duplicate);
    let r = p.receive(a.piece, 0).unwrap();
    assert_eq!(
        r,
        Received {
            slot: 0,
            first: true,
            complete: true
        }
    );
    // Complete, so a late duplicate is nothing, and the slot waits for
    // its verdict rather than being picked from or freed.
    assert_eq!(p.slot(0).map(|s| s.state), Some(SlotState::Complete));
    assert!(p.receive(a.piece, 0).is_none());
    assert!(p.pick(&all, none).is_none());
    p.verified(0, true);
    assert!(p.has(a.piece));
    assert_eq!(p.have_count(), 1);
    // Done slots hold their bytes until released.
    assert!(p.pick(&all, none).is_none());
    p.release(0);
    let b = p.pick(&all, none).unwrap();
    assert_eq!(b.piece, 1);
    p.receive(1, 0);
    p.verified(b.slot, false);
    assert!(!p.has(1));
    assert!(!p.is_complete());
    // Back to missing, so it is picked again.
    let c = p.pick(&all, none).unwrap();
    assert_eq!(c.piece, 1);
    p.receive(1, 0);
    p.verified(c.slot, true);
    assert!(p.is_complete());
    assert!(!p.endgame());
}

#[test]
fn unrequest_and_endgame() {
    let mut s = store(1, 1);
    let mut p = pieces(&mut s, 1, 2 * BLOCK, 2 * BLOCK as u64);
    let all = [0x80u8];
    let a = p.pick(&all, none).unwrap();
    let b = p.pick(&all, none).unwrap();
    assert_eq!((a.block, b.block), (0, 1));
    // Everything is requested and nothing is missing: endgame.
    assert!(p.endgame());
    // The same peer is not asked twice for its own outstanding blocks.
    assert!(
        p.pick(&all, |p, b| [(0, 0), (0, 1)].contains(&(p, b)))
            .is_none()
    );
    // Another peer is.
    let e = p.pick(&all, none).unwrap();
    assert!(e.duplicate);
    assert_eq!(e.block, 0);
    // A timed out request frees the block for a normal pick.
    p.unrequest(0, 1);
    let c = p.pick(&all, |p, b| (p, b) == (0, 0)).unwrap();
    assert_eq!((c.block, c.duplicate), (1, false));
    // A received block cannot be unrequested.
    p.receive(0, 1);
    p.unrequest(0, 1);
    assert!(p.pick(&all, |p, b| (p, b) == (0, 0)).is_none());
}

#[test]
fn seeding_and_availability() {
    let mut s = store(3, 1);
    let mut p = pieces(&mut s, 3, BLOCK, 3 * BLOCK as u64);
    p.set_have(0);
    p.set_have(0);
    assert_eq!(p.have_count(), 1);
    assert_eq!(p.have(), &[0x80]);
    p.avail_add(&[0xe0]);
    p.avail_inc(1);
    assert_eq!((p.avail(0), p.avail(1), p.avail(2)), (1, 2, 1));
    p.avail_sub(&[0xe0]);
    assert_eq!((p.avail(0), p.avail(1), p.avail(2)), (0, 1, 0));
    // A have piece is never picked.
    let a = p.pick(&[0xe0], none).unwrap();
    assert_ne!(a.piece, 0);
}

#[test]
fn storage_checks() {
    let mut s = store(3, 1);
    s.avail.pop();
    let e = Pieces::new(
        3,
        BLOCK,
        3 * BLOCK as u64,
        &mut s.have,
        &mut s.wanted,
        &mut s.state,
        &mut s.avail,
        &mut s.active,
    )
    .err()
    .unwrap();
    assert!(matches!(
        e,
        PiecesError::Length {
            column: "avail",
            ..
        }
    ));
    let mut s = store(1, 1);
    let e = Pieces::new(
        1,
        (MAX_BLOCKS as u32 + 1) * BLOCK,
        1,
        &mut s.have,
        &mut s.wanted,
        &mut s.state,
        &mut s.avail,
        &mut s.active,
    )
    .err()
    .unwrap();
    assert_eq!(e, PiecesError::PieceTooLarge);
}

#[test]
fn unwanted_pieces_are_never_started_and_do_not_count() {
    let mut s = store(4, 4);
    let mut p = pieces(&mut s, 4, BLOCK, 4 * BLOCK as u64);
    let all = [0xf0u8];
    p.avail_add(&all);
    p.set_wanted(0, false);
    p.set_wanted(2, false);
    assert_eq!(p.want_count(), 2);
    // Pieces 1 and 3 only, whatever the rarity says.
    let a = p.pick(&all, none).unwrap();
    let b = p.pick(&all, none).unwrap();
    assert_eq!((a.piece, b.piece), (1, 3));
    assert!(p.endgame(), "nothing wanted is untouched");
    for pick in [a, b] {
        let r = p.receive(pick.piece, 0).unwrap();
        assert!(r.complete);
        p.verified(r.slot, true);
    }
    assert!(p.is_complete(), "complete means every wanted piece");
    assert_eq!(p.have_count(), 2);
}

#[test]
fn wanting_again_adjusts_every_count() {
    let mut s = store(3, 2);
    let mut p = pieces(&mut s, 3, BLOCK, 3 * BLOCK as u64);
    p.set_have(0);
    p.set_wanted(0, false);
    p.set_wanted(1, false);
    // Unwanting twice is once.
    p.set_wanted(1, false);
    assert_eq!((p.want_count(), p.want_have()), (1, 0));
    assert!(!p.wants_any(&[0xc0]), "they have 0 and 1, neither wanted");
    assert!(p.wants_any(&[0x20]));
    p.set_wanted(0, true);
    p.set_wanted(1, true);
    assert_eq!((p.want_count(), p.want_have()), (3, 1));
    assert!(p.wants_any(&[0x40]));
    // A piece had while unwanted counts once wanted.
    p.set_wanted(2, false);
    p.set_have(2);
    assert_eq!(p.want_have(), 1);
    p.set_wanted(2, true);
    assert_eq!(p.want_have(), 2);
    assert!(!p.is_complete());
    // The one missing wanted piece is still pickable.
    assert_eq!(p.pick(&[0xe0], none).unwrap().piece, 1);
}

#[test]
fn a_failed_unwanted_piece_is_not_missing_work() {
    let mut s = store(2, 2);
    let mut p = pieces(&mut s, 2, BLOCK, 2 * BLOCK as u64);
    let a = p.pick(&[0xc0], none).unwrap();
    p.set_wanted(a.piece, false);
    let r = p.receive(a.piece, 0).unwrap();
    p.verified(r.slot, false);
    // Only the other piece is left to start.
    let b = p.pick(&[0xc0], none).unwrap();
    assert_ne!(b.piece, a.piece);
    assert!(p.pick(&[0xc0], none).is_none_or(|x| x.duplicate));
}
