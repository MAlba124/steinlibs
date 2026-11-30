#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::Event;
use core::net::SocketAddr;
use std::vec::Vec;

fn announce() -> Announce {
    Announce {
        info_hash: [0xaa; 20],
        peer_id: *b"-SN0001-abcdefghijkl",
        port: 6881,
        uploaded: 1,
        downloaded: 2,
        left: 3,
        event: Event::Started,
        key: 0x0102_0304,
        num_want: 0,
    }
}

#[test]
fn packets_are_exact() {
    let mut out = [0u8; 128];
    let n = connect_request(0x1234_5678, &mut out).unwrap();
    assert_eq!(
        &out[..n],
        [
            0, 0, 4, 23, 39, 16, 25, 128, 0, 0, 0, 0, 0x12, 0x34, 0x56, 0x78
        ]
    );
    let n = announce_request(0x0102_0304_0506_0708, 9, &announce(), &mut out).unwrap();
    assert_eq!(n, ANNOUNCE_LEN);
    assert_eq!(&out[..8], [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(&out[8..16], [0, 0, 0, 1, 0, 0, 0, 9]);
    assert_eq!(&out[16..36], [0xaa; 20]);
    assert_eq!(&out[36..56], b"-SN0001-abcdefghijkl");
    assert_eq!(
        &out[56..80],
        [
            0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 1
        ]
    );
    assert_eq!(&out[80..84], [0, 0, 0, 2]);
    assert_eq!(&out[84..88], [0; 4]);
    assert_eq!(&out[88..92], [1, 2, 3, 4]);
    assert_eq!(&out[92..96], [0xff; 4]);
    assert_eq!(&out[96..98], [0x1a, 0xe1]);
    let mut a = announce();
    a.num_want = 50;
    announce_request(0, 0, &a, &mut out).unwrap();
    assert_eq!(&out[92..96], [0, 0, 0, 50]);
    let mut small = [0u8; 10];
    assert_eq!(connect_request(1, &mut small), Err(UdpError::Full));
    assert_eq!(announce_request(0, 0, &a, &mut small), Err(UdpError::Full));
}

#[test]
fn replies_parse() {
    let connect = [0, 0, 0, 0, 0, 0, 0, 7, 1, 2, 3, 4, 5, 6, 7, 8];
    assert_eq!(
        parse(&connect, false).unwrap(),
        Packet::Connect {
            tx: 7,
            conn: 0x0102_0304_0506_0708
        }
    );
    let mut ann = std::vec![0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 7, 8, 0, 0, 0, 2, 0, 0, 0, 3];
    ann.extend_from_slice(&[127, 0, 0, 1, 0x1a, 0xe1]);
    let Packet::Announce {
        tx,
        interval,
        leechers,
        seeders,
        peers,
    } = parse(&ann, false).unwrap()
    else {
        panic!("not an announce");
    };
    assert_eq!((tx, interval, leechers, seeders), (7, 1800, 2, 3));
    assert_eq!(peers.len(), 6);
    assert_eq!(parse(&ann, true), Err(UdpError::BadPeers));
    let err = [0, 0, 0, 3, 0, 0, 0, 7, b'n', b'o'];
    assert_eq!(
        parse(&err, false).unwrap(),
        Packet::Error {
            tx: 7,
            message: b"no"
        }
    );
    assert_eq!(parse(&[0; 7], false), Err(UdpError::Short));
    assert_eq!(parse(&[0; 12], false), Err(UdpError::Short));
    assert_eq!(
        parse(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0], false),
        Err(UdpError::Short)
    );
    assert_eq!(
        parse(&[0, 0, 0, 9, 0, 0, 0, 0], false),
        Err(UdpError::BadAction(9))
    );
}

/// The transaction id sits at the same offset in both request kinds.
fn tx_of(packet: &[u8]) -> u32 {
    u32::from_be_bytes([packet[12], packet[13], packet[14], packet[15]])
}

fn connect_reply(tx: u32, conn: u64) -> Vec<u8> {
    let mut v = std::vec![0, 0, 0, 0];
    v.extend_from_slice(&tx.to_be_bytes());
    v.extend_from_slice(&conn.to_be_bytes());
    v
}

fn announce_reply(tx: u32, peers: &[u8]) -> Vec<u8> {
    let mut v = std::vec![0, 0, 0, 1];
    v.extend_from_slice(&tx.to_be_bytes());
    v.extend_from_slice(&900u32.to_be_bytes());
    v.extend_from_slice(&4u32.to_be_bytes());
    v.extend_from_slice(&5u32.to_be_bytes());
    v.extend_from_slice(peers);
    v
}

#[test]
fn connect_then_announce_then_reuse() {
    let mut t = UdpTracker::new(42, false);
    let mut out = [0u8; 128];
    assert_eq!(t.poll_transmit(Millis(0), &mut out).unwrap(), None);
    assert!(!t.is_busy());
    t.announce(announce());
    let n = t.poll_transmit(Millis(1000), &mut out).unwrap().unwrap();
    assert_eq!(n, CONNECT_LEN);
    assert!(t.is_busy());
    let tx = tx_of(&out[..n]);
    // Nothing more until the timeout.
    assert_eq!(t.poll_transmit(Millis(2000), &mut out).unwrap(), None);
    assert_eq!(t.poll_timeout(), Some(Millis(16_000)));
    // A reply with the wrong transaction is ignored.
    assert!(
        t.handle_packet(Millis(2000), &connect_reply(tx ^ 1, 5))
            .unwrap()
            .is_none()
    );
    assert!(
        t.handle_packet(Millis(2000), &connect_reply(tx, 0xc0ffee))
            .unwrap()
            .is_none()
    );
    // The announce goes out at once under the new id.
    let n = t.poll_transmit(Millis(2000), &mut out).unwrap().unwrap();
    assert_eq!(n, ANNOUNCE_LEN);
    assert_eq!(&out[..8], &0xc0ffeeu64.to_be_bytes());
    let tx2 = tx_of(&out[..n]);
    assert_ne!(tx, tx2);
    let peers = [10, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0, 80];
    let reply = announce_reply(tx2, &peers);
    let Some(Outcome::Response(r)) = t.handle_packet(Millis(2500), &reply).unwrap() else {
        panic!("no response");
    };
    assert_eq!((r.interval, r.seeders, r.leechers), (900, 5, 4));
    let got: Vec<SocketAddr> = r.peers.iter().collect();
    assert_eq!(
        got,
        [
            "10.0.0.1:6881".parse().unwrap(),
            "10.0.0.2:80".parse().unwrap()
        ]
    );
    assert!(!t.is_busy());
    assert_eq!(t.poll_timeout(), None);
    // Within the minute the connection id is reused.
    t.announce(announce());
    let n = t.poll_transmit(Millis(30_000), &mut out).unwrap().unwrap();
    assert_eq!(n, ANNOUNCE_LEN);
    let tx3 = tx_of(&out[..n]);
    t.handle_packet(Millis(30_100), &announce_reply(tx3, &[]))
        .unwrap();
    // Past it a connect comes first.
    t.announce(announce());
    let n = t.poll_transmit(Millis(70_000), &mut out).unwrap().unwrap();
    assert_eq!(n, CONNECT_LEN);
}

#[test]
fn retransmits_double_then_give_up() {
    let mut t = UdpTracker::new(7, false);
    let mut out = [0u8; 128];
    t.announce(announce());
    let mut now = Millis(0);
    let n = t.poll_transmit(now, &mut out).unwrap().unwrap();
    let tx = tx_of(&out[..n]);
    let mut waits = Vec::new();
    for _ in 0..MAX_TRIES {
        let due = t.poll_timeout().unwrap();
        waits.push(due.0 - now.0);
        assert_eq!(t.poll_transmit(Millis(due.0 - 1), &mut out).unwrap(), None);
        now = due;
        let n = t.poll_transmit(now, &mut out).unwrap().unwrap();
        assert_eq!(n, CONNECT_LEN);
        assert_eq!(tx_of(&out[..n]), tx, "the transaction survives a resend");
    }
    assert_eq!(
        waits,
        [
            15_000, 30_000, 60_000, 120_000, 240_000, 480_000, 960_000, 1_920_000
        ]
    );
    assert!(!t.gave_up());
    let due = t.poll_timeout().unwrap();
    assert_eq!(due.0 - now.0, 3_840_000);
    assert_eq!(t.poll_transmit(due, &mut out).unwrap(), None);
    assert!(t.gave_up());
    assert!(!t.is_busy());
    assert_eq!(t.poll_timeout(), None);
    // A new announce starts over.
    t.announce(announce());
    assert!(!t.gave_up());
    assert!(t.poll_transmit(due, &mut out).unwrap().is_some());
}

#[test]
fn errors_and_v6() {
    let mut t = UdpTracker::new(9, true);
    let mut out = [0u8; 128];
    t.announce(announce());
    let n = t.poll_transmit(Millis(0), &mut out).unwrap().unwrap();
    let tx = tx_of(&out[..n]);
    let mut err = std::vec![0, 0, 0, 3];
    err.extend_from_slice(&tx.to_be_bytes());
    err.extend_from_slice(b"go away");
    let Some(Outcome::Failed(why)) = t.handle_packet(Millis(1), &err).unwrap() else {
        panic!("no failure");
    };
    assert_eq!(why, b"go away");
    assert!(!t.is_busy());
    assert!(matches!(
        t.handle_packet(Millis(1), &[0; 4]),
        Err(UdpError::Short)
    ));

    t.announce(announce());
    let n = t.poll_transmit(Millis(10), &mut out).unwrap().unwrap();
    let tx = tx_of(&out[..n]);
    t.handle_packet(Millis(11), &connect_reply(tx, 1)).unwrap();
    let n = t.poll_transmit(Millis(11), &mut out).unwrap().unwrap();
    let tx = tx_of(&out[..n]);
    let mut peer = [0u8; 18];
    peer[15] = 1;
    peer[16..].copy_from_slice(&6881u16.to_be_bytes());
    let reply = announce_reply(tx, &peer);
    let Some(Outcome::Response(r)) = t.handle_packet(Millis(12), &reply).unwrap() else {
        panic!("no response");
    };
    let got: Vec<SocketAddr> = r.peers.iter().collect();
    assert_eq!(got, ["[::1]:6881".parse().unwrap()]);
}

#[test]
fn an_expired_connection_reconnects_mid_retry() {
    let mut t = UdpTracker::new(3, false);
    let mut out = [0u8; 128];
    t.announce(announce());
    let n = t.poll_transmit(Millis(0), &mut out).unwrap().unwrap();
    let tx = tx_of(&out[..n]);
    t.handle_packet(Millis(1), &connect_reply(tx, 1)).unwrap();
    let n = t.poll_transmit(Millis(1), &mut out).unwrap().unwrap();
    assert_eq!(n, ANNOUNCE_LEN);
    // Unanswered; the retries run past the id's minute.
    let mut now;
    loop {
        now = t.poll_timeout().unwrap();
        let n = t.poll_transmit(now, &mut out).unwrap().unwrap();
        if n == CONNECT_LEN {
            break;
        }
        assert!(now.0 < 61_000);
    }
    assert!(now.0 >= 60_000);
    assert!(t.is_busy());
}
