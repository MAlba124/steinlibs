#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::ErrorKind;
use std::vec::Vec;

// Fixtures.

/// A gzip header with no optional fields, the shortest one that is legal.
fn minimal_gzip_header() -> [u8; 10] {
    [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]
}

/// A gzip header with every optional field present, 36 bytes long.
fn full_gzip_header() -> Vec<u8> {
    let mut h = Vec::new();
    h.extend_from_slice(&[0x1f, 0x8b, 8, FTEXT | FHCRC | FEXTRA | FNAME | FCOMMENT]);
    h.extend_from_slice(&0x1234_5678u32.to_le_bytes());
    h.extend_from_slice(&[2, 3]);
    h.extend_from_slice(&[3, 0, b'a', b'b', b'c']);
    h.extend_from_slice(b"name.txt\0");
    h.extend_from_slice(b"a comment\0");
    h.extend_from_slice(&[0xde, 0xad]);
    h
}

/// A single final stored DEFLATE block, the one block shape that can be
/// written without a Huffman coder.
fn stored_block(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.push(0x01);
    let len = data.len() as u16;
    v.extend_from_slice(&len.to_le_bytes());
    v.extend_from_slice(&(!len).to_le_bytes());
    v.extend_from_slice(data);
    v
}

fn gzip_member(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&minimal_gzip_header());
    v.extend_from_slice(&stored_block(data));
    v.extend_from_slice(&crc32(CRC32_INIT, data).to_le_bytes());
    v.extend_from_slice(&(data.len() as u32).to_le_bytes());
    v
}

fn zlib_stream(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&[0x78, 0x01]);
    v.extend_from_slice(&stored_block(data));
    v.extend_from_slice(&adler32(ADLER32_INIT, data).to_be_bytes());
    v
}

fn gzip_trailer_bytes(crc: u32, len: u32) -> [u8; 8] {
    let mut t = [0u8; 8];
    t[..4].copy_from_slice(&crc.to_le_bytes());
    t[4..].copy_from_slice(&len.to_le_bytes());
    t
}

/// Deterministic pseudo random bytes, so a long input is not all one value.
fn noise(n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n);
    let mut s: u32 = 0x1234_5678;
    for _ in 0..n {
        s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        v.push((s >> 24) as u8);
    }
    v
}

