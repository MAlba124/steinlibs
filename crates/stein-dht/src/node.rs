//! The node: a routing table, queries in flight, searches under way.
//!
//! Everything is a fixed table. Queries in flight are a slot array keyed
//! by transaction id, searches are a handful of slots each with a bounded
//! candidate list, outgoing datagrams wait in a ring of fixed frames, and
//! events in another. When a table is full the newest thing is dropped,
//! which the protocol tolerates: a lost query is a timeout, a lost
//! datagram is a retransmit, and a lost peer event is one the next reply
//! repeats.

use core::net::{Ipv4Addr, SocketAddrV4};

use stein_bencode::Node;

use crate::msg::{self, MAX_NODES, MAX_PACKET, Message, Query, Response};
use crate::table::{K, Table};
use crate::{Id, distance};

/// Milliseconds since an epoch the caller chose.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Millis(pub u64);

/// Queries in flight per search.
const ALPHA: usize = 3;
/// A query unanswered this long is lost.
const QUERY_TIMEOUT_MS: u64 = 3_000;
/// Candidates a search keeps, closest first.
const SEARCH_WIDTH: usize = 32;
/// Searches under way at once.
pub const MAX_SEARCHES: usize = 8;
/// Queries in flight at once.
pub const MAX_PENDING: usize = 256;
/// Datagrams waiting to go out.
const OUT_RING: usize = 64;
const EVENT_RING: usize = 32;
/// Peers one event carries; a reply with more raises more events.
pub const PEERS_PER_EVENT: usize = 32;
/// Hashes announced to us that are remembered, and peers per hash.
const STORE_HASHES: usize = 64;
const STORE_PEERS: usize = 32;
/// Bootstrap nodes remembered.
const BOOTSTRAP_MAX: usize = 8;
/// A token is short; this is room for any client's.
const TOKEN_MAX: usize = 32;
/// Token secrets turn over this often, and the previous one stays valid.
const SECRET_MS: u64 = 5 * 60 * 1000;
/// Peers announced to us are forgotten after this.
const PEER_TTL_MS: u64 = 30 * 60 * 1000;
/// Search for our own id this often, which keeps the table fresh.
const REFRESH_MS: u64 = 10 * 60 * 1000;
/// With fewer nodes than this the bootstrap list is asked again.
const THIN: usize = 20;
const REBOOTSTRAP_MS: u64 = 10_000;

const UNSPEC: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Peers for a hash a search was asked about, `count` of them.
    Peers {
        info_hash: Id,
        peers: [SocketAddrV4; PEERS_PER_EVENT],
        count: u8,
    },
    /// A search ran out of closer nodes. Its announces, if any, went out.
    SearchDone { info_hash: Id },
}

