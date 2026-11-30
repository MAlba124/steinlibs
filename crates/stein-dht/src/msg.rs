//! KRPC: queries, responses and errors as bencoded datagrams.

use core::fmt;
use core::net::{Ipv4Addr, SocketAddrV4};

use stein_bencode::{Doc, Encoder, Kind, Node, ROOT};

pub type Id = [u8; 20];

/// Bencode nodes a message needs at most. A get_peers reply can carry a
/// hundred values, each its own node, on top of the dictionary around
/// them.
pub const MAX_NODES: usize = 1024;
/// Bytes a KRPC datagram is allowed. Compact nodes and values keep even a
/// full response under a kilobyte.
pub const MAX_PACKET: usize = 1500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhtError {
    Bencode(stein_bencode::BencodeError),
    /// Not a KRPC message: no `y`, no `t`, or a shape the type forbids.
    Malformed,
    /// A query this node does not answer.
    UnknownQuery,
    /// The output buffer is full.
    Full,
}

impl fmt::Display for DhtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bencode(e) => write!(f, "bencode: {e}"),
            Self::Malformed => f.write_str("not a KRPC message"),
            Self::UnknownQuery => f.write_str("unknown query"),
            Self::Full => f.write_str("output buffer full"),
        }
    }
}

impl core::error::Error for DhtError {}

impl From<stein_bencode::BencodeError> for DhtError {
    fn from(e: stein_bencode::BencodeError) -> DhtError {
        DhtError::Bencode(e)
    }
}

impl From<stein_bencode::EncodeError> for DhtError {
    fn from(_: stein_bencode::EncodeError) -> DhtError {
        DhtError::Full
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query<'a> {
    Ping,
    FindNode {
        target: Id,
    },
    GetPeers {
        info_hash: Id,
    },
    AnnouncePeer {
        info_hash: Id,
        port: u16,
        token: &'a [u8],
        implied_port: bool,
    },
}

/// A response, with its compact nodes and values left in the reply.
#[derive(Clone, Copy, Debug)]
pub struct Response<'a> {
    pub id: Id,
    /// Compact node info, 26 bytes each.
    pub nodes: &'a [u8],
    pub token: Option<&'a [u8]>,
    doc: Doc<'a>,
    values: Option<u32>,
}

impl<'a> Response<'a> {
    pub fn node_infos(&self) -> impl Iterator<Item = (Id, SocketAddrV4)> + 'a {
        self.nodes.as_chunks::<26>().0.iter().map(|c| {
            let mut id = [0u8; 20];
            id.copy_from_slice(&c[..20]);
            (id, addr_of(&c[20..26]))
        })
    }

    /// Peers the node knows for the hash, from `values`.
    pub fn peers(&self) -> impl Iterator<Item = SocketAddrV4> + 'a {
        let doc = self.doc;
        self.values
            .into_iter()
            .flat_map(move |v| doc.children(v))
            .filter_map(move |i| doc.bytes(i))
            .filter(|b| b.len() == 6)
            .map(addr_of)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Message<'a> {
    Query {
        tx: &'a [u8],
        id: Id,
        query: Query<'a>,
    },
    Response {
        tx: &'a [u8],
        response: Response<'a>,
    },
    Error {
        tx: &'a [u8],
        code: i64,
        message: &'a [u8],
    },
}

fn id_of(b: &[u8]) -> Option<Id> {
    let mut id = [0u8; 20];
    id.copy_from_slice(b.get(..20)?);
    (b.len() == 20).then_some(id)
}

pub fn addr_of(b: &[u8]) -> SocketAddrV4 {
    SocketAddrV4::new(
        Ipv4Addr::new(b[0], b[1], b[2], b[3]),
        u16::from_be_bytes([b[4], b[5]]),
    )
}

pub fn compact(a: SocketAddrV4) -> [u8; 6] {
    let mut out = [0u8; 6];
    out[..4].copy_from_slice(&a.ip().octets());
    out[4..].copy_from_slice(&a.port().to_be_bytes());
    out
}

/// Read one datagram. `nodes` must hold [`MAX_NODES`].
pub fn decode<'a>(bytes: &'a [u8], nodes: &'a mut [Node]) -> Result<Message<'a>, DhtError> {
    let doc = stein_bencode::parse_prefix(bytes, nodes)?;
    if doc.kind(ROOT) != Some(Kind::Dict) {
        return Err(DhtError::Malformed);
    }
    let tx = doc.get_bytes(ROOT, b"t").ok_or(DhtError::Malformed)?;
    match doc.get_bytes(ROOT, b"y") {
        Some(b"q") => decode_query(&doc, tx),
        Some(b"r") => decode_response(&doc, tx),
        Some(b"e") => {
            let e = doc
                .get_kind(ROOT, b"e", Kind::List)
                .ok_or(DhtError::Malformed)?;
            let mut items = doc.children(e);
            let code = items.next().and_then(|i| doc.int(i)).unwrap_or(0);
            let message = items.next().and_then(|i| doc.bytes(i)).unwrap_or(b"");
            Ok(Message::Error { tx, code, message })
        }
        _ => Err(DhtError::Malformed),
    }
}