/// The definition straight out of RFC 1950, reducing on every byte and using
/// 64 bit sums so nothing can wrap. Slow, obviously correct, and the thing
/// the deferred modulo in [`adler32`] has to agree with.
fn slow_adler32(seed: u32, bytes: &[u8]) -> u32 {
    let mut a = u64::from(seed & 0xffff);
    let mut b = u64::from(seed >> 16);
    for &x in bytes {
        a = (a + u64::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    ((b << 16) | a) as u32
}

// CRC-32.

#[test]
fn crc32_of_the_check_string_matches_the_published_value() {
    assert_eq!(crc32(CRC32_INIT, b"123456789"), 0xCBF4_3926);
}

#[test]
fn crc32_of_nothing_is_the_initial_value() {
    assert_eq!(crc32(CRC32_INIT, &[]), CRC32_INIT);
    assert_eq!(CRC32_INIT, 0);
}

#[test]
fn crc32_resumed_in_two_chunks_matches_the_one_shot() {
    let data = noise(1000);
    let want = crc32(CRC32_INIT, &data);
    for split in [0, 1, 7, 499, 999, 1000] {
        let mid = crc32(CRC32_INIT, &data[..split]);
        assert_eq!(crc32(mid, &data[split..]), want, "split at {split}");
    }
}

#[test]
fn crc32_resumed_one_byte_at_a_time_matches_the_one_shot() {
    let data = noise(300);
    let mut acc = CRC32_INIT;
    for b in &data {
        acc = crc32(acc, core::slice::from_ref(b));
    }
    assert_eq!(acc, crc32(CRC32_INIT, &data));
}

// Adler-32.

#[test]
fn adler32_of_the_check_string_matches_the_published_value() {
    assert_eq!(adler32(ADLER32_INIT, b"123456789"), 0x091E_01DE);
}

#[test]
fn adler32_of_nothing_is_one() {
    assert_eq!(adler32(ADLER32_INIT, &[]), 1);
    assert_eq!(ADLER32_INIT, 1);
}

#[test]
fn adler32_resumed_in_two_chunks_matches_the_one_shot() {
    let data = noise(1000);
    let want = adler32(ADLER32_INIT, &data);
    for split in [0, 1, 7, 499, 999, 1000] {
        let mid = adler32(ADLER32_INIT, &data[..split]);
        assert_eq!(adler32(mid, &data[split..]), want, "split at {split}");
    }
}

#[test]
fn adler32_defers_its_modulo_without_drifting_from_the_definition() {
    // Every length here straddles the 5552 byte reduction boundary, which is
    // the only place the deferred modulo can go wrong. All of these are past
    // the roughly 4 KiB where a missing reduction starts to wrap.
    let data = noise(20_000);
    for len in [5551, 5552, 5553, 11_103, 11_104, 11_105, 16_656, 20_000] {
        let slice = &data[..len];
        assert_eq!(
            adler32(ADLER32_INIT, slice),
            slow_adler32(ADLER32_INIT, slice),
            "length {len}"
        );
    }
}

#[test]
fn adler32_stays_correct_on_the_worst_case_all_ones_input() {
    // All 0xff maximises both sums, so this is the input that overflows
    // soonest if the reduction is ever skipped.
    let data = std::vec![0xffu8; 20_000];
    assert_eq!(
        adler32(ADLER32_INIT, &data),
        slow_adler32(ADLER32_INIT, &data)
    );
}

#[test]
fn adler32_resumed_across_the_reduction_boundary_matches_the_one_shot() {
    let data = noise(12_000);
    let want = adler32(ADLER32_INIT, &data);
    for split in [5551, 5552, 5553, 11_104] {
        let mid = adler32(ADLER32_INIT, &data[..split]);
        assert_eq!(adler32(mid, &data[split..]), want, "split at {split}");
    }
}

// gzip headers.

#[test]
fn a_minimal_gzip_header_is_ten_bytes() {
    let h = gzip_header(&minimal_gzip_header()).unwrap();
    assert_eq!(h.len, 10);
    assert_eq!(h.flags, 0);
    assert_eq!(h.mtime, 0);
    assert_eq!(h.xfl, 0);
    assert_eq!(h.os, 0xff);
}

#[test]
fn a_gzip_header_with_every_optional_field_is_parsed() {
    let bytes = full_gzip_header();
    let h = gzip_header(&bytes).unwrap();
    assert_eq!(h.len, bytes.len());
    assert_eq!(h.len, 36);
    assert_eq!(h.flags, FTEXT | FHCRC | FEXTRA | FNAME | FCOMMENT);
    assert_eq!(h.mtime, 0x1234_5678);
    assert_eq!(h.xfl, 2);
    assert_eq!(h.os, 3);
}

#[test]
fn a_gzip_header_stops_at_the_payload_and_does_not_eat_it() {
    let mut bytes = full_gzip_header();
    let head_len = bytes.len();
    bytes.extend_from_slice(b"\0\0\0deflate payload\0\0");
    assert_eq!(gzip_header(&bytes).unwrap().len, head_len);
}

#[test]
fn an_empty_gzip_extra_field_is_fine() {
    let mut h = Vec::new();
    h.extend_from_slice(&[0x1f, 0x8b, 8, FEXTRA, 0, 0, 0, 0, 0, 3]);
    h.extend_from_slice(&[0, 0]);
    assert_eq!(gzip_header(&h).unwrap().len, 12);
}

#[test]
fn an_empty_gzip_file_name_is_just_its_terminator() {
    let mut h = Vec::new();
    h.extend_from_slice(&[0x1f, 0x8b, 8, FNAME, 0, 0, 0, 0, 0, 3]);
    h.push(0);
    assert_eq!(gzip_header(&h).unwrap().len, 11);
}

#[test]
fn each_reserved_gzip_flag_bit_is_rejected() {
    for bit in [0x20u8, 0x40, 0x80] {
        let mut h = minimal_gzip_header();
        h[3] = bit;
        let e = gzip_header(&h).unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadHeader, "reserved bit {bit:#04x}");
        assert_eq!(e.at, 3, "reserved bit {bit:#04x}");
    }
}

#[test]
fn a_reserved_gzip_flag_bit_is_rejected_even_beside_legal_ones() {
    let mut h = minimal_gzip_header();
    h[3] = FTEXT | FNAME | 0x40;
    assert_eq!(gzip_header(&h).unwrap_err().kind, ErrorKind::BadHeader);
}

#[test]
fn a_gzip_header_truncated_at_any_offset_reports_truncated() {
    let full = full_gzip_header();
    for cut in 0..full.len() {
        let e = gzip_header(&full[..cut]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "cut at {cut}");
    }
    assert!(gzip_header(&full).is_ok());
}

#[test]
fn a_minimal_gzip_header_truncated_at_any_offset_reports_truncated() {
    let full = minimal_gzip_header();
    for cut in 0..full.len() {
        let e = gzip_header(&full[..cut]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "cut at {cut}");
    }
}

#[test]
fn a_gzip_extra_field_longer_than_the_input_reports_truncated() {
    // The length is attacker supplied, so it must never be trusted as a
    // bound on a slice that is shorter than it claims.
    let mut h = Vec::new();
    h.extend_from_slice(&[0x1f, 0x8b, 8, FEXTRA, 0, 0, 0, 0, 0, 3]);
    h.extend_from_slice(&[0xff, 0xff, 1, 2, 3]);
    assert_eq!(gzip_header(&h).unwrap_err().kind, ErrorKind::Truncated);
}

#[test]
fn an_unterminated_gzip_file_name_reports_truncated() {
    let mut h = Vec::new();
    h.extend_from_slice(&[0x1f, 0x8b, 8, FNAME, 0, 0, 0, 0, 0, 3]);
    h.extend_from_slice(b"no terminator here");
    assert_eq!(gzip_header(&h).unwrap_err().kind, ErrorKind::Truncated);
}

#[test]
fn the_gzip_magic_must_be_1f_8b() {
    let mut h = minimal_gzip_header();
    h[0] = 0x1e;
    assert_eq!(gzip_header(&h).unwrap_err().kind, ErrorKind::BadHeader);

    let mut h = minimal_gzip_header();
    h[1] = 0x8c;
    assert_eq!(gzip_header(&h).unwrap_err().kind, ErrorKind::BadHeader);

    // A zlib stream is not a gzip member, however well formed it is.
    assert_eq!(
        gzip_header(&[0x78, 0x9c, 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap_err()
            .kind,
        ErrorKind::BadHeader
    );
}

#[test]
fn the_gzip_compression_method_must_be_deflate() {
    for cm in [0u8, 1, 7, 9, 0x80, 0xff] {
        let mut h = minimal_gzip_header();
        h[2] = cm;
        let e = gzip_header(&h).unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadHeader, "method {cm}");
        assert_eq!(e.at, 2, "method {cm}");
    }
}

// gzip trailer.

#[test]
fn a_good_gzip_trailer_verifies() {
    let data = b"hello world";
    let crc = crc32(CRC32_INIT, data);
    let t = gzip_trailer_bytes(crc, data.len() as u32);
    assert!(gzip_trailer(&t, 0, crc, data.len()).is_ok());
}

#[test]
fn a_gzip_trailer_is_read_at_the_offset_it_is_given() {
    let data = b"hello world";
    let crc = crc32(CRC32_INIT, data);
    let mut buf = Vec::new();
    buf.extend_from_slice(b"padding before the trailer");
    let at = buf.len();
    buf.extend_from_slice(&gzip_trailer_bytes(crc, data.len() as u32));
    assert!(gzip_trailer(&buf, at, crc, data.len()).is_ok());
    assert_eq!(
        gzip_trailer(&buf, at - 1, crc, data.len())
            .unwrap_err()
            .kind,
        ErrorKind::BadChecksum
    );
}

#[test]
fn a_corrupted_gzip_crc_is_a_checksum_error() {
    let data = b"hello world";
    let crc = crc32(CRC32_INIT, data);
    for bit in [0u32, 7, 15, 31] {
        let t = gzip_trailer_bytes(crc ^ (1 << bit), data.len() as u32);
        let e = gzip_trailer(&t, 0, crc, data.len()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadChecksum, "bit {bit}");
    }
}

#[test]
fn a_gzip_crc_written_big_endian_is_a_checksum_error() {
    // gzip's trailer is little endian. Writing it the zlib way must fail.
    let data = b"hello world";
    let crc = crc32(CRC32_INIT, data);
    let mut t = [0u8; 8];
    t[..4].copy_from_slice(&crc.to_be_bytes());
    t[4..].copy_from_slice(&(data.len() as u32).to_le_bytes());
    assert_ne!(crc.to_be_bytes(), crc.to_le_bytes());
    assert_eq!(
        gzip_trailer(&t, 0, crc, data.len()).unwrap_err().kind,
        ErrorKind::BadChecksum
    );
}

#[test]
fn a_wrong_gzip_isize_is_a_length_error() {
    let data = b"hello world";
    let crc = crc32(CRC32_INIT, data);
    let t = gzip_trailer_bytes(crc, data.len() as u32 + 1);
    let e = gzip_trailer(&t, 0, crc, data.len()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadLength);
    assert_eq!(e.at, 4);
}

#[test]
fn a_zero_length_gzip_member_has_a_zero_trailer() {
    let t = gzip_trailer_bytes(crc32(CRC32_INIT, &[]), 0);
    assert_eq!(t, [0u8; 8]);
    assert!(gzip_trailer(&t, 0, CRC32_INIT, 0).is_ok());
}

#[test]
fn a_truncated_gzip_trailer_reports_truncated() {
    let t = gzip_trailer_bytes(0x1234_5678, 11);
    for cut in 0..GZIP_TRAILER {
        let e = gzip_trailer(&t[..cut], 0, 0x1234_5678, 11).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "cut at {cut}");
    }
    assert!(gzip_trailer(&t, 0, 0x1234_5678, 11).is_ok());
}

#[test]
fn a_gzip_trailer_offset_past_the_input_reports_truncated() {
    let t = gzip_trailer_bytes(0, 0);
    assert_eq!(
        gzip_trailer(&t, 99, 0, 0).unwrap_err().kind,
        ErrorKind::Truncated
    );
}

// zlib headers.

#[test]
fn a_well_formed_zlib_header_is_accepted() {
    let h = zlib_header(&[0x78, 0x9c]).unwrap();
    assert_eq!(h.len, 2);
    assert_eq!(h.window, 32 * 1024);
    assert_eq!(h.level, 2);
}

#[test]
fn every_legal_zlib_window_is_accepted() {
    // CINFO 0 through 7 means 256 bytes through 32 KiB.
    for cinfo in 0u8..=7 {
        let cmf = (cinfo << 4) | 8;
        let flg = zlib_check_byte(cmf);
        let h = zlib_header(&[cmf, flg]).unwrap();
        assert_eq!(h.window, 1usize << (cinfo + 8), "cinfo {cinfo}");
    }
}

/// The FLG byte that makes `cmf` pass the `% 31` check with FDICT clear.
fn zlib_check_byte(cmf: u8) -> u8 {
    for flg in 0u16..256 {
        let ok = ((u16::from(cmf) << 8) | flg) % 31 == 0;
        if ok && flg & 0x20 == 0 {
            return flg as u8;
        }
    }
    panic!("no valid FLG for CMF {cmf:#04x}");
}

#[test]
fn a_zlib_header_that_fails_the_mod_31_check_is_rejected() {
    // 0x789c is the usual header. 0x789d differs only in the check.
    assert!(zlib_header(&[0x78, 0x9c]).is_ok());
    let e = zlib_header(&[0x78, 0x9d]).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadHeader);
    assert_eq!(e.at, 1);
}

