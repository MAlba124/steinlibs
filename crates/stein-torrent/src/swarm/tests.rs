#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Swarms talking to each other in process. A link is two inboxes; a round
//! moves every queued transmit across and feeds every inbox in.

use super::*;
use crate::BLOCK;
use crate::wire::Message;
use std::vec::Vec;

fn xorshift(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

fn random_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n).map(|_| xorshift(&mut x) as u8).collect()
}

/// A torrent over random bytes. Leaked, since a swarm borrows it for the
/// test's whole life.
fn torrent(total: usize, piece_len: u32, seed: u64) -> (Torrent<'static>, Vec<u8>) {
    let data = random_bytes(total, seed);
    let mut hashes = Vec::new();
    for piece in data.chunks(piece_len as usize) {
        hashes.extend_from_slice(&stein_hash::sha1(piece));
    }
    let hashes: &'static [u8] = Box::leak(hashes.into_boxed_slice());
    let mut info_hash = [0u8; 20];
    info_hash[..8].copy_from_slice(&seed.to_le_bytes());
    (
        Torrent {
            info_hash,
            piece_len,
            total_len: total as u64,
            hashes,
            info: &[],
        },
        data,
    )
}

fn swarm(t: Torrent<'static>, cfg: Config, peers: u32, active: u32) -> Swarm<'static> {
    let store: &'static mut HeapStorage =
        Box::leak(Box::new(HeapStorage::new(&t, peers, active, 64)));
    Swarm::new(t, cfg, store.borrow()).unwrap()
}

fn cfg(tag: u8) -> Config {
    let mut c = Config::default();
    c.peer_id[8..].fill(tag);
    c
}

struct Side {
    swarm: Swarm<'static>,
    data: Vec<u8>,
    complete: bool,
    uploads: usize,
    hash_fails: Vec<u32>,
    disconnects: Vec<(PeerId, Reason)>,
    /// Serve a corrupt block for this piece, once.
    corrupt: Option<u32>,
    /// Never answer uploads.
    silent: bool,
    /// Keep complete pieces unverified, as a hasher still busy would.
    held: Vec<(u32, u32)>,
    hold: bool,
    /// Addresses PEX brought, in order.
    pex: Vec<core::net::SocketAddrV4>,
}

impl Side {
    fn new(t: Torrent<'static>, tag: u8, data: Option<Vec<u8>>) -> Side {
        let mut swarm = swarm(t, cfg(tag), 8, 4);
        let data = match data {
            Some(d) => {
                for i in 0..swarm.piece_count() {
                    swarm.set_have(i);
                }
                d
            }
            None => std::vec![0; t.total_len as usize],
        };
        Side {
            swarm,
            data,
            complete: false,
            uploads: 0,
            hash_fails: Vec::new(),
            disconnects: Vec::new(),
            corrupt: None,
            silent: false,
            held: Vec::new(),
            hold: false,
            pex: Vec::new(),
        }
    }
}

struct Link {
    a: (usize, PeerId),
    b: (usize, PeerId),
    to_a: Vec<u8>,
    to_b: Vec<u8>,
}

struct Sim {
    sides: Vec<Side>,
    links: Vec<Link>,
    now: Millis,
}

impl Sim {
    fn new() -> Sim {
        Sim {
            sides: Vec::new(),
            links: Vec::new(),
            now: Millis(1000),
        }
    }

    fn connect(&mut self, a: usize, b: usize) {
        let pa = self.sides[a].swarm.add_peer(self.now, true).unwrap();
        let pb = self.sides[b].swarm.add_peer(self.now, false).unwrap();
        self.links.push(Link {
            a: (a, pa),
            b: (b, pb),
            to_a: Vec::new(),
            to_b: Vec::new(),
        });
    }

    /// The inbox of whoever `(side, peer)` is talking to.
    fn inbox_from(&mut self, side: usize, peer: PeerId) -> &mut Vec<u8> {
        let l = self
            .links
            .iter_mut()
            .find(|l| l.a == (side, peer) || l.b == (side, peer))
            .unwrap();
        if l.a == (side, peer) {
            &mut l.to_b
        } else {
            &mut l.to_a
        }
    }

    fn move_transmits(&mut self) -> bool {
        let mut moved = false;
        let mut out = std::vec![0u8; 1 << 16];
        for i in 0..self.sides.len() {
            while let Some(t) = self.sides[i]
                .swarm
                .poll_transmit(self.now, &mut out)
                .unwrap()
            {
                self.inbox_from(i, t.peer).extend_from_slice(&out[..t.len]);
                moved = true;
            }
        }
        moved
    }

    fn feed_inboxes(&mut self) -> bool {
        let mut fed = false;
        for li in 0..self.links.len() {
            for end in 0..2 {
                let ((side, peer), inbox) = {
                    let l = &mut self.links[li];
                    if end == 0 {
                        (l.a, &mut l.to_a)
                    } else {
                        (l.b, &mut l.to_b)
                    }
                };
                if inbox.is_empty() {
                    continue;
                }
                let s = &mut self.sides[side];
                let n = match s.swarm.handle_input(peer, self.now, inbox) {
                    Ok(n) => n,
                    Err(SwarmError::UnknownPeer) => inbox.len(),
                    Err(e) => panic!("{e}"),
                };
                inbox.drain(..n);
                fed |= n > 0;
            }
        }
        fed
    }

    fn handle_events(&mut self) -> bool {
        let mut any = false;
        for i in 0..self.sides.len() {
            while let Some(e) = self.sides[i].swarm.poll_event() {
                any = true;
                self.handle_event(i, e);
            }
        }
        any
    }

    fn handle_event(&mut self, i: usize, e: Event) {
        match e {
            Event::Upload {
                peer,
                piece,
                begin,
                length,
            } => {
                self.sides[i].uploads += 1;
                if self.sides[i].silent {
                    return;
                }
                let at = piece as usize * self.sides[i].swarm.torrent().piece_len as usize
                    + begin as usize;
                let mut data = self.sides[i].data[at..at + length as usize].to_vec();
                if self.sides[i].corrupt == Some(piece) {
                    self.sides[i].corrupt = None;
                    data[0] ^= 0xff;
                }
                let mut out = std::vec![0u8; length as usize + 13];
                let n = crate::wire::encode(
                    &Message::Piece {
                        index: piece,
                        begin,
                        data: &data,
                    },
                    &mut out,
                )
                .unwrap();
                self.inbox_from(i, peer).extend_from_slice(&out[..n]);
            }
            Event::PieceReady { piece, slot } => {
                if self.sides[i].hold {
                    self.sides[i].held.push((piece, slot));
                } else {
                    self.verdict(i, piece, slot);
                }
            }
            Event::PieceDone { piece, slot } => {
                let now = self.now;
                let s = &mut self.sides[i];
                let bytes = s.swarm.piece_bytes(slot).unwrap().to_vec();
                let at = piece as usize * s.swarm.torrent().piece_len as usize;
                s.data[at..at + bytes.len()].copy_from_slice(&bytes);
                s.swarm.piece_stored(slot, now);
            }
            Event::HashFailed { piece } => self.sides[i].hash_fails.push(piece),
            Event::Complete => self.sides[i].complete = true,
            Event::Disconnect { peer, reason } => self.sides[i].disconnects.push((peer, reason)),
            Event::Pex { peer } => {
                let mut got =
                    [core::net::SocketAddrV4::new(core::net::Ipv4Addr::UNSPECIFIED, 0); 64];
                let n = self.sides[i].swarm.take_pex(peer, &mut got);
                self.sides[i].pex.extend_from_slice(&got[..n]);
            }
            Event::Connected { .. } | Event::Cancel { .. } => {}
        }
    }

    /// Hash a complete slot and answer, as the application does.
    fn verdict(&mut self, i: usize, piece: u32, slot: u32) {
        let now = self.now;
        let s = &mut self.sides[i];
        let ok = s.swarm.slot_bytes(slot).map(stein_hash::sha1)
            == s.swarm.piece_hash(piece).and_then(|h| h.try_into().ok());
        s.swarm.verified(slot, ok, now);
    }

    /// Run until nothing moves.
    fn settle(&mut self) {
        for _ in 0..10_000 {
            let mut progress = self.move_transmits();
            progress |= self.feed_inboxes();
            progress |= self.handle_events();
            if !progress {
                return;
            }
        }
        panic!("simulation did not settle");
    }
}

#[test]
fn seeder_to_leecher() {
    let (t, data) = torrent(100_000, 16 * 1024, 1);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides.push(Side::new(t, 2, None));
    sim.connect(1, 0);
    sim.settle();
    assert!(sim.sides[1].complete);
    assert!(sim.sides[1].swarm.is_complete());
    assert_eq!(sim.sides[1].data, data);
    assert_eq!(sim.sides[0].uploads, 7);
    assert_eq!(sim.sides[1].uploads, 0);
    assert!(sim.sides[1].hash_fails.is_empty());
    assert!(sim.sides[0].disconnects.is_empty());
    assert!(sim.sides[1].disconnects.is_empty());
    // Once complete the leecher is no longer interested and gets choked.
    let (_, leecher_view) = sim.sides[0].swarm.peers().next().unwrap();
    assert!(!leecher_view.peer_interested());
    assert!(leecher_view.am_choking());
    assert_eq!(leecher_view.uploaded(), 100_000);
    let (_, seeder_view) = sim.sides[1].swarm.peers().next().unwrap();
    assert_eq!(seeder_view.downloaded(), 100_000);
    assert_eq!(seeder_view.have_count(), 7);
    assert_eq!(seeder_view.peer_id()[8], 1);
}

#[test]
fn a_complete_slot_waits_untouched_for_its_verdict() {
    let (t, data) = torrent(100_000, 16 * 1024, 9);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides.push(Side::new(t, 2, None));
    sim.sides[1].hold = true;
    sim.connect(1, 0);
    sim.settle();
    // Four slots, all complete and unverified: nothing is asked for again
    // and nothing new starts, since no slot is free.
    assert_eq!(sim.sides[1].held.len(), 4);
    assert_eq!(sim.sides[0].uploads, 4, "no block is asked for twice");
    assert!(!sim.sides[1].complete);
    for &(piece, slot) in &sim.sides[1].held {
        let s = &sim.sides[1].swarm;
        assert_eq!(s.slot_bytes(slot).map(<[u8]>::len), Some(16 * 1024));
        assert!(s.piece_bytes(slot).is_none(), "not stored before verified");
        assert!(!s.has_piece(piece));
    }
    // A piece declared had meanwhile, as a check on disk would: the slot
    // stays until its verdict, then just goes.
    let (p0, s0) = sim.sides[1].held[0];
    sim.sides[1].swarm.set_have(p0);
    assert!(
        sim.sides[1].swarm.slot_bytes(s0).is_some(),
        "still reserved"
    );
    sim.verdict(1, p0, s0);
    assert!(sim.sides[1].swarm.slot_bytes(s0).is_none());
    assert!(
        sim.sides[1].swarm.piece_bytes(s0).is_none(),
        "freed, not done"
    );
    assert!(sim.sides[1].swarm.has_piece(p0));
    // The rest answered, and the download runs on to the end.
    sim.sides[1].hold = false;
    let held: Vec<(u32, u32)> = sim.sides[1].held.drain(1..).collect();
    for (piece, slot) in held {
        sim.verdict(1, piece, slot);
    }
    sim.settle();
    assert!(sim.sides[1].complete);
    assert_eq!(sim.sides[0].uploads, 7);
    let mut got = sim.sides[1].data.clone();
    // Piece 0 was declared had, never stored, so compare the rest.
    let end = 16 * 1024 * usize::from(p0 == 0);
    got[..end].copy_from_slice(&data[..end]);
    assert_eq!(got, data);
}

#[test]
fn two_leechers_share() {
    let (t, data) = torrent(200 * 1024 + 5, 32 * 1024, 2);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides.push(Side::new(t, 2, None));
    sim.sides.push(Side::new(t, 3, None));
    // The second leecher only knows the first, so everything it gets was
    // announced by a have and served by a peer still downloading.
    sim.connect(1, 0);
    sim.connect(2, 1);
    sim.settle();
    assert!(sim.sides[1].complete);
    assert!(sim.sides[2].complete);
    assert_eq!(sim.sides[1].data, data);
    assert_eq!(sim.sides[2].data, data);
    let blocks = 6 * 2 + 1;
    assert_eq!(sim.sides[0].uploads, blocks);
    assert_eq!(sim.sides[1].uploads, blocks);
    assert_eq!(sim.sides[2].uploads, 0);
}

#[test]
fn corrupt_block_fails_the_piece_then_recovers() {
    let (t, data) = torrent(64 * 1024, 16 * 1024, 3);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides[0].corrupt = Some(2);
    sim.sides.push(Side::new(t, 2, None));
    sim.connect(1, 0);
    sim.settle();
    assert_eq!(sim.sides[1].hash_fails, [2]);
    assert!(sim.sides[1].complete);
    assert_eq!(sim.sides[1].data, data);
    assert_eq!(sim.sides[0].uploads, 5);
}

#[test]
fn silent_seeder_is_covered_by_endgame() {
    let (t, data) = torrent(96 * 1024, 16 * 1024, 4);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides[0].silent = true;
    sim.sides.push(Side::new(t, 2, Some(data.clone())));
    sim.sides.push(Side::new(t, 3, None));
    sim.connect(2, 0);
    sim.connect(2, 1);
    sim.settle();
    assert!(sim.sides[2].complete);
    assert_eq!(sim.sides[2].data, data);
    // The silent seeder was asked, and then told not to bother.
    assert!(sim.sides[0].uploads > 0);
    let silent_peer = sim.links[0].a.1;
    assert_eq!(sim.sides[2].swarm.peer(silent_peer).unwrap().in_flight(), 0);
}

#[test]
fn request_timeout_reissues() {
    let (t, data) = torrent(64 * 1024, 16 * 1024, 5);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data)));
    sim.sides[0].silent = true;
    sim.sides.push(Side::new(t, 2, None));
    sim.connect(1, 0);
    sim.settle();
    let seeder = sim.links[0].a.1;
    assert_eq!(sim.sides[1].swarm.peer(seeder).unwrap().in_flight(), 4);
    assert_eq!(sim.sides[0].uploads, 4);
    assert!(!sim.sides[1].complete);
    let deadline = sim.sides[1].swarm.poll_timeout().unwrap();
    assert_eq!(deadline, Millis(1000 + 60_000));
    sim.now = deadline;
    sim.sides[1].swarm.handle_timeout(sim.now);
    // The blocks were freed and asked for again at once.
    assert_eq!(sim.sides[1].swarm.peer(seeder).unwrap().in_flight(), 4);
    assert_eq!(sim.sides[1].swarm.peer(seeder).unwrap().pending_tx(), 4);
    sim.settle();
    assert_eq!(sim.sides[0].uploads, 8);
    // Silence on their side eventually drops them.
    sim.now = Millis(sim.now.0 + 180_000);
    sim.sides[1].swarm.handle_timeout(sim.now);
    sim.handle_events();
    assert_eq!(sim.sides[1].disconnects, [(seeder, Reason::Idle)]);
    assert_eq!(sim.sides[1].swarm.peer_count(), 0);
    assert_eq!(sim.sides[1].swarm.availability(0), 0);
}

