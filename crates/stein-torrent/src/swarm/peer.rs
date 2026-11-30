//! One connection's state: the four flags, what they have, what we asked
//! them for, and what we have queued to send them.

use super::Millis;

/// Requests in flight to one peer, at most. Sixty four blocks of 16 KiB is a
/// megabyte on the wire, enough to fill a fast link at 100 ms.
pub const MAX_PIPELINE: usize = 64;
/// Messages queued to one peer, at most.
pub(super) const OUTBOX: usize = 128;
/// Room kept for state messages, so a burst of haves cannot crowd out a
/// choke that has to go.
const RESERVE: usize = 16;

/// A queued message. Small enough to copy, because the bytes it becomes are
/// produced at send time from state the swarm still has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Msg {
    Handshake,
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield,
    /// Piece and block; the byte offset and length come from the piece
    /// table when the message is encoded.
    Request(u32, u32),
    Cancel(u32, u32),
    /// Our extended handshake, once theirs said they speak extensions.
    ExtHandshake,
    /// A piece of the info dictionary, or a reject past its end.
    MetadataPiece(u32),
    /// Peers gained and lost since the last one, built at send time.
    Pex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Req {
    pub piece: u32,
    pub block: u32,
    pub sent: Millis,
}

const NO_REQ: Req = Req {
    piece: 0,
    block: 0,
    sent: Millis(0),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerState {
    /// Waiting for their 68 bytes.
    Handshaking,
    Active,
}

/// `Copy` because a slot of it is written into arena storage by value;
/// it is plain integers, flags and rings, and nothing outside the pool
/// ever holds one.
#[derive(Clone, Copy)]
pub struct Peer {
    pub(super) state: PeerState,
    pub(super) outgoing: bool,
    pub(super) peer_id: [u8; 20],
    pub(super) am_choking: bool,
    pub(super) am_interested: bool,
    pub(super) peer_choking: bool,
    pub(super) peer_interested: bool,
    /// Pieces they have, kept alongside the bitfield so availability can be
    /// undone on disconnect without counting bits.
    pub(super) have_count: u32,
    /// They set the extension bit in their handshake.
    pub(super) extensions: bool,
    /// The id they answer `ut_metadata` on, zero for none.
    pub(super) ut_metadata: u8,
    /// The id they take `ut_pex` on, zero for none.
    pub(super) ut_pex: u8,
    /// Their address as others could reach it, compact; a zero port means
    /// unknown, which an incoming peer stays until its handshake says.
    pub(super) addr: [u8; crate::extension::COMPACT],
    /// When the port became known, so PEX can tell who is new since.
    pub(super) reachable_at: Millis,
    /// When PEX was last queued for them, zero for never, and what the
    /// queued one covers up to: the time of the one before.
    pub(super) pex_at: Millis,
    pub(super) pex_since: Millis,
    /// Addresses their last PEX brought, until the caller takes them.
    pub(super) pex_in: [u8; crate::extension::COMPACT * crate::extension::PEX_MAX],
    pub(super) pex_in_len: u16,
    /// Bytes at the last rechoke, so the interval's rate is a difference.
    pub(super) down_mark: u64,
    pub(super) up_mark: u64,
    /// Picked by the last rechoke for a slot.
    pub(super) unchoke_now: bool,
    reqs: [Req; MAX_PIPELINE],
    req_len: u8,
    outbox: [Msg; OUTBOX],
    out_head: u16,
    out_len: u16,
    pub(super) last_rx: Millis,
    pub(super) last_tx: Millis,
    pub(super) downloaded: u64,
    pub(super) uploaded: u64,
}

impl Peer {
    pub(super) fn new(now: Millis, outgoing: bool) -> Peer {
        Peer {
            state: PeerState::Handshaking,
            outgoing,
            peer_id: [0; 20],
            am_choking: true,
            am_interested: false,
            peer_choking: true,
            peer_interested: false,
            have_count: 0,
            extensions: false,
            ut_metadata: 0,
            ut_pex: 0,
            addr: [0; crate::extension::COMPACT],
            reachable_at: Millis(0),
            pex_at: Millis(0),
            pex_since: Millis(0),
            pex_in: [0; crate::extension::COMPACT * crate::extension::PEX_MAX],
            pex_in_len: 0,
            down_mark: 0,
            up_mark: 0,
            unchoke_now: false,
            reqs: [NO_REQ; MAX_PIPELINE],
            req_len: 0,
            outbox: [Msg::KeepAlive; OUTBOX],
            out_head: 0,
            out_len: 0,
            last_rx: now,
            last_tx: now,
            downloaded: 0,
            uploaded: 0,
        }
    }

    pub fn state(&self) -> PeerState {
        self.state
    }

    pub fn is_outgoing(&self) -> bool {
        self.outgoing
    }

    pub fn peer_id(&self) -> &[u8; 20] {
        &self.peer_id
    }

    pub fn am_choking(&self) -> bool {
        self.am_choking
    }

    pub fn am_interested(&self) -> bool {
        self.am_interested
    }

    pub fn peer_choking(&self) -> bool {
        self.peer_choking
    }

    pub fn peer_interested(&self) -> bool {
        self.peer_interested
    }

    pub fn have_count(&self) -> u32 {
        self.have_count
    }

    /// Whether the peer speaks `ut_metadata`, and so can be asked for the
    /// info dictionary.
    pub fn serves_metadata(&self) -> bool {
        self.ut_metadata != 0
    }

    pub fn speaks_pex(&self) -> bool {
        self.ut_pex != 0
    }

    /// Whether their address can be passed on: a port is known.
    pub(super) fn reachable(&self) -> bool {
        self.addr[4] | self.addr[5] != 0
    }

    /// Their listening address as far as it is known.
    pub fn addr(&self) -> Option<core::net::SocketAddrV4> {
        let a = self.addr;
        self.reachable().then(|| {
            core::net::SocketAddrV4::new(
                core::net::Ipv4Addr::new(a[0], a[1], a[2], a[3]),
                u16::from_be_bytes([a[4], a[5]]),
            )
        })
    }

    /// Requests out to this peer without a block back yet.
    pub fn in_flight(&self) -> usize {
        self.req_len as usize
    }

    /// Messages queued and not yet handed to [`super::Swarm::poll_transmit`].
    pub fn pending_tx(&self) -> usize {
        self.out_len as usize
    }

    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }

    pub fn uploaded(&self) -> u64 {
        self.uploaded
    }

    /// Queue a message that changes state. `false` means the outbox is
    /// full, which is a peer that is not reading and has to go.
    pub(super) fn push(&mut self, m: Msg) -> bool {
        if self.out_len as usize >= OUTBOX {
            return false;
        }
        let at = (self.out_head as usize + self.out_len as usize) % OUTBOX;
        self.outbox[at] = m;
        self.out_len += 1;
        true
    }

    /// Queue a message that may be dropped when the outbox is nearly full:
    /// a have, a cancel or a keep-alive costs nothing to lose.
    pub(super) fn push_soft(&mut self, m: Msg) -> bool {
        self.has_room() && self.push(m)
    }

    /// Whether a request may be queued without eating the reserve.
    pub(super) fn has_room(&self) -> bool {
        (self.out_len as usize) < OUTBOX - RESERVE
    }

    pub(super) fn peek(&self) -> Option<Msg> {
        (self.out_len > 0).then(|| self.outbox[self.out_head as usize])
    }

    pub(super) fn pop(&mut self) -> Option<Msg> {
        let m = self.peek()?;
        self.out_head = ((self.out_head as usize + 1) % OUTBOX) as u16;
        self.out_len -= 1;
        Some(m)
    }

    pub(super) fn reqs(&self) -> &[Req] {
        &self.reqs[..self.req_len as usize]
    }

    pub(super) fn has_req(&self, piece: u32, block: u32) -> bool {
        self.reqs()
            .iter()
            .any(|r| r.piece == piece && r.block == block)
    }

    pub(super) fn add_req(&mut self, piece: u32, block: u32, now: Millis) -> bool {
        let Some(slot) = self.reqs.get_mut(self.req_len as usize) else {
            return false;
        };
        *slot = Req {
            piece,
            block,
            sent: now,
        };
        self.req_len += 1;
        true
    }

    /// Remove a request, returning whether it was there. Order is not kept,
    /// which is fine since blocks arrive in whatever order the peer likes.
    pub(super) fn take_req(&mut self, piece: u32, block: u32) -> bool {
        let n = self.req_len as usize;
        let Some(i) = self.reqs[..n]
            .iter()
            .position(|r| r.piece == piece && r.block == block)
        else {
            return false;
        };
        self.reqs.swap(i, n - 1);
        self.req_len -= 1;
        true
    }

    /// Drop every request, handing each to `f`.
    pub(super) fn clear_reqs(&mut self, mut f: impl FnMut(Req)) {
        for r in &self.reqs[..self.req_len as usize] {
            f(*r);
        }
        self.req_len = 0;
    }

    /// Drop requests older than `timeout`, handing each to `f`.
    pub(super) fn expire_reqs(&mut self, now: Millis, timeout: u64, mut f: impl FnMut(Req)) {
        let mut i = 0;
        while i < self.req_len as usize {
            let r = self.reqs[i];
            if now.0.saturating_sub(r.sent.0) < timeout {
                i += 1;
                continue;
            }
            f(r);
            self.reqs.swap(i, self.req_len as usize - 1);
            self.req_len -= 1;
        }
    }

    /// The soonest a request out to this peer times out.
    pub(super) fn oldest_req(&self) -> Option<Millis> {
        self.reqs().iter().map(|r| r.sent).min()
    }
}
