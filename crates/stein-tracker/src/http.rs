//! The HTTP tracker protocol of BEP 3, with compact peers from BEP 23.
//!
//! The request is a GET whose query carries the announce; the reply is a
//! bencoded dictionary. Only the path is built here, since the request line,
//! the host header and the connection are `stein-http`'s.

use core::fmt;

use stein_bencode::{BencodeError, Kind, Node, ROOT};
use stein_url::Url;

use crate::{Announce, Event, Peers, Response};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// The path buffer cannot hold the request.
    Full,
    Bencode(BencodeError),
    /// The reply is not a dictionary with an interval.
    BadReply,
    /// A peers string that is not a whole number of entries.
    BadPeers,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("path buffer full"),
            Self::Bencode(e) => write!(f, "reply: {e}"),
            Self::BadReply => f.write_str("reply is not a tracker response"),
            Self::BadPeers => f.write_str("peers are not whole entries"),
        }
    }
}

impl core::error::Error for HttpError {}

impl From<BencodeError> for HttpError {
    fn from(e: BencodeError) -> HttpError {
        HttpError::Bencode(e)
    }
}

/// The request target: the tracker's path and query, with the announce
/// parameters appended. Binary fields are percent encoded byte by byte, as
/// the trackers expect, and a query the URL already had is kept in front.
pub fn announce_path(url: &Url, a: &Announce, out: &mut [u8]) -> Result<usize, HttpError> {
    let mut w = Writer { out, len: 0 };
    let path = url.path();
    w.put(if path.is_empty() { b"/" } else { path })?;
    w.put(b"?")?;
    if url.has_query() && !url.query().is_empty() {
        w.put(url.query())?;
        w.put(b"&")?;
    }
    w.put(b"info_hash=")?;
    w.escaped(&a.info_hash)?;
    w.put(b"&peer_id=")?;
    w.escaped(&a.peer_id)?;
    w.put(b"&port=")?;
    w.decimal(u64::from(a.port))?;
    w.put(b"&uploaded=")?;
    w.decimal(a.uploaded)?;
    w.put(b"&downloaded=")?;
    w.decimal(a.downloaded)?;
    w.put(b"&left=")?;
    w.decimal(a.left)?;
    w.put(b"&compact=1&key=")?;
    w.decimal(u64::from(a.key))?;
    if a.num_want > 0 {
        w.put(b"&numwant=")?;
        w.decimal(u64::from(a.num_want))?;
    }
    let event: &[u8] = match a.event {
        Event::None => b"",
        Event::Completed => b"&event=completed",
        Event::Started => b"&event=started",
        Event::Stopped => b"&event=stopped",
    };
    w.put(event)?;
    Ok(w.len)
}

/// What a tracker said, once the reply parsed.
#[derive(Clone, Copy, Debug)]
pub enum Reply<'a> {
    Ok(Response<'a>),
    /// The tracker refused, with its reason.
    Failed(&'a [u8]),
}

/// How many nodes [`parse_response`] needs, to size the slice it takes.
pub fn count_nodes(bytes: &[u8]) -> Result<usize, HttpError> {
    Ok(stein_bencode::count(bytes)?)
}

/// Read a reply body. Peers in the dictionary form of BEP 3 are accepted
/// when they carry IP literals, since a name would need a resolver, and
/// are copied into `scratch` in compact form; `scratch` may be empty when
/// the tracker was asked for compact peers and complied.
pub fn parse_response<'a>(
    bytes: &'a [u8],
    nodes: &'a mut [Node],
    scratch: &'a mut [u8],
) -> Result<Reply<'a>, HttpError> {
    let doc = stein_bencode::parse(bytes, nodes)?;
    if doc.kind(ROOT) != Some(Kind::Dict) {
        return Err(HttpError::BadReply);
    }
    if let Some(reason) = doc.get_bytes(ROOT, b"failure reason") {
        return Ok(Reply::Failed(reason));
    }
    let interval = doc
        .get_int(ROOT, b"interval")
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(HttpError::BadReply)?;
    let count = |key: &[u8]| {
        doc.get_int(ROOT, key)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0)
    };
    let v6 = doc.get_bytes(ROOT, b"peers6").unwrap_or(&[]);
    if !v6.len().is_multiple_of(18) {
        return Err(HttpError::BadPeers);
    }
    let v4 = match doc.get(ROOT, b"peers").map(|p| (p, doc.kind(p))) {
        None => &[][..],
        Some((p, Some(Kind::Bytes))) => {
            let b = doc.bytes(p).unwrap_or(&[]);
            if !b.len().is_multiple_of(6) {
                return Err(HttpError::BadPeers);
            }
            b
        }
        Some((p, Some(Kind::List))) => {
            let n = compact_from_list(&doc, p, scratch);
            &scratch[..n]
        }
        Some(_) => return Err(HttpError::BadPeers),
    };
    Ok(Reply::Ok(Response {
        interval,
        seeders: count(b"complete"),
        leechers: count(b"incomplete"),
        peers: Peers { v4, v6 },
    }))
}

/// Dictionary peers into compact IPv4 entries. Entries that do not fit, or
/// are not IPv4 literals with a port, are skipped.
fn compact_from_list(doc: &stein_bencode::Doc, list: u32, scratch: &mut [u8]) -> usize {
    let mut n = 0;
    for p in doc.children(list) {
        let Some(ip) = doc
            .get_str(p, b"ip")
            .and_then(|s| s.parse::<core::net::Ipv4Addr>().ok())
        else {
            continue;
        };
        let Some(port) = doc.get_int(p, b"port").and_then(|v| u16::try_from(v).ok()) else {
            continue;
        };
        let Some(slot) = scratch.get_mut(n..n + 6) else {
            break;
        };
        slot[..4].copy_from_slice(&ip.octets());
        slot[4..].copy_from_slice(&port.to_be_bytes());
        n += 6;
    }
    n
}

struct Writer<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Writer<'_> {
    fn put(&mut self, b: &[u8]) -> Result<(), HttpError> {
        let dst = self
            .out
            .get_mut(self.len..self.len + b.len())
            .ok_or(HttpError::Full)?;
        dst.copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }

    /// Every byte as `%XX`. Unreserved bytes could pass through, but the
    /// fields this is for are hashes and ids, so it is not worth the
    /// branch.
    fn escaped(&mut self, b: &[u8]) -> Result<(), HttpError> {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for &x in b {
            self.put(&[b'%', HEX[usize::from(x >> 4)], HEX[usize::from(x & 15)]])?;
        }
        Ok(())
    }

    fn decimal(&mut self, v: u64) -> Result<(), HttpError> {
        let mut buf = [0u8; 20];
        let mut at = buf.len() - 1;
        let mut v = v;
        buf[at] = b'0' + (v % 10) as u8;
        v /= 10;
        while v != 0 {
            at -= 1;
            buf[at] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.put(&buf[at..])
    }
}

#[cfg(test)]
mod tests;