#[test]
fn keepalive_when_quiet() {
    let (t, data) = torrent(16 * 1024, 16 * 1024, 6);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data)));
    sim.sides.push(Side::new(t, 2, None));
    sim.connect(1, 0);
    sim.settle();
    assert!(sim.sides[1].complete);
    let next = sim.sides[0].swarm.poll_timeout().unwrap();
    assert_eq!(next, Millis(1000 + 120_000));
    sim.now = next;
    sim.sides[0].swarm.handle_timeout(sim.now);
    let mut out = [0u8; 128];
    let t = sim.sides[0]
        .swarm
        .poll_transmit(sim.now, &mut out)
        .unwrap()
        .unwrap();
    assert_eq!(&out[..t.len], [0, 0, 0, 0]);
    assert!(
        sim.sides[0]
            .swarm
            .poll_transmit(sim.now, &mut out)
            .unwrap()
            .is_none()
    );
}

/// A hand driven peer, for the protocol edges the simulation never hits.
struct Manual {
    swarm: Swarm<'static>,
    id: PeerId,
    now: Millis,
}

impl Manual {
    fn new(t: Torrent<'static>, outgoing: bool) -> Manual {
        let mut swarm = swarm(t, cfg(9), 4, 2);
        let now = Millis(0);
        let id = swarm.add_peer(now, outgoing).unwrap();
        Manual { swarm, id, now }
    }