impl Event {
    /// The peers of a [`Event::Peers`], empty otherwise.
    pub fn peers(&self) -> &[SocketAddrV4] {
        match self {
            Event::Peers { peers, count, .. } => &peers[..*count as usize],
            Event::SearchDone { .. } => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ping,
    FindNode { search: Option<usize> },
    GetPeers { search: usize },
    Announce,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    addr: SocketAddrV4,
    kind: Kind,
    sent: u64,
    /// The generation half of the transaction id, so a stale reply to a
    /// reused slot misses.
    generation: u8,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    id: Id,
    addr: SocketAddrV4,
    queried: bool,
    responded: bool,
    token: [u8; TOKEN_MAX],
    token_len: u8,
}

const NO_CANDIDATE: Candidate = Candidate {
    id: [0; 20],
    addr: UNSPEC,
    queried: false,
    responded: false,
    token: [0; TOKEN_MAX],
    token_len: 0,
};

#[derive(Clone, Copy)]
struct Search {
    target: Id,
    /// A find_node search for the table rather than get_peers for a hash.
    for_nodes: bool,
    announce_port: Option<u16>,
    candidates: [Candidate; SEARCH_WIDTH],
    len: usize,
    in_flight: usize,
    done: bool,
}

impl Search {
    /// Insert by distance, dropping the farthest when full.
    fn add(&mut self, id: Id, addr: SocketAddrV4) {
        if self.candidates[..self.len].iter().any(|c| c.addr == addr) {
            return;
        }
        let d = distance(&id, &self.target);
        let at = self.candidates[..self.len]
            .iter()
            .position(|c| distance(&c.id, &self.target) > d)
            .unwrap_or(self.len);
        if at >= SEARCH_WIDTH {
            return;
        }
        let end = self.len.min(SEARCH_WIDTH - 1);
        self.candidates.copy_within(at..end, at + 1);
        self.candidates[at] = Candidate {
            id,
            addr,
            ..NO_CANDIDATE
        };
        self.len = (self.len + 1).min(SEARCH_WIDTH);
    }
}

#[derive(Clone, Copy)]
struct Stored {
    hash: Id,
    peers: [(SocketAddrV4, u64); STORE_PEERS],
    len: usize,
    used: bool,
}

const NO_STORE: Stored = Stored {
    hash: [0; 20],
    peers: [(UNSPEC, 0); STORE_PEERS],
    len: 0,
    used: false,
};

#[derive(Clone, Copy)]
struct Frame {
    to: SocketAddrV4,
    len: u16,
    bytes: [u8; MAX_PACKET],
}

const NO_FRAME: Frame = Frame {
    to: UNSPEC,
    len: 0,
    bytes: [0; MAX_PACKET],
};

pub struct Dht {
    table: Table,
    bootstrap: [SocketAddrV4; BOOTSTRAP_MAX],
    bootstrap_len: usize,
    pending: [Option<Pending>; MAX_PENDING],
    next_slot: usize,
    searches: [Option<Search>; MAX_SEARCHES],
    store: [Stored; STORE_HASHES],
    secrets: [u64; 2],
    secret_at: u64,
    out: [Frame; OUT_RING],
    out_head: usize,
    out_len: usize,
    events: [Option<Event>; EVENT_RING],
    ev_head: usize,
    ev_len: usize,
    rng: u64,
    last_refresh: u64,
    last_bootstrap: u64,
    nodes: [Node; MAX_NODES],
}

impl Dht {
    /// `id` is this node's, random per install. Large: keep one and keep
    /// it where it was made.
    pub fn new(id: Id, seed: u64) -> Dht {
        Dht {
            table: Table::new(id),
            bootstrap: [UNSPEC; BOOTSTRAP_MAX],
            bootstrap_len: 0,
            pending: [None; MAX_PENDING],
            next_slot: 0,
            searches: [None; MAX_SEARCHES],
            store: [NO_STORE; STORE_HASHES],
            secrets: [seed ^ 0x5851_f42d_4c95_7f2d, seed.rotate_left(31)],
            secret_at: 0,
            out: [NO_FRAME; OUT_RING],
            out_head: 0,
            out_len: 0,
            events: [None; EVENT_RING],
            ev_head: 0,
            ev_len: 0,
            rng: seed | 1,
            last_refresh: 0,
            last_bootstrap: 0,
            nodes: [Node::EMPTY; MAX_NODES],
        }
    }

    pub fn id(&self) -> &Id {
        self.table.own()
    }

    pub fn node_count(&self) -> usize {
        self.table.len()
    }

    /// Searches still running.
    pub fn active_searches(&self) -> usize {
        self.searches.iter().flatten().filter(|s| !s.done).count()
    }

    /// Queries out and unanswered.
    pub fn pending_queries(&self) -> usize {
        self.pending.iter().flatten().count()
    }

    /// Nodes to ask first. Asked at once, and again whenever the table is
    /// thin.
    pub fn bootstrap(&mut self, now: Millis, nodes: &[SocketAddrV4]) {
        for &n in nodes {
            if self.bootstrap_len < BOOTSTRAP_MAX
                && !self.bootstrap[..self.bootstrap_len].contains(&n)
            {
                self.bootstrap[self.bootstrap_len] = n;
                self.bootstrap_len += 1;
            }
        }
        self.last_bootstrap = now.0;
        let own = *self.id();
        let Some(s) = self.start_search(own, true, None) else {
            return;
        };
        for &addr in nodes {
            let sent = self.send(
                now,
                addr,
                Kind::FindNode { search: Some(s) },
                &Query::FindNode { target: own },
            );
            if let (true, Some(search)) = (sent, self.searches[s].as_mut()) {
                search.in_flight += 1;
            }
        }
    }

    /// Look for peers of a hash. Peers come back as [`Event::Peers`], and
    /// with a port the closest nodes are told we have it too.
    pub fn find_peers(&mut self, now: Millis, info_hash: Id, announce_port: Option<u16>) {
        let running = self
            .searches
            .iter()
            .flatten()
            .any(|s| s.target == info_hash && !s.done && !s.for_nodes);
        if running {
            return;
        }
        if let Some(s) = self.start_search(info_hash, false, announce_port) {
            self.step_search(now, s);
        }
    }

    /// A free search slot, filled with the closest nodes known. A finished
    /// search with nothing in flight has no queries naming its slot.
    fn start_search(
        &mut self,
        target: Id,
        for_nodes: bool,
        announce_port: Option<u16>,
    ) -> Option<usize> {
        let slot = self
            .searches
            .iter()
            .position(|s| s.as_ref().is_none_or(|s| s.done && s.in_flight == 0))?;
        let mut search = Search {
            target,
            for_nodes,
            announce_port,
            candidates: [NO_CANDIDATE; SEARCH_WIDTH],
            len: 0,
            in_flight: 0,
            done: false,
        };
        let mut near = [crate::table::NodeInfo::EMPTY; SEARCH_WIDTH];
        let n = self.table.closest(&target, &mut near);
        for node in &near[..n] {
            search.add(node.id, node.addr);
        }
        self.searches[slot] = Some(search);
        Some(slot)
    }

    /// Ask the closest unasked candidates, up to the parallelism.
    fn step_search(&mut self, now: Millis, s: usize) {
        loop {
            let Some(search) = self.searches[s].as_mut() else {
                return;
            };
            if search.done || search.in_flight >= ALPHA {
                return;
            }
            let next = search.candidates[..search.len.min(K + ALPHA)]
                .iter()
                .position(|c| !c.queried);
            let Some(i) = next else {
                if search.in_flight == 0 {
                    self.finish_search(now, s);
                }
                return;
            };
            search.candidates[i].queried = true;
            let addr = search.candidates[i].addr;
            let target = search.target;
            let (kind, query) = if search.for_nodes {
                (
                    Kind::FindNode { search: Some(s) },
                    Query::FindNode { target },
                )
            } else {
                (
                    Kind::GetPeers { search: s },
                    Query::GetPeers { info_hash: target },
                )
            };
            search.in_flight += 1;
            if !self.send(now, addr, kind, &query) {
                if let Some(search) = self.searches[s].as_mut() {
                    search.in_flight -= 1;
                }
                return;
            }
        }
    }

    fn finish_search(&mut self, now: Millis, s: usize) {
        let Some(search) = self.searches[s].as_mut() else {
            return;
        };
        search.done = true;
        let target = search.target;
        if search.for_nodes {
            return;
        }
        if let Some(port) = search.announce_port {
            let search = *search;
            let mut sent = 0;
            for c in search.candidates[..search.len].iter() {
                if !c.responded || c.token_len == 0 || sent >= K {
                    continue;
                }
                let q = Query::AnnouncePeer {
                    info_hash: target,
                    port,
                    token: &c.token[..c.token_len as usize],
                    implied_port: false,
                };
                self.send(now, c.addr, Kind::Announce, &q);
                sent += 1;
            }
        }
        self.push_event(Event::SearchDone { info_hash: target });
    }

    /// Encode and queue a query. False when no slot or frame was free.
    fn send(&mut self, now: Millis, addr: SocketAddrV4, kind: Kind, q: &Query) -> bool {
        let Some(slot) = self.free_slot() else {
            return false;
        };
        if self.out_len >= OUT_RING {
            return false;
        }
        let generation = self.next_gen();
        let tx = ((slot as u16) << 8 | u16::from(generation)).to_be_bytes();
        let at = (self.out_head + self.out_len) % OUT_RING;
        let id = *self.id();
        let frame = &mut self.out[at];
        let Ok(n) = msg::encode_query(&tx, &id, q, &mut frame.bytes) else {
            return false;
        };
        frame.to = addr;
        frame.len = n as u16;
        self.out_len += 1;
        self.pending[slot] = Some(Pending {
            addr,
            kind,
            sent: now.0,
            generation,
        });
        true
    }

    fn free_slot(&mut self) -> Option<usize> {
        for _ in 0..MAX_PENDING {
            let s = self.next_slot;
            self.next_slot = (s + 1) % MAX_PENDING;
            if self.pending[s].is_none() {
                return Some(s);
            }
        }
        None
    }

    fn next_gen(&mut self) -> u8 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 40) as u8
    }

