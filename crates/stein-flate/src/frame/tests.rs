#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::deflate::Standard;
use crate::wrap::{gunzip, gzip_header, unzlib, zlib_header};
use std::boxed::Box;
use std::vec;
use std::vec::Vec;

const LEVELS: [Level; 4] = [Level::Fastest, Level::Fast, Level::Default, Level::High];

/// The whole of `data` through a frame, `room` bytes of output a call.
fn frame(format: Format, level: Level, data: &[u8], room: usize) -> Vec<u8> {
    let mut d = Box::new(Standard::new(level));
    let mut f = Frame::new(format);
    let (mut out, mut buf, mut at) = (Vec::new(), vec![0u8; room], 0);
    loop {
        let t = f.deflate(&mut *d, &data[at..], &mut buf, Flush::Finish);
        at += t.read;
        out.extend_from_slice(&buf[..t.written]);
        if t.step == Step::Done {
            return out;
        }
        assert_eq!(t.step, Step::OutputFull);
    }
}

/// The two bytes every zlib stream at the default level starts with.
#[test]
fn the_zlib_header_is_the_familiar_one() {
    assert_eq!(zlib_head(32 * 1024, Level::Default), [0x78, 0x9c]);
    assert_eq!(zlib_head(32 * 1024, Level::Fastest), [0x78, 0x01]);
    assert_eq!(zlib_head(32 * 1024, Level::High), [0x78, 0xda]);
}

#[test]
fn every_zlib_header_parses_back_to_what_it_says() {
    for bits in 8..=15 {
        for (i, level) in LEVELS.into_iter().enumerate() {
            let head = zlib_head(1 << bits, level);
            assert_eq!(u16::from_be_bytes(head) % 31, 0);
            let parsed = zlib_header(&head).unwrap();
            assert_eq!(parsed.window, 1 << bits);
            assert_eq!(usize::from(parsed.level), i);
        }
    }
}

/// No name, no time and no flags, so the bytes depend on the level alone.
#[test]
fn the_gzip_header_carries_nothing_that_changes() {
    assert_eq!(
        gzip_head(Level::Default),
        [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]
    );
    for (level, xfl) in LEVELS.into_iter().zip([4, 0, 0, 2]) {
        let parsed = gzip_header(&gzip_head(level)).unwrap();
        assert_eq!((parsed.len, parsed.flags, parsed.mtime), (10, 0, 0));
        assert_eq!((parsed.xfl, parsed.os), (xfl, 255));
    }
}

#[test]
fn trailers_are_in_the_byte_order_each_container_wants() {
    assert_eq!(zlib_tail(0x0102_0304), [1, 2, 3, 4]);
    assert_eq!(
        gzip_tail(0x0102_0304, 0x0a0b_0c0d),
        [4, 3, 2, 1, 0x0d, 0x0c, 0x0b, 0x0a]
    );
}

#[test]
fn a_frame_is_header_stream_and_trailer_whatever_the_room() {
    let data: Vec<u8> = (0..20_000u32).map(|i| ((i * i) >> 7) as u8).collect();
    for level in LEVELS {
        let raw = frame(Format::Raw, level, &data, 1 << 16);
        for format in [Format::Raw, Format::Zlib, Format::Gzip] {
            let whole = frame(format, level, &data, 1 << 16);
            assert_eq!(whole.len(), raw.len() + Frame::overhead(format));
            let rooms = [1, 2, 3, 9, 11, 500];
            assert!(
                rooms
                    .iter()
                    .all(|&r| frame(format, level, &data, r) == whole)
            );
        }
        let mut out = vec![0u8; data.len()];
        let z = frame(Format::Zlib, level, &data, 100);
        assert_eq!(unzlib(&z, &mut out), Ok(data.len()));
        assert!(out == data);
        let g = frame(Format::Gzip, level, &data, 100);
        out.fill(0);
        assert_eq!(gunzip(&g, &mut out), Ok(data.len()));
        assert!(out == data);
        assert_eq!(g[g.len() - 4..], (data.len() as u32).to_le_bytes());
    }
}

/// The trailer follows the encoder's last byte in the same call when
/// there is room, and a finished frame stays finished.
#[test]
fn a_finished_frame_takes_no_more() {
    let mut d = Box::new(Standard::new(Level::Default));
    let mut f = Frame::new(Format::Gzip);
    let mut out = [0u8; 64];
    let t = f.deflate(&mut *d, b"abc", &mut out, Flush::Finish);
    assert_eq!((t.read, t.step), (3, Step::Done));
    let mut plain = [0u8; 3];
    assert_eq!(gunzip(&out[..t.written], &mut plain), Ok(3));
    let more = f.deflate(&mut *d, b"def", &mut out, Flush::Finish);
    assert_eq!((more.read, more.written, more.step), (0, 0, Step::Done));
}

/// A sync flush with a container is the header and the marker, and the
/// checksum covers what came before and after it.
#[test]
fn a_flush_in_the_middle_keeps_the_checksum_whole() {
    let mut d = Box::new(Standard::new(Level::Default));
    let mut f = Frame::new(Format::Zlib);
    let mut out = [0u8; 256];
    let a = f.deflate(&mut *d, b"first half, ", &mut out, Flush::Sync);
    assert_eq!(a.step, Step::NeedInput);
    assert!(out[..a.written].ends_with(&[0, 0, 0xff, 0xff]));
    let (done, rest) = out.split_at_mut(a.written);
    let b = f.deflate(&mut *d, b"second half", rest, Flush::Finish);
    assert_eq!(b.step, Step::Done);
    let mut plain = [0u8; 23];
    let n = unzlib(&[&done[..], &rest[..b.written]].concat(), &mut plain);
    assert_eq!(n, Ok(23));
    assert_eq!(&plain, b"first half, second half");
}
