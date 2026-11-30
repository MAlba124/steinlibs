//! The UDP tracker protocol, BEP 15.
//!
//! ```text
//! connect(tx) --> connection id, good for a minute
//! announce(connection id, tx) --> interval, counts, peers
//! ```
//!
//! Datagrams get lost, so a request is sent again after 15 seconds, then
//! 30, then 60, doubling up to eight times before the tracker is given up
//! on. [`UdpTracker`] keeps the connection id, the transaction in flight and
//! that schedule; the caller moves the bytes and tells it the time.

use core::fmt;

use crate::{Announce, Peers, Response};

/// Milliseconds since an epoch the caller chose.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Millis(pub u64);

/// The magic in every connect request.
pub const PROTOCOL_ID: u64 = 0x0417_2710_1980;
pub const CONNECT_LEN: usize = 16;
pub const ANNOUNCE_LEN: usize = 98;
/// A connection id is honoured this long after it was issued.
pub const CONNECTION_TTL_MS: u64 = 60_000;
/// Retransmits before giving up: the timeout doubles from 15 s through
/// n = 8, so the last wait is over an hour.
pub const MAX_TRIES: u8 = 8;

const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_ERROR: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpError {
    /// The output buffer cannot hold the packet.
    Full,
    /// A packet shorter than its action requires.
    Short,
    /// An action this crate does not know.
    BadAction(u32),
    /// Peers that are not whole entries.
    BadPeers,
}

impl fmt::Display for UdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("output buffer full"),
            Self::Short => f.write_str("packet too short"),
            Self::BadAction(a) => write!(f, "unknown action {a}"),
            Self::BadPeers => f.write_str("peers are not whole entries"),
        }
    }
}

impl core::error::Error for UdpError {}

pub fn connect_request(tx: u32, out: &mut [u8]) -> Result<usize, UdpError> {
    let out = out.get_mut(..CONNECT_LEN).ok_or(UdpError::Full)?;
    out[..8].copy_from_slice(&PROTOCOL_ID.to_be_bytes());
    out[8..12].copy_from_slice(&ACTION_CONNECT.to_be_bytes());
    out[12..].copy_from_slice(&tx.to_be_bytes());
    Ok(CONNECT_LEN)
}

pub fn announce_request(
    conn: u64,
    tx: u32,
    a: &Announce,
    out: &mut [u8],
) -> Result<usize, UdpError> {
    let out = out.get_mut(..ANNOUNCE_LEN).ok_or(UdpError::Full)?;
    out[..8].copy_from_slice(&conn.to_be_bytes());
    out[8..12].copy_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
    out[12..16].copy_from_slice(&tx.to_be_bytes());
    out[16..36].copy_from_slice(&a.info_hash);
    out[36..56].copy_from_slice(&a.peer_id);
    out[56..64].copy_from_slice(&a.downloaded.to_be_bytes());
    out[64..72].copy_from_slice(&a.left.to_be_bytes());
    out[72..80].copy_from_slice(&a.uploaded.to_be_bytes());
    out[80..84].copy_from_slice(&(a.event as u32).to_be_bytes());
    // IP address zero: the tracker uses the datagram's source.
    out[84..88].fill(0);
    out[88..92].copy_from_slice(&a.key.to_be_bytes());
    let want: i32 = if a.num_want == 0 {
        -1
    } else {
        i32::try_from(a.num_want).unwrap_or(i32::MAX)
    };
    out[92..96].copy_from_slice(&want.to_be_bytes());
    out[96..].copy_from_slice(&a.port.to_be_bytes());
    Ok(ANNOUNCE_LEN)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    Connect {
        tx: u32,
        conn: u64,
    },
    Announce {
        tx: u32,
        interval: u32,
        leechers: u32,
        seeders: u32,
        /// Six bytes an entry, or eighteen when the socket is IPv6.
        peers: &'a [u8],
    },
    Error {
        tx: u32,
        message: &'a [u8],
    },
}

#[inline]
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Decode a reply. `v6` says which socket it arrived on, since the
/// packet itself does not say how wide its peers are.
pub fn parse(bytes: &[u8], v6: bool) -> Result<Packet<'_>, UdpError> {
    if bytes.len() < 8 {
        return Err(UdpError::Short);
    }
    let action = u32_at(bytes, 0);
    let tx = u32_at(bytes, 4);
    match action {
        ACTION_CONNECT => {
            let id = bytes.get(8..16).ok_or(UdpError::Short)?;
            let mut conn = [0u8; 8];
            conn.copy_from_slice(id);
            Ok(Packet::Connect {
                tx,
                conn: u64::from_be_bytes(conn),
            })
        }
        ACTION_ANNOUNCE => {
            let peers = bytes.get(20..).ok_or(UdpError::Short)?;
            let entry = if v6 { 18 } else { 6 };
            if !peers.len().is_multiple_of(entry) {
                return Err(UdpError::BadPeers);
            }
            Ok(Packet::Announce {
                tx,
                interval: u32_at(bytes, 8),
                leechers: u32_at(bytes, 12),
                seeders: u32_at(bytes, 16),
                peers,
            })
        }
        ACTION_ERROR => Ok(Packet::Error {
            tx,
            message: &bytes[8..],
        }),
        a => Err(UdpError::BadAction(a)),
    }
}

