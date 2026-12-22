//! Fuzz stein-io's byte parsers (`msg`, `addr_of`, `statx_of`, `file`, `dir`) and `Bufs` model.

#![no_main]

use libfuzzer_sys::fuzz_target;
use stein_io::buf::{BufId, Bufs, Own};
use stein_io::{dir, file, msg, queue};

struct Ops<'a>(&'a [u8]);

impl<'a> Ops<'a> {
    fn u8(&mut self) -> u8 {
        let Some((&byte, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        byte
    }

    fn bytes(&mut self, max: usize) -> &'a [u8] {
        let len = usize::from(self.u8()).min(max).min(self.0.len());
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        head
    }

    fn more(&self) -> bool {
        !self.0.is_empty()
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    match which % 4 {
        0 => fuzz_msg(rest),
        1 => fuzz_parsers(rest),
        2 => fuzz_encode_roundtrip(rest),
        _ => fuzz_bufs(&mut Ops(rest)),
    }
});

fn fuzz_msg(bytes: &[u8]) {
    if let Some(parsed) = msg::parse(bytes) {
        let count = parsed.controls.count();
        assert_eq!(parsed.control.is_some(), count > 0);
        assert!(parsed.payload.len() <= bytes.len());
    }
    if let Some(named) = msg::parse_named(bytes) {
        let count = named.controls.count();
        assert_eq!(named.control.is_some(), count > 0);
        assert!(named.payload.len() <= bytes.len());
    }
    let _ = msg::payload_len(bytes);
    let _ = msg::controls(bytes).count();
}

fn fuzz_parsers(bytes: &[u8]) {
    let _ = queue::addr_of(bytes);
    let _ = queue::statx_of(bytes);
    let _ = file::meta(bytes);
    let _ = dir::entries(bytes).count();
}

fn fuzz_encode_roundtrip(bytes: &[u8]) {
    if bytes.len() < 8 {
        return;
    }
    let level = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let kind = i32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let payload = &bytes[8..];
    let control = msg::Control {
        level,
        kind,
        data: payload,
    };
    let mut room = [0u8; msg::CONTROL_ROOM];
    if let Some(written) = msg::encode(&mut room, control) {
        assert!(written <= room.len());
        let decoded = msg::first(&room[..written]);
        assert_eq!(decoded, Some(control));
        let all: Vec<_> = msg::controls(&room[..written]).collect();
        assert_eq!(all.as_slice(), &[control]);
    }
}

fn fuzz_bufs(ops: &mut Ops<'_>) {
    let count = 1 + usize::from(ops.u8() % 16);
    let size = 1 + u32::from(ops.u8() % 64);
    let Ok(mut bufs) = Bufs::owned(count, size) else {
        return;
    };
    let mut held: Vec<(BufId, Vec<u8>)> = Vec::new();
    while ops.more() {
        match ops.u8() % 5 {
            0 => {
                if let Ok(id) = bufs.take() {
                    assert_eq!(bufs.owner(&id), Some(Own::Caller));
                    let data = bufs.bytes(&id).to_vec();
                    held.push((id, data));
                } else {
                    assert!(bufs.is_empty());
                }
            }
            1 => {
                if !held.is_empty() {
                    let idx = usize::from(ops.u8()) % held.len();
                    let (id, want) = held.swap_remove(idx);
                    assert_eq!(bufs.bytes(&id), want.as_slice());
                    assert!(bufs.release(id));
                }
            }
            2 => {
                if !held.is_empty() {
                    let idx = usize::from(ops.u8()) % held.len();
                    let at = usize::from(ops.u8()) % size as usize;
                    let chunk = ops.bytes(size as usize - at);
                    let (id, want) = &mut held[idx];
                    bufs.bytes_mut(id)[at..at + chunk.len()].copy_from_slice(chunk);
                    want[at..at + chunk.len()].copy_from_slice(chunk);
                }
            }
            3 => {
                if !held.is_empty() {
                    let dst_idx = usize::from(ops.u8()) % held.len();
                    let src_idx = usize::from(ops.u8()) % held.len();
                    let dst_at = usize::from(ops.u8()) % (size as usize + 4);
                    let src_at = usize::from(ops.u8()) % (size as usize + 4);
                    let len = usize::from(ops.u8()) % (size as usize + 4);
                    let copied =
                        bufs.copy_range(&held[dst_idx].0, dst_at, &held[src_idx].0, src_at, len);
                    let src_bytes = held[src_idx].1.clone();
                    let expected = len
                        .min(src_bytes.len().saturating_sub(src_at))
                        .min(held[dst_idx].1.len().saturating_sub(dst_at));
                    assert_eq!(copied, expected);
                    if copied > 0 {
                        held[dst_idx].1[dst_at..dst_at + copied]
                            .copy_from_slice(&src_bytes[src_at..src_at + copied]);
                    }
                }
            }
            _ => {
                let want_reserve = u16::from(ops.u8() % (count as u8 + 2));
                let res = bufs.reserve(want_reserve);
                assert_eq!(
                    res.is_ok(),
                    held.is_empty() && usize::from(want_reserve) <= count
                );
            }
        }
        assert_eq!(
            bufs.available() + held.len() + usize::from(bufs.reserved()),
            count
        );
    }
    for (id, want) in held {
        assert_eq!(bufs.bytes(&id), want.as_slice());
        assert!(bufs.release(id));
    }
}
