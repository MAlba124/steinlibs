//! One torrent's download engine, sans-io.
//!
//! ```text
//! add_peer --> handle_input(bytes) --> poll_transmit(out) --> poll_event()
//!                    ^                                          |
//!                    +---- handle_timeout(now) <-- poll_timeout +
//! ```
//!
//! Peers live in a [`stein_core::handle::Pool`], so a [`PeerId`] that has
//! been disconnected is detected rather than reused. Their bitfields are one
//! column of bytes indexed by slot. Pieces are in [`crate::pieces`], and the
//! bytes of pieces being assembled sit in one buffer with a region per
//! active slot.
//!
//! Everything a peer sends back is validated against what was asked of it:
//! a block nobody requested is dropped, a wrong sized one disconnects, an
//! index past the end disconnects. A complete piece is handed to the caller
//! to hash through [`Event::PieceReady`], so the hashing can happen off the
//! caller's thread and in lanes; [`Swarm::verified`] takes the verdict. A
//! verified piece is announced to every peer and handed back through
//! [`Event::PieceDone`], and its slot stays reserved until
//! [`Swarm::piece_stored`] says the bytes are safe.

use core::fmt;

use stein_core::handle::{Handle, Pool, PoolError};

use crate::bits;
use crate::extension as ext;
use crate::metainfo::Metainfo;
use crate::pieces::{Active, PieceState, Pieces, PiecesError};
use crate::wire::{self, HANDSHAKE_LEN, WireError};

mod input;
mod peer;

use peer::Msg;
pub use peer::{MAX_PIPELINE, Peer, PeerState};

/// Milliseconds since an epoch the caller chose. Injected, never read, so
/// every test is deterministic.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Millis(pub u64);

impl Millis {
    pub fn saturating_add(self, d: u64) -> Millis {
        Millis(self.0.saturating_add(d))
    }
}

pub type PeerId = Handle<Peer>;

/// What the swarm needs to know about the torrent. A copy of the numbers
/// and a borrow of the hashes, so the metainfo document can be dropped.
#[derive(Clone, Copy, Debug)]
pub struct Torrent<'a> {
    pub info_hash: [u8; 20],
    pub piece_len: u32,
    pub total_len: u64,
    /// Twenty bytes per piece.
    pub hashes: &'a [u8],
    /// The info dictionary as written, served to peers that ask for it
    /// over `ut_metadata`. Empty when not available.
    pub info: &'a [u8],
}

impl<'a> Torrent<'a> {
    pub fn from_metainfo(m: &Metainfo<'a>) -> Torrent<'a> {
        Torrent {
            info_hash: m.info_hash,
            piece_len: m.piece_len,
            total_len: m.total_len,
            hashes: m.pieces,
            info: m.info_raw,
        }
    }

    pub fn piece_count(&self) -> u32 {
        (self.hashes.len() / 20) as u32
    }
}

/// Policy, not capacity. Capacity is the [`Storage`].
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Sent in every handshake. Make the tail random per session.
    pub peer_id: [u8; 20],
    /// Requests kept in flight to one peer, at most [`MAX_PIPELINE`].
    pub pipeline: u8,
    /// Peers unchoked at once.
    pub upload_slots: u8,
    /// A request unanswered this long is asked of someone else.
    pub request_timeout_ms: u64,
    /// Silence on our side this long sends a keep-alive.
    pub keepalive_ms: u64,
    /// Silence on their side this long drops the peer.
    pub idle_timeout_ms: u64,
    /// The port we listen on, told to peers so they can pass us on; zero
    /// for none.
    pub listen_port: u16,
    /// How often peers get a PEX message.
    pub pex_interval_ms: u64,
    /// How often upload slots are handed out again by rate, and how long
    /// the optimistic slot stays with one peer.
    pub rechoke_interval_ms: u64,
    pub optimistic_interval_ms: u64,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            peer_id: *b"-SN0001-000000000000",
            pipeline: 32,
            upload_slots: 4,
            request_timeout_ms: 60_000,
            keepalive_ms: 120_000,
            idle_timeout_ms: 180_000,
            listen_port: 0,
            pex_interval_ms: 60_000,
            rechoke_interval_ms: 10_000,
            optimistic_interval_ms: 30_000,
        }
    }
}

/// Peers dropped and not yet told to everyone, at most.
const DROPPED: usize = 64;