#[test]
fn a_zlib_preset_dictionary_is_refused() {
    // 0x7820 sets FDICT and still passes the % 31 check, so the refusal has
    // to come from the FDICT test and not from the checksum.
    assert_eq!(((0x78u16 << 8) | 0x20) % 31, 0);
    let e = zlib_header(&[0x78, 0x20]).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadHeader);
    assert_eq!(e.at, 1);
}

#[test]
fn a_zlib_window_above_thirty_two_kib_is_refused() {
    // 0x881c passes the % 31 check and has FDICT clear, so only CINFO 8 can
    // be what rejects it.
    assert_eq!(((0x88u16 << 8) | 0x1c) % 31, 0);
    let e = zlib_header(&[0x88, 0x1c]).unwrap_err();
    assert_eq!(e.kind, ErrorKind::BadHeader);
    assert_eq!(e.at, 0);
}

#[test]
fn the_zlib_compression_method_must_be_deflate() {
    for cm in 0u8..16 {
        if cm == 8 {
            continue;
        }
        let cmf = 0x70 | cm;
        let e = zlib_header(&[cmf, 0]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadHeader, "method {cm}");
        assert_eq!(e.at, 0, "method {cm}");
    }
}

#[test]
fn a_truncated_zlib_header_reports_truncated() {
    for cut in 0..ZLIB_FIXED {
        let e = zlib_header(&[0x78, 0x9c][..cut]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "cut at {cut}");
    }
}

