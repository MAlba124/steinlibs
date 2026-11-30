//! Fetching the info dictionary from one peer, for a magnet link.
//!
//! ```text
//! handshake --> extended handshake --> request pieces --> caller assembles
//! ```
//!
//! One connection, driven like the swarm: bytes in, bytes out, a phase to
//! read. The fetcher owns no buffers: it says which piece it is ready to
//! ask for, the caller picks one, and each piece's bytes are handed to
//! the caller as they arrive. So several fetchers share one assembly
//! buffer and one bitmap, and the caller verifies the whole.

use core::fmt;

use crate::extension::{self, Meta, RESERVED_BIT, RESERVED_BYTE, UT_METADATA};
use crate::wire::{self, Handshake, Message};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaError {
    BadHandshake,
    WrongTorrent,
    /// The peer does not speak the extension protocol or `ut_metadata`.
    NoExtension,
    /// The peer sent no usable size, or refused a piece.
    Refused,
    Protocol,
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadHandshake => "not a BitTorrent peer",
            Self::WrongTorrent => "peer is on another torrent",
            Self::NoExtension => "peer cannot send metadata",
            Self::Refused => "peer refused metadata",
            Self::Protocol => "protocol error",
        })
    }
}

impl core::error::Error for MetaError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Handshake,
    Extended,
    /// The peer's size is known and no request is out.
    Ready,
    /// A piece was asked for.
    Fetching(u32),
    Failed(MetaError),
}

/// What is queued to send. At most two at a time: a handshake and the
/// extended one that follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Out {
    Handshake,
    ExtHandshake,
    Request(u32),
}

/// Plain data, so a table of fetchers can live in an arena.
#[derive(Clone, Copy)]
pub struct MetaFetch {
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    phase: Phase,
    their_id: u8,
    size: u32,
    out: [Option<Out>; 2],
}

