//! Bytes from a peer, applied to the swarm.

use super::peer::Msg;
use super::{
    Budget, Config, EVENTS_PER_MESSAGE, Event, Millis, Peer, PeerId, PeerState, Reason, Ring,
    Swarm, SwarmError,
};
use crate::BLOCK;
use crate::bits;
use crate::pieces::Pieces;
use crate::wire::{self, MAX_REQUEST, Message};

/// The swarm minus the peer table, so a handler can hold `&mut Peer` and
/// the rest of the swarm at once.
struct Parts<'s, 'a> {
    pieces: &'s mut Pieces<'a>,
    budget: &'s mut Budget,
    piece_bytes: &'s mut [u8],
    events: &'s mut Ring<'a>,
    info: &'a [u8],
    cfg: &'s Config,
    now: Millis,
    id: PeerId,
}

/// Work a message leaves for the whole peer table, done once the borrow of
/// one peer is over.
#[derive(Clone, Copy, Default)]
struct After {
    /// A piece verified, to announce.
    have: Option<u32>,
    /// A block arrived, to cancel wherever else it is outstanding.
    cancel: Option<(u32, u32)>,
    rechoke: bool,
    /// A piece verified or failed, so blocks or a slot came free for
    /// everyone.
    refill: bool,
}

impl<'a> Swarm<'a> {
    /// Bytes read from a peer's socket. Returns how many were consumed;
    /// the caller keeps the rest for the next call. Consumption stops early
    /// when the event ring is nearly full, so drain events and call again.
    /// A protocol error raises [`Event::Disconnect`] and the peer is gone.
    pub fn handle_input(
        &mut self,
        id: PeerId,
        now: Millis,
        bytes: &[u8],
    ) -> Result<usize, SwarmError> {
        if !self.peers.contains(id) {
            return Err(SwarmError::UnknownPeer);
        }
        self.clock = now;
        let mut at = 0;
        while self.events.free() >= EVENTS_PER_MESSAGE {
            let Some(peer) = self.peers.get(id) else {
                break;
            };
            let rest = &bytes[at..];
            let n = match peer.state {
                PeerState::Handshaking => self.on_handshake(id, now, rest),
                PeerState::Active => self.on_bytes(id, now, rest),
            };
            if n == 0 {
                break;
            }
            at += n;
        }
        Ok(at)
    }

    fn on_handshake(&mut self, id: PeerId, now: Millis, bytes: &[u8]) -> usize {
        let h = match wire::decode_handshake(bytes) {
            Ok(Some(h)) => h,
            Ok(None) => return 0,
            Err(_) => {
                self.disconnect(id, Reason::BadHandshake);
                return 0;
            }
        };
        if h.info_hash != self.torrent.info_hash {
            self.disconnect(id, Reason::WrongTorrent);
            return 0;
        }
        if h.peer_id == self.cfg.peer_id {
            self.disconnect(id, Reason::Ourselves);
            return 0;
        }
        let seeding = self.pieces.have_count() > 0;
        let Some(peer) = self.peers.get_mut(id) else {
            return 0;
        };
        peer.peer_id = h.peer_id;
        peer.state = PeerState::Active;
        peer.last_rx = now;
        peer.extensions =
            h.reserved[crate::extension::RESERVED_BYTE] & crate::extension::RESERVED_BIT != 0;
        if !peer.outgoing {
            peer.push(Msg::Handshake);
        }
        if peer.extensions {
            peer.push(Msg::ExtHandshake);
        }
        if seeding {
            peer.push(Msg::Bitfield);
        }
        self.events.push(Event::Connected { peer: id });
        wire::HANDSHAKE_LEN
    }