// zlib trailer.

#[test]
fn a_good_zlib_trailer_verifies() {
    let data = b"hello world";
    let sum = adler32(ADLER32_INIT, data);
    assert!(zlib_trailer(&sum.to_be_bytes(), 0, sum).is_ok());
}

#[test]
fn the_zlib_trailer_is_big_endian_unlike_the_gzip_one() {
    let data = b"hello world";
    let sum = adler32(ADLER32_INIT, data);
    assert_ne!(sum.to_be_bytes(), sum.to_le_bytes());
    assert!(zlib_trailer(&sum.to_be_bytes(), 0, sum).is_ok());
    assert_eq!(
        zlib_trailer(&sum.to_le_bytes(), 0, sum).unwrap_err().kind,
        ErrorKind::BadChecksum
    );
}

#[test]
fn a_corrupted_zlib_adler_is_a_checksum_error() {
    let data = b"hello world";
    let sum = adler32(ADLER32_INIT, data);
    for bit in [0u32, 7, 15, 31] {
        let bad = (sum ^ (1 << bit)).to_be_bytes();
        let e = zlib_trailer(&bad, 0, sum).unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadChecksum, "bit {bit}");
    }
}

#[test]
fn a_truncated_zlib_trailer_reports_truncated() {
    let t = 0x091E_01DEu32.to_be_bytes();
    for cut in 0..ZLIB_TRAILER {
        let e = zlib_trailer(&t[..cut], 0, 0x091E_01DE).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "cut at {cut}");
    }
    assert!(zlib_trailer(&t, 0, 0x091E_01DE).is_ok());
}

