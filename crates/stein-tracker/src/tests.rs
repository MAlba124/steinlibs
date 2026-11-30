#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::vec::Vec;

#[test]
fn compact_peers_decode() {
    let p = Peers {
        v4: &[127, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0, 80],
        v6: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x1a, 0xe1],
    };
    assert_eq!(p.len(), 3);
    let got: Vec<SocketAddr> = p.iter().collect();
    assert_eq!(
        got,
        [
            "127.0.0.1:6881".parse().unwrap(),
            "10.0.0.2:80".parse().unwrap(),
            "[::1]:6881".parse().unwrap()
        ]
    );
    // A trailing partial entry is ignored, not misread.
    let p = Peers {
        v4: &[1, 2, 3, 4, 0, 1, 9],
        v6: &[],
    };
    assert_eq!(p.len(), 1);
    assert_eq!(p.iter().count(), 1);
    assert!(Peers::default().is_empty());
}

#[test]
fn kinds_and_udp_hosts() {
    assert_eq!(kind(b"http://t.example/announce"), Some(Kind::Http));
    assert_eq!(kind(b"HTTPS://t.example/announce"), Some(Kind::Http));
    assert_eq!(kind(b"udp://t.example:6969/announce"), Some(Kind::Udp));
    assert_eq!(kind(b"wss://t.example"), None);
    assert_eq!(kind(b"nonsense"), None);
    assert_eq!(
        udp_host(b"udp://tracker.example:6969/announce"),
        Some((&b"tracker.example"[..], 6969))
    );
    assert_eq!(udp_host(b"udp://1.2.3.4:80"), Some((&b"1.2.3.4"[..], 80)));
    assert_eq!(udp_host(b"udp://[::1]:6969/a?b"), Some((&b"::1"[..], 6969)));
    assert_eq!(udp_host(b"udp://tracker.example/announce"), None);
    assert_eq!(udp_host(b"udp://:6969"), None);
    assert_eq!(udp_host(b"udp://h:x"), None);
    assert_eq!(udp_host(b"http://h:1"), None);
}