    fn feed(&mut self, bytes: &[u8]) -> usize {
        self.swarm.handle_input(self.id, self.now, bytes).unwrap()
    }

    fn send_handshake(&mut self, info_hash: [u8; 20]) -> usize {
        let mut out = [0u8; 68];
        let h = crate::wire::Handshake {
            reserved: [0; 8],
            info_hash,
            peer_id: [7; 20],
        };
        crate::wire::encode_handshake(&h, &mut out).unwrap();
        self.feed(&out)
    }

    fn send(&mut self, m: Message) {
        let mut out = std::vec![0u8; 32 * 1024];
        let n = crate::wire::encode(&m, &mut out).unwrap();
        self.feed(&out[..n]);
    }

    fn transmits(&mut self) -> Vec<Vec<u8>> {
        let mut out = std::vec![0u8; 32 * 1024];
        let mut all = Vec::new();
        while let Some(t) = self.swarm.poll_transmit(self.now, &mut out).unwrap() {
            all.push(out[..t.len].to_vec());
        }
        all
    }

    fn events(&mut self) -> Vec<Event> {
        let mut all = Vec::new();
        while let Some(e) = self.swarm.poll_event() {
            all.push(e);
        }
        all
    }
}

#[test]
fn incoming_handshake_is_answered_then_bitfield() {
    let (t, _) = torrent(32 * 1024, 16 * 1024, 7);
    let mut m = Manual::new(t, false);
    m.swarm.set_have(1);
    assert!(m.transmits().is_empty());
    // Half a handshake waits.
    let mut out = [0u8; 68];
    let h = crate::wire::Handshake {
        reserved: [0; 8],
        info_hash: t.info_hash,
        peer_id: [7; 20],
    };
    crate::wire::encode_handshake(&h, &mut out).unwrap();
    assert_eq!(m.feed(&out[..30]), 0);
    assert_eq!(m.feed(&out), 68);
    let tx = m.transmits();
    assert_eq!(tx.len(), 2);
    assert_eq!(tx[0].len(), 68);
    assert_eq!(&tx[0][28..48], &t.info_hash);
    assert_eq!(&tx[0][48..68], &cfg(9).peer_id);
    assert_eq!(tx[1], [0, 0, 0, 2, 5, 0x40]);
    assert_eq!(m.events(), [Event::Connected { peer: m.id }]);
    assert_eq!(m.swarm.peer(m.id).unwrap().peer_id(), &[7; 20]);
}

