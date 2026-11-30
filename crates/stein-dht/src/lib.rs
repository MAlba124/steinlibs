//! The mainline DHT, BEP 5, without a socket.
//!
//! ```text
//! bootstrap --> find_node --> routing table
//! find_peers(hash) --> get_peers, closer and closer --> Event::Peers
//! announce(hash, port) --> announce_peer to the closest with tokens
//! ```
//!
//! [`Dht`] is the node: hand it datagrams and the time, take datagrams to
//! send and events. IPv4 only, which is what the swarm is.

pub mod msg;
pub mod node;
pub mod table;

pub use msg::{DhtError, Id, Message, Query, Response};
pub use node::{Dht, Event, Millis};
pub use table::{NodeInfo, Table};

/// XOR distance, as the bytes to compare lexicographically.
pub fn distance(a: &Id, b: &Id) -> Id {
    let mut d = [0u8; 20];
    for i in 0..20 {
        d[i] = a[i] ^ b[i];
    }
    d
}

/// Leading bits two ids share, 0 to 160.
pub fn shared_prefix(a: &Id, b: &Id) -> u32 {
    let mut n = 0;
    for i in 0..20 {
        let x = a[i] ^ b[i];
        if x == 0 {
            n += 8;
            continue;
        }
        return n + x.leading_zeros();
    }
    n
}