    /// The query a reply answers, taken out of its slot.
    fn take_pending(&mut self, tx: &[u8]) -> Option<Pending> {
        let raw: [u8; 2] = tx.try_into().ok()?;
        let tx = u16::from_be_bytes(raw);
        let slot = (tx >> 8) as usize;
        let p = self.pending.get(slot).copied().flatten()?;
        if p.generation != tx as u8 {
            return None;
        }
        self.pending[slot] = None;
        Some(p)
    }

    fn push_event(&mut self, e: Event) {
        if self.ev_len >= EVENT_RING {
            return;
        }
        let at = (self.ev_head + self.ev_len) % EVENT_RING;
        self.events[at] = Some(e);
        self.ev_len += 1;
    }

    /// The next datagram to send, copied into `out`, with its destination.
    pub fn poll_transmit(&mut self, out: &mut [u8]) -> Option<(SocketAddrV4, usize)> {
        if self.out_len == 0 {
            return None;
        }
        let frame = &self.out[self.out_head];
        let n = frame.len as usize;
        let dst = out.get_mut(..n)?;
        dst.copy_from_slice(&frame.bytes[..n]);
        let to = frame.to;
        self.out_head = (self.out_head + 1) % OUT_RING;
        self.out_len -= 1;
        Some((to, n))
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        if self.ev_len == 0 {
            return None;
        }
        let e = self.events[self.ev_head].take();
        self.ev_head = (self.ev_head + 1) % EVENT_RING;
        self.ev_len -= 1;
        e
    }