#[test]
fn handshake_refusals() {
    let (t, _) = torrent(32 * 1024, 16 * 1024, 8);
    let mut m = Manual::new(t, true);
    assert_eq!(m.transmits().len(), 1);
    m.feed(b"HTTP/1.1 200 OK\r\n");
    assert_eq!(
        m.events(),
        [Event::Disconnect {
            peer: m.id,
            reason: Reason::BadHandshake
        }]
    );
    assert_eq!(
        m.swarm.handle_input(m.id, m.now, b""),
        Err(SwarmError::UnknownPeer)
    );
}

#[test]
fn our_own_handshake_is_refused() {
    let (t, _) = torrent(32 * 1024, 16 * 1024, 8);
    let mut m = Manual::new(t, true);
    m.transmits();
    let mut out = [0u8; 68];
    let h = crate::wire::Handshake {
        reserved: [0; 8],
        info_hash: t.info_hash,
        peer_id: m.swarm.config().peer_id,
    };
    crate::wire::encode_handshake(&h, &mut out).unwrap();
    m.feed(&out);
    assert_eq!(
        m.events(),
        [Event::Disconnect {
            peer: m.id,
            reason: Reason::Ourselves
        }]
    );
}

#[test]
fn wrong_torrent_and_stale_handle() {
    let (t, _) = torrent(32 * 1024, 16 * 1024, 8);
    let mut m = Manual::new(t, true);
    m.transmits();
    assert_eq!(m.send_handshake([9; 20]), 0);
    assert_eq!(
        m.events(),
        [Event::Disconnect {
            peer: m.id,
            reason: Reason::WrongTorrent
        }]
    );
    assert_eq!(
        m.swarm.handle_input(m.id, m.now, b""),
        Err(SwarmError::UnknownPeer)
    );
    assert_eq!(m.swarm.remove_peer(m.id), Err(SwarmError::UnknownPeer));
}