/// Why a peer was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Not a BitTorrent handshake.
    BadHandshake,
    /// A handshake for another torrent.
    WrongTorrent,
    /// Our own peer id: an address of ours came back round, by PEX say.
    Ourselves,
    /// A message the wire codec refused.
    Protocol(WireError),
    /// A message that is well formed and wrong: an index past the end, a
    /// bitfield of the wrong length, a block of the wrong size.
    BadMessage,
    /// Nothing heard for the idle timeout.
    Idle,
    /// The peer is not reading and our queue to it filled.
    OutboxFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The handshake completed.
    Connected { peer: PeerId },
    /// An unchoked peer asked for a block we have. The caller reads it and
    /// sends a [`wire::Message::Piece`] itself.
    Upload {
        peer: PeerId,
        piece: u32,
        begin: u32,
        length: u32,
    },
    /// The peer no longer wants a block it asked for.
    Cancel {
        peer: PeerId,
        piece: u32,
        begin: u32,
        length: u32,
    },
    /// Every block of a piece landed. Its bytes are at
    /// [`Swarm::slot_bytes`]; hash them against [`Swarm::piece_hash`] and
    /// answer with [`Swarm::verified`]. The slot is untouched until then.
    PieceReady { piece: u32, slot: u32 },
    /// A piece verified. Its bytes are at [`Swarm::piece_bytes`] until
    /// [`Swarm::piece_stored`].
    PieceDone { piece: u32, slot: u32 },
    /// A piece failed its hash and went back to missing.
    HashFailed { piece: u32 },
    /// Every piece verified.
    Complete,
    /// The swarm dropped the peer; close its socket.
    Disconnect { peer: PeerId, reason: Reason },
    /// The peer sent addresses of others; take them with
    /// [`Swarm::take_pex`] before feeding it more bytes.
    Pex { peer: PeerId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transmit {
    pub peer: PeerId,
    pub len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwarmError {
    Storage(StorageError),
    /// `pipeline` is zero or above [`MAX_PIPELINE`].
    BadConfig,
    /// The peer table is full.
    TooManyPeers,
    /// A stale or unknown [`PeerId`].
    UnknownPeer,
    /// The output buffer is smaller than [`Swarm::max_transmit`].
    OutTooSmall {
        need: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageError {
    Peers(PoolError),
    Pieces(PiecesError),
    /// A slice whose length does not fit the torrent.
    Length {
        column: &'static str,
        want: usize,
        got: usize,
    },
}

impl fmt::Display for SwarmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage: {e:?}"),
            Self::BadConfig => f.write_str("pipeline out of range"),
            Self::TooManyPeers => f.write_str("peer table full"),
            Self::UnknownPeer => f.write_str("unknown peer"),
            Self::OutTooSmall { need } => write!(f, "output buffer needs {need} bytes"),
        }
    }
}

impl core::error::Error for SwarmError {}

/// The tables a [`Swarm`] runs on. Columns, so a peer's bitfield and a
/// piece's state are each one contiguous run.
pub struct Storage<'a> {
    pub peer_slots: &'a mut [Option<Peer>],
    pub peer_generations: &'a mut [u32],
    pub peer_free: &'a mut [u32],
    /// One bitfield per peer slot, `bits::len_for(pieces)` bytes each.
    pub peer_bits: &'a mut [u8],
    pub have: &'a mut [u8],
    /// Which pieces are wanted, the same length as `have`.
    pub wanted: &'a mut [u8],
    pub state: &'a mut [PieceState],
    pub avail: &'a mut [u16],
    /// Pieces in flight at once.
    pub active: &'a mut [Active],
    /// `active.len()` regions of `piece_len` bytes.
    pub piece_bytes: &'a mut [u8],
    /// Events not yet polled. At least eight.
    pub events: &'a mut [Option<Event>],
}

impl<'a> Storage<'a> {
    /// Columns carved from a bump arena, for `peers` connections, `active`
    /// pieces in flight and `events` unpolled events. Nothing is freed:
    /// the storage lives as long as the arena.
    pub fn in_bump(
        bump: &'a stein_arena::Bump,
        torrent: &Torrent,
        peers: u32,
        active: u32,
        events: usize,
    ) -> Result<Storage<'a>, stein_arena::ArenaError> {
        let count = torrent.piece_count();
        let bits_len = bits::len_for(count);
        Ok(Storage {
            peer_slots: bump.alloc_slice(peers as usize, None)?,
            peer_generations: bump.alloc_slice(peers as usize, 0)?,
            peer_free: bump.alloc_slice(peers as usize, 0)?,
            peer_bits: bump.alloc_bytes(peers as usize * bits_len)?,
            have: bump.alloc_bytes(bits_len)?,
            wanted: bump.alloc_bytes(bits_len)?,
            state: bump.alloc_slice(count as usize, PieceState::Missing)?,
            avail: bump.alloc_slice(count as usize, 0)?,
            active: bump.alloc_slice(active as usize, Active::EMPTY)?,
            piece_bytes: bump.alloc_bytes(active as usize * torrent.piece_len as usize)?,
            events: bump.alloc_slice(events, None)?,
        })
    }
}

/// Heap-backed owner for a [`Storage`]. The one allocation, made once.
pub struct HeapStorage {
    peer_slots: Vec<Option<Peer>>,
    peer_generations: Vec<u32>,
    peer_free: Vec<u32>,
    peer_bits: Vec<u8>,
    have: Vec<u8>,
    wanted: Vec<u8>,
    state: Vec<PieceState>,
    avail: Vec<u16>,
    active: Vec<Active>,
    piece_bytes: Vec<u8>,
    events: Vec<Option<Event>>,
}