    /// When [`Dht::handle_timeout`] next has something to do.
    pub fn poll_timeout(&self) -> Option<Millis> {
        let oldest = self.pending.iter().flatten().map(|p| p.sent).min();
        oldest.map(|t| Millis(t + QUERY_TIMEOUT_MS))
    }

    /// Expire lost queries, refresh the table, ask bootstrap nodes again
    /// while the table is thin.
    pub fn handle_timeout(&mut self, now: Millis) {
        for slot in 0..MAX_PENDING {
            let Some(p) = self.pending[slot] else {
                continue;
            };
            if now.0.saturating_sub(p.sent) < QUERY_TIMEOUT_MS {
                continue;
            }
            self.pending[slot] = None;
            self.table.failed(p.addr);
            self.settle(now, p, None);
        }
        self.rotate_secret(now);
        self.expire_store(now);
        self.ping_stale(now);
        if now.0.saturating_sub(self.last_refresh) >= REFRESH_MS && !self.table.is_empty() {
            self.last_refresh = now.0;
            let own = *self.id();
            if let Some(s) = self.start_search(own, true, None) {
                self.step_search(now, s);
            }
        }
        let thin = self.table.len() < THIN && self.bootstrap_len > 0;
        if thin && now.0.saturating_sub(self.last_bootstrap) >= REBOOTSTRAP_MS {
            let nodes = self.bootstrap;
            let n = self.bootstrap_len;
            self.bootstrap(now, &nodes[..n]);
        }
    }

    /// Ask a few questionable nodes whether they are still there, so a
    /// full bucket can tell a dead node from a quiet one.
    fn ping_stale(&mut self, now: Millis) {
        let mut picked = [UNSPEC; ALPHA];
        let mut n = 0;
        for addr in self.table.stale(now.0) {
            if n == ALPHA {
                break;
            }
            if self.pending.iter().flatten().any(|p| p.addr == addr) {
                continue;
            }
            picked[n] = addr;
            n += 1;
        }
        for &addr in &picked[..n] {
            self.send(now, addr, Kind::Ping, &Query::Ping);
        }
    }