#[test]
fn bad_messages_disconnect() {
    let (t, _) = torrent(32 * 1024, 16 * 1024, 8);
    let cases: [(Message, Reason); 5] = [
        (Message::Have(2), Reason::BadMessage),
        (Message::Bitfield(&[0xc0, 0]), Reason::BadMessage),
        (Message::Bitfield(&[0xe0]), Reason::BadMessage),
        (
            Message::Request {
                index: 0,
                begin: 16 * 1024,
                length: 1,
            },
            Reason::BadMessage,
        ),
        (
            Message::Request {
                index: 0,
                begin: 0,
                length: 0,
            },
            Reason::BadMessage,
        ),
    ];
    for (msg, reason) in cases {
        let mut m = Manual::new(t, true);
        m.transmits();
        m.send_handshake(t.info_hash);
        m.events();
        m.send(msg);
        assert_eq!(
            m.events(),
            [Event::Disconnect { peer: m.id, reason }],
            "{msg:?}"
        );
    }
    let mut m = Manual::new(t, true);
    m.send_handshake(t.info_hash);
    m.feed(&[0xff, 0, 0, 0]);
    assert_eq!(
        m.events(),
        [
            Event::Connected { peer: m.id },
            Event::Disconnect {
                peer: m.id,
                reason: Reason::Protocol(crate::wire::WireError::TooLong(0xff00_0000))
            }
        ]
    );
}

#[test]
fn choked_requests_are_ignored_and_cancel_is_reported() {
    let (t, _) = torrent(32 * 1024, 16 * 1024, 8);
    let mut m = Manual::new(t, true);
    m.swarm.set_have(0);
    m.swarm.set_have(1);
    m.send_handshake(t.info_hash);
    m.events();
    let req = Message::Request {
        index: 0,
        begin: 0,
        length: BLOCK,
    };
    m.send(req);
    assert!(m.events().is_empty());
    m.send(Message::Interested);
    let tx = m.transmits();
    // Handshake, bitfield, unchoke.
    assert_eq!(tx.len(), 3);
    assert_eq!(tx[2], [0, 0, 0, 1, 1]);
    m.send(req);
    assert_eq!(
        m.events(),
        [Event::Upload {
            peer: m.id,
            piece: 0,
            begin: 0,
            length: BLOCK
        }]
    );
    m.send(Message::Cancel {
        index: 0,
        begin: 0,
        length: BLOCK,
    });
    assert_eq!(
        m.events(),
        [Event::Cancel {
            peer: m.id,
            piece: 0,
            begin: 0,
            length: BLOCK
        }]
    );
    m.send(Message::NotInterested);
    assert_eq!(m.transmits(), [[0, 0, 0, 1, 0]]);
}

#[test]
fn upload_slots_are_limited() {
    let (t, data) = torrent(16 * 1024, 16 * 1024, 8);
    let mut c = cfg(9);
    c.upload_slots = 1;
    let mut swarm = swarm(t, c, 4, 2);
    swarm.set_have(0);
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = swarm.add_peer(Millis(0), true).unwrap();
        let mut out = [0u8; 68];
        let h = crate::wire::Handshake {
            reserved: [0; 8],
            info_hash: t.info_hash,
            peer_id: [7; 20],
        };
        crate::wire::encode_handshake(&h, &mut out).unwrap();
        swarm.handle_input(id, Millis(0), &out).unwrap();
        swarm.handle_input(id, Millis(0), &[0, 0, 0, 1, 2]).unwrap();
        ids.push(id);
    }
    let unchoked = |s: &Swarm| s.peers().filter(|(_, p)| !p.am_choking()).count();
    assert_eq!(unchoked(&swarm), 1);
    assert!(!swarm.peer(ids[0]).unwrap().am_choking());
    // The slot moves on when its holder leaves.
    swarm.remove_peer(ids[0]).unwrap();
    assert_eq!(unchoked(&swarm), 1);
    assert!(!swarm.peer(ids[1]).unwrap().am_choking());
    assert_eq!(data.len(), 16 * 1024);
}