impl MetaFetch {
    /// An outgoing connection: the handshake is queued at once.
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20]) -> MetaFetch {
        MetaFetch {
            info_hash,
            peer_id,
            phase: Phase::Handshake,
            their_id: 0,
            size: 0,
            out: [Some(Out::Handshake), None],
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The info dictionary's size, once the peer said.
    pub fn size(&self) -> Option<u32> {
        (self.size > 0).then_some(self.size)
    }

    /// Ask for a piece. Only while [`Phase::Ready`].
    pub fn request(&mut self, piece: u32) -> bool {
        if self.phase != Phase::Ready || !self.queue(Out::Request(piece)) {
            return false;
        }
        self.phase = Phase::Fetching(piece);
        true
    }

    fn queue(&mut self, o: Out) -> bool {
        let Some(slot) = self.out.iter_mut().find(|s| s.is_none()) else {
            return false;
        };
        *slot = Some(o);
        true
    }

    /// The next message to send, encoded into `out`.
    pub fn poll_transmit(&mut self, out: &mut [u8]) -> Option<usize> {
        let next = self.out[0].take()?;
        self.out[0] = self.out[1].take();
        match next {
            Out::Handshake => {
                let mut reserved = [0u8; 8];
                reserved[RESERVED_BYTE] |= RESERVED_BIT;
                let h = Handshake {
                    reserved,
                    info_hash: self.info_hash,
                    peer_id: self.peer_id,
                };
                wire::encode_handshake(&h, out).ok()
            }
            Out::ExtHandshake => {
                let mut payload = [0u8; 128];
                let n = extension::encode_handshake(None, None, &mut payload).ok()?;
                wire::encode(
                    &Message::Extended {
                        id: 0,
                        payload: &payload[..n],
                    },
                    out,
                )
                .ok()
            }
            Out::Request(piece) => {
                let mut payload = [0u8; 64];
                let n = extension::encode_meta(&Meta::Request { piece }, &mut payload).ok()?;
                wire::encode(
                    &Message::Extended {
                        id: self.their_id,
                        payload: &payload[..n],
                    },
                    out,
                )
                .ok()
            }
        }
    }

    /// Bytes from the peer. Returns how many were consumed; the caller
    /// keeps the rest. A piece's bytes go to `sink` with its number.
    pub fn handle_input(&mut self, bytes: &[u8], sink: &mut dyn FnMut(u32, &[u8])) -> usize {
        let mut at = 0;
        while !matches!(self.phase, Phase::Failed(_)) {
            let n = match self.phase {
                Phase::Handshake => self.on_handshake(&bytes[at..]),
                _ => self.on_message(&bytes[at..], sink),
            };
            if n == 0 {
                break;
            }
            at += n;
        }
        at
    }

    fn fail(&mut self, e: MetaError) -> usize {
        self.phase = Phase::Failed(e);
        0
    }

    fn on_handshake(&mut self, bytes: &[u8]) -> usize {
        let h = match wire::decode_handshake(bytes) {
            Ok(Some(h)) => h,
            Ok(None) => return 0,
            Err(_) => return self.fail(MetaError::BadHandshake),
        };
        if h.info_hash != self.info_hash {
            return self.fail(MetaError::WrongTorrent);
        }
        if h.reserved[RESERVED_BYTE] & RESERVED_BIT == 0 {
            return self.fail(MetaError::NoExtension);
        }
        self.queue(Out::ExtHandshake);
        self.phase = Phase::Extended;
        wire::HANDSHAKE_LEN
    }

    fn on_message(&mut self, bytes: &[u8], sink: &mut dyn FnMut(u32, &[u8])) -> usize {
        let (msg, n) = match wire::decode(bytes) {
            Ok(Some(m)) => m,
            Ok(None) => return 0,
            Err(_) => return self.fail(MetaError::Protocol),
        };
        match msg {
            Message::Extended { id: 0, payload } => self.on_ext_handshake(payload),
            Message::Extended { id, payload } if id == UT_METADATA => self.on_meta(payload, sink),
            // Bitfields, haves and chokes are none of this connection's
            // business.
            _ => (),
        }
        n
    }

    fn on_ext_handshake(&mut self, payload: &[u8]) {
        let Ok(h) = extension::decode_handshake(payload) else {
            self.phase = Phase::Failed(MetaError::Protocol);
            return;
        };
        let (Some(id), Some(size)) = (h.ut_metadata, h.metadata_size) else {
            self.phase = Phase::Failed(if h.ut_metadata.is_none() {
                MetaError::NoExtension
            } else {
                MetaError::Refused
            });
            return;
        };
        if self.phase != Phase::Extended {
            return;
        }
        self.their_id = id;
        self.size = size;
        self.phase = Phase::Ready;
    }

    fn on_meta(&mut self, payload: &[u8], sink: &mut dyn FnMut(u32, &[u8])) {
        let Phase::Fetching(asked) = self.phase else {
            return;
        };
        match extension::decode_meta(payload) {
            Ok(Meta::Data { piece, data, .. }) if piece == asked => {
                let want = extension::piece_len(self.size, piece) as usize;
                if data.len() < want || want == 0 {
                    self.phase = Phase::Failed(MetaError::Protocol);
                    return;
                }
                sink(piece, &data[..want]);
                self.phase = Phase::Ready;
            }
            Ok(Meta::Data { .. }) => (),
            Ok(Meta::Reject { .. }) => self.phase = Phase::Failed(MetaError::Refused),
            // A request from the peer; nothing to give it.
            Ok(Meta::Request { .. }) => (),
            Err(_) => self.phase = Phase::Failed(MetaError::Protocol),
        }
    }
}

/// Bytes a `.torrent` around an info dictionary with `trackers` needs,
/// for sizing the buffer [`wrap_info`] writes into.
pub fn wrapped_len(info_len: usize, trackers: &[&[u8]]) -> usize {
    64 + info_len + trackers.iter().map(|t| t.len() + 16).sum::<usize>()
}

/// A `.torrent` around an info dictionary, with trackers, into `out`, so a
/// magnet's metadata goes through the same parser as a file. Returns the
/// length written.
pub fn wrap_info(info: &[u8], trackers: &[&[u8]], out: &mut [u8]) -> Option<usize> {
    let mut e = stein_bencode::Encoder::new(out);
    let r = (|| {
        e.begin_dict()?;
        if let Some(first) = trackers.first() {
            e.key(b"announce")?;
            e.bytes(first)?;
            e.key(b"announce-list")?;
            e.begin_list()?;
            for t in trackers {
                e.begin_list()?;
                e.bytes(t)?;
                e.end()?;
            }
            e.end()?;
        }
        e.key(b"info")?;
        Ok::<(), stein_bencode::EncodeError>(())
    })();
    r.ok()?;
    let n = e.len();
    let end = n + info.len() + 1;
    let tail = out.get_mut(n..end)?;
    tail[..info.len()].copy_from_slice(info);
    tail[info.len()] = b'e';
    Some(end)
}

#[cfg(test)]
mod tests;
