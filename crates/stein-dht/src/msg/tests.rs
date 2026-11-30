#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

fn dec(bytes: &[u8]) -> Result<(), DhtError> {
    let mut nodes = [Node::EMPTY; MAX_NODES];
    decode(bytes, &mut nodes).map(|_| ())
}

#[test]
fn bep5_examples() {
    let mut nodes = [Node::EMPTY; MAX_NODES];
    let ping = b"d1:ad2:id20:abcdefghij0123456789e1:q4:ping1:t2:aa1:y1:qe";
    let Message::Query { tx, id, query } = decode(ping, &mut nodes).unwrap() else {
        panic!("not a query");
    };
    assert_eq!(tx, b"aa");
    assert_eq!(&id, b"abcdefghij0123456789");
    assert_eq!(query, Query::Ping);
    let mut out = [0u8; 256];
    let n = encode_query(b"aa", b"abcdefghij0123456789", &Query::Ping, &mut out).unwrap();
    assert_eq!(&out[..n], ping);

    let pong = b"d1:rd2:id20:mnopqrstuvwxyz123456e1:t2:aa1:y1:re";
    let n = encode_response(b"aa", b"mnopqrstuvwxyz123456", &[], None, &[], &mut out).unwrap();
    assert_eq!(&out[..n], pong);

    let get = b"d1:ad2:id20:abcdefghij01234567899:info_hash20:mnopqrstuvwxyz123456e1:q9:get_peers1:t2:aa1:y1:qe";
    let n = encode_query(
        b"aa",
        b"abcdefghij0123456789",
        &Query::GetPeers {
            info_hash: *b"mnopqrstuvwxyz123456",
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..n], get);

    let announce = b"d1:ad2:id20:abcdefghij012345678912:implied_porti1e9:info_hash20:mnopqrstuvwxyz1234564:porti6881e5:token8:aoeusnthe1:q13:announce_peer1:t2:aa1:y1:qe";
    let n = encode_query(
        b"aa",
        b"abcdefghij0123456789",
        &Query::AnnouncePeer {
            info_hash: *b"mnopqrstuvwxyz123456",
            port: 6881,
            token: b"aoeusnth",
            implied_port: true,
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..n], announce);
    let Message::Query { query, .. } = decode(announce, &mut nodes).unwrap() else {
        panic!("not a query");
    };
    assert!(matches!(
        query,
        Query::AnnouncePeer {
            port: 6881,
            implied_port: true,
            ..
        }
    ));

    let err = b"d1:eli201e23:A Generic Error Ocurrede1:t2:aa1:y1:ee";
    let Message::Error { code, message, .. } = decode(err, &mut nodes).unwrap() else {
        panic!("not an error");
    };
    assert_eq!((code, message), (201, &b"A Generic Error Ocurred"[..]));
    let n = encode_error(b"aa", 201, b"A Generic Error Ocurred", &mut out).unwrap();
    assert_eq!(&out[..n], err);
}

#[test]
fn get_peers_reply_with_nodes_values_and_token() {
    let mut nodes = [Node::EMPTY; MAX_NODES];
    let a = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 6881);
    let b = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 80);
    let mut compact_nodes = Vec::new();
    compact_nodes.extend_from_slice(&[1u8; 20]);
    compact_nodes.extend_from_slice(&compact(a));
    compact_nodes.extend_from_slice(&[2u8; 20]);
    compact_nodes.extend_from_slice(&compact(b));
    let mut out = [0u8; 512];
    let n = encode_response(
        b"xy",
        &[9; 20],
        &compact_nodes,
        Some(b"tok"),
        &[a, b],
        &mut out,
    )
    .unwrap();
    let Message::Response { tx, response } = decode(&out[..n], &mut nodes).unwrap() else {
        panic!("not a response");
    };
    assert_eq!(tx, b"xy");
    assert_eq!(response.id, [9; 20]);
    assert_eq!(response.token, Some(&b"tok"[..]));
    let infos: Vec<_> = response.node_infos().collect();
    assert_eq!(infos, [([1; 20], a), ([2; 20], b)]);
    let peers: Vec<_> = response.peers().collect();
    assert_eq!(peers, [a, b]);
}

#[test]
fn refusals() {
    assert_eq!(dec(b"le"), Err(DhtError::Malformed));
    assert_eq!(dec(b"d1:t2:aae"), Err(DhtError::Malformed));
    assert_eq!(dec(b"d1:t2:aa1:y1:qe"), Err(DhtError::Malformed));
    assert_eq!(
        dec(b"d1:ad2:id20:abcdefghij0123456789e1:q4:wxyz1:t2:aa1:y1:qe"),
        Err(DhtError::UnknownQuery)
    );
    assert_eq!(
        dec(b"d1:ad2:id3:abce1:q4:ping1:t2:aa1:y1:qe"),
        Err(DhtError::Malformed)
    );
    assert!(matches!(dec(b"d1:ad"), Err(DhtError::Bencode(_))));
    // Trailing bytes after the dictionary are tolerated, some nodes send them.
    assert!(dec(b"d1:rd2:id20:mnopqrstuvwxyz123456e1:t2:aa1:y1:re\x00").is_ok());
    // A nodes string with a partial entry keeps the whole ones.
    let mut nodes = [Node::EMPTY; MAX_NODES];
    let r = b"d1:rd2:id20:mnopqrstuvwxyz1234565:nodes27:aaaaaaaaaaaaaaaaaaaa\x0a\x00\x00\x01\x1a\xe1Xe1:t2:aa1:y1:re";
    let Message::Response { response, .. } = decode(r, &mut nodes).unwrap() else {
        panic!("not a response");
    };
    assert_eq!(response.node_infos().count(), 1);
}