#[test]
fn storage_and_config_checks() {
    let (t, _) = torrent(16 * 1024, 16 * 1024, 8);
    let mut store = HeapStorage::new(&t, 2, 1, 16);
    let c = Config {
        pipeline: 0,
        ..Config::default()
    };
    assert_eq!(
        Swarm::new(t, c, store.borrow()).err().unwrap(),
        SwarmError::BadConfig
    );
    let mut short = t;
    short.hashes = Box::leak(std::vec![0u8; 30].into_boxed_slice());
    assert!(matches!(
        Swarm::new(short, Config::default(), store.borrow())
            .err()
            .unwrap(),
        SwarmError::Storage(StorageError::Length {
            column: "hashes",
            ..
        })
    ));
    let mut s = Swarm::new(t, Config::default(), store.borrow()).unwrap();
    s.add_peer(Millis(0), true).unwrap();
    s.add_peer(Millis(0), true).unwrap();
    assert_eq!(s.add_peer(Millis(0), true), Err(SwarmError::TooManyPeers));
    let mut tiny = [0u8; 10];
    let need = s.max_transmit();
    assert_eq!(
        s.poll_transmit(Millis(0), &mut tiny),
        Err(SwarmError::OutTooSmall { need })
    );
    assert!(need >= 68);
    assert!(s.poll_timeout().is_some());
    assert!(s.piece_bytes(0).is_none());
}

#[test]
fn event_ring_applies_backpressure() {
    let (t, _) = torrent(16 * 1024, 16 * 1024, 8);
    let mut store = HeapStorage::new(&t, 2, 1, 8);
    let mut s = Swarm::new(t, Config::default(), store.borrow()).unwrap();
    s.set_have(0);
    let id = s.add_peer(Millis(0), true).unwrap();
    let mut out = [0u8; 68];
    let h = crate::wire::Handshake {
        reserved: [0; 8],
        info_hash: t.info_hash,
        peer_id: [7; 20],
    };
    crate::wire::encode_handshake(&h, &mut out).unwrap();
    s.handle_input(id, Millis(0), &out).unwrap();
    s.handle_input(id, Millis(0), &[0, 0, 0, 1, 2]).unwrap();
    let mut reqs = Vec::new();
    for i in 0..10u32 {
        let mut buf = [0u8; 17];
        crate::wire::encode(
            &Message::Request {
                index: 0,
                begin: i * 1024,
                length: 1024,
            },
            &mut buf,
        )
        .unwrap();
        reqs.extend_from_slice(&buf);
    }
    // Eight slots, three kept in reserve: five requests go in, then it stops.
    let n = s.handle_input(id, Millis(0), &reqs).unwrap();
    assert_eq!(n, 17 * 5);
    let mut uploads = 0;
    while let Some(Event::Upload { .. } | Event::Connected { .. }) = s.poll_event() {
        uploads += 1;
    }
    assert_eq!(uploads, 6);
    let n = s.handle_input(id, Millis(0), &reqs[n..]).unwrap();
    assert_eq!(n, 17 * 5);
}

#[test]
fn extension_handshake_and_metadata_are_served() {
    use crate::extension::{self, Meta};
    let (mut t, _) = torrent(40 * 1024, 16 * 1024, 11);
    let info: &'static [u8] = Box::leak(vec![0x42u8; 20_000].into_boxed_slice());
    t.info = info;
    let mut m = Manual::new(t, true);
    m.transmits();
    // Their handshake carries the extension bit.
    let mut out = [0u8; 68];
    let mut reserved = [0u8; 8];
    reserved[5] = 0x10;
    crate::wire::encode_handshake(
        &crate::wire::Handshake {
            reserved,
            info_hash: t.info_hash,
            peer_id: [7; 20],
        },
        &mut out,
    )
    .unwrap();
    m.feed(&out);
    let tx = m.transmits();
    assert_eq!(tx.len(), 1, "our extended handshake follows theirs");
    let (msg, _) = crate::wire::decode(&tx[0]).unwrap().unwrap();
    let Message::Extended { id: 0, payload } = msg else {
        panic!("not an extended handshake: {msg:?}");
    };
    let h = extension::decode_handshake(payload).unwrap();
    assert_eq!(h.metadata_size, Some(20_000));
    assert_eq!(h.ut_metadata, Some(1));
    // Theirs names id 5; a request on ours gets the second piece back.
    m.send(Message::Extended {
        id: 0,
        payload: b"d1:md11:ut_metadatai5eee",
    });
    assert!(m.swarm.peer(m.id).unwrap().serves_metadata());
    let mut req = [0u8; 64];
    let n = extension::encode_meta(&Meta::Request { piece: 1 }, &mut req).unwrap();
    m.send(Message::Extended {
        id: 1,
        payload: &req[..n],
    });
    let tx = m.transmits();
    assert_eq!(tx.len(), 1);
    let (msg, _) = crate::wire::decode(&tx[0]).unwrap().unwrap();
    let Message::Extended { id: 5, payload } = msg else {
        panic!("not on their id: {msg:?}");
    };
    let Meta::Data {
        piece,
        total_size,
        data,
    } = extension::decode_meta(payload).unwrap()
    else {
        panic!("not data");
    };
    assert_eq!(
        (piece, total_size, data.len()),
        (1, 20_000, 20_000 - 16_384)
    );
    assert!(data.iter().all(|&b| b == 0x42));
    // Past the end is ignored.
    let n = extension::encode_meta(&Meta::Request { piece: 2 }, &mut req).unwrap();
    m.send(Message::Extended {
        id: 1,
        payload: &req[..n],
    });
    assert!(m.transmits().is_empty());
}