/// What a reply meant.
#[derive(Clone, Copy, Debug)]
pub enum Outcome<'a> {
    Response(Response<'a>),
    /// The tracker refused, with its reason.
    Failed(&'a [u8]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Connecting,
    Announcing,
}

/// One tracker's connection and the request in flight to it. Plain data,
/// so a table of them can live in an arena.
#[derive(Clone, Copy, Debug)]
pub struct UdpTracker {
    v6: bool,
    conn: Option<(u64, Millis)>,
    pending: Option<Announce>,
    phase: Phase,
    tx: u32,
    sent: Millis,
    tries: u8,
    gave_up: bool,
    rng: u64,
}

impl UdpTracker {
    /// `seed` starts the transaction ids; make it random per process so a
    /// stale reply from a previous run cannot match. `v6` is the socket's
    /// family, which decides how wide the peers come back.
    pub fn new(seed: u64, v6: bool) -> UdpTracker {
        UdpTracker {
            v6,
            conn: None,
            pending: None,
            phase: Phase::Idle,
            tx: 0,
            sent: Millis(0),
            tries: 0,
            gave_up: false,
            rng: seed | 1,
        }
    }

    /// Ask the tracker. Replaces an announce still waiting to go out; one
    /// already in flight finishes first.
    pub fn announce(&mut self, a: Announce) {
        self.pending = Some(a);
        self.gave_up = false;
    }

    /// A request is out and unanswered.
    pub fn is_busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// The retransmits ran out. Cleared by the next [`UdpTracker::announce`].
    pub fn gave_up(&self) -> bool {
        self.gave_up
    }

    /// The connection id in hand, if it is still fresh.
    fn connection(&self, now: Millis) -> Option<u64> {
        let (id, at) = self.conn?;
        (now.0.saturating_sub(at.0) < CONNECTION_TTL_MS).then_some(id)
    }

    /// When the request in flight is due to go again.
    pub fn poll_timeout(&self) -> Option<Millis> {
        if self.phase == Phase::Idle || self.tries == 0 {
            return None;
        }
        let wait = 15_000u64 << u32::from(self.tries - 1).min(MAX_TRIES.into());
        Some(Millis(self.sent.0.saturating_add(wait)))
    }

    /// The next datagram to send, if one is due: a connect or announce not
    /// yet sent, or one whose timeout passed.
    pub fn poll_transmit(
        &mut self,
        now: Millis,
        out: &mut [u8],
    ) -> Result<Option<usize>, UdpError> {
        if self.phase == Phase::Idle {
            return self.start(now, out);
        }
        if self.poll_timeout().is_some_and(|due| now < due) {
            return Ok(None);
        }
        if self.tries > MAX_TRIES {
            self.phase = Phase::Idle;
            self.pending = None;
            self.conn = None;
            self.gave_up = true;
            return Ok(None);
        }
        self.send(now, out).map(Some)
    }

    /// Begin the pending announce: straight away if a connection id is
    /// fresh, through a connect otherwise.
    fn start(&mut self, now: Millis, out: &mut [u8]) -> Result<Option<usize>, UdpError> {
        if self.pending.is_none() {
            return Ok(None);
        }
        self.phase = if self.connection(now).is_some() {
            Phase::Announcing
        } else {
            Phase::Connecting
        };
        self.tx = self.next_tx();
        self.tries = 0;
        self.send(now, out).map(Some)
    }

    fn send(&mut self, now: Millis, out: &mut [u8]) -> Result<usize, UdpError> {
        self.sent = now;
        self.tries += 1;
        match (self.phase, self.pending, self.connection(now)) {
            (Phase::Announcing, Some(a), Some(conn)) => announce_request(conn, self.tx, &a, out),
            (Phase::Announcing, _, _) => {
                // The id expired while retransmitting. Connect again.
                self.phase = Phase::Connecting;
                connect_request(self.tx, out)
            }
            _ => connect_request(self.tx, out),
        }
    }

    /// A datagram from the tracker. `Ok(None)` is a reply to nothing in
    /// flight, or a connect that moves the announce along.
    pub fn handle_packet<'a>(
        &mut self,
        now: Millis,
        bytes: &'a [u8],
    ) -> Result<Option<Outcome<'a>>, UdpError> {
        let packet = parse(bytes, self.v6)?;
        let tx = match packet {
            Packet::Connect { tx, .. } | Packet::Announce { tx, .. } | Packet::Error { tx, .. } => {
                tx
            }
        };
        if self.phase == Phase::Idle || tx != self.tx {
            return Ok(None);
        }
        Ok(match packet {
            Packet::Connect { conn, .. } => self.on_connect(now, conn),
            Packet::Announce {
                interval,
                leechers,
                seeders,
                peers,
                ..
            } => self.on_announce(interval, leechers, seeders, peers),
            Packet::Error { message, .. } => {
                self.finish();
                // An error to a connect or an announce alike ends it, and the
                // connection id may be what was wrong.
                self.conn = None;
                Some(Outcome::Failed(message))
            }
        })
    }

    fn on_connect(&mut self, now: Millis, conn: u64) -> Option<Outcome<'static>> {
        if self.phase != Phase::Connecting {
            return None;
        }
        self.conn = Some((conn, now));
        self.phase = Phase::Announcing;
        self.tx = self.next_tx();
        self.tries = 0;
        None
    }

    fn on_announce<'a>(
        &mut self,
        interval: u32,
        leechers: u32,
        seeders: u32,
        peers: &'a [u8],
    ) -> Option<Outcome<'a>> {
        if self.phase != Phase::Announcing {
            return None;
        }
        self.finish();
        let (v4, v6) = if self.v6 {
            (&[][..], peers)
        } else {
            (peers, &[][..])
        };
        Some(Outcome::Response(Response {
            interval,
            seeders,
            leechers,
            peers: Peers { v4, v6 },
        }))
    }

    fn finish(&mut self) {
        self.phase = Phase::Idle;
        self.pending = None;
        self.tries = 0;
    }

    fn next_tx(&mut self) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 32) as u32
    }
}

#[cfg(test)]
mod tests;
