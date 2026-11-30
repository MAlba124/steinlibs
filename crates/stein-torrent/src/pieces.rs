//! Piece state and the picker.
//!
//! Three columns per piece: a have bit, a state byte and an availability
//! count. Pieces being downloaded get a slot in a small active table that
//! tracks their blocks, so memory is bounded by pieces in flight rather than
//! pieces in the torrent.
//!
//! Picking is rarest first: a peer is asked for blocks of pieces already in
//! flight before a new piece is started, and a new piece is the least
//! available one that peer has. A peer with nothing fresh to ask for, either
//! because every piece is had or in flight (endgame) or because every slot
//! is taken, is given a block already outstanding to someone else rather
//! than left idle, and the first copy back cancels the rest.
//!
//! A fourth column says which pieces are wanted. Unwanted pieces are never
//! started, count toward neither interest nor completion, and are kept if
//! they arrive anyway. Complete means every wanted piece is had.

use crate::BLOCK;
use crate::bits;
use crate::metainfo::piece_size;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PieceState {
    #[default]
    Missing,
    /// In the active table.
    Active,
    Have,
}

/// Blocks per piece the active table tracks: 32 MiB pieces of 16 KiB blocks.
pub const MAX_BLOCKS: usize = 2048;
const WORDS: usize = MAX_BLOCKS / 64;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SlotState {
    #[default]
    Free,
    Filling,
    /// Every block landed, the hash not yet checked. Nothing touches the
    /// bytes until [`Pieces::verified`], so a hasher may read them.
    Complete,
    /// Verified, bytes waiting for the caller to store.
    Done,
}

#[derive(Clone, Copy, Debug)]
pub struct Active {
    pub state: SlotState,
    pub piece: u32,
    pub blocks: u16,
    pub received_count: u16,
    pub requested: [u64; WORDS],
    pub received: [u64; WORDS],
}

