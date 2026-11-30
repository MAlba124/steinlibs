#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

fn addr(n: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(10, 0, (n >> 8) as u8, n as u8), 6881)
}

fn id(first: u8, n: u8) -> Id {
    let mut id = [n; 20];
    id[0] = first;
    id
}

#[test]
fn buckets_by_shared_prefix() {
    let mut t = Table::new([0; 20]);
    // Ids starting 0x80 share no bits with zero; 0x01 shares seven.
    for n in 0..20u8 {
        t.seen(id(0x80, n), addr(u16::from(n)), 0);
    }
    assert_eq!(t.len(), K, "a bucket holds eight");
    t.seen(id(0x01, 1), addr(100), 0);
    assert_eq!(t.len(), K + 1);
    // Our own id never enters.
    t.seen([0; 20], addr(200), 0);
    assert_eq!(t.len(), K + 1);
    let mut close = [NodeInfo::EMPTY; 3];
    assert_eq!(t.closest(&id(0x01, 1), &mut close), 3);
    assert_eq!(close[0].id, id(0x01, 1));
    let mut out = [0u8; 26 * K];
    assert_eq!(t.compact_closest(&[0; 20], &mut out), 26 * K);
    let mut two = [NodeInfo::EMPTY; 40];
    assert_eq!(t.closest(&[0; 20], &mut two), K + 1);
}

#[test]
fn failures_and_replacement() {
    let mut t = Table::new([0; 20]);
    for n in 0..8u8 {
        t.seen(id(0x80, n), addr(u16::from(n)), 0);
    }
    // Full and all good: a newcomer is dropped.
    t.seen(id(0x80, 99), addr(99), 0);
    assert!(t.iter().all(|n| n.id != id(0x80, 99)));
    // Two failures keep a node, three remove it.
    t.failed(addr(3));
    t.failed(addr(3));
    assert_eq!(t.len(), 8);
    t.failed(addr(3));
    assert_eq!(t.len(), 7);
    t.seen(id(0x80, 99), addr(99), 0);
    assert_eq!(t.len(), 8);
    // A stale node gives way.
    let later = STALE_MS + 1;
    assert_eq!(t.stale(later).count(), 8);
    t.seen(id(0x80, 5), addr(5), later);
    t.seen(id(0x80, 100), addr(100), later);
    assert!(t.iter().any(|n| n.id == id(0x80, 100)));
    assert!(t.iter().any(|n| n.id == id(0x80, 5)));
    assert_eq!(t.stale(later).count(), 6);
}
