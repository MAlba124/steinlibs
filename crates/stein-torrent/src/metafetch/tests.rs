#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::extension::{self, METADATA_PIECE};

/// A peer that serves an info dictionary, by hand.
struct Server {
    info: Vec<u8>,
    hash: [u8; 20],
    ut: u8,
    rx: Vec<u8>,
    shook: bool,
    reject: bool,
}

impl Server {
    fn new(info: Vec<u8>) -> Server {
        Server {
            hash: stein_hash::sha1(&info),
            info,
            ut: 7,
            rx: Vec::new(),
            shook: false,
            reject: false,
        }
    }

    fn ext(&self, id: u8, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; wire::encoded_len(1 + payload.len())];
        let n = wire::encode(&Message::Extended { id, payload }, &mut buf).unwrap();
        buf.truncate(n);
        buf
    }

    /// Bytes in, replies out.
    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.rx.extend_from_slice(bytes);
        let mut out = Vec::new();
        if !self.shook {
            let Ok(Some(h)) = wire::decode_handshake(&self.rx) else {
                return out;
            };
            assert_eq!(h.info_hash, self.hash);
            assert!(h.reserved[5] & 0x10 != 0);
            self.rx.drain(..68);
            self.shook = true;
            let mut reply = [0u8; 68];
            let mut reserved = [0u8; 8];
            reserved[5] = 0x10;
            wire::encode_handshake(
                &Handshake {
                    reserved,
                    info_hash: self.hash,
                    peer_id: [3; 20],
                },
                &mut reply,
            )
            .unwrap();
            out.extend_from_slice(&reply);
        }
        while let Ok(Some((msg, n))) = wire::decode(&self.rx) {
            match msg {
                Message::Extended { id: 0, .. } => {
                    let hs = format!(
                        "d1:md11:ut_metadatai{}ee13:metadata_sizei{}ee",
                        self.ut,
                        self.info.len()
                    );
                    out.extend(self.ext(0, hs.as_bytes()));
                }
                Message::Extended { id, payload } if id == self.ut => {
                    let Meta::Request { piece } = extension::decode_meta(payload).unwrap() else {
                        panic!("not a request");
                    };
                    let reply = if self.reject {
                        let mut b = [0u8; 64];
                        let n = extension::encode_meta(&Meta::Reject { piece }, &mut b).unwrap();
                        b[..n].to_vec()
                    } else {
                        let at = piece as usize * METADATA_PIECE;
                        let end = (at + METADATA_PIECE).min(self.info.len());
                        let mut b = vec![0u8; 100 + METADATA_PIECE];
                        let n = extension::encode_meta(
                            &Meta::Data {
                                piece,
                                total_size: self.info.len() as u32,
                                data: &self.info[at..end],
                            },
                            &mut b,
                        )
                        .unwrap();
                        b[..n].to_vec()
                    };
                    out.extend(self.ext(UT_METADATA, &reply));
                }
                _ => (),
            }
            self.rx.drain(..n);
        }
        out
    }
}

fn info_of(len: usize) -> Vec<u8> {
    let hashes = len.div_ceil(16384) * 20;
    let mut v =
        format!("d6:lengthi{len}e4:name1:x12:piece lengthi16384e6:pieces{hashes}:").into_bytes();
    v.extend(std::iter::repeat_n(0xab, hashes));
    // Pad with a private key so the dictionary can be any size.
    let pad = len.saturating_sub(v.len() + 20);
    v.extend_from_slice(format!("7:padding{pad}:").as_bytes());
    v.extend(std::iter::repeat_n(b'p', pad));
    v.push(b'e');
    v
}

/// Drive a fetcher against the server, assembling pieces the way the
/// app does, and return the bytes once every piece is in.
fn run(server: &mut Server, f: &mut MetaFetch) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut have: Vec<bool> = Vec::new();
    let mut out = vec![0u8; 64 * 1024];
    for _ in 0..100 {
        let mut moved = false;
        if f.phase() == Phase::Ready {
            if bytes.is_empty() {
                let size = f.size().unwrap() as usize;
                bytes = vec![0; size];
                have = vec![false; size.div_ceil(METADATA_PIECE)];
            }
            match have.iter().position(|h| !h) {
                Some(p) => assert!(f.request(p as u32)),
                None => return Some(bytes),
            }
        }
        while let Some(n) = f.poll_transmit(&mut out) {
            moved = true;
            let reply = server.feed(&out[..n]);
            let mut sink = |piece: u32, data: &[u8]| {
                let at = piece as usize * METADATA_PIECE;
                bytes[at..at + data.len()].copy_from_slice(data);
                have[piece as usize] = true;
            };
            // Delivered a byte at a time first, then the rest, so partial
            // frames are exercised.
            if !reply.is_empty() {
                let n = f.handle_input(&reply[..1], &mut sink);
                assert_eq!(n, 0);
                f.handle_input(&reply, &mut sink);
            }
        }
        if !moved && f.phase() != Phase::Ready {
            return None;
        }
    }
    None
}

#[test]
fn fetches_across_pieces() {
    let info = info_of(40_000);
    let mut server = Server::new(info.clone());
    let mut f = MetaFetch::new(server.hash, [1; 20]);
    assert_eq!(f.phase(), Phase::Handshake);
    let got = run(&mut server, &mut f).unwrap();
    assert_eq!(got, info);
    assert_eq!(stein_hash::sha1(&got), server.hash);
    let trackers: [&[u8]; 2] = [b"udp://t.example:1/a", b"http://x/"];
    let mut wrapped = vec![0u8; wrapped_len(info.len(), &trackers)];
    let n = wrap_info(&info, &trackers, &mut wrapped).unwrap();
    wrapped.truncate(n);
    let n = crate::metainfo::count_nodes(&wrapped).unwrap();
    let mut nodes = vec![stein_bencode::Node::EMPTY; n];
    let m = crate::metainfo::parse(&wrapped, &mut nodes).unwrap();
    assert_eq!(m.info_hash, server.hash);
    assert_eq!(m.total_len, 40_000);
    assert_eq!(m.trackers().count(), 2);
}

#[test]
fn failures() {
    let info = info_of(100);
    let mut server = Server::new(info.clone());
    server.reject = true;
    let mut f = MetaFetch::new(server.hash, [1; 20]);
    assert!(run(&mut server, &mut f).is_none());
    assert_eq!(f.phase(), Phase::Failed(MetaError::Refused));

    let mut f = MetaFetch::new([9; 20], [1; 20]);
    let mut out = [0u8; 128];
    f.poll_transmit(&mut out);
    f.handle_input(b"HTTP/1.1 200 OK\r\n\r\n", &mut |_, _| {});
    assert_eq!(f.phase(), Phase::Failed(MetaError::BadHandshake));

    // A peer without the extension bit is useless for this.
    let mut f = MetaFetch::new(server.hash, [1; 20]);
    let mut plain = [0u8; 68];
    wire::encode_handshake(
        &Handshake {
            reserved: [0; 8],
            info_hash: server.hash,
            peer_id: [2; 20],
        },
        &mut plain,
    )
    .unwrap();
    f.handle_input(&plain, &mut |_, _| {});
    assert_eq!(f.phase(), Phase::Failed(MetaError::NoExtension));

    // Wrong bytes for the hash are the caller's to notice.
    let mut liar = Server::new(info);
    liar.hash = [5; 20];
    let mut f = MetaFetch::new([5; 20], [1; 20]);
    let got = run(&mut liar, &mut f).unwrap();
    assert_ne!(stein_hash::sha1(&got), [5; 20]);
}