#[test]
fn a_zlib_trailer_is_read_at_the_offset_it_is_given() {
    let sum = adler32(ADLER32_INIT, b"hello world");
    let mut buf = Vec::new();
    buf.extend_from_slice(b"payload");
    let at = buf.len();
    buf.extend_from_slice(&sum.to_be_bytes());
    assert!(zlib_trailer(&buf, at, sum).is_ok());
}

// Sniffing.

#[test]
fn sniffing_recognises_gzip() {
    assert_eq!(sniff(&minimal_gzip_header()), Format::Gzip);
    assert_eq!(sniff(&gzip_member(b"hello world")), Format::Gzip);
    assert_eq!(sniff(&[0x1f, 0x8b]), Format::Gzip);
}

#[test]
fn sniffing_recognises_zlib() {
    for header in [[0x78u8, 0x01], [0x78, 0x9c], [0x78, 0xda], [0x08, 0x1d]] {
        assert_eq!(sniff(&header), Format::Zlib, "header {header:?}");
    }
    assert_eq!(sniff(&zlib_stream(b"hello world")), Format::Zlib);
}

#[test]
fn sniffing_falls_back_to_raw_deflate() {
    // A final stored block, a fixed Huffman block and a dynamic one. None of
    // their first bytes can pass for a zlib CMF.
    assert_eq!(sniff(&stored_block(b"hello world")), Format::Raw);
    assert_eq!(sniff(&[0x4b, 0xcb, 0xcf, 0x07, 0x00]), Format::Raw);
    assert_eq!(sniff(&[0x05, 0xc1, 0x81, 0x01]), Format::Raw);
}

