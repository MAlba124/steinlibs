//! Trackers, without sockets.
//!
//! ```text
//! http://  announce_path --> stein-http --> parse_response --> peers
//! udp://   UdpTracker::poll_transmit --> socket --> handle_packet --> peers
//! ```
//!
//! An HTTP tracker is an HTTP request, so this crate only builds the path
//! and reads the bencoded reply; `stein-http` and `stein-io` carry it. A UDP
//! tracker is its own little protocol, BEP 15, with a connection handshake,
//! transaction ids and a retransmit schedule, so [`UdpTracker`] keeps that
//! state and the caller moves datagrams.
//!
//! No allocation. Peers come back as an iterator over the reply bytes.

#![no_std]

#[cfg(test)]
extern crate std;

use core::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

pub mod http;
pub mod udp;

pub use http::HttpError;
pub use udp::{UdpError, UdpTracker};

/// What a client tells the tracker about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Announce {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    /// The port we accept connections on.
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    /// Bytes still wanted. Zero marks a seeder.
    pub left: u64,
    pub event: Event,
    /// Random per session, so a tracker can tell a client that changed IP
    /// from a new one.
    pub key: u32,
    /// Peers asked for, or zero for the tracker's default.
    pub num_want: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Event {
    None = 0,
    Completed = 1,
    Started = 2,
    Stopped = 3,
}

/// A tracker's answer.
#[derive(Clone, Copy, Debug)]
pub struct Response<'a> {
    /// Seconds until the next announce.
    pub interval: u32,
    pub seeders: u32,
    pub leechers: u32,
    pub peers: Peers<'a>,
}

/// Peers in the compact form of BEP 23: six bytes each for IPv4, eighteen
/// for IPv6, network order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Peers<'a> {
    pub v4: &'a [u8],
    pub v6: &'a [u8],
}

impl<'a> Peers<'a> {
    pub fn len(&self) -> usize {
        self.v4.len() / 6 + self.v6.len() / 18
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> PeerIter<'a> {
        PeerIter {
            v4: self.v4.as_chunks::<6>().0.iter(),
            v6: self.v6.as_chunks::<18>().0.iter(),
        }
    }
}

impl<'a> IntoIterator for Peers<'a> {
    type Item = SocketAddr;
    type IntoIter = PeerIter<'a>;

    fn into_iter(self) -> PeerIter<'a> {
        self.iter()
    }
}

pub struct PeerIter<'a> {
    v4: core::slice::Iter<'a, [u8; 6]>,
    v6: core::slice::Iter<'a, [u8; 18]>,
}

impl Iterator for PeerIter<'_> {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<SocketAddr> {
        if let Some(c) = self.v4.next() {
            let ip = Ipv4Addr::new(c[0], c[1], c[2], c[3]);
            let port = u16::from_be_bytes([c[4], c[5]]);
            return Some(SocketAddr::V4(SocketAddrV4::new(ip, port)));
        }
        let c = self.v6.next()?;
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&c[..16]);
        let port = u16::from_be_bytes([c[16], c[17]]);
        Some(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::from(octets),
            port,
            0,
            0,
        )))
    }
}

/// Which protocol a tracker URL speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Http,
    Udp,
}

/// The protocol of a tracker URL, or `None` for one this crate cannot
/// speak, such as `wss://`.
pub fn kind(url: &[u8]) -> Option<Kind> {
    let scheme = url.iter().position(|&b| b == b':')?;
    let s = &url[..scheme];
    if s.eq_ignore_ascii_case(b"http") || s.eq_ignore_ascii_case(b"https") {
        return Some(Kind::Http);
    }
    if s.eq_ignore_ascii_case(b"udp") {
        return Some(Kind::Udp);
    }
    None
}

/// The host and port of a `udp://host:port/...` tracker URL. The host is
/// returned as written, a name to resolve or an IP literal, since this
/// crate has no resolver.
pub fn udp_host(url: &[u8]) -> Option<(&[u8], u16)> {
    let rest = url
        .strip_prefix(b"udp://")
        .or_else(|| url.strip_prefix(b"UDP://"))?;
    let end = rest
        .iter()
        .position(|&b| b == b'/' || b == b'?')
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let (host, port) = if let Some(close) = authority.iter().position(|&b| b == b']') {
        // `[v6]:port`
        let host = authority.get(1..close)?;
        let port = authority.get(close + 1..)?.strip_prefix(b":")?;
        (host, port)
    } else {
        let colon = authority.iter().rposition(|&b| b == b':')?;
        (&authority[..colon], &authority[colon + 1..])
    };
    if host.is_empty() {
        return None;
    }
    let port = core::str::from_utf8(port).ok()?.parse().ok()?;
    Some((host, port))
}

#[cfg(test)]
mod tests;
