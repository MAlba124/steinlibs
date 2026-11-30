#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

fn round_trip(msg: Message) {
    let mut out = [0u8; 256];
    let n = encode(&msg, &mut out).unwrap();
    let (back, used) = decode(&out[..n]).unwrap().unwrap();
    assert_eq!(back, msg);
    assert_eq!(used, n);
    // A byte short is incomplete, not an error.
    assert_eq!(decode(&out[..n - 1]).unwrap(), None);
}

#[test]
fn every_message_round_trips() {
    round_trip(Message::KeepAlive);
    round_trip(Message::Choke);
    round_trip(Message::Unchoke);
    round_trip(Message::Interested);
    round_trip(Message::NotInterested);
    round_trip(Message::Have(0x0102_0304));
    round_trip(Message::Bitfield(&[0xff, 0x80]));
    round_trip(Message::Request {
        index: 1,
        begin: 16384,
        length: 16384,
    });
    round_trip(Message::Piece {
        index: 7,
        begin: 32768,
        data: b"hello",
    });
    round_trip(Message::Cancel {
        index: 1,
        begin: 2,
        length: 3,
    });
    round_trip(Message::Port(6881));
    round_trip(Message::Extended {
        id: 0,
        payload: b"d1:md11:ut_metadatai1eee",
    });
    round_trip(Message::Unknown {
        id: 99,
        payload: b"?",
    });
}

#[test]
fn exact_bytes() {
    let mut out = [0u8; 32];
    let n = encode(&Message::KeepAlive, &mut out).unwrap();
    assert_eq!(&out[..n], [0, 0, 0, 0]);
    let n = encode(&Message::Choke, &mut out).unwrap();
    assert_eq!(&out[..n], [0, 0, 0, 1, 0]);
    let n = encode(&Message::Have(1), &mut out).unwrap();
    assert_eq!(&out[..n], [0, 0, 0, 5, 4, 0, 0, 0, 1]);
    let n = encode(
        &Message::Piece {
            index: 1,
            begin: 2,
            data: b"ab",
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(
        &out[..n],
        [0, 0, 0, 11, 7, 0, 0, 0, 1, 0, 0, 0, 2, b'a', b'b']
    );
    assert_eq!(n, encoded_len(8 + 2));
}

#[test]
fn two_messages_in_one_buffer() {
    let buf = [0, 0, 0, 1, 2, 0, 0, 0, 1, 1, 0, 0];
    let (m, n) = decode(&buf).unwrap().unwrap();
    assert_eq!(m, Message::Interested);
    let (m, n2) = decode(&buf[n..]).unwrap().unwrap();
    assert_eq!(m, Message::Unchoke);
    assert_eq!(decode(&buf[n + n2..]).unwrap(), None);
}

#[test]
fn refusals() {
    assert_eq!(
        decode(&[0xff, 0, 0, 0, 0]).unwrap_err(),
        WireError::TooLong(0xff00_0000)
    );
    assert_eq!(
        decode(&[0, 0, 0, 3, 4, 0, 0]).unwrap_err(),
        WireError::Short { id: 4, len: 3 }
    );
    assert_eq!(
        decode(&[0, 0, 0, 1, 7]).unwrap_err(),
        WireError::Short { id: 7, len: 1 }
    );
    let mut small = [0u8; 4];
    assert_eq!(encode(&Message::Choke, &mut small), Err(WireError::Full));
    assert_eq!(decode(&[0, 0, 0]).unwrap(), None);
}

#[test]
fn handshake() {
    let h = Handshake {
        reserved: [0, 0, 0, 0, 0, 0x10, 0, 0],
        info_hash: [1; 20],
        peer_id: [2; 20],
    };
    let mut out = [0u8; 100];
    let n = encode_handshake(&h, &mut out).unwrap();
    assert_eq!(n, HANDSHAKE_LEN);
    assert_eq!(out[0], 19);
    assert_eq!(&out[1..20], PROTOCOL);
    assert_eq!(decode_handshake(&out[..n]).unwrap(), Some(h));
    assert_eq!(decode_handshake(&out[..n - 1]).unwrap(), None);
    assert_eq!(decode_handshake(&out[..5]).unwrap(), None);
    assert_eq!(decode_handshake(&[]).unwrap(), None);
    assert_eq!(
        decode_handshake(b"GET / HTTP/1.1").unwrap_err(),
        WireError::BadProtocol
    );
    assert_eq!(
        decode_handshake(&[19, b'X']).unwrap_err(),
        WireError::BadProtocol
    );
    let mut small = [0u8; 10];
    assert_eq!(encode_handshake(&h, &mut small), Err(WireError::Full));
}
