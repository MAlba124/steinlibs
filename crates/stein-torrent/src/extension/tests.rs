#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

#[test]
fn handshake_round_trip() {
    let mut out = [0u8; 256];
    let n = encode_handshake(Some(31337), Some(6881), &mut out).unwrap();
    assert_eq!(
        &out[..n],
        &b"d1:md11:ut_metadatai1e6:ut_pexi2ee13:metadata_sizei31337e1:pi6881e1:v16:steintorrent 0.1e"[..]
    );
    let h = decode_handshake(&out[..n]).unwrap();
    assert_eq!(h.ut_metadata, Some(1));
    assert_eq!(h.ut_pex, Some(2));
    assert_eq!(h.port, Some(6881));
    assert_eq!(h.metadata_size, Some(31337));
    let n = encode_handshake(None, None, &mut out).unwrap();
    assert_eq!(decode_handshake(&out[..n]).unwrap().metadata_size, None);
    // Another client's handshake, with extras and a different id.
    let h = decode_handshake(
        b"d1:md6:ut_pexi2e11:ut_metadatai3ee13:metadata_sizei100e4:reqqi250e1:v7:libtor0e",
    )
    .unwrap();
    assert_eq!(
        h,
        Handshake {
            ut_metadata: Some(3),
            ut_pex: Some(2),
            metadata_size: Some(100),
            port: None,
        }
    );
    assert_eq!(
        decode_handshake(b"d1:md11:ut_metadatai0eee")
            .unwrap()
            .ut_metadata,
        None
    );
    assert_eq!(decode_handshake(b"le").unwrap_err(), ExtError::Malformed);
    assert_eq!(
        decode_handshake(b"d13:metadata_sizei99999999ee")
            .unwrap()
            .metadata_size,
        None
    );
}

#[test]
fn metadata_messages() {
    let mut out = [0u8; 256];
    let n = encode_meta(&Meta::Request { piece: 2 }, &mut out).unwrap();
    assert_eq!(&out[..n], b"d8:msg_typei0e5:piecei2ee");
    assert_eq!(decode_meta(&out[..n]).unwrap(), Meta::Request { piece: 2 });
    let n = encode_meta(
        &Meta::Data {
            piece: 0,
            total_size: 5,
            data: b"hello",
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..n], b"d8:msg_typei1e5:piecei0e10:total_sizei5eehello");
    assert_eq!(
        decode_meta(&out[..n]).unwrap(),
        Meta::Data {
            piece: 0,
            total_size: 5,
            data: b"hello"
        }
    );
    let n = encode_meta(&Meta::Reject { piece: 7 }, &mut out).unwrap();
    assert_eq!(decode_meta(&out[..n]).unwrap(), Meta::Reject { piece: 7 });
    assert_eq!(
        decode_meta(b"d8:msg_typei9e5:piecei0ee").unwrap_err(),
        ExtError::Malformed
    );
    assert_eq!(
        decode_meta(b"d8:msg_typei1e5:piecei0ee").unwrap_err(),
        ExtError::Malformed
    );
    let mut small = [0u8; 8];
    assert_eq!(
        encode_meta(&Meta::Request { piece: 2 }, &mut small),
        Err(ExtError::Full)
    );
    assert_eq!(piece_len(40_000, 0), 16384);
    assert_eq!(piece_len(40_000, 2), 40_000 - 32_768);
    assert_eq!(piece_len(40_000, 3), 0);
    assert_eq!(piece_count(40_000), 3);
    assert_eq!(piece_count(16384), 1);
}

#[test]
fn pex_round_trip_keeps_whole_addresses() {
    let mut out = [0u8; 256];
    let added = [10, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0x1a, 0xe2];
    let n = encode_pex(
        &added,
        &[PEX_REACHABLE, PEX_SEED],
        &[10, 0, 0, 3, 0, 1],
        &mut out,
    )
    .unwrap();
    assert_eq!(
        &out[..n],
        &b"d5:added12:\x0a\x00\x00\x01\x1a\xe1\x0a\x00\x00\x02\x1a\xe27:added.f2:\x10\x027:dropped6:\x0a\x00\x00\x03\x00\x01e"[..]
    );
    let mut got = [0u8; 64];
    assert_eq!(decode_pex(&out[..n], &mut got).unwrap(), 12);
    assert_eq!(&got[..12], &added);
    // A ragged tail is cut, a message without added is empty, not an error.
    assert_eq!(
        decode_pex(b"d5:added7:\x0a\x00\x00\x01\x1a\xe1\x00e", &mut got).unwrap(),
        6
    );
    assert_eq!(decode_pex(b"d7:dropped0:e", &mut got).unwrap(), 0);
    assert!(decode_pex(b"le", &mut got).is_err());
    // Room for one entry takes one.
    assert_eq!(decode_pex(&out[..n], &mut got[..9]).unwrap(), 6);
}