    /// A query finished, answered or not; move its search along.
    fn settle(&mut self, now: Millis, p: Pending, response: Option<&Response>) {
        let s = match p.kind {
            Kind::FindNode { search: Some(s) } | Kind::GetPeers { search: s } => s,
            _ => return,
        };
        let Some(search) = self.searches.get_mut(s).and_then(Option::as_mut) else {
            return;
        };
        search.in_flight = search.in_flight.saturating_sub(1);
        if let Some(r) = response {
            if let Some(c) = search.candidates[..search.len]
                .iter_mut()
                .find(|c| c.addr == p.addr)
            {
                c.responded = true;
                if let Some(t) = r.token {
                    let n = t.len().min(TOKEN_MAX);
                    c.token[..n].copy_from_slice(&t[..n]);
                    c.token_len = n as u8;
                }
            }
            for (id, addr) in r.node_infos() {
                search.add(id, addr);
            }
        }
        self.step_search(now, s);
    }

    /// A datagram from `from`.
    pub fn handle_packet(&mut self, now: Millis, from: SocketAddrV4, bytes: &[u8]) {
        // The scratch table is taken out for the call, since the message
        // borrows it while the handlers need the rest of `self`.
        let mut nodes = core::mem::replace(&mut self.nodes, [Node::EMPTY; MAX_NODES]);
        let parsed = msg::decode(bytes, &mut nodes);
        match parsed {
            Ok(Message::Query { tx, id, query }) => {
                self.table.seen(id, from, now.0);
                self.answer(now, from, tx, query);
            }
            Ok(Message::Response { tx, response }) => self.on_response(now, from, tx, &response),
            Ok(Message::Error { tx, .. }) => {
                if let Some(p) = self.take_pending(tx) {
                    self.settle(now, p, None);
                }
            }
            Err(_) => (),
        }
        self.nodes = nodes;
    }

    fn on_response(&mut self, now: Millis, from: SocketAddrV4, tx: &[u8], r: &Response) {
        let Some(p) = self.take_pending(tx) else {
            return;
        };
        if p.addr != from {
            // A reply from somewhere else than was asked is a forgery or a
            // NAT rewriting addresses; either way it does not count.
            return;
        }
        self.table.seen(r.id, from, now.0);
        for (id, addr) in r.node_infos() {
            if !self.table.iter().any(|n| n.id == id) {
                // Known of, not yet heard from: enters as questionable
                // so a real reply outranks it.
                self.table.seen(id, addr, now.0.saturating_sub(STALE_HINT));
            }
        }
        if let Kind::GetPeers { search } = p.kind {
            let info_hash = self
                .searches
                .get(search)
                .and_then(|s| s.as_ref())
                .map(|s| s.target);
            if let Some(info_hash) = info_hash {
                self.emit_peers(info_hash, r);
            }
        }
        self.settle(now, p, Some(r));
    }

    /// Peers from a reply, in events of [`PEERS_PER_EVENT`].
    fn emit_peers(&mut self, info_hash: Id, r: &Response) {
        let mut peers = [UNSPEC; PEERS_PER_EVENT];
        let mut count = 0;
        for p in r.peers() {
            peers[count] = p;
            count += 1;
            if count == PEERS_PER_EVENT {
                self.push_event(Event::Peers {
                    info_hash,
                    peers,
                    count: count as u8,
                });
                count = 0;
            }
        }
        if count > 0 {
            self.push_event(Event::Peers {
                info_hash,
                peers,
                count: count as u8,
            });
        }
    }

