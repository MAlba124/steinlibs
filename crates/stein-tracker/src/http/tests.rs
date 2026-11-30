#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use core::net::SocketAddr;
use std::vec::Vec;

fn announce() -> Announce {
    let mut info_hash = [0u8; 20];
    info_hash[0] = 0x12;
    info_hash[1] = 0xab;
    info_hash[19] = 0xff;
    Announce {
        info_hash,
        peer_id: *b"-SN0001-abcdefghijkl",
        port: 6881,
        uploaded: 10,
        downloaded: 2000,
        left: 12345678901,
        event: Event::Started,
        key: 0xdead,
        num_want: 0,
    }
}

#[test]
fn path_is_built_exactly() {
    let url = stein_url::parse(b"http://t.example:8080/announce").unwrap();
    let mut out = [0u8; 512];
    let n = announce_path(&url, &announce(), &mut out).unwrap();
    let want = "/announce?info_hash=%12%AB%00%00%00%00%00%00%00%00%00%00%00%00%00%00%00%00%00%FF\
        &peer_id=%2D%53%4E%30%30%30%31%2D%61%62%63%64%65%66%67%68%69%6A%6B%6C\
        &port=6881&uploaded=10&downloaded=2000&left=12345678901&compact=1&key=57005&event=started";
    assert_eq!(core::str::from_utf8(&out[..n]).unwrap(), want);
}

#[test]
fn existing_query_and_options() {
    let url = stein_url::parse(b"http://t.example/a?passkey=xyz").unwrap();
    let mut a = announce();
    a.event = Event::None;
    a.num_want = 30;
    let mut out = [0u8; 512];
    let n = announce_path(&url, &a, &mut out).unwrap();
    let s = core::str::from_utf8(&out[..n]).unwrap();
    assert!(s.starts_with("/a?passkey=xyz&info_hash="));
    assert!(s.ends_with("&compact=1&key=57005&numwant=30"));
    let url = stein_url::parse(b"http://t.example").unwrap();
    let n = announce_path(&url, &a, &mut out).unwrap();
    assert!(out[..n].starts_with(b"/?info_hash="));
    let mut small = [0u8; 40];
    assert_eq!(announce_path(&url, &a, &mut small), Err(HttpError::Full));
}

fn parse(bytes: &[u8]) -> Result<Vec<SocketAddr>, HttpError> {
    let mut nodes = std::vec![Node::EMPTY; count_nodes(bytes)?];
    let mut scratch = [0u8; 64];
    match parse_response(bytes, &mut nodes, &mut scratch)? {
        Reply::Ok(r) => Ok(r.peers.iter().collect()),
        Reply::Failed(_) => panic!("failed"),
    }
}

#[test]
fn compact_reply() {
    let body = b"d8:completei5e10:incompletei7e8:intervali1800e5:peers12:\x7f\x00\x00\x01\x1a\xe1\x0a\x00\x00\x02\x00\x506:peers618:\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x1a\xe1e";
    let mut nodes = std::vec![Node::EMPTY; count_nodes(body).unwrap()];
    let Reply::Ok(r) = parse_response(body, &mut nodes, &mut []).unwrap() else {
        panic!("failed");
    };
    assert_eq!((r.interval, r.seeders, r.leechers), (1800, 5, 7));
    assert_eq!(r.peers.len(), 3);
    let got: Vec<SocketAddr> = r.peers.iter().collect();
    assert_eq!(got[0], "127.0.0.1:6881".parse().unwrap());
    assert_eq!(got[2], "[::1]:6881".parse().unwrap());
}

#[test]
fn dictionary_reply() {
    let body = b"d8:intervali60e5:peersld2:ip9:10.0.0.254:porti6881e7:peer id20:aaaaaaaaaaaaaaaaaaaaed2:ip12:host.invalid4:porti1eed2:ip7:1.2.3.44:porti70000eed2:ip7:1.2.3.44:porti80eeee";
    let got = parse(body).unwrap();
    assert_eq!(
        got,
        [
            "10.0.0.25:6881".parse().unwrap(),
            "1.2.3.4:80".parse().unwrap()
        ]
    );
}

#[test]
fn failures_and_refusals() {
    let body = b"d14:failure reason17:torrent not founde";
    let mut nodes = std::vec![Node::EMPTY; count_nodes(body).unwrap()];
    let Reply::Failed(why) = parse_response(body, &mut nodes, &mut []).unwrap() else {
        panic!("should have failed");
    };
    assert_eq!(why, b"torrent not found");
    assert_eq!(parse(b"le").unwrap_err(), HttpError::BadReply);
    assert_eq!(parse(b"d5:peers0:e").unwrap_err(), HttpError::BadReply);
    assert_eq!(
        parse(b"d8:intervali1e5:peers5:abcdee").unwrap_err(),
        HttpError::BadPeers
    );
    assert_eq!(
        parse(b"d8:intervali1e6:peers63:abce").unwrap_err(),
        HttpError::BadPeers
    );
    assert_eq!(
        parse(b"d8:intervali1e5:peersi1ee").unwrap_err(),
        HttpError::BadPeers
    );
    assert!(matches!(
        parse(b"d8:interval").unwrap_err(),
        HttpError::Bencode(_)
    ));
    assert!(parse(b"d8:intervali1ee").unwrap().is_empty());
}
