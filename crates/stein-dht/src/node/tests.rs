#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Nodes talking to each other in process, datagrams moved by hand.

use super::*;
use core::net::Ipv4Addr;

fn addr(i: usize) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(10, 1, (i >> 8) as u8, i as u8), 6881)
}

fn id_for(seed: u64) -> Id {
    let mut x = seed | 1;
    let mut id = [0u8; 20];
    for b in &mut id {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
    id
}

struct Net {
    nodes: Vec<Box<Dht>>,
    now: Millis,
    /// Addresses that swallow everything sent to them.
    dead: Vec<SocketAddrV4>,
    delivered: usize,
}

impl Net {
    fn new(n: usize) -> Net {
        let nodes = (0..n)
            .map(|i| Box::new(Dht::new(id_for(i as u64 + 7), i as u64 * 977 + 1)))
            .collect();
        Net {
            nodes,
            now: Millis(1000),
            dead: Vec::new(),
            delivered: 0,
        }
    }

    fn index_of(&self, a: SocketAddrV4) -> Option<usize> {
        (0..self.nodes.len()).find(|&i| addr(i) == a)
    }

    /// Move every queued datagram, until nothing moves.
    fn settle(&mut self) {
        for _ in 0..10_000 {
            let mut moved = false;
            let mut buf = [0u8; MAX_PACKET];
            for i in 0..self.nodes.len() {
                while let Some((to, n)) = self.nodes[i].poll_transmit(&mut buf) {
                    moved = true;
                    if self.dead.contains(&to) {
                        continue;
                    }
                    let Some(j) = self.index_of(to) else {
                        continue;
                    };
                    self.delivered += 1;
                    self.nodes[j].handle_packet(self.now, addr(i), &buf[..n]);
                }
            }
            if !moved {
                return;
            }
        }
        panic!("did not settle");
    }

    fn tick(&mut self, ms: u64) {
        self.now = Millis(self.now.0 + ms);
        for n in &mut self.nodes {
            n.handle_timeout(self.now);
        }
        self.settle();
    }

    fn events(&mut self, i: usize) -> Vec<Event> {
        let mut out = Vec::new();
        while let Some(e) = self.nodes[i].poll_event() {
            out.push(e);
        }
        out
    }
}

/// Everyone bootstraps from node 0, which learns them all in turn.
fn bootstrapped(n: usize) -> Net {
    let mut net = Net::new(n);
    for i in 1..n {
        net.nodes[i].bootstrap(net.now, &[addr(0)]);
        net.settle();
    }
    net
}

#[test]
fn bootstrap_fills_tables() {
    let mut net = bootstrapped(40);
    // Random ids fall mostly into the far buckets, which hold eight each,
    // so the bootstrap node keeps a couple of dozen of the thirty nine.
    assert!(
        net.nodes[0].node_count() >= 15,
        "{}",
        net.nodes[0].node_count()
    );
    // The first to bootstrap found an empty table; the thin-table retry
    // fills theirs once the others have arrived.
    net.tick(REBOOTSTRAP_MS + 1);
    net.tick(QUERY_TIMEOUT_MS + 1);
    for (i, node) in net.nodes.iter().enumerate().take(40).skip(1) {
        assert!(node.node_count() >= 8, "node {i} has {}", node.node_count());
    }
}

#[test]
fn announce_then_find() {
    let mut net = bootstrapped(40);
    let hash = id_for(99);
    // Node 5 announces on port 7000; its search ends with the announces.
    net.nodes[5].find_peers(net.now, hash, Some(7000));
    net.settle();
    assert_eq!(net.events(5), [Event::SearchDone { info_hash: hash }]);
    let holders: usize = net.nodes.iter().map(|n| n.stored(&hash)).sum();
    assert!(holders >= 4, "{holders} nodes stored the announce");
    // Node 30 looks and finds it.
    net.nodes[30].find_peers(net.now, hash, None);
    net.settle();
    let events = net.events(30);
    let peers: Vec<SocketAddrV4> = events.iter().flat_map(|e| e.peers().to_vec()).collect();
    assert!(
        peers.contains(&SocketAddrV4::new(*addr(5).ip(), 7000)),
        "{peers:?}"
    );
    assert!(matches!(events.last(), Some(Event::SearchDone { .. })));
    // The same search is not started twice while running.
    net.nodes[30].find_peers(net.now, hash, None);
    net.nodes[30].find_peers(net.now, hash, None);
    net.settle();
    let done = net
        .events(30)
        .iter()
        .filter(|e| matches!(e, Event::SearchDone { .. }))
        .count();
    assert_eq!(done, 1);
}

#[test]
fn lost_queries_time_out_and_dead_nodes_leave() {
    let mut net = bootstrapped(12);
    net.dead.push(addr(3));
    let hash = id_for(5);
    net.nodes[1].find_peers(net.now, hash, None);
    net.settle();
    // Node 3 never answers, so the search waits on it until the timeout.
    net.tick(3_100);
    net.tick(3_100);
    net.tick(3_100);
    assert!(
        net.events(1)
            .iter()
            .any(|e| matches!(e, Event::SearchDone { .. }))
    );
    for _ in 0..3 {
        net.nodes[1].bootstrap(net.now, &[addr(3)]);
        net.tick(3_100);
    }
    assert!(net.nodes[1].table.iter().all(|n| n.addr != addr(3)));
}

#[test]
fn tokens_are_checked() {
    let mut net = Net::new(2);
    net.nodes[1].bootstrap(net.now, &[addr(0)]);
    net.settle();
    let hash = id_for(42);
    let mut buf = [0u8; 512];
    let n = msg::encode_query(
        b"zz",
        net.nodes[1].id(),
        &Query::AnnouncePeer {
            info_hash: hash,
            port: 1,
            token: b"forged",
            implied_port: false,
        },
        &mut buf,
    )
    .unwrap();
    net.nodes[0].handle_packet(net.now, addr(1), &buf[..n]);
    let mut reply = [0u8; MAX_PACKET];
    let (_, n) = net.nodes[0].poll_transmit(&mut reply).unwrap();
    assert!(reply[..n].starts_with(b"d1:eli203e"));
    assert_eq!(net.nodes[0].stored(&hash), 0);
    // With a real token, from a get_peers, it lands and later expires.
    net.nodes[1].find_peers(net.now, hash, Some(9));
    net.settle();
    assert_eq!(net.nodes[0].stored(&hash), 1);
    net.tick(PEER_TTL_MS + 1);
    assert_eq!(net.nodes[0].stored(&hash), 0);
}

#[test]
fn refresh_and_rebootstrap_keep_a_thin_table_trying() {
    let mut net = Net::new(3);
    net.dead.push(addr(0));
    net.nodes[1].bootstrap(net.now, &[addr(0)]);
    net.settle();
    assert_eq!(net.nodes[1].node_count(), 0);
    // The bootstrap node is asked again after a while.
    net.tick(QUERY_TIMEOUT_MS + 1);
    net.tick(REBOOTSTRAP_MS);
    assert!(
        net.nodes[1].poll_timeout().is_some(),
        "a query went out again"
    );
    net.dead.clear();
    net.tick(QUERY_TIMEOUT_MS + 1);
    net.tick(REBOOTSTRAP_MS);
    assert!(net.nodes[1].node_count() >= 1);
    // A refresh search runs on its own later.
    let before = net.delivered;
    net.tick(REFRESH_MS + 1);
    assert!(net.delivered > before);
}
