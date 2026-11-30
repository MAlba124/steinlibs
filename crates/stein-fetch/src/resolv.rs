//! Turning a hostname into an address.
//!
//! `getaddrinfo` blocks the calling thread, which is exactly what an event
//! loop cannot afford: resolving forty feed hostnames would mean forty threads
//! or forty stalls. So this speaks DNS directly, over the same driver
//! everything else uses, and a resolution in flight costs one operation slot
//! like any other.
//!
//! What is here is a *stub* resolver, the same thing libc implements: ask a
//! configured recursive server and believe the answer. No cache, no recursion
//! from the root, no DNSSEC.
//!
//! # What is and is not defended against
//!
//! The socket is connected to the server, so the kernel drops replies from any
//! other address; the id and the question are both checked against what was
//! asked. That defeats an off-path forger, who has to guess all three. It does
//! nothing against anyone who can see the query, and is not meant to: the
//! answer to that is DNSSEC or DNS over TLS, and neither is here.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use stein_dns::{Data, Query, Rcode, Record, Storage, Type, decode, encode, matches_query};

use crate::error::FetchError;

const RESOLV_CONF: &str = "/etc/resolv.conf";

/// Where to ask when `resolv.conf` says nothing usable.
///
/// A guess, but the one most likely to be right: it is where systemd-resolved
/// listens, and a machine whose configuration this cannot read is very often
/// running it.
const FALLBACK: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53)), 53);

/// Largest reply worth accepting, matching the EDNS0 size the query
/// advertises. Anything bigger means the server ignored it.
pub const MAX_REPLY: usize = 1232;

/// Records to make room for. A name behind a chain of aliases needs several,
/// and a server padding its answer should not be able to make decoding fail.
const MAX_RECORDS: usize = 32;

/// Bytes of name arena. Every name in a reply is materialised into this.
const MAX_NAMES: usize = 4096;

/// The servers to ask, in file order.
///
/// Fails soft: a machine with no readable `resolv.conf` gets a usable resolver
/// rather than an error at the first fetch.
pub fn nameservers() -> Vec<SocketAddr> {
    let found = std::fs::read_to_string(RESOLV_CONF)
        .map(|s| parse_conf(&s))
        .unwrap_or_default();
    if found.is_empty() {
        return vec![FALLBACK];
    }
    found
}

/// Every `nameserver` line of a `resolv.conf`.
pub fn parse_conf(src: &str) -> Vec<SocketAddr> {
    src.lines().filter_map(server_on).collect()
}

/// One line, if it names a server.
fn server_on(line: &str) -> Option<SocketAddr> {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let rest = line.strip_prefix("nameserver")?;
    // "nameserverfoo" is not a nameserver line.
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let addr = rest.trim();
    // A scope suffix, `fe80::1%eth0`, is not part of the address.
    let bare = addr.split('%').next().unwrap_or(addr);
    let ip: IpAddr = bare.parse().ok()?;
    Some(SocketAddr::new(ip, 53))
}

/// Build a query for `host`, returning how many bytes it occupies.
///
/// `id` must be unpredictable. On a connected socket it and the question are
/// the only things separating a real answer from a forged one, so a counter
/// here would give away half the defence.
pub fn question(host: &str, kind: Type, id: u16, out: &mut [u8]) -> Result<usize, FetchError> {
    encode(&Query::new(host, kind, id), out).map_err(FetchError::Dns)
}

/// What a reply yielded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// An address to connect to.
    Address(IpAddr),
    /// The name exists but holds no address of this kind. Worth asking for the
    /// other family rather than giving up.
    NoAddress,
    /// The name does not exist. Asking again will not change that.
    NoSuchName,
}

/// Read a reply, refusing one that does not answer the question asked.
///
/// On UDP a reply is whatever arrives first, so this check is not a formality.
pub fn answer(src: &[u8], asked: &Query<'_>) -> Result<Answer, FetchError> {
    let mut records = [Record::default(); MAX_RECORDS];
    let mut names = [0u8; MAX_NAMES];
    let mut store = Storage::new(&mut records, &mut names);
    let reply = decode(src, &mut store).map_err(FetchError::Dns)?;
    if !matches_query(&reply, &names, asked) {
        return Err(FetchError::DnsMismatch);
    }
    if reply.rcode == Rcode::NxDomain {
        return Ok(Answer::NoSuchName);
    }
    if reply.rcode != Rcode::NoError {
        return Err(FetchError::DnsRefused(reply.rcode));
    }
    // Truncation is only a problem if the part that arrived holds no address.
    // A server that sent one and flagged the rest has still answered.
    match first_address(reply.answers(&records)) {
        Some(ip) => Ok(Answer::Address(ip)),
        None if reply.is_truncated() => Err(FetchError::DnsTruncated),
        None => Ok(Answer::NoAddress),
    }
}

/// The first address in the answer section.
///
/// Aliases are not walked. A recursive server that answers with a `CNAME` also
/// returns the addresses it resolved to, in the same section, so following the
/// chain here would only be a way to disagree with it.
fn first_address(records: &[Record]) -> Option<IpAddr> {
    records.iter().find_map(address_of)
}

fn address_of(r: &Record) -> Option<IpAddr> {
    match r.data {
        Data::A(o) => Some(IpAddr::V4(Ipv4Addr::from(o))),
        Data::Aaaa(o) => Some(IpAddr::V6(Ipv6Addr::from(o))),
        _ => None,
    }
}

/// Which record type to ask for, for a host the caller has not resolved.
pub fn kind_for(prefer_v6: bool) -> Type {
    if prefer_v6 { Type::AAAA } else { Type::A }
}

#[cfg(test)]
mod tests;