    fn on_bytes(&mut self, id: PeerId, now: Millis, bytes: &[u8]) -> usize {
        let (msg, n) = match wire::decode(bytes) {
            Ok(Some(m)) => m,
            Ok(None) => return 0,
            Err(e) => {
                self.disconnect(id, Reason::Protocol(e));
                return 0;
            }
        };
        let slot = id.slot() as usize;
        let Some(peer) = self.peers.get_mut(id) else {
            return 0;
        };
        // A PEX message waits until the caller took the last one's peers.
        if let Message::Extended { id, .. } = msg
            && id == crate::extension::UT_PEX
            && peer.pex_in_len != 0
        {
            return 0;
        }
        let theirs = &mut self.peer_bits[slot * self.bits_len..(slot + 1) * self.bits_len];
        let mut parts = Parts {
            pieces: &mut self.pieces,
            budget: &mut self.budget,
            piece_bytes: self.piece_bytes,
            events: &mut self.events,
            info: self.torrent.info,
            cfg: &self.cfg,
            now,
            id,
        };
        let after = match apply(&mut parts, peer, theirs, &msg) {
            Ok(a) => a,
            Err(reason) => {
                self.disconnect(id, reason);
                return n;
            }
        };
        if let Some(piece) = after.have {
            self.broadcast_have(piece);
        }
        if let Some((piece, block)) = after.cancel {
            self.cancel_others(id, piece, block);
        }
        if after.rechoke {
            self.rechoke();
        }
        if after.refill {
            self.fill_all(now);
        }
        n
    }
}

fn apply(
    p: &mut Parts,
    peer: &mut Peer,
    theirs: &mut [u8],
    msg: &Message,
) -> Result<After, Reason> {
    peer.last_rx = p.now;
    let none = After::default();
    match *msg {
        Message::KeepAlive | Message::Port(_) | Message::Unknown { .. } => Ok(none),
        Message::Extended { id, payload } => {
            on_extended(p, peer, id, payload);
            Ok(none)
        }
        Message::Choke => {
            peer.peer_choking = true;
            let pieces = &mut *p.pieces;
            peer.clear_reqs(|r| pieces.unrequest(r.piece, r.block));
            Ok(none)
        }
        Message::Unchoke => {
            peer.peer_choking = false;
            fill(peer, theirs, p.pieces, p.budget, p.cfg, p.now);
            Ok(none)
        }
        Message::Interested => {
            peer.peer_interested = true;
            Ok(After {
                rechoke: true,
                ..none
            })
        }
        Message::NotInterested => {
            peer.peer_interested = false;
            Ok(After {
                rechoke: true,
                ..none
            })
        }
        Message::Have(i) => on_have(p, peer, theirs, i),
        Message::Bitfield(b) => on_bitfield(p, peer, theirs, b),
        Message::Request {
            index,
            begin,
            length,
        } => on_request(p, peer, index, begin, length),
        Message::Piece { index, begin, data } => on_piece(p, peer, theirs, index, begin, data),
        Message::Cancel {
            index,
            begin,
            length,
        } => {
            p.events.push(Event::Cancel {
                peer: p.id,
                piece: index,
                begin,
                length,
            });
            Ok(none)
        }
    }
}

/// The extension protocol: their handshake names the ids they take
/// metadata requests and PEX on, and their listening port; a metadata
/// request on ours is answered from the info dictionary; PEX on ours is
/// kept for the caller. Anything else is ignored.
fn on_extended(p: &mut Parts, peer: &mut Peer, id: u8, payload: &[u8]) {
    use crate::extension as ext;
    if id == 0 {
        if let Ok(h) = ext::decode_handshake(payload) {
            peer.ut_metadata = h.ut_metadata.unwrap_or(0);
            peer.ut_pex = h.ut_pex.unwrap_or(0);
            if let Some(port) = h.port
                && !peer.reachable()
            {
                peer.addr[4..].copy_from_slice(&port.to_be_bytes());
                peer.reachable_at = p.now;
            }
        }
        return;
    }
    if id == ext::UT_PEX && peer.ut_pex != 0 {
        if let Ok(n) = ext::decode_pex(payload, &mut peer.pex_in)
            && n > 0
        {
            peer.pex_in_len = n as u16;
            p.events.push(Event::Pex { peer: p.id });
        }
        return;
    }
    if id != ext::UT_METADATA || peer.ut_metadata == 0 {
        return;
    }
    let Ok(ext::Meta::Request { piece }) = ext::decode_meta(payload) else {
        return;
    };
    let total = p.info.len() as u32;
    if total == 0 || piece >= ext::piece_count(total) {
        return;
    }
    peer.push_soft(Msg::MetadataPiece(piece));
}

fn on_have(p: &mut Parts, peer: &mut Peer, theirs: &mut [u8], piece: u32) -> Result<After, Reason> {
    if piece >= p.pieces.count() {
        return Err(Reason::BadMessage);
    }
    if !bits::get(theirs, piece) {
        bits::set(theirs, piece);
        peer.have_count += 1;
        p.pieces.avail_inc(piece);
    }
    update_interest(peer, theirs, p.pieces)?;
    fill(peer, theirs, p.pieces, p.budget, p.cfg, p.now);
    Ok(After::default())
}

