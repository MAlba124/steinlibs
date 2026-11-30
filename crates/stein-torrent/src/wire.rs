//! The peer wire protocol, BEP 3. Bytes to a message and back, no state.
//!
//! ```text
//! <len u32 be><id u8><payload>     len 0 is a keep-alive
//! ```

use core::fmt;

pub const HANDSHAKE_LEN: usize = 68;
pub const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";

/// A length prefix above this is not a message, it is a peer filling memory.
/// A bitfield for a million pieces is 128 KiB and a block is 16 KiB, so a
/// megabyte is far above anything honest.
pub const MAX_MESSAGE: u32 = 1 << 20;

/// The longest block a request may ask for. Clients send 16 KiB; libtorrent
/// tolerates up to this and drops the peer past it.
pub const MAX_REQUEST: u32 = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The handshake does not start with the protocol string.
    BadProtocol,
    /// A length prefix past [`MAX_MESSAGE`].
    TooLong(u32),
    /// A message shorter than its id requires.
    Short { id: u8, len: u32 },
    /// The output buffer cannot hold the message.
    Full,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadProtocol => f.write_str("not a BitTorrent handshake"),
            Self::TooLong(n) => write!(f, "message of {n} bytes is too long"),
            Self::Short { id, len } => write!(f, "message id {id} is short at {len} bytes"),
            Self::Full => f.write_str("output buffer full"),
        }
    }
}

impl core::error::Error for WireError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

pub fn encode_handshake(h: &Handshake, out: &mut [u8]) -> Result<usize, WireError> {
    let out = out.get_mut(..HANDSHAKE_LEN).ok_or(WireError::Full)?;
    out[0] = PROTOCOL.len() as u8;
    out[1..20].copy_from_slice(PROTOCOL);
    out[20..28].copy_from_slice(&h.reserved);
    out[28..48].copy_from_slice(&h.info_hash);
    out[48..68].copy_from_slice(&h.peer_id);
    Ok(HANDSHAKE_LEN)
}

/// `None` until all 68 bytes are in. The protocol string is checked as soon
/// as it is there, so a stranger is refused on the first packet.
pub fn decode_handshake(buf: &[u8]) -> Result<Option<Handshake>, WireError> {
    let head = &buf[..buf.len().min(20)];
    let expected = |i: usize| {
        if i == 0 {
            PROTOCOL.len() as u8
        } else {
            PROTOCOL[i - 1]
        }
    };
    if head.iter().enumerate().any(|(i, &b)| b != expected(i)) {
        return Err(WireError::BadProtocol);
    }
    let Some(buf) = buf.get(..HANDSHAKE_LEN) else {
        return Ok(None);
    };
    let mut h = Handshake {
        reserved: [0; 8],
        info_hash: [0; 20],
        peer_id: [0; 20],
    };
    h.reserved.copy_from_slice(&buf[20..28]);
    h.info_hash.copy_from_slice(&buf[28..48]);
    h.peer_id.copy_from_slice(&buf[48..68]);
    Ok(Some(h))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message<'a> {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(&'a [u8]),
    Request {
        index: u32,
        begin: u32,
        length: u32,
    },
    Piece {
        index: u32,
        begin: u32,
        data: &'a [u8],
    },
    Cancel {
        index: u32,
        begin: u32,
        length: u32,
    },
    Port(u16),
    Extended {
        id: u8,
        payload: &'a [u8],
    },
    /// An id this crate does not know. Kept rather than refused, since
    /// extensions arrive faster than clients.
    Unknown {
        id: u8,
        payload: &'a [u8],
    },
}

const CHOKE: u8 = 0;
const UNCHOKE: u8 = 1;
const INTERESTED: u8 = 2;
const NOT_INTERESTED: u8 = 3;
const HAVE: u8 = 4;
const BITFIELD: u8 = 5;
const REQUEST: u8 = 6;
const PIECE: u8 = 7;
const CANCEL: u8 = 8;
const PORT: u8 = 9;
const EXTENDED: u8 = 20;

#[inline]
fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut w = [0u8; 4];
    w.copy_from_slice(&b[at..at + 4]);
    u32::from_be_bytes(w)
}

