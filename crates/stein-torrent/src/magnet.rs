//! Magnet links, BEP 9: an infohash and, optionally, a name and trackers.
//!
//! ```text
//! magnet:?xt=urn:btih:<40 hex or 32 base32>&dn=<name>&tr=<url>&tr=<url>
//! ```
//!
//! Parsed in place. Values stay percent encoded; [`Magnet::params`] hands
//! them out raw and `stein_url::percent_decode` turns one into bytes.

use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MagnetError {
    /// Not a `magnet:?` link.
    NotMagnet,
    /// No `xt=urn:btih:` hash.
    NoHash,
    /// A hash that is neither 40 hex digits nor 32 base32 characters.
    BadHash,
}

impl fmt::Display for MagnetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotMagnet => "not a magnet link",
            Self::NoHash => "magnet link without an infohash",
            Self::BadHash => "malformed infohash",
        })
    }
}

impl core::error::Error for MagnetError {}

#[derive(Clone, Copy, Debug)]
pub struct Magnet<'a> {
    pub info_hash: [u8; 20],
    query: &'a [u8],
}

pub fn parse(uri: &[u8]) -> Result<Magnet<'_>, MagnetError> {
    let query = uri
        .strip_prefix(b"magnet:?")
        .or_else(|| uri.strip_prefix(b"MAGNET:?"))
        .ok_or(MagnetError::NotMagnet)?;
    let m = Magnet {
        info_hash: [0; 20],
        query,
    };
    let xt = m
        .params(b"xt")
        .find_map(|v| v.strip_prefix(b"urn:btih:"))
        .ok_or(MagnetError::NoHash)?;
    let info_hash = match xt.len() {
        40 => hex(xt),
        32 => base32(xt),
        _ => None,
    }
    .ok_or(MagnetError::BadHash)?;
    Ok(Magnet { info_hash, query })
}

impl<'a> Magnet<'a> {
    /// Every value of `key`, still percent encoded.
    pub fn params(&self, key: &'a [u8]) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.query.split(|&b| b == b'&').filter_map(move |kv| {
            let (k, v) = split_eq(kv)?;
            (k == key).then_some(v)
        })
    }

    /// The display name, percent encoded.
    pub fn name(&self) -> Option<&'a [u8]> {
        self.params(b"dn").next()
    }

    /// Tracker URLs, percent encoded.
    pub fn trackers(&self) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.params(b"tr")
    }
}

fn split_eq(kv: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = kv.iter().position(|&b| b == b'=')?;
    Some((&kv[..at], &kv[at + 1..]))
}

fn hex(s: &[u8]) -> Option<[u8; 20]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 20];
    for (i, pair) in s.as_chunks::<2>().0.iter().enumerate() {
        out[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

/// RFC 4648 base32, which some older links use for the hash.
fn base32(s: &[u8]) -> Option<[u8; 20]> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a'),
        b'2'..=b'7' => Some(c - b'2' + 26),
        _ => None,
    };
    let mut out = [0u8; 20];
    let mut acc = 0u64;
    let mut bits = 0u32;
    let mut at = 0;
    for &c in s {
        acc = acc << 5 | u64::from(value(c)?);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[at] = (acc >> bits) as u8;
            at += 1;
        }
    }
    (at == 20).then_some(out)
}

#[cfg(test)]
mod tests;
