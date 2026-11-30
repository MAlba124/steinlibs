//! The extension protocol, BEP 10, the metadata exchange over it, BEP 9,
//! and peer exchange, BEP 11.
//!
//! An extended message is wire id 20, then one byte naming the extension,
//! then a payload. Id 0 is the handshake, a dictionary whose `m` maps
//! extension names to the ids the sender will answer to. Metadata travels
//! in 16 KiB pieces as a small dictionary followed by the raw bytes. A PEX
//! message is a dictionary of compact addresses, six bytes each, of peers
//! the sender gained and lost since its last one.

use core::fmt;

use stein_bencode::{Encoder, Kind, Node, ROOT};

/// The bit in the handshake's sixth reserved byte.
pub const RESERVED_BYTE: usize = 5;
pub const RESERVED_BIT: u8 = 0x10;
/// The id this crate answers `ut_metadata` requests on.
pub const UT_METADATA: u8 = 1;
/// The id this crate takes `ut_pex` messages on.
pub const UT_PEX: u8 = 2;
/// Addresses one PEX message carries at most, each way.
pub const PEX_MAX: usize = 50;
/// A compact IPv4 address: four bytes of ip, two of port, big endian.
pub const COMPACT: usize = 6;
/// PEX flags on an added peer.
pub const PEX_SEED: u8 = 0x02;
pub const PEX_REACHABLE: u8 = 0x10;
pub const METADATA_PIECE: usize = 16 * 1024;
/// An info dictionary larger than this is refused, since it is held in
/// memory while it arrives and a peer names the size.
pub const MAX_METADATA: u32 = 8 << 20;
/// Nodes a handshake or a metadata header needs at most.
pub const MAX_NODES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtError {
    Bencode(stein_bencode::BencodeError),
    /// Not the dictionary the message needs.
    Malformed,
    Full,
}

impl fmt::Display for ExtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bencode(e) => write!(f, "bencode: {e}"),
            Self::Malformed => f.write_str("malformed extension message"),
            Self::Full => f.write_str("output buffer full"),
        }
    }
}

impl core::error::Error for ExtError {}

impl From<stein_bencode::BencodeError> for ExtError {
    fn from(e: stein_bencode::BencodeError) -> ExtError {
        ExtError::Bencode(e)
    }
}

impl From<stein_bencode::EncodeError> for ExtError {
    fn from(_: stein_bencode::EncodeError) -> ExtError {
        ExtError::Full
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Handshake {
    /// The id the peer answers `ut_metadata` on, if it speaks it.
    pub ut_metadata: Option<u8>,
    /// The id the peer takes `ut_pex` on, if it speaks it.
    pub ut_pex: Option<u8>,
    pub metadata_size: Option<u32>,
    /// The port the peer listens on, so an incoming one can be passed on.
    pub port: Option<u16>,
}

/// Our handshake: `ut_metadata` on [`UT_METADATA`], `ut_pex` on
/// [`UT_PEX`], the size of the info dictionary when we have it, and our
/// listening port when we have one.
pub fn encode_handshake(
    metadata_size: Option<u32>,
    port: Option<u16>,
    out: &mut [u8],
) -> Result<usize, ExtError> {
    let mut e = Encoder::new(out);
    e.begin_dict()?;
    e.key(b"m")?;
    e.begin_dict()?;
    e.key(b"ut_metadata")?;
    e.int(i64::from(UT_METADATA))?;
    e.key(b"ut_pex")?;
    e.int(i64::from(UT_PEX))?;
    e.end()?;
    if let Some(n) = metadata_size {
        e.key(b"metadata_size")?;
        e.int(i64::from(n))?;
    }
    if let Some(p) = port {
        e.key(b"p")?;
        e.int(i64::from(p))?;
    }
    e.key(b"v")?;
    e.str("steintorrent 0.1")?;
    e.end()?;
    Ok(e.finish()?)
}

pub fn decode_handshake(payload: &[u8]) -> Result<Handshake, ExtError> {
    let mut nodes = [Node::EMPTY; MAX_NODES];
    let doc = stein_bencode::parse_prefix(payload, &mut nodes)?;
    if doc.kind(ROOT) != Some(Kind::Dict) {
        return Err(ExtError::Malformed);
    }
    let m = doc.get_kind(ROOT, b"m", Kind::Dict);
    let id = |name: &[u8]| {
        m.and_then(|m| doc.get_int(m, name))
            .and_then(|v| u8::try_from(v).ok())
            .filter(|&v| v != 0)
    };
    let metadata_size = doc
        .get_int(ROOT, b"metadata_size")
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0 && v <= MAX_METADATA);
    let port = doc
        .get_int(ROOT, b"p")
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&v| v != 0);
    Ok(Handshake {
        ut_metadata: id(b"ut_metadata"),
        ut_pex: id(b"ut_pex"),
        metadata_size,
        port,
    })
}

