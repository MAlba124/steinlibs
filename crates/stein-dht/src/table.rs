//! The routing table: nodes by how many leading bits they share with us.
//!
//! Bucket `i` holds nodes whose ids share exactly `i` leading bits with our
//! own, eight at most. Far buckets fill at once and near ones slowly, which
//! is the Kademlia shape without any bucket splitting to get wrong. Every
//! bucket is a fixed row, so the table is one flat array and never grows.

use core::net::{Ipv4Addr, SocketAddrV4};

use crate::{Id, distance, shared_prefix};

pub const K: usize = 8;
/// Buckets: one per possible shared prefix length, 0 through 160.
pub const BUCKETS: usize = 161;
/// Failures before a node is dropped.
pub const MAX_FAILS: u8 = 3;
/// A node not heard from this long is questionable and may be replaced.
pub const STALE_MS: u64 = 15 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    pub id: Id,
    pub addr: SocketAddrV4,
    pub last_seen: u64,
    pub failed: u8,
}

impl NodeInfo {
    pub const EMPTY: NodeInfo = NodeInfo {
        id: [0; 20],
        addr: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
        last_seen: 0,
        failed: 0,
    };

    pub fn is_good(&self, now: u64) -> bool {
        self.failed == 0 && now.saturating_sub(self.last_seen) < STALE_MS
    }
}

pub struct Table {
    own: Id,
    buckets: [[NodeInfo; K]; BUCKETS],
    lens: [u8; BUCKETS],
}

impl Table {
    pub fn new(own: Id) -> Table {
        Table {
            own,
            buckets: [[NodeInfo::EMPTY; K]; BUCKETS],
            lens: [0; BUCKETS],
        }
    }

    pub fn own(&self) -> &Id {
        &self.own
    }

    pub fn len(&self) -> usize {
        self.lens.iter().map(|&n| n as usize).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &NodeInfo> {
        self.buckets
            .iter()
            .zip(&self.lens)
            .flat_map(|(b, &n)| &b[..n as usize])
    }

    fn bucket_of(&self, id: &Id) -> usize {
        shared_prefix(&self.own, id) as usize
    }

    /// A node answered or asked: it is alive now.
    pub fn seen(&mut self, id: Id, addr: SocketAddrV4, now: u64) {
        if id == self.own {
            return;
        }
        let b = self.bucket_of(&id);
        let n = self.lens[b] as usize;
        let bucket = &mut self.buckets[b];
        if let Some(node) = bucket[..n].iter_mut().find(|node| node.id == id) {
            node.addr = addr;
            node.last_seen = now;
            node.failed = 0;
            return;
        }
        let fresh = NodeInfo {
            id,
            addr,
            last_seen: now,
            failed: 0,
        };
        if n < K {
            bucket[n] = fresh;
            self.lens[b] += 1;
            return;
        }
        // Full: a bad or questionable node gives up its place.
        if let Some(i) = bucket.iter().position(|node| !node.is_good(now)) {
            bucket[i] = fresh;
        }
    }

    /// A query to a node went unanswered.
    pub fn failed(&mut self, addr: SocketAddrV4) {
        for (bucket, len) in self.buckets.iter_mut().zip(&mut self.lens) {
            let n = *len as usize;
            let Some(i) = bucket[..n].iter().position(|node| node.addr == addr) else {
                continue;
            };
            bucket[i].failed += 1;
            if bucket[i].failed >= MAX_FAILS {
                bucket.swap(i, n - 1);
                *len -= 1;
            }
            return;
        }
    }

    /// The nodes closest to `target`, closest first, into `out`. Returns
    /// how many. A selection scan per slot rather than a sort, since the
    /// table is small and `out` is smaller.
    pub fn closest(&self, target: &Id, out: &mut [NodeInfo]) -> usize {
        let mut taken = [0u64; BUCKETS];
        let mut n = 0;
        while n < out.len() {
            let mut best: Option<(Id, usize, usize)> = None;
            for (b, (bucket, &len)) in self.buckets.iter().zip(&self.lens).enumerate() {
                for (i, node) in bucket[..len as usize].iter().enumerate() {
                    if taken[b] & (1 << i) != 0 {
                        continue;
                    }
                    let d = distance(&node.id, target);
                    if best.is_none_or(|(bd, _, _)| d < bd) {
                        best = Some((d, b, i));
                    }
                }
            }
            let Some((_, b, i)) = best else {
                break;
            };
            taken[b] |= 1 << i;
            out[n] = self.buckets[b][i];
            n += 1;
        }
        n
    }

    /// The closest [`K`] as compact node info, for a reply.
    pub fn compact_closest(&self, target: &Id, out: &mut [u8; 26 * K]) -> usize {
        let mut nodes = [NodeInfo::EMPTY; K];
        let n = self.closest(target, &mut nodes);
        for (i, node) in nodes[..n].iter().enumerate() {
            out[i * 26..i * 26 + 20].copy_from_slice(&node.id);
            out[i * 26 + 20..i * 26 + 26].copy_from_slice(&crate::msg::compact(node.addr));
        }
        n * 26
    }

    /// Nodes questionable enough to be worth a ping.
    pub fn stale(&self, now: u64) -> impl Iterator<Item = SocketAddrV4> + '_ {
        self.iter().filter(move |n| !n.is_good(now)).map(|n| n.addr)
    }
}

#[cfg(test)]
mod tests;