fn on_bitfield(
    p: &mut Parts,
    peer: &mut Peer,
    theirs: &mut [u8],
    b: &[u8],
) -> Result<After, Reason> {
    if b.len() != theirs.len() || !bits::spare_clear(b, p.pieces.count()) {
        return Err(Reason::BadMessage);
    }
    if peer.have_count > 0 {
        p.pieces.avail_sub(theirs);
    }
    theirs.copy_from_slice(b);
    peer.have_count = bits::count(theirs);
    p.pieces.avail_add(theirs);
    update_interest(peer, theirs, p.pieces)?;
    fill(peer, theirs, p.pieces, p.budget, p.cfg, p.now);
    Ok(After::default())
}

fn on_request(
    p: &mut Parts,
    peer: &mut Peer,
    index: u32,
    begin: u32,
    length: u32,
) -> Result<After, Reason> {
    let size = p.pieces.piece_size(index);
    let in_range = index < p.pieces.count()
        && length > 0
        && length <= MAX_REQUEST
        && begin.checked_add(length).is_some_and(|end| end <= size);
    if !in_range {
        return Err(Reason::BadMessage);
    }
    // Choked peers are meant to drop theirs; a request from one is a race,
    // not an offence. A piece we lack is the same on their side.
    if peer.am_choking || !p.pieces.has(index) {
        return Ok(After::default());
    }
    peer.uploaded += u64::from(length);
    p.events.push(Event::Upload {
        peer: p.id,
        piece: index,
        begin,
        length,
    });
    Ok(After::default())
}

fn on_piece(
    p: &mut Parts,
    peer: &mut Peer,
    theirs: &[u8],
    index: u32,
    begin: u32,
    data: &[u8],
) -> Result<After, Reason> {
    let mut after = After::default();
    let block = begin / BLOCK;
    if !begin.is_multiple_of(BLOCK) || !peer.take_req(index, block) {
        // Not something we asked for. Late after a cancel, or unsolicited.
        return Ok(after);
    }
    if data.len() as u32 != p.pieces.block_len(index, block) {
        return Err(Reason::BadMessage);
    }
    peer.downloaded += data.len() as u64;
    // Anyone else asked for this block is told not to bother.
    after.cancel = Some((index, block));
    if let Some(r) = p.pieces.receive(index, block) {
        if r.first {
            let at = r.slot as usize * p.pieces.piece_len() as usize + begin as usize;
            p.piece_bytes[at..at + data.len()].copy_from_slice(data);
        }
        if r.complete {
            // The caller hashes it and answers with `Swarm::verified`.
            p.events.push(Event::PieceReady {
                piece: index,
                slot: r.slot,
            });
        }
    }
    fill(peer, theirs, p.pieces, p.budget, p.cfg, p.now);
    Ok(after)
}

/// Interest is having something we lack. A change is told to the peer,
/// and that message must go, so a full outbox is an error.
pub(super) fn update_interest(
    peer: &mut Peer,
    theirs: &[u8],
    pieces: &Pieces,
) -> Result<(), Reason> {
    let want = pieces.wants_any(theirs);
    if want == peer.am_interested {
        return Ok(());
    }
    peer.am_interested = want;
    let msg = if want {
        Msg::Interested
    } else {
        Msg::NotInterested
    };
    if !peer.push(msg) {
        return Err(Reason::OutboxFull);
    }
    Ok(())
}

/// Top the pipeline up with requests, while the peer lets us, the budget
/// lasts and the picker has blocks for it.
pub(super) fn fill(
    peer: &mut Peer,
    theirs: &[u8],
    pieces: &mut Pieces,
    budget: &mut Budget,
    cfg: &Config,
    now: Millis,
) {
    if peer.state != PeerState::Active || peer.peer_choking || !peer.am_interested {
        return;
    }
    while peer.in_flight() < cfg.pipeline as usize && peer.has_room() && budget.left > 0 {
        let Some(pick) = pieces.pick(theirs, |piece, block| peer.has_req(piece, block)) else {
            return;
        };
        budget.spend(pieces.block_len(pick.piece, pick.block));
        peer.add_req(pick.piece, pick.block, now);
        peer.push(Msg::Request(pick.piece, pick.block));
    }
}