impl HeapStorage {
    /// Room for `peers` connections, `active` pieces in flight and `events`
    /// unpolled events.
    pub fn new(torrent: &Torrent, peers: u32, active: u32, events: usize) -> HeapStorage {
        let count = torrent.piece_count();
        let bits_len = bits::len_for(count);
        let mut peer_slots = Vec::new();
        peer_slots.resize_with(peers as usize, || None);
        HeapStorage {
            peer_slots,
            peer_generations: vec![0; peers as usize],
            peer_free: vec![0; peers as usize],
            peer_bits: vec![0; peers as usize * bits_len],
            have: vec![0; bits_len],
            wanted: vec![0; bits_len],
            state: vec![PieceState::Missing; count as usize],
            avail: vec![0; count as usize],
            active: vec![Active::EMPTY; active as usize],
            piece_bytes: vec![0; active as usize * torrent.piece_len as usize],
            events: vec![None; events],
        }
    }

    pub fn borrow(&mut self) -> Storage<'_> {
        Storage {
            peer_slots: &mut self.peer_slots,
            peer_generations: &mut self.peer_generations,
            peer_free: &mut self.peer_free,
            peer_bits: &mut self.peer_bits,
            have: &mut self.have,
            wanted: &mut self.wanted,
            state: &mut self.state,
            avail: &mut self.avail,
            active: &mut self.active,
            piece_bytes: &mut self.piece_bytes,
            events: &mut self.events,
        }
    }
}

/// Events waiting to be polled.
struct Ring<'a> {
    buf: &'a mut [Option<Event>],
    head: usize,
    len: usize,
}

impl Ring<'_> {
    fn free(&self) -> usize {
        self.buf.len() - self.len
    }

    fn push(&mut self, e: Event) {
        if self.len == self.buf.len() {
            return;
        }
        let at = (self.head + self.len) % self.buf.len();
        self.buf[at] = Some(e);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<Event> {
        if self.len == 0 {
            return None;
        }
        let e = self.buf[self.head].take();
        self.head = (self.head + 1) % self.buf.len();
        self.len -= 1;
        e
    }
}

/// Events a single message can raise, so [`Swarm::handle_input`] stops
/// consuming before the ring cannot hold them.
const EVENTS_PER_MESSAGE: usize = 3;

/// Bytes of block requests the swarm may still send, and how many it has
/// sent since the caller last asked. A download limit is this budget,
/// topped up by the caller as time passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    pub left: u64,
    pub used: u64,
}

impl Budget {
    const UNLIMITED: Budget = Budget {
        left: u64::MAX,
        used: 0,
    };

    pub fn spend(&mut self, n: u32) {
        self.left = self.left.saturating_sub(u64::from(n));
        self.used += u64::from(n);
    }
}

pub struct Swarm<'a> {
    torrent: Torrent<'a>,
    cfg: Config,
    peers: Pool<'a, Peer>,
    peer_bits: &'a mut [u8],
    bits_len: usize,
    pieces: Pieces<'a>,
    piece_bytes: &'a mut [u8],
    events: Ring<'a>,
    /// Slot the next transmit scan starts at, so no peer starves.
    tx_cursor: u32,
    budget: Budget,
    /// Reachable peers lost lately, for PEX: address and when.
    dropped: [([u8; ext::COMPACT], Millis); DROPPED],
    dropped_at: usize,
    /// The latest time seen, for what has no clock of its own.
    clock: Millis,
    rechoke_at: Millis,
    /// The peer holding the optimistic slot, and since when.
    optimistic: Option<PeerId>,
    optimistic_at: Millis,
    rng: u64,
}