impl Active {
    pub const EMPTY: Active = Active {
        state: SlotState::Free,
        piece: 0,
        blocks: 0,
        received_count: 0,
        requested: [0; WORDS],
        received: [0; WORDS],
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    pub piece: u32,
    pub block: u32,
    pub slot: u32,
    /// A duplicate of a request already out to another peer.
    pub duplicate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    pub slot: u32,
    /// The first copy of this block, so its bytes are wanted.
    pub first: bool,
    /// Every block of the piece is in.
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiecesError {
    /// A column's length does not match the piece count.
    Length {
        column: &'static str,
        want: usize,
        got: usize,
    },
    /// The piece length needs more blocks than a slot tracks.
    PieceTooLarge,
}

pub struct Pieces<'a> {
    count: u32,
    piece_len: u32,
    total: u64,
    have: &'a mut [u8],
    wanted: &'a mut [u8],
    state: &'a mut [PieceState],
    avail: &'a mut [u16],
    active: &'a mut [Active],
    have_count: u32,
    /// Wanted pieces, and how many of them are had.
    want_count: u32,
    want_have: u32,
    /// Wanted pieces neither had nor active.
    missing_count: u32,
}

impl<'a> Pieces<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        count: u32,
        piece_len: u32,
        total: u64,
        have: &'a mut [u8],
        wanted: &'a mut [u8],
        state: &'a mut [PieceState],
        avail: &'a mut [u16],
        active: &'a mut [Active],
    ) -> Result<Pieces<'a>, PiecesError> {
        let check = |column, want, got| {
            if want == got {
                Ok(())
            } else {
                Err(PiecesError::Length { column, want, got })
            }
        };
        check("have", bits::len_for(count), have.len())?;
        check("wanted", bits::len_for(count), wanted.len())?;
        check("state", count as usize, state.len())?;
        check("avail", count as usize, avail.len())?;
        if (piece_len as usize).div_ceil(BLOCK as usize) > MAX_BLOCKS {
            return Err(PiecesError::PieceTooLarge);
        }
        have.fill(0);
        wanted.fill(0);
        for i in 0..count {
            bits::set(wanted, i);
        }
        state.fill(PieceState::Missing);
        avail.fill(0);
        active.fill(Active::EMPTY);
        Ok(Pieces {
            count,
            piece_len,
            total,
            have,
            wanted,
            state,
            avail,
            active,
            have_count: 0,
            want_count: count,
            want_have: 0,
            missing_count: count,
        })
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn piece_len(&self) -> u32 {
        self.piece_len
    }

    pub fn have(&self) -> &[u8] {
        self.have
    }

    pub fn have_count(&self) -> u32 {
        self.have_count
    }

    pub fn wanted(&self) -> &[u8] {
        self.wanted
    }

    pub fn want_count(&self) -> u32 {
        self.want_count
    }

    pub fn want_have(&self) -> u32 {
        self.want_have
    }

    /// Every wanted piece is had.
    pub fn is_complete(&self) -> bool {
        self.want_have == self.want_count
    }

    #[inline]
    pub fn is_wanted(&self, piece: u32) -> bool {
        bits::get(self.wanted, piece)
    }

    /// Whether a peer with `theirs` has a wanted piece we lack, which is
    /// what interest means.
    pub fn wants_any(&self, theirs: &[u8]) -> bool {
        theirs
            .iter()
            .zip(self.wanted.iter())
            .zip(self.have.iter())
            .any(|((t, w), h)| t & w & !h != 0)
    }

    /// Want a piece or stop wanting it. One in flight finishes either way.
    pub fn set_wanted(&mut self, piece: u32, want: bool) {
        let Some(s) = self.state.get(piece as usize).copied() else {
            return;
        };
        if self.is_wanted(piece) == want {
            return;
        }
        let step = |n: &mut u32| match want {
            true => *n += 1,
            false => *n -= 1,
        };
        match want {
            true => bits::set(self.wanted, piece),
            false => bits::clear(self.wanted, piece),
        }
        step(&mut self.want_count);
        match s {
            PieceState::Have => step(&mut self.want_have),
            PieceState::Missing => step(&mut self.missing_count),
            PieceState::Active => (),
        }
    }

    /// No piece is still untouched, so outstanding blocks may be asked for
    /// twice.
    pub fn endgame(&self) -> bool {
        self.missing_count == 0 && !self.is_complete()
    }

    #[inline]
    pub fn has(&self, piece: u32) -> bool {
        bits::get(self.have, piece)
    }

    pub fn piece_size(&self, piece: u32) -> u32 {
        piece_size(self.total, self.piece_len, piece)
    }

    pub fn blocks_in(&self, piece: u32) -> u32 {
        self.piece_size(piece).div_ceil(BLOCK)
    }

    /// Bytes in block `block` of `piece`, zero past the end.
    pub fn block_len(&self, piece: u32, block: u32) -> u32 {
        let size = self.piece_size(piece);
        size.saturating_sub(block * BLOCK).min(BLOCK)
    }

    pub fn avail(&self, piece: u32) -> u16 {
        self.avail.get(piece as usize).copied().unwrap_or(0)
    }

    /// Declare a piece present, for seeding what is already on disk.
    pub fn set_have(&mut self, piece: u32) {
        let Some(s) = self.state.get(piece as usize).copied() else {
            return;
        };
        if s == PieceState::Have {
            return;
        }
        let wanted = self.is_wanted(piece);
        if s == PieceState::Missing && wanted {
            self.missing_count -= 1;
        }
        // A slot being hashed stays until its verdict, which frees it.
        if let Some(slot) = self.slot_of(piece)
            && self.active[slot as usize].state != SlotState::Complete
        {
            self.active[slot as usize] = Active::EMPTY;
        }
        self.state[piece as usize] = PieceState::Have;
        bits::set(self.have, piece);
        self.have_count += 1;
        self.want_have += u32::from(wanted);
    }

    /// A peer announced a whole bitfield.
    pub fn avail_add(&mut self, theirs: &[u8]) {
        for (i, a) in self.avail.iter_mut().enumerate() {
            *a = a.saturating_add(u16::from(bits::get(theirs, i as u32)));
        }
    }

    pub fn avail_sub(&mut self, theirs: &[u8]) {
        for (i, a) in self.avail.iter_mut().enumerate() {
            *a = a.saturating_sub(u16::from(bits::get(theirs, i as u32)));
        }
    }

    pub fn avail_inc(&mut self, piece: u32) {
        if let Some(a) = self.avail.get_mut(piece as usize) {
            *a = a.saturating_add(1);
        }
    }

    pub fn slot_of(&self, piece: u32) -> Option<u32> {
        self.active
            .iter()
            .position(|a| a.state != SlotState::Free && a.piece == piece)
            .map(|i| i as u32)
    }

    pub fn slot(&self, slot: u32) -> Option<&Active> {
        self.active.get(slot as usize)
    }

    /// The next block to ask a peer with `theirs` for. `mine` says whether
    /// that peer already has a block in flight, so endgame never doubles
    /// up on one connection.
    pub fn pick(&mut self, theirs: &[u8], mine: impl Fn(u32, u32) -> bool) -> Option<Pick> {
        if let Some(p) = self.pick_active(theirs) {
            return Some(p);
        }
        if let Some(p) = self.pick_new(theirs) {
            return Some(p);
        }
        self.pick_duplicate(theirs, &mine)
    }

    fn pick_active(&mut self, theirs: &[u8]) -> Option<Pick> {
        for (slot, a) in self.active.iter_mut().enumerate() {
            if a.state != SlotState::Filling || !bits::get(theirs, a.piece) {
                continue;
            }
            let Some(block) = first_clear(&a.requested, a.blocks) else {
                continue;
            };
            word_set(&mut a.requested, block);
            return Some(Pick {
                piece: a.piece,
                block,
                slot: slot as u32,
                duplicate: false,
            });
        }
        None
    }

    /// The rarest missing piece the peer has, moved into a free slot.
    fn pick_new(&mut self, theirs: &[u8]) -> Option<Pick> {
        if self.missing_count == 0 {
            return None;
        }
        let slot = self
            .active
            .iter()
            .position(|a| a.state == SlotState::Free)?;
        let mut best: Option<(u32, u16)> = None;
        for (i, s) in self.state.iter().enumerate() {
            let i = i as u32;
            if *s != PieceState::Missing || !bits::get(theirs, i) || !bits::get(self.wanted, i) {
                continue;
            }
            let a = self.avail[i as usize];
            if best.is_none_or(|(_, b)| a < b) {
                best = Some((i, a));
            }
        }
        let (piece, _) = best?;
        self.state[piece as usize] = PieceState::Active;
        self.missing_count -= 1;
        let blocks = self.blocks_in(piece) as u16;
        let a = &mut self.active[slot];
        *a = Active::EMPTY;
        a.state = SlotState::Filling;
        a.piece = piece;
        a.blocks = blocks;
        word_set(&mut a.requested, 0);
        Some(Pick {
            piece,
            block: 0,
            slot: slot as u32,
            duplicate: false,
        })
    }

    /// A block out to another peer and not yet back. Only when nothing fresh
    /// is available, so the cost is one wasted block per stalled request
    /// rather than an idle connection.
    fn pick_duplicate(&mut self, theirs: &[u8], mine: &dyn Fn(u32, u32) -> bool) -> Option<Pick> {
        for (slot, a) in self.active.iter().enumerate() {
            if a.state != SlotState::Filling || !bits::get(theirs, a.piece) {
                continue;
            }
            let outstanding = (0..u32::from(a.blocks)).find(|&b| {
                word_get(&a.requested, b) && !word_get(&a.received, b) && !mine(a.piece, b)
            });
            if let Some(block) = outstanding {
                return Some(Pick {
                    piece: a.piece,
                    block,
                    slot: slot as u32,
                    duplicate: true,
                });
            }
        }
        None
    }

    /// A request was dropped, so the block can be picked again.
    pub fn unrequest(&mut self, piece: u32, block: u32) {
        let Some(slot) = self.slot_of(piece) else {
            return;
        };
        let a = &mut self.active[slot as usize];
        if !word_get(&a.received, block) {
            word_clear(&mut a.requested, block);
        }
    }

    /// A block arrived.
    pub fn receive(&mut self, piece: u32, block: u32) -> Option<Received> {
        let slot = self.slot_of(piece)?;
        let a = &mut self.active[slot as usize];
        if a.state != SlotState::Filling || block >= u32::from(a.blocks) {
            return None;
        }
        if word_get(&a.received, block) {
            return Some(Received {
                slot,
                first: false,
                complete: false,
            });
        }
        word_set(&mut a.received, block);
        word_set(&mut a.requested, block);
        a.received_count += 1;
        let complete = a.received_count == a.blocks;
        if complete {
            a.state = SlotState::Complete;
        }
        Some(Received {
            slot,
            first: true,
            complete,
        })
    }

    /// The hash check's verdict on a complete slot. Good goes to have and
    /// waits for [`Pieces::release`]; bad goes back to missing at once. A
    /// piece declared had meanwhile just frees the slot.
    pub fn verified(&mut self, slot: u32, ok: bool) {
        let Some(a) = self.active.get_mut(slot as usize) else {
            return;
        };
        if a.state != SlotState::Complete {
            return;
        }
        let piece = a.piece;
        if self.state[piece as usize] == PieceState::Have {
            *a = Active::EMPTY;
            return;
        }
        let wanted = u32::from(bits::get(self.wanted, piece));
        if ok {
            a.state = SlotState::Done;
            self.state[piece as usize] = PieceState::Have;
            bits::set(self.have, piece);
            self.have_count += 1;
            self.want_have += wanted;
        } else {
            *a = Active::EMPTY;
            self.state[piece as usize] = PieceState::Missing;
            self.missing_count += wanted;
        }
    }

    /// The caller has the bytes of a done slot, so it can be reused.
    pub fn release(&mut self, slot: u32) {
        if let Some(a) = self.active.get_mut(slot as usize)
            && a.state == SlotState::Done
        {
            *a = Active::EMPTY;
        }
    }
}

#[inline]
fn word_get(words: &[u64; WORDS], i: u32) -> bool {
    words[i as usize / 64] & (1 << (i % 64)) != 0
}

#[inline]
fn word_set(words: &mut [u64; WORDS], i: u32) {
    words[i as usize / 64] |= 1 << (i % 64);
}

#[inline]
fn word_clear(words: &mut [u64; WORDS], i: u32) {
    words[i as usize / 64] &= !(1 << (i % 64));
}

fn first_clear(words: &[u64; WORDS], n: u16) -> Option<u32> {
    (0..u32::from(n)).find(|&b| !word_get(words, b))
}

#[cfg(test)]
mod tests;