/// A PEX message: `added` and `dropped` as runs of compact addresses,
/// `added.f` one flag byte per added peer. IPv4 only.
pub fn encode_pex(
    added: &[u8],
    flags: &[u8],
    dropped: &[u8],
    out: &mut [u8],
) -> Result<usize, ExtError> {
    let mut e = Encoder::new(out);
    e.begin_dict()?;
    e.key(b"added")?;
    e.bytes(added)?;
    e.key(b"added.f")?;
    e.bytes(flags)?;
    e.key(b"dropped")?;
    e.bytes(dropped)?;
    e.end()?;
    Ok(e.finish()?)
}

/// The `added` addresses of a PEX message into `out`, whole entries
/// only and as many as fit. Returns the bytes written.
pub fn decode_pex(payload: &[u8], out: &mut [u8]) -> Result<usize, ExtError> {
    let mut nodes = [Node::EMPTY; MAX_NODES];
    let doc = stein_bencode::parse_prefix(payload, &mut nodes)?;
    if doc.kind(ROOT) != Some(Kind::Dict) {
        return Err(ExtError::Malformed);
    }
    let added = doc.get_bytes(ROOT, b"added").unwrap_or(&[]);
    let n = added.len().min(out.len()) / COMPACT * COMPACT;
    out[..n].copy_from_slice(&added[..n]);
    Ok(n)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Meta<'a> {
    Request {
        piece: u32,
    },
    Data {
        piece: u32,
        total_size: u32,
        data: &'a [u8],
    },
    Reject {
        piece: u32,
    },
}

pub fn encode_meta(m: &Meta, out: &mut [u8]) -> Result<usize, ExtError> {
    let (kind, piece, data) = match *m {
        Meta::Request { piece } => (0, piece, None),
        Meta::Data {
            piece,
            total_size,
            data,
        } => (1, piece, Some((total_size, data))),
        Meta::Reject { piece } => (2, piece, None),
    };
    let mut e = Encoder::new(out);
    e.begin_dict()?;
    e.key(b"msg_type")?;
    e.int(kind)?;
    e.key(b"piece")?;
    e.int(i64::from(piece))?;
    if let Some((total, _)) = data {
        e.key(b"total_size")?;
        e.int(i64::from(total))?;
    }
    e.end()?;
    let n = e.finish()?;
    let Some((_, bytes)) = data else {
        return Ok(n);
    };
    let dst = out.get_mut(n..n + bytes.len()).ok_or(ExtError::Full)?;
    dst.copy_from_slice(bytes);
    Ok(n + bytes.len())
}

pub fn decode_meta(payload: &[u8]) -> Result<Meta<'_>, ExtError> {
    let mut nodes = [Node::EMPTY; MAX_NODES];
    let doc = stein_bencode::parse_prefix(payload, &mut nodes)?;
    if doc.kind(ROOT) != Some(Kind::Dict) {
        return Err(ExtError::Malformed);
    }
    let piece = doc
        .get_int(ROOT, b"piece")
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(ExtError::Malformed)?;
    match doc.get_int(ROOT, b"msg_type") {
        Some(0) => Ok(Meta::Request { piece }),
        Some(1) => Ok(Meta::Data {
            piece,
            total_size: doc
                .get_int(ROOT, b"total_size")
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(ExtError::Malformed)?,
            data: &payload[doc.used()..],
        }),
        Some(2) => Ok(Meta::Reject { piece }),
        _ => Err(ExtError::Malformed),
    }
}

/// Bytes of piece `piece` of an info dictionary `total` bytes long.
pub fn piece_len(total: u32, piece: u32) -> u32 {
    let start = piece.saturating_mul(METADATA_PIECE as u32);
    total.saturating_sub(start).min(METADATA_PIECE as u32)
}

pub fn piece_count(total: u32) -> u32 {
    total.div_ceil(METADATA_PIECE as u32)
}

#[cfg(test)]
mod tests;