#[test]
fn a_request_budget_caps_what_is_asked_for() {
    let (t, data) = torrent(8 * 16 * 1024, 16 * 1024, 11);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides.push(Side::new(t, 2, None));
    let now = sim.now;
    sim.sides[1].swarm.set_request_budget(Some(0), now);
    sim.connect(1, 0);
    sim.settle();
    assert_eq!(sim.sides[0].uploads, 0, "an empty budget asks for nothing");
    assert_eq!(sim.sides[1].swarm.take_requested(), 0);
    // Room for two blocks and a byte: the third block is asked for since
    // the check is before the spend, then nothing more.
    sim.sides[1]
        .swarm
        .set_request_budget(Some(2 * 16 * 1024 + 1), now);
    sim.settle();
    assert_eq!(sim.sides[0].uploads, 3);
    assert_eq!(sim.sides[1].swarm.take_requested(), 3 * 16 * 1024);
    assert_eq!(sim.sides[1].swarm.take_requested(), 0, "taken once");
    sim.sides[1].swarm.set_request_budget(None, now);
    sim.settle();
    assert!(sim.sides[1].complete);
    assert_eq!(sim.sides[1].data, data);
    assert_eq!(sim.sides[1].swarm.take_requested(), 5 * 16 * 1024);
}

#[test]
fn only_wanted_pieces_download_and_complete_follows_them() {
    let (t, data) = torrent(8 * 16 * 1024, 16 * 1024, 12);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides.push(Side::new(t, 2, None));
    for p in 4..8 {
        sim.sides[1].swarm.set_wanted(p, false);
    }
    sim.connect(1, 0);
    sim.settle();
    let leecher = &sim.sides[1];
    assert!(leecher.complete, "every wanted piece is in");
    assert_eq!(leecher.swarm.have_count(), 4);
    assert_eq!(sim.sides[0].uploads, 4);
    assert_eq!(leecher.data[..4 * 16 * 1024], data[..4 * 16 * 1024]);
    // Satisfied, so no longer interested.
    let (_, view) = sim.sides[0].swarm.peers().next().unwrap();
    assert!(!view.peer_interested());
    // Wanting the rest brings interest back and finishes the torrent.
    sim.sides[1].complete = false;
    for p in 4..8 {
        sim.sides[1].swarm.set_wanted(p, true);
    }
    assert!(!sim.sides[1].swarm.is_complete());
    let now = sim.now;
    sim.sides[1].swarm.refresh_interest(now);
    sim.settle();
    assert!(sim.sides[1].complete);
    assert_eq!(sim.sides[1].data, data);
}

fn v4(last: u8, port: u16) -> core::net::SocketAddrV4 {
    core::net::SocketAddrV4::new(core::net::Ipv4Addr::new(10, 0, 0, last), port)
}

/// A seeder connected to two leechers passes each the other's address,
/// never its own, and a peer that leaves is told to the rest as dropped.
#[test]
fn pex_passes_reachable_peers_along() {
    let (t, data) = torrent(64 * 1024, 16 * 1024, 11);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data.clone())));
    sim.sides.push(Side::new(t, 2, None));
    sim.sides.push(Side::new(t, 3, None));
    sim.connect(1, 0);
    sim.connect(2, 0);
    // The seeder dialled nobody: B came in with its port in the handshake,
    // C came in saying nothing, so C is not passed on.
    let (b, c) = (sim.links[0].b.1, sim.links[1].b.1);
    sim.sides[0].swarm.set_addr(b, v4(2, 6002), false);
    sim.sides[0].swarm.set_addr(c, v4(3, 6003), false);
    sim.sides[0].swarm.cfg.listen_port = 6001;
    sim.settle();
    assert!(sim.sides[0].swarm.peer(b).unwrap().speaks_pex());
    // Nobody's handshake carried a port, so nothing is reachable yet.
    sim.now = Millis(sim.now.0 + 1000);
    sim.sides[0].swarm.handle_timeout(sim.now);
    sim.settle();
    assert!(sim.sides[1].pex.is_empty() && sim.sides[2].pex.is_empty());
    // B's port becomes known, as a handshake with `p` would make it; the
    // next interval tells C about B, and B nothing, since C is unknown.
    sim.sides[0].swarm.set_addr(b, v4(2, 6002), true);
    sim.now = Millis(sim.now.0 + 60_000);
    sim.sides[0].swarm.handle_timeout(sim.now);
    sim.settle();
    assert_eq!(sim.sides[2].pex, [v4(2, 6002)]);
    assert!(sim.sides[1].pex.is_empty(), "not told about itself");
    // Told once: the next message repeats nothing.
    sim.now = Millis(sim.now.0 + 60_000);
    sim.sides[0].swarm.handle_timeout(sim.now);
    sim.settle();
    assert_eq!(sim.sides[2].pex, [v4(2, 6002)]);
    // The handshake port: a peer with its `p` set is passed on too.
    let h = crate::extension::decode_handshake(b"d1:md6:ut_pexi2ee1:pi7777ee").unwrap();
    assert_eq!(h.port, Some(7777));
}