    fn answer(&mut self, now: Millis, from: SocketAddrV4, tx: &[u8], q: Query) {
        let id = *self.id();
        if self.out_len >= OUT_RING {
            return;
        }
        let mut nodes = [0u8; 26 * K];
        let mut values = [UNSPEC; STORE_PEERS];
        let at = (self.out_head + self.out_len) % OUT_RING;
        let buf = &mut self.out[at].bytes;
        let n = match q {
            Query::Ping => msg::encode_response(tx, &id, &[], None, &[], buf),
            Query::FindNode { target } => {
                let n = self.table.compact_closest(&target, &mut nodes);
                msg::encode_response(tx, &id, &nodes[..n], None, &[], buf)
            }
            Query::GetPeers { info_hash } => {
                let token = token_for(from, self.secrets[0]);
                let found = self.store.iter().find(|s| s.used && s.hash == info_hash);
                let count = found.map_or(0, |s| {
                    for (i, (a, _)) in s.peers[..s.len].iter().enumerate() {
                        values[i] = *a;
                    }
                    s.len
                });
                let n = if count == 0 {
                    self.table.compact_closest(&info_hash, &mut nodes)
                } else {
                    0
                };
                msg::encode_response(tx, &id, &nodes[..n], Some(&token), &values[..count], buf)
            }
            Query::AnnouncePeer {
                info_hash,
                port,
                token,
                implied_port,
            } => {
                let valid = self.secrets.iter().any(|s| token_for(from, *s) == token);
                if !valid {
                    msg::encode_error(tx, 203, b"bad token", buf)
                } else {
                    let port = if implied_port || port == 0 {
                        from.port()
                    } else {
                        port
                    };
                    let peer = SocketAddrV4::new(*from.ip(), port);
                    store_peer(&mut self.store, info_hash, peer, now.0);
                    msg::encode_response(tx, &id, &[], None, &[], buf)
                }
            }
        };
        if let Ok(n) = n {
            self.out[at].to = from;
            self.out[at].len = n as u16;
            self.out_len += 1;
        }
    }

    fn rotate_secret(&mut self, now: Millis) {
        if now.0.saturating_sub(self.secret_at) < SECRET_MS {
            return;
        }
        self.secret_at = now.0;
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.secrets = [self.rng, self.secrets[0]];
    }

    fn expire_store(&mut self, now: Millis) {
        for s in self.store.iter_mut().filter(|s| s.used) {
            let mut i = 0;
            while i < s.len {
                if now.0.saturating_sub(s.peers[i].1) >= PEER_TTL_MS {
                    s.peers[i] = s.peers[s.len - 1];
                    s.len -= 1;
                } else {
                    i += 1;
                }
            }
            if s.len == 0 {
                s.used = false;
            }
        }
    }

    /// Peers stored for a hash, for tests and for the window.
    pub fn stored(&self, info_hash: &Id) -> usize {
        self.store
            .iter()
            .find(|s| s.used && s.hash == *info_hash)
            .map_or(0, |s| s.len)
    }
}

/// Remember a peer for a hash, evicting the entry with the oldest news
/// when every hash slot is taken.
fn store_peer(store: &mut [Stored; STORE_HASHES], hash: Id, peer: SocketAddrV4, now: u64) {
    let slot = store
        .iter()
        .position(|s| s.used && s.hash == hash)
        .or_else(|| {
            store.iter().position(|s| !s.used).or_else(|| {
                store
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| {
                        s.peers[..s.len].iter().map(|(_, t)| *t).max().unwrap_or(0)
                    })
                    .map(|(i, _)| i)
            })
        });
    let Some(i) = slot else {
        return;
    };
    let s = &mut store[i];
    if !s.used || s.hash != hash {
        *s = NO_STORE;
        s.used = true;
        s.hash = hash;
    }
    if let Some(p) = s.peers[..s.len].iter_mut().find(|(a, _)| *a == peer) {
        p.1 = now;
        return;
    }
    if s.len < STORE_PEERS {
        s.peers[s.len] = (peer, now);
        s.len += 1;
        return;
    }
    // Full: the oldest gives way.
    if let Some(i) = (0..s.len).min_by_key(|&i| s.peers[i].1) {
        s.peers[i] = (peer, now);
    }
}

/// Eight bytes tied to the asker's address and a secret, so a token
/// cannot be reused from another address or after the secret turns.
fn token_for(from: SocketAddrV4, secret: u64) -> [u8; 8] {
    let mut h = stein_hash::Sha1::new();
    h.update(&secret.to_le_bytes());
    h.update(&from.ip().octets());
    let d = h.finish();
    let mut t = [0u8; 8];
    t.copy_from_slice(&d[..8]);
    t
}

/// Nodes learned second hand enter this far into the past, so any node
/// actually heard from ranks above them when a bucket is full.
const STALE_HINT: u64 = crate::table::STALE_MS;

#[cfg(test)]
mod tests;