impl<'a> Swarm<'a> {
    pub fn new(
        torrent: Torrent<'a>,
        cfg: Config,
        store: Storage<'a>,
    ) -> Result<Swarm<'a>, SwarmError> {
        if cfg.pipeline == 0 || cfg.pipeline as usize > MAX_PIPELINE {
            return Err(SwarmError::BadConfig);
        }
        let count = torrent.piece_count();
        let bits_len = bits::len_for(count);
        Self::check_lengths(&torrent, &store, store.peer_slots.len() * bits_len)?;
        let peers = Pool::new(store.peer_slots, store.peer_generations, store.peer_free)
            .map_err(|e| SwarmError::Storage(StorageError::Peers(e)))?;
        let pieces = Pieces::new(
            count,
            torrent.piece_len,
            torrent.total_len,
            store.have,
            store.wanted,
            store.state,
            store.avail,
            store.active,
        )
        .map_err(|e| SwarmError::Storage(StorageError::Pieces(e)))?;
        store.peer_bits.fill(0);
        store.events.fill(None);
        Ok(Swarm {
            torrent,
            cfg,
            peers,
            peer_bits: store.peer_bits,
            bits_len,
            pieces,
            piece_bytes: store.piece_bytes,
            events: Ring {
                buf: store.events,
                head: 0,
                len: 0,
            },
            tx_cursor: 0,
            budget: Budget::UNLIMITED,
            dropped: [([0; ext::COMPACT], Millis(0)); DROPPED],
            dropped_at: 0,
            clock: Millis(0),
            rechoke_at: Millis(0),
            optimistic: None,
            optimistic_at: Millis(0),
            rng: u64::from_le_bytes(cfg.peer_id[12..20].try_into().unwrap_or([1; 8])) | 1,
        })
    }

    /// Every column the storage must size to the torrent and the pool.
    fn check_lengths(
        torrent: &Torrent<'a>,
        store: &Storage<'a>,
        peer_bits: usize,
    ) -> Result<(), SwarmError> {
        let count = torrent.piece_count();
        let check = |column, want, got| {
            if want == got {
                Ok(())
            } else {
                Err(SwarmError::Storage(StorageError::Length {
                    column,
                    want,
                    got,
                }))
            }
        };
        check("peer_bits", peer_bits, store.peer_bits.len())?;
        check("hashes", count as usize * 20, torrent.hashes.len())?;
        check(
            "piece_bytes",
            store.active.len() * torrent.piece_len as usize,
            store.piece_bytes.len(),
        )?;
        if store.events.len() < 8 {
            return Err(SwarmError::Storage(StorageError::Length {
                column: "events",
                want: 8,
                got: store.events.len(),
            }));
        }
        Ok(())
    }

    pub fn torrent(&self) -> &Torrent<'a> {
        &self.torrent
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn have(&self) -> &[u8] {
        self.pieces.have()
    }

    pub fn have_count(&self) -> u32 {
        self.pieces.have_count()
    }

    pub fn has_piece(&self, piece: u32) -> bool {
        piece < self.pieces.count() && self.pieces.has(piece)
    }

    pub fn piece_count(&self) -> u32 {
        self.pieces.count()
    }

    /// Every wanted piece is had.
    pub fn is_complete(&self) -> bool {
        self.pieces.is_complete()
    }

    pub fn wanted(&self) -> &[u8] {
        self.pieces.wanted()
    }

    pub fn want_count(&self) -> u32 {
        self.pieces.want_count()
    }

    pub fn want_have(&self) -> u32 {
        self.pieces.want_have()
    }

    /// Want a piece or stop wanting it. Call [`Swarm::refresh_interest`]
    /// once the set is changed.
    pub fn set_wanted(&mut self, piece: u32, want: bool) {
        self.pieces.set_wanted(piece, want);
    }

    /// Interest follows what is wanted, and pipelines refill with it.
    pub fn refresh_interest(&mut self, now: Millis) {
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            let Some(peer) = self.peers.get_mut(id) else {
                continue;
            };
            if peer.state != PeerState::Active {
                continue;
            }
            let at = id.slot() as usize * self.bits_len;
            let theirs = &self.peer_bits[at..at + self.bits_len];
            if input::update_interest(peer, theirs, &self.pieces).is_err() {
                self.disconnect(id, Reason::OutboxFull);
                continue;
            }
            self.fill_peer(id, now);
        }
    }

    /// Bytes of block requests allowed from now, `None` for no limit.
    /// Pipelines that stalled on an empty budget refill.
    pub fn set_request_budget(&mut self, bytes: Option<u64>, now: Millis) {
        let starved = self.budget.left == 0;
        self.budget.left = bytes.unwrap_or(u64::MAX);
        if starved && self.budget.left > 0 {
            self.fill_all(now);
        }
    }

    /// Bytes of block requests sent since the last call.
    pub fn take_requested(&mut self) -> u64 {
        core::mem::take(&mut self.budget.used)
    }

    pub fn endgame(&self) -> bool {
        self.pieces.endgame()
    }

    /// How many peers have piece `i`.
    pub fn availability(&self, piece: u32) -> u16 {
        self.pieces.avail(piece)
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn peer(&self, id: PeerId) -> Option<&Peer> {
        self.peers.get(id)
    }

    pub fn peers(&self) -> impl Iterator<Item = (PeerId, &Peer)> {
        self.peers.iter()
    }

    /// The bitfield of a peer.
    pub fn peer_bits(&self, id: PeerId) -> Option<&[u8]> {
        self.peers.contains(id).then(|| {
            let at = id.slot() as usize * self.bits_len;
            &self.peer_bits[at..at + self.bits_len]
        })
    }

    /// Declare a piece present, for seeding what was verified on disk.
    /// Peers already connected are told.
    pub fn set_have(&mut self, piece: u32) {
        if piece >= self.pieces.count() || self.pieces.has(piece) {
            return;
        }
        self.pieces.set_have(piece);
        self.broadcast_have(piece);
    }

    /// The bytes of a verified piece, until [`Swarm::piece_stored`].
    pub fn piece_bytes(&self, slot: u32) -> Option<&[u8]> {
        let a = self.pieces.slot(slot)?;
        if a.state != crate::pieces::SlotState::Done {
            return None;
        }
        let at = slot as usize * self.torrent.piece_len as usize;
        self.piece_bytes
            .get(at..at + self.pieces.piece_size(a.piece) as usize)
    }

    /// The bytes of a complete, unverified piece, for hashing.
    pub fn slot_bytes(&self, slot: u32) -> Option<&[u8]> {
        let a = self.pieces.slot(slot)?;
        if a.state != crate::pieces::SlotState::Complete {
            return None;
        }
        let at = slot as usize * self.torrent.piece_len as usize;
        self.piece_bytes
            .get(at..at + self.pieces.piece_size(a.piece) as usize)
    }

    /// The hash the metainfo gives a piece.
    pub fn piece_hash(&self, piece: u32) -> Option<&[u8]> {
        let at = piece as usize * 20;
        self.torrent.hashes.get(at..at + 20)
    }

    /// The hash check's verdict on a [`Event::PieceReady`] slot. Good
    /// raises [`Event::PieceDone`] and tells every peer, bad raises
    /// [`Event::HashFailed`] and the piece is asked for again. Either way
    /// pipelines refill. Drain events first: this raises up to two.
    pub fn verified(&mut self, slot: u32, ok: bool, now: Millis) {
        let Some(a) = self.pieces.slot(slot) else {
            return;
        };
        if a.state != crate::pieces::SlotState::Complete {
            return;
        }
        let piece = a.piece;
        let had = self.pieces.has(piece);
        self.pieces.verified(slot, ok);
        if !had && self.pieces.has(piece) {
            self.events.push(Event::PieceDone { piece, slot });
            self.broadcast_have(piece);
            if self.pieces.is_complete() {
                self.events.push(Event::Complete);
            }
        } else if !ok && !had {
            self.events.push(Event::HashFailed { piece });
        }
        self.fill_all(now);
    }

    /// The caller has written the piece out; the slot can be reused, and
    /// peers idle for want of one are put back to work.
    pub fn piece_stored(&mut self, slot: u32, now: Millis) {
        self.pieces.release(slot);
        self.fill_all(now);
    }

    /// The largest [`Swarm::poll_transmit`] can produce: a handshake, a
    /// bitfield, or a piece of metadata.
    pub fn max_transmit(&self) -> usize {
        HANDSHAKE_LEN
            .max(wire::encoded_len(self.bits_len))
            .max(wire::encoded_len(1 + 64 + crate::extension::METADATA_PIECE))
    }

    /// A connection opened. Outgoing ones send the handshake at once;
    /// incoming ones answer the peer's.
    pub fn add_peer(&mut self, now: Millis, outgoing: bool) -> Result<PeerId, SwarmError> {
        let mut peer = Peer::new(now, outgoing);
        if outgoing {
            peer.push(Msg::Handshake);
        }
        let id = self
            .peers
            .insert(peer)
            .map_err(|_| SwarmError::TooManyPeers)?;
        let at = id.slot() as usize * self.bits_len;
        self.peer_bits[at..at + self.bits_len].fill(0);
        Ok(id)
    }

    /// Where the peer is. `listening` when the port is one others can
    /// dial, which an outgoing connection's is; an incoming peer's port is
    /// taken from its extended handshake instead.
    pub fn set_addr(&mut self, id: PeerId, addr: core::net::SocketAddrV4, listening: bool) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        let port = if listening { addr.port() } else { 0 };
        peer.addr[..4].copy_from_slice(&addr.ip().octets());
        peer.addr[4..].copy_from_slice(&port.to_be_bytes());
        if listening {
            peer.reachable_at = self.clock;
        }
    }

    /// The addresses a peer's last PEX brought, into `out`, and the peer
    /// may be fed again. Returns how many.
    pub fn take_pex(&mut self, id: PeerId, out: &mut [core::net::SocketAddrV4]) -> usize {
        let Some(peer) = self.peers.get_mut(id) else {
            return 0;
        };
        let n = (peer.pex_in_len as usize / ext::COMPACT).min(out.len());
        for (dst, a) in out
            .iter_mut()
            .zip(peer.pex_in.as_chunks::<{ ext::COMPACT }>().0)
        {
            *dst = core::net::SocketAddrV4::new(
                core::net::Ipv4Addr::new(a[0], a[1], a[2], a[3]),
                u16::from_be_bytes([a[4], a[5]]),
            );
        }
        peer.pex_in_len = 0;
        n
    }

    /// The caller closed the connection. No event follows.
    pub fn remove_peer(&mut self, id: PeerId) -> Result<(), SwarmError> {
        if !self.peers.contains(id) {
            return Err(SwarmError::UnknownPeer);
        }
        self.drop_peer(id);
        self.rechoke();
        Ok(())
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop()
    }

    /// The next message to send, encoded into `out`, round robin over peers.
    pub fn poll_transmit(
        &mut self,
        now: Millis,
        out: &mut [u8],
    ) -> Result<Option<Transmit>, SwarmError> {
        let cap = self.peers.capacity() as u32;
        let mut slot = self.tx_cursor;
        let mut probes = 0;
        while probes <= cap {
            probes += 1;
            let Some(id) = self.peers.next_live(slot) else {
                slot = 0;
                continue;
            };
            slot = id.slot() + 1;
            if let Some(len) = self.transmit_from(id, now, out)? {
                self.tx_cursor = slot;
                return Ok(Some(Transmit { peer: id, len }));
            }
        }
        Ok(None)
    }

    /// One peer's next queued message, if it has one.
    fn transmit_from(
        &mut self,
        id: PeerId,
        now: Millis,
        out: &mut [u8],
    ) -> Result<Option<usize>, SwarmError> {
        let Some(msg) = self.peers.get(id).and_then(Peer::peek) else {
            return Ok(None);
        };
        let len = self.encode(id, msg, out)?;
        if let Some(peer) = self.peers.get_mut(id) {
            peer.pop();
            peer.last_tx = now;
            if msg == Msg::Pex {
                peer.pex_since = peer.pex_at;
            }
        }
        Ok(Some(len))
    }

    fn encode(&self, id: PeerId, msg: Msg, out: &mut [u8]) -> Result<usize, SwarmError> {
        use wire::Message as M;
        let too_small = SwarmError::OutTooSmall {
            need: self.max_transmit(),
        };
        let full = |_: wire::WireError| too_small;
        let p = &self.pieces;
        let Some(to) = self.peers.get(id) else {
            return Err(SwarmError::UnknownPeer);
        };
        let mut payload = [0u8; 64 + ext::METADATA_PIECE];
        let m = match msg {
            Msg::Handshake => {
                let mut reserved = [0u8; 8];
                reserved[ext::RESERVED_BYTE] |= ext::RESERVED_BIT;
                let h = wire::Handshake {
                    reserved,
                    info_hash: self.torrent.info_hash,
                    peer_id: self.cfg.peer_id,
                };
                return wire::encode_handshake(&h, out).map_err(full);
            }
            Msg::ExtHandshake | Msg::Pex | Msg::MetadataPiece(_) => {
                let (ext_id, n) = self.encode_extended(id, to, msg, &mut payload)?;
                M::Extended {
                    id: ext_id,
                    payload: &payload[..n],
                }
            }
            Msg::KeepAlive => M::KeepAlive,
            Msg::Choke => M::Choke,
            Msg::Unchoke => M::Unchoke,
            Msg::Interested => M::Interested,
            Msg::NotInterested => M::NotInterested,
            Msg::Have(i) => M::Have(i),
            Msg::Bitfield => M::Bitfield(p.have()),
            Msg::Request(piece, block) => M::Request {
                index: piece,
                begin: block * crate::BLOCK,
                length: p.block_len(piece, block),
            },
            Msg::Cancel(piece, block) => M::Cancel {
                index: piece,
                begin: block * crate::BLOCK,
                length: p.block_len(piece, block),
            },
        };
        wire::encode(&m, out).map_err(full)
    }

    /// When [`Swarm::handle_timeout`] next has something to do.
    pub fn poll_timeout(&self) -> Option<Millis> {
        let cfg = &self.cfg;
        self.peers
            .iter()
            .flat_map(|(_, p)| {
                let keepalive =
                    (p.pending_tx() == 0).then(|| p.last_tx.saturating_add(cfg.keepalive_ms));
                let req = p
                    .oldest_req()
                    .map(|t| t.saturating_add(cfg.request_timeout_ms));
                [
                    Some(p.last_rx.saturating_add(cfg.idle_timeout_ms)),
                    keepalive,
                    req,
                ]
            })
            .flatten()
            .min()
    }

    /// An extended message's id on their side and its payload: our
    /// handshake, a PEX, or a piece of the info dictionary.
    fn encode_extended(
        &self,
        id: PeerId,
        to: &Peer,
        msg: Msg,
        payload: &mut [u8],
    ) -> Result<(u8, usize), SwarmError> {
        let too_small = SwarmError::OutTooSmall {
            need: self.max_transmit(),
        };
        match msg {
            Msg::ExtHandshake => {
                let size = u32::try_from(self.torrent.info.len())
                    .ok()
                    .filter(|&n| n > 0);
                let port = Some(self.cfg.listen_port).filter(|&p| p != 0);
                let n = ext::encode_handshake(size, port, payload).map_err(|_| too_small)?;
                Ok((0, n))
            }
            Msg::Pex => Ok((to.ut_pex, self.encode_pex(id, to.pex_since, payload)?)),
            Msg::MetadataPiece(piece) => {
                let info = self.torrent.info;
                let total = info.len() as u32;
                let at = piece as usize * ext::METADATA_PIECE;
                let len = ext::piece_len(total, piece) as usize;
                let meta = if len == 0 {
                    ext::Meta::Reject { piece }
                } else {
                    ext::Meta::Data {
                        piece,
                        total_size: total,
                        data: &info[at..at + len],
                    }
                };
                let n = ext::encode_meta(&meta, payload).map_err(|_| too_small)?;
                Ok((to.ut_metadata, n))
            }
            _ => Err(too_small),
        }
    }

    /// Whether a PEX to `to` would carry anything since `since`.
    fn pex_news(&self, to: PeerId, since: Millis) -> bool {
        self.peers
            .iter()
            .any(|(id, p)| id != to && p.reachable() && p.reachable_at >= since)
            || self
                .dropped
                .iter()
                .any(|(_, at)| *at >= since && *at > Millis(0))
    }

    /// Queue a PEX to every peer that speaks it, is due one, and would
    /// hear something new.
    fn pex_round(&mut self, now: Millis) {
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            let Some(p) = self.peers.get(id) else {
                continue;
            };
            let due = p.pex_at == Millis(0)
                || now.0.saturating_sub(p.pex_at.0) >= self.cfg.pex_interval_ms;
            let speaks = p.ut_pex != 0 && p.state == PeerState::Active;
            if !speaks || !due || !self.pex_news(id, p.pex_since) {
                continue;
            }
            if let Some(p) = self.peers.get_mut(id) {
                // Marked sent now, so a slow outbox does not queue it twice.
                p.pex_at = now;
                p.push_soft(Msg::Pex);
            }
        }
    }

    /// A PEX message for `to`: peers that became reachable and peers that
    /// left since `since`, their last one. Never the receiver itself.
    fn encode_pex(&self, to: PeerId, since: Millis, out: &mut [u8]) -> Result<usize, SwarmError> {
        let too_small = SwarmError::OutTooSmall {
            need: self.max_transmit(),
        };
        let mut added = [0u8; ext::COMPACT * ext::PEX_MAX];
        let mut flags = [0u8; ext::PEX_MAX];
        let mut dropped = [0u8; ext::COMPACT * ext::PEX_MAX];
        let (mut na, mut nd) = (0, 0);
        let count = self.pieces.count();
        for (id, p) in self.peers.iter() {
            let fresh = p.reachable() && p.reachable_at >= since;
            if id == to || !fresh || na >= ext::PEX_MAX {
                continue;
            }
            added[na * ext::COMPACT..(na + 1) * ext::COMPACT].copy_from_slice(&p.addr);
            flags[na] = (u8::from(p.outgoing) * ext::PEX_REACHABLE)
                | (u8::from(p.have_count >= count) * ext::PEX_SEED);
            na += 1;
        }
        for (addr, at) in &self.dropped {
            if *at >= since && *at > Millis(0) && nd < ext::PEX_MAX {
                dropped[nd * ext::COMPACT..(nd + 1) * ext::COMPACT].copy_from_slice(addr);
                nd += 1;
            }
        }
        ext::encode_pex(
            &added[..na * ext::COMPACT],
            &flags[..na],
            &dropped[..nd * ext::COMPACT],
            out,
        )
        .map_err(|_| too_small)
    }

    /// Expire requests, drop idle peers, send keep-alives, refill
    /// pipelines; and on their intervals, send PEX and hand out the
    /// upload slots again.
    pub fn handle_timeout(&mut self, now: Millis) {
        self.clock = now;
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            self.timeout_peer(id, now);
        }
        self.pex_round(now);
        if now.0.saturating_sub(self.rechoke_at.0) >= self.cfg.rechoke_interval_ms {
            self.rechoke_at = now;
            self.rechoke_by_rate(now);
        }
    }

    fn timeout_peer(&mut self, id: PeerId, now: Millis) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        if now.0.saturating_sub(peer.last_rx.0) >= self.cfg.idle_timeout_ms {
            self.disconnect(id, Reason::Idle);
            return;
        }
        let pieces = &mut self.pieces;
        peer.expire_reqs(now, self.cfg.request_timeout_ms, |r| {
            pieces.unrequest(r.piece, r.block);
        });
        let quiet = now.0.saturating_sub(peer.last_tx.0) >= self.cfg.keepalive_ms;
        if peer.pending_tx() == 0 && quiet {
            peer.push_soft(Msg::KeepAlive);
        }
        let at = id.slot() as usize * self.bits_len;
        let theirs = &self.peer_bits[at..at + self.bits_len];
        input::fill(
            peer,
            theirs,
            &mut self.pieces,
            &mut self.budget,
            &self.cfg,
            now,
        );
    }

    /// Top up every pipeline, after something freed blocks or a slot.
    fn fill_all(&mut self, now: Millis) {
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            self.fill_peer(id, now);
        }
    }

    fn fill_peer(&mut self, id: PeerId, now: Millis) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        let at = id.slot() as usize * self.bits_len;
        let theirs = &self.peer_bits[at..at + self.bits_len];
        input::fill(
            peer,
            theirs,
            &mut self.pieces,
            &mut self.budget,
            &self.cfg,
            now,
        );
    }

    /// Tell every peer about a piece, and drop interest in peers that have
    /// nothing left for us.
    fn broadcast_have(&mut self, piece: u32) {
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            self.have_to_peer(id, piece);
        }
    }

    fn have_to_peer(&mut self, id: PeerId, piece: u32) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        if peer.state != PeerState::Active {
            return;
        }
        peer.push_soft(Msg::Have(piece));
        let at = id.slot() as usize * self.bits_len;
        let theirs = &self.peer_bits[at..at + self.bits_len];
        if input::update_interest(peer, theirs, &self.pieces).is_err() {
            self.disconnect(id, Reason::OutboxFull);
        }
    }

    /// A block arrived; every other peer asked for it is told not to
    /// bother. A scan of every pipeline, which is cheap next to the block.
    fn cancel_others(&mut self, except: PeerId, piece: u32, block: u32) {
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            let Some(peer) = self.peers.get_mut(id) else {
                continue;
            };
            if id != except && peer.take_req(piece, block) {
                peer.push_soft(Msg::Cancel(piece, block));
            }
        }
    }

    /// Hand out the upload slots by what each interested peer sent us over
    /// the last interval, or took from us once we are a seed, with one
    /// slot going to a peer picked at random and kept for a while, so a
    /// newcomer can show what it has. Only changes are sent.
    fn rechoke_by_rate(&mut self, now: Millis) {
        let seeding = self.pieces.is_complete();
        let slots = usize::from(self.cfg.upload_slots);
        let regular = slots.saturating_sub(1);
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            if let Some(p) = self.peers.get_mut(id) {
                p.unchoke_now = false;
            }
        }
        // The best `regular` by rate, one pass each: the table is small.
        for _ in 0..regular {
            let mut best: Option<(u64, PeerId)> = None;
            for (id, p) in self.peers.iter() {
                if p.unchoke_now || !p.peer_interested || p.state != PeerState::Active {
                    continue;
                }
                let rate = if seeding {
                    p.uploaded - p.up_mark
                } else {
                    p.downloaded - p.down_mark
                };
                if best.is_none_or(|(r, _)| rate > r) {
                    best = Some((rate, id));
                }
            }
            let Some((_, id)) = best else {
                break;
            };
            if let Some(p) = self.peers.get_mut(id) {
                p.unchoke_now = true;
            }
        }
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            if let Some(p) = self.peers.get_mut(id) {
                p.down_mark = p.downloaded;
                p.up_mark = p.uploaded;
            }
        }
        // The optimistic slot: kept while its holder is still a choked
        // candidate and the interval runs, otherwise drawn again.
        let holder_ok = self
            .optimistic
            .and_then(|id| self.peers.get(id))
            .is_some_and(|p| p.peer_interested && p.state == PeerState::Active && !p.unchoke_now);
        let expired = now.0.saturating_sub(self.optimistic_at.0) >= self.cfg.optimistic_interval_ms;
        if slots > 0 && (!holder_ok || expired) {
            self.optimistic = self.draw_optimistic();
            self.optimistic_at = now;
        }
        if let Some(p) = self.optimistic.and_then(|id| self.peers.get_mut(id)) {
            p.unchoke_now = true;
        }
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            let Some(p) = self.peers.get_mut(id) else {
                continue;
            };
            let msg = match (p.am_choking, p.unchoke_now) {
                (true, true) => Msg::Unchoke,
                (false, false) => Msg::Choke,
                _ => continue,
            };
            p.am_choking = !p.unchoke_now;
            if !p.push(msg) {
                self.disconnect(id, Reason::OutboxFull);
            }
        }
    }

    /// A random interested peer not already given a slot.
    fn draw_optimistic(&mut self) -> Option<PeerId> {
        let candidate =
            |p: &Peer| p.peer_interested && p.state == PeerState::Active && !p.unchoke_now;
        let n = self.peers.iter().filter(|(_, p)| candidate(p)).count();
        if n == 0 {
            return None;
        }
        // xorshift, seeded from the peer id's random tail.
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let pick = (self.rng % n as u64) as usize;
        self.peers
            .iter()
            .filter(|(_, p)| candidate(p))
            .nth(pick)
            .map(|(id, _)| id)
    }

    /// Hand out upload slots between rechokes: choke peers that stopped
    /// being interested, unchoke interested ones while slots remain.
    fn rechoke(&mut self) {
        let mut open = self
            .peers
            .iter()
            .filter(|(_, p)| !p.am_choking && p.peer_interested)
            .count();
        let mut slot = 0;
        while let Some(id) = self.peers.next_live(slot) {
            slot = id.slot() + 1;
            self.rechoke_peer(id, &mut open);
        }
    }

    /// `open` is how many upload slots are in use.
    fn rechoke_peer(&mut self, id: PeerId, open: &mut usize) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        let msg = if !peer.am_choking && !peer.peer_interested {
            peer.am_choking = true;
            Msg::Choke
        } else if peer.am_choking && peer.peer_interested && *open < self.cfg.upload_slots as usize
        {
            peer.am_choking = false;
            *open += 1;
            Msg::Unchoke
        } else {
            return;
        };
        if !peer.push(msg) {
            self.disconnect(id, Reason::OutboxFull);
        }
    }

    fn disconnect(&mut self, id: PeerId, reason: Reason) {
        if !self.peers.contains(id) {
            return;
        }
        self.drop_peer(id);
        self.events.push(Event::Disconnect { peer: id, reason });
        self.rechoke();
    }

    /// Undo a peer's contributions and free its slot.
    fn drop_peer(&mut self, id: PeerId) {
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        if peer.reachable() {
            self.dropped[self.dropped_at] = (peer.addr, self.clock);
            self.dropped_at = (self.dropped_at + 1) % DROPPED;
        }
        if self.optimistic == Some(id) {
            self.optimistic = None;
        }
        let pieces = &mut self.pieces;
        peer.clear_reqs(|r| pieces.unrequest(r.piece, r.block));
        let at = id.slot() as usize * self.bits_len;
        let theirs = &mut self.peer_bits[at..at + self.bits_len];
        if peer.have_count > 0 {
            pieces.avail_sub(theirs);
        }
        theirs.fill(0);
        self.peers.remove(id);
    }
}

#[cfg(test)]
mod tests;