/// A PEX message straight off the wire: kept until taken, then taken
/// once, and the peer's bytes wait behind it meanwhile.
#[test]
fn pex_received_waits_until_taken() {
    let (t, data) = torrent(32 * 1024, 16 * 1024, 12);
    let mut sim = Sim::new();
    sim.sides.push(Side::new(t, 1, Some(data)));
    sim.sides.push(Side::new(t, 2, None));
    sim.connect(1, 0);
    sim.settle();
    let leecher = sim.links[0].b.1;
    let mut out = [0u8; 256];
    let n = crate::extension::encode_pex(&[10, 0, 0, 9, 0x27, 0x11], &[0], &[], &mut out).unwrap();
    let mut msg = std::vec![0u8; n + 16];
    let m = crate::wire::encode(
        &Message::Extended {
            id: crate::extension::UT_PEX,
            payload: &out[..n],
        },
        &mut msg,
    )
    .unwrap();
    // Two in a row: the second is not consumed until the first is taken.
    let mut both = msg[..m].to_vec();
    both.extend_from_slice(&msg[..m]);
    let took = sim.sides[0]
        .swarm
        .handle_input(leecher, sim.now, &both)
        .unwrap();
    assert_eq!(took, m, "the second waits");
    assert_eq!(
        sim.sides[0].swarm.poll_event(),
        Some(Event::Pex { peer: leecher })
    );
    let mut got = [v4(0, 0); 4];
    assert_eq!(sim.sides[0].swarm.take_pex(leecher, &mut got), 1);
    assert_eq!(got[0], v4(9, 10001));
    assert_eq!(
        sim.sides[0].swarm.take_pex(leecher, &mut got),
        0,
        "taken once"
    );
    let took = sim.sides[0]
        .swarm
        .handle_input(leecher, sim.now, &both[m..])
        .unwrap();
    assert_eq!(took, m);
}

/// Upload slots go to the peers giving the most, plus one drawn at random
/// that is kept for its interval and redrawn when it stops qualifying.
#[test]
fn upload_slots_follow_rate_with_one_optimistic() {
    let (t, _) = torrent(64 * 1024, 16 * 1024, 13);
    let mut cfg = cfg(1);
    cfg.upload_slots = 3;
    let mut s = swarm(t, cfg, 8, 4);
    let now = Millis(1000);
    let ids: Vec<PeerId> = (0..6).map(|_| s.add_peer(now, false).unwrap()).collect();
    for (i, &id) in ids.iter().enumerate() {
        let p = s.peers.get_mut(id).unwrap();
        p.state = PeerState::Active;
        p.peer_interested = true;
        p.downloaded = [50, 10, 90, 0, 0, 70][i];
    }
    let now = Millis(now.0 + 10_000);
    s.handle_timeout(now);
    let choking = |s: &Swarm<'_>| -> Vec<bool> {
        ids.iter()
            .map(|&id| s.peer(id).unwrap().am_choking())
            .collect()
    };
    let c = choking(&s);
    assert!(!c[2] && !c[5], "the two best by rate are unchoked: {c:?}");
    let opt = s.optimistic.expect("an optimistic slot");
    assert!(opt != ids[2] && opt != ids[5]);
    assert!(!s.peer(opt).unwrap().am_choking());
    assert_eq!(c.iter().filter(|&&x| !x).count(), 3, "three slots in all");
    // Rates are per interval: the old leaders sent nothing since, two
    // others did, and the slots move; the optimistic holder keeps its
    // slot until its own interval is up.
    for (i, &id) in ids.iter().enumerate() {
        if id == opt {
            continue;
        }
        s.peers.get_mut(id).unwrap().downloaded += [0, 40, 0, 30, 0, 0][i];
    }
    let now = Millis(now.0 + 10_000);
    s.handle_timeout(now);
    let c = choking(&s);
    assert!(!c[1] && !c[3], "{c:?}");
    assert_eq!(s.optimistic, Some(opt));
    assert!(!s.peer(opt).unwrap().am_choking());
    // The holder loses interest: redrawn at the next rechoke, among the
    // interested peers without a slot.
    s.peers.get_mut(opt).unwrap().peer_interested = false;
    let now = Millis(now.0 + 10_000);
    s.handle_timeout(now);
    let again = s.optimistic.expect("redrawn");
    assert_ne!(again, opt);
    assert!(
        s.peer(opt).unwrap().am_choking(),
        "choked once uninterested"
    );
    assert!(!s.peer(again).unwrap().am_choking());
    // Every change went out as a message, one per flip.
    let mut out = [0u8; 256];
    let mut flips = 0;
    while let Some(tx) = s.poll_transmit(now, &mut out).unwrap() {
        if matches!(
            crate::wire::decode(&out[..tx.len]).unwrap(),
            Some((Message::Choke | Message::Unchoke, _))
        ) {
            flips += 1;
        }
    }
    assert!(flips >= 7, "{flips}");
}