/// One message off the front of `buf`, and how many bytes it took. `None`
/// when the buffer holds only part of one.
pub fn decode(buf: &[u8]) -> Result<Option<(Message<'_>, usize)>, WireError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32_at(buf, 0);
    if len > MAX_MESSAGE {
        return Err(WireError::TooLong(len));
    }
    if len == 0 {
        return Ok(Some((Message::KeepAlive, 4)));
    }
    let total = 4 + len as usize;
    let Some(body) = buf.get(5..total) else {
        return Ok(None);
    };
    let id = buf[4];
    let short = WireError::Short { id, len };
    let need = |n: usize| if body.len() >= n { Ok(()) } else { Err(short) };
    let msg = match id {
        CHOKE => Message::Choke,
        UNCHOKE => Message::Unchoke,
        INTERESTED => Message::Interested,
        NOT_INTERESTED => Message::NotInterested,
        HAVE => {
            need(4)?;
            Message::Have(u32_at(body, 0))
        }
        BITFIELD => Message::Bitfield(body),
        REQUEST | CANCEL => {
            need(12)?;
            let (index, begin, length) = (u32_at(body, 0), u32_at(body, 4), u32_at(body, 8));
            if id == REQUEST {
                Message::Request {
                    index,
                    begin,
                    length,
                }
            } else {
                Message::Cancel {
                    index,
                    begin,
                    length,
                }
            }
        }
        PIECE => {
            need(8)?;
            Message::Piece {
                index: u32_at(body, 0),
                begin: u32_at(body, 4),
                data: &body[8..],
            }
        }
        PORT => {
            need(2)?;
            Message::Port(u16::from_be_bytes([body[0], body[1]]))
        }
        EXTENDED => {
            need(1)?;
            Message::Extended {
                id: body[0],
                payload: &body[1..],
            }
        }
        _ => Message::Unknown { id, payload: body },
    };
    Ok(Some((msg, total)))
}

/// Encode into `out`, returning the length written.
pub fn encode(msg: &Message, out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = Writer { out, len: 0 };
    match *msg {
        Message::KeepAlive => w.put(&0u32.to_be_bytes())?,
        Message::Choke => w.frame(CHOKE, &[])?,
        Message::Unchoke => w.frame(UNCHOKE, &[])?,
        Message::Interested => w.frame(INTERESTED, &[])?,
        Message::NotInterested => w.frame(NOT_INTERESTED, &[])?,
        Message::Have(i) => w.frame(HAVE, &i.to_be_bytes())?,
        Message::Bitfield(b) => w.frame(BITFIELD, b)?,
        Message::Request {
            index,
            begin,
            length,
        } => w.frame(REQUEST, &triple(index, begin, length))?,
        Message::Cancel {
            index,
            begin,
            length,
        } => w.frame(CANCEL, &triple(index, begin, length))?,
        Message::Piece { index, begin, data } => {
            w.head(PIECE, 8 + data.len())?;
            w.put(&index.to_be_bytes())?;
            w.put(&begin.to_be_bytes())?;
            w.put(data)?;
        }
        Message::Port(p) => w.frame(PORT, &p.to_be_bytes())?,
        Message::Extended { id, payload } => {
            w.head(EXTENDED, 1 + payload.len())?;
            w.put(&[id])?;
            w.put(payload)?;
        }
        Message::Unknown { id, payload } => w.frame(id, payload)?,
    }
    Ok(w.len)
}

/// Bytes [`encode`] needs for a message with `payload` bytes after the id.
#[inline]
pub const fn encoded_len(payload: usize) -> usize {
    5 + payload
}

fn triple(a: u32, b: u32, c: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&a.to_be_bytes());
    out[4..8].copy_from_slice(&b.to_be_bytes());
    out[8..].copy_from_slice(&c.to_be_bytes());
    out
}

struct Writer<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Writer<'_> {
    fn put(&mut self, b: &[u8]) -> Result<(), WireError> {
        let dst = self
            .out
            .get_mut(self.len..self.len + b.len())
            .ok_or(WireError::Full)?;
        dst.copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }

    /// Length prefix and id for a message whose body is `body` bytes.
    fn head(&mut self, id: u8, body: usize) -> Result<(), WireError> {
        self.put(&(1 + body as u32).to_be_bytes())?;
        self.put(&[id])
    }

    fn frame(&mut self, id: u8, body: &[u8]) -> Result<(), WireError> {
        self.head(id, body.len())?;
        self.put(body)
    }
}

#[cfg(test)]
mod tests;