#[test]
fn sniffing_a_body_too_short_to_classify_says_raw() {
    assert_eq!(sniff(&[]), Format::Raw);
    assert_eq!(sniff(&[0x1f]), Format::Raw);
    assert_eq!(sniff(&[0x78]), Format::Raw);
}

#[test]
fn a_raw_stored_block_that_looks_like_zlib_is_read_as_zlib() {
    // The top five bits of a stored block's first byte are padding nobody
    // reads, so 0x78 0x9c is both a valid zlib header and a valid non final
    // stored block header. The collision is in the formats, not here. The
    // zlib reading wins, which turns the ambiguity into a decode error
    // rather than into silently wrong output.
    let ambiguous = [0x78u8, 0x9c, 0x63, 0x00, 0x00];
    assert_eq!(
        ambiguous[0] & 0x07,
        0,
        "first byte is a stored block header"
    );
    assert_eq!(sniff(&ambiguous), Format::Zlib);
}

// Container drivers.

#[test]
fn gunzip_rejects_a_bad_header_before_it_decodes_anything() {
    let mut out = [0u8; 64];
    assert_eq!(
        gunzip(b"this is not a gzip member at all", &mut out)
            .unwrap_err()
            .kind,
        ErrorKind::BadHeader
    );
}

#[test]
fn gunzip_rejects_a_member_with_no_room_for_a_trailer() {
    let mut out = [0u8; 64];
    for extra in 0..GZIP_TRAILER {
        let mut m = Vec::new();
        m.extend_from_slice(&minimal_gzip_header());
        m.extend_from_slice(&std::vec![0u8; extra]);
        let e = gunzip(&m, &mut out).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "{extra} bytes after header");
    }
}

#[test]
fn gunzip_rejects_a_member_truncated_inside_its_header() {
    let m = gzip_member(b"hello world");
    let mut out = [0u8; 64];
    for cut in 0..10 {
        let e = gunzip(&m[..cut], &mut out).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "cut at {cut}");
    }
}

#[test]
fn unzlib_rejects_a_stream_with_no_room_for_a_trailer() {
    let mut out = [0u8; 64];
    for extra in 0..ZLIB_TRAILER {
        let mut s = Vec::new();
        s.extend_from_slice(&[0x78, 0x01]);
        s.extend_from_slice(&std::vec![0u8; extra]);
        let e = unzlib(&s, &mut out).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Truncated, "{extra} bytes after header");
    }
}

#[test]
fn unzlib_rejects_a_bad_header_before_it_decodes_anything() {
    let mut out = [0u8; 64];
    let mut s = zlib_stream(b"hello world");
    s[1] ^= 1;
    assert_eq!(unzlib(&s, &mut out).unwrap_err().kind, ErrorKind::BadHeader);
}

// These need a working `crate::inflate::inflate`. While it is a stub that
// returns Ok(0) they fail on the checksum, which is the stub reporting that
// it produced nothing rather than a fault in this module.

#[test]
fn gunzip_decodes_a_stored_member() {
    let m = gzip_member(b"hello world");
    let mut out = [0u8; 64];
    let n = gunzip(&m, &mut out).unwrap();
    assert_eq!(&out[..n], b"hello world");
}

#[test]
fn gunzip_decodes_an_empty_member() {
    let m = gzip_member(b"");
    let mut out = [0u8; 8];
    assert_eq!(gunzip(&m, &mut out).unwrap(), 0);
}