fn decode_query<'a>(doc: &Doc<'a>, tx: &'a [u8]) -> Result<Message<'a>, DhtError> {
    let a = doc
        .get_kind(ROOT, b"a", Kind::Dict)
        .ok_or(DhtError::Malformed)?;
    let id = doc
        .get_bytes(a, b"id")
        .and_then(id_of)
        .ok_or(DhtError::Malformed)?;
    let hash = |key: &[u8]| {
        doc.get_bytes(a, key)
            .and_then(id_of)
            .ok_or(DhtError::Malformed)
    };
    let query = match doc.get_bytes(ROOT, b"q") {
        Some(b"ping") => Query::Ping,
        Some(b"find_node") => Query::FindNode {
            target: hash(b"target")?,
        },
        Some(b"get_peers") => Query::GetPeers {
            info_hash: hash(b"info_hash")?,
        },
        Some(b"announce_peer") => Query::AnnouncePeer {
            info_hash: hash(b"info_hash")?,
            port: doc
                .get_int(a, b"port")
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(0),
            token: doc.get_bytes(a, b"token").ok_or(DhtError::Malformed)?,
            implied_port: doc.get_int(a, b"implied_port") == Some(1),
        },
        _ => return Err(DhtError::UnknownQuery),
    };
    Ok(Message::Query { tx, id, query })
}

fn decode_response<'a>(doc: &Doc<'a>, tx: &'a [u8]) -> Result<Message<'a>, DhtError> {
    let r = doc
        .get_kind(ROOT, b"r", Kind::Dict)
        .ok_or(DhtError::Malformed)?;
    let id = doc
        .get_bytes(r, b"id")
        .and_then(id_of)
        .ok_or(DhtError::Malformed)?;
    let nodes = doc.get_bytes(r, b"nodes").unwrap_or(&[]);
    let nodes = &nodes[..nodes.len() - nodes.len() % 26];
    Ok(Message::Response {
        tx,
        response: Response {
            id,
            nodes,
            token: doc.get_bytes(r, b"token"),
            doc: *doc,
            values: doc.get_kind(r, b"values", Kind::List),
        },
    })
}

pub fn encode_query(tx: &[u8], id: &Id, q: &Query, out: &mut [u8]) -> Result<usize, DhtError> {
    let mut e = Encoder::new(out);
    e.begin_dict()?;
    e.key(b"a")?;
    e.begin_dict()?;
    e.key(b"id")?;
    e.bytes(id)?;
    match *q {
        Query::Ping => (),
        Query::FindNode { target } => {
            e.key(b"target")?;
            e.bytes(&target)?;
        }
        Query::GetPeers { info_hash } => {
            e.key(b"info_hash")?;
            e.bytes(&info_hash)?;
        }
        Query::AnnouncePeer {
            info_hash,
            port,
            token,
            implied_port,
        } => {
            e.key(b"implied_port")?;
            e.int(i64::from(implied_port))?;
            e.key(b"info_hash")?;
            e.bytes(&info_hash)?;
            e.key(b"port")?;
            e.int(i64::from(port))?;
            e.key(b"token")?;
            e.bytes(token)?;
        }
    }
    e.end()?;
    e.key(b"q")?;
    e.bytes(match q {
        Query::Ping => b"ping",
        Query::FindNode { .. } => b"find_node",
        Query::GetPeers { .. } => b"get_peers",
        Query::AnnouncePeer { .. } => b"announce_peer",
    })?;
    e.key(b"t")?;
    e.bytes(tx)?;
    e.key(b"y")?;
    e.bytes(b"q")?;
    e.end()?;
    Ok(e.finish()?)
}

/// A response with whatever of nodes, token and values applies.
pub fn encode_response(
    tx: &[u8],
    id: &Id,
    nodes: &[u8],
    token: Option<&[u8]>,
    values: &[SocketAddrV4],
    out: &mut [u8],
) -> Result<usize, DhtError> {
    let mut e = Encoder::new(out);
    e.begin_dict()?;
    e.key(b"r")?;
    e.begin_dict()?;
    e.key(b"id")?;
    e.bytes(id)?;
    if !nodes.is_empty() {
        e.key(b"nodes")?;
        e.bytes(nodes)?;
    }
    if let Some(t) = token {
        e.key(b"token")?;
        e.bytes(t)?;
    }
    if !values.is_empty() {
        e.key(b"values")?;
        e.begin_list()?;
        for v in values {
            e.bytes(&compact(*v))?;
        }
        e.end()?;
    }
    e.end()?;
    e.key(b"t")?;
    e.bytes(tx)?;
    e.key(b"y")?;
    e.bytes(b"r")?;
    e.end()?;
    Ok(e.finish()?)
}

pub fn encode_error(
    tx: &[u8],
    code: i64,
    message: &[u8],
    out: &mut [u8],
) -> Result<usize, DhtError> {
    let mut e = Encoder::new(out);
    e.begin_dict()?;
    e.key(b"e")?;
    e.begin_list()?;
    e.int(code)?;
    e.bytes(message)?;
    e.end()?;
    e.key(b"t")?;
    e.bytes(tx)?;
    e.key(b"y")?;
    e.bytes(b"e")?;
    e.end()?;
    Ok(e.finish()?)
}

#[cfg(test)]
mod tests;