#[test]
fn gunzip_reports_a_corrupted_crc() {
    let mut m = gzip_member(b"hello world");
    let n = m.len();
    m[n - 8] ^= 0xff;
    let mut out = [0u8; 64];
    assert_eq!(
        gunzip(&m, &mut out).unwrap_err().kind,
        ErrorKind::BadChecksum
    );
}

#[test]
fn gunzip_reports_a_wrong_isize() {
    let mut m = gzip_member(b"hello world");
    let n = m.len();
    m[n - 4] = m[n - 4].wrapping_add(1);
    let mut out = [0u8; 64];
    assert_eq!(gunzip(&m, &mut out).unwrap_err().kind, ErrorKind::BadLength);
}

#[test]
fn unzlib_decodes_a_stored_stream() {
    let s = zlib_stream(b"hello world");
    let mut out = [0u8; 64];
    let n = unzlib(&s, &mut out).unwrap();
    assert_eq!(&out[..n], b"hello world");
}

#[test]
fn unzlib_reports_a_corrupted_adler() {
    let mut s = zlib_stream(b"hello world");
    let n = s.len();
    s[n - 4] ^= 0xff;
    let mut out = [0u8; 64];
    assert_eq!(
        unzlib(&s, &mut out).unwrap_err().kind,
        ErrorKind::BadChecksum
    );
}

#[test]
fn decode_picks_the_container_from_the_bytes() {
    let mut out = [0u8; 64];

    let g = gzip_member(b"hello world");
    let n = decode(&g, &mut out).unwrap();
    assert_eq!(&out[..n], b"hello world");

    let z = zlib_stream(b"hello world");
    let n = decode(&z, &mut out).unwrap();
    assert_eq!(&out[..n], b"hello world");

    let r = stored_block(b"hello world");
    let n = decode(&r, &mut out).unwrap();
    assert_eq!(&out[..n], b"hello world");
}

// ---- the whole stack ------------------------------------------------------

use crate::inflate::tests::vectors;

/// Every vector through the gzip container, which is what an HTTP body with
/// `Content-Encoding: gzip` actually is.
#[test]
fn every_vector_survives_the_gzip_container() {
    for (name, plain, _, _, gzip) in vectors::ALL {
        let mut out = std::vec![0u8; plain.len().max(1)];
        let n = gunzip(gzip, &mut out).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(n, plain.len(), "{name} produced {n} bytes");
        assert_eq!(&out[..n], *plain, "{name} decoded wrong");
    }
}

/// And through zlib, which is what `Content-Encoding: deflate` is supposed to
/// be.
#[test]
fn every_vector_survives_the_zlib_container() {
    for (name, plain, _, zlib, _) in vectors::ALL {
        let mut out = std::vec![0u8; plain.len().max(1)];
        let n = unzlib(zlib, &mut out).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&out[..n], *plain, "{name} decoded wrong");
    }
}

/// Sniffing has to pick the right one for every real container.
#[test]
fn sniffing_picks_the_right_container_for_every_vector() {
    for (name, plain, deflate, zlib, gzip) in vectors::ALL {
        assert_eq!(sniff(gzip), Format::Gzip, "{name} gzip");
        assert_eq!(sniff(zlib), Format::Zlib, "{name} zlib");
        let mut out = std::vec![0u8; plain.len().max(1)];
        // Whatever it guesses for the raw stream, decoding through `decode`
        // must still produce the right bytes or a clean error.
        if let Ok(n) = decode(deflate, &mut out) {
            assert_eq!(&out[..n], *plain, "{name} raw decoded wrong");
        }
    }
}

/// Truncating a gzip member anywhere must be an error rather than a panic or
/// a quietly short result.
#[test]
fn truncating_a_gzip_member_anywhere_is_caught() {
    let (_, plain, _, _, gzip) = vectors::ALL[1];
    for cut in 0..gzip.len() {
        check_short(plain, &gzip[..cut]);
    }
}

fn check_short(plain: &[u8], part: &[u8]) {
    let mut out = std::vec![0u8; plain.len().max(1)];
    if let Ok(n) = gunzip(part, &mut out) {
        assert_eq!(n, plain.len(), "a short member reported success");
    }
}
