use super::*;
use crate::build::*;
use crate::doc::{Doc, Kind};
use crate::encode;
use stein_arena::Grow;

fn doc() -> Doc {
    Doc::reserve(4096).expect("reserve")
}

/// A header, an empty colour table and `rest`.
fn file(flags: u8, size: &[u8], rest: &[u8]) -> Vec<u8> {
    let mut v = vec![0x72, 0x56, 1, flags];
    v.extend_from_slice(size);
    v.extend_from_slice(rest);
    v
}

fn varuint(bytes: &[u8]) -> Result<u32, TvgError> {
    Reader {
        bytes,
        at: 0,
        header: Header::default(),
    }
    .varuint()
}

#[test]
fn varuints_match_the_spec_table() {
    let table: &[(u32, &[u8])] = &[
        (0, &[0x00]),
        (100, &[0x64]),
        (127, &[0x7f]),
        (128, &[0x80, 0x01]),
        (16271, &[0x8f, 0x7f]),
        (16383, &[0xff, 0x7f]),
        (16384, &[0x80, 0x80, 0x01]),
        (1048576, &[0x80, 0x80, 0x40]),
        (2097151, &[0xff, 0xff, 0x7f]),
        (2097152, &[0x80, 0x80, 0x80, 0x01]),
        (2147483648, &[0x80, 0x80, 0x80, 0x80, 0x08]),
        (4294967295, &[0xff, 0xff, 0xff, 0xff, 0x0f]),
    ];
    for (value, bytes) in table {
        assert_eq!(varuint(bytes), Ok(*value), "{bytes:02x?}");
    }
}

#[test]
fn a_varuint_past_32_bits_or_five_bytes_is_refused() {
    assert_eq!(
        varuint(&[0x80, 0x80, 0x80, 0x80, 0x10]),
        Err(TvgError::BadVarUInt { at: 0 })
    );
    assert_eq!(
        varuint(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x01]),
        Err(TvgError::BadVarUInt { at: 0 })
    );
    assert_eq!(varuint(&[0x80]), Err(TvgError::Truncated { at: 1 }));
}

#[test]
fn a_reduced_unit_of_0x13_at_scale_4_is_1_1875() {
    // The spec's own example.
    let header = Header {
        scale: 4,
        range: Range::Reduced,
        ..Header::default()
    };
    let mut rd = Reader {
        bytes: &[0x13],
        at: 0,
        header,
    };
    assert_eq!(rd.unit(), Ok(1.1875));
}

#[test]
fn the_header_splits_scale_encoding_and_range() {
    // scale 5, RGB 565, reduced, 24 by 0, which is 256.
    let mut d = doc();
    decode(&file(0x55, &[24, 0], &[0, 0]), &mut d).expect("decodes");
    let h = d.header;
    assert_eq!(
        (h.scale, h.encoding, h.range),
        (5, ColorEncoding::Rgb565, Range::Reduced)
    );
    assert_eq!((h.width, h.height), (24, 256));
    // Default range zero is 65536, enhanced zero does not fit.
    decode(&file(0x00, &[0, 0, 1, 0], &[0, 0]), &mut d).expect("decodes");
    assert_eq!((d.header.width, d.header.height), (65536, 1));
    let enhanced = file(0x80, &[0, 0, 0, 0, 1, 0, 0, 0], &[0, 0]);
    assert_eq!(decode(&enhanced, &mut d), Err(TvgError::SizeOverflow));
}

#[test]
fn colours_decode_in_all_three_encodings() {
    let mut d = doc();
    // 565: red all bits, green none, blue half.
    let v: u16 = 0x1f | (16 << 11);
    let mut rest = vec![1];
    rest.extend_from_slice(&v.to_le_bytes());
    rest.push(0);
    decode(&file(0x10, &[1, 0, 1, 0], &rest), &mut d).expect("565");
    assert_eq!(d.colors[0], [1.0, 0.0, 16.0 / 31.0, 1.0]);
    let mut rest = vec![1];
    for v in [0.25f32, -0.5, 2.0, 1.0] {
        rest.extend_from_slice(&v.to_le_bytes());
    }
    rest.push(0);
    decode(&file(0x20, &[1, 0, 1, 0], &rest), &mut d).expect("f32");
    assert_eq!(d.colors[0], [0.25, -0.5, 2.0, 1.0]);
    decode(&file(0x00, &[1, 0, 1, 0], &[1, 255, 0, 51, 255, 0]), &mut d).expect("8888");
    assert_eq!(d.colors[0], [1.0, 0.0, 0.2, 1.0]);
    assert_eq!(
        decode(&file(0x30, &[1, 0, 1, 0], &[0, 0]), &mut d),
        Ok(()),
        "no custom colours to read"
    );
    assert_eq!(
        decode(&file(0x30, &[1, 0, 1, 0], &[1, 0]), &mut d),
        Err(TvgError::CustomColors)
    );
}

#[test]
fn bad_files_say_where() {
    let mut d = doc();
    assert_eq!(decode(b"PNG", &mut d), Err(TvgError::BadMagic));
    assert_eq!(
        decode(&[0x72, 0x56, 2, 0], &mut d),
        Err(TvgError::BadVersion(2))
    );
    assert_eq!(
        decode(&file(0xc0, &[1, 0], &[]), &mut d),
        Err(TvgError::BadRange)
    );
    // One colour, then command 11.
    let one = [1, 0, 0, 0, 255];
    let with = |cmd: &[u8]| file(0x00, &[1, 0, 1, 0], &[&one[..], cmd].concat());
    assert_eq!(
        decode(&with(&[11]), &mut d),
        Err(TvgError::BadCommand { at: 13, byte: 11 })
    );
    // Fill polygon with style kind 3.
    assert_eq!(
        decode(&with(&[0xc1, 0]), &mut d),
        Err(TvgError::BadStyle { at: 15 })
    );
    // Flat colour 1 of a one colour table.
    assert_eq!(
        decode(&with(&[0x01, 0, 1]), &mut d),
        Err(TvgError::BadColorIndex { at: 15, index: 1 })
    );
    // A rectangle of zero width.
    let rect = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 16, 0];
    assert_eq!(
        decode(&with(&rect), &mut d),
        Err(TvgError::BadRect { at: 16 })
    );
    // No end of document command.
    assert_eq!(
        decode(&with(&[]), &mut d),
        Err(TvgError::Truncated { at: 13 })
    );
}

/// A document with every command, style and node kind.
fn everything() -> Build {
    let mut b = Build::new(48, 40).unwrap();
    // Alpha 51 of 255, so the colour survives eight bits exactly.
    let red = b.color([1.0, 0.0, 0.0, 51.0 / 255.0]).unwrap();
    let lin = Style::Linear(Gradient {
        from: [0.0, 0.0],
        to: [48.0, 0.0],
        colors: [0, 1],
    });
    let rad = Style::Radial(Gradient {
        from: [24.0, 20.0],
        to: [30.0, 20.0],
        colors: [1, 0],
    });
    let tri = [[1.0, 1.0], [10.0, 1.0], [5.5, 9.0]];
    b.polygon(Kind::FillPolygon, red, BLACK, 0.0, &tri).unwrap();
    b.polygon(Kind::DrawLineLoop, BLACK, lin, 1.5, &tri)
        .unwrap();
    b.polygon(Kind::DrawLineStrip, BLACK, rad, 0.25, &tri)
        .unwrap();
    b.polygon(Kind::OutlineFillPolygon, lin, red, 2.0, &tri)
        .unwrap();
    b.rects(
        Kind::FillRects,
        rad,
        BLACK,
        0.0,
        &[[2.0, 3.0, 4.0, 5.0], [20.0, 1.0, 0.5, 0.5]],
    )
    .unwrap();
    b.rects(
        Kind::OutlineFillRects,
        red,
        rad,
        1.0,
        &[[30.0, 30.0, 8.0, 6.0]],
    )
    .unwrap();
    b.lines(
        red,
        3.0,
        &[[[0.0, 0.0], [47.0, 39.0]], [[47.0, 0.0], [0.0, 39.0]]],
    )
    .unwrap();
    let nodes = [
        line(10.0, 2.0).w(2.0),
        hor(20.0),
        ver(10.0).w(0.5),
        cubic([22.0, 12.0], [24.0, 14.0], [20.0, 18.0]),
        quad([18.0, 20.0], [12.0, 18.0]),
        circle(4.0, true, false, [6.0, 18.0]),
        ellipse([6.0, 3.0], 30.0, false, true, [2.0, 10.0]),
        close().w(1.0),
    ];
    b.path(
        Kind::FillPath,
        lin,
        BLACK,
        0.0,
        &[([2.0, 2.0], &nodes), ([30.0, 2.0], &nodes[..3])],
    )
    .unwrap();
    b.path(
        Kind::DrawLinePath,
        BLACK,
        red,
        1.25,
        &[([2.0, 2.0], &nodes)],
    )
    .unwrap();
    b.path(
        Kind::OutlineFillPath,
        rad,
        lin,
        0.75,
        &[([2.0, 2.0], &nodes[4..])],
    )
    .unwrap();
    b
}

fn tables_equal(a: &Doc, b: &Doc) {
    assert_eq!(a.header, b.header);
    assert_eq!(&a.colors[..], &b.colors[..]);
    assert_eq!(&a.commands[..], &b.commands[..]);
    assert_eq!(&a.points[..], &b.points[..]);
    assert_eq!(&a.rects[..], &b.rects[..]);
    assert_eq!(&a.segments[..], &b.segments[..]);
    assert_eq!(&a.nodes[..], &b.nodes[..]);
    assert_eq!(&a.values[..], &b.values[..]);
}

#[test]
fn every_command_round_trips_through_the_encoder_in_every_range() {
    for range in [Range::Default, Range::Reduced, Range::Enhanced] {
        let mut b = everything();
        b.doc.header.range = range;
        // Reduced coordinates hold -64 to 63.5 at scale 1, where the quarter
        // widths round, so only the shape of the document is compared.
        if range == Range::Reduced {
            b.doc.header.scale = 1;
        }
        let back = b.round_trip();
        if range == Range::Reduced {
            assert_eq!(back.commands.len(), b.doc.commands.len());
            continue;
        }
        tables_equal(&b.doc, &back);
    }
}

#[test]
fn colours_round_trip_in_each_encoding() {
    for encoding in [
        ColorEncoding::Rgba8888,
        ColorEncoding::Rgb565,
        ColorEncoding::RgbaF32,
    ] {
        let mut b = Build::new(8, 8).unwrap();
        b.doc.header.encoding = encoding;
        b.doc.colors[0] = [1.0, 0.0, 1.0, 1.0];
        b.color([0.0, 1.0, 0.0, 1.0]).unwrap();
        b.polygon(
            Kind::FillPolygon,
            Style::Flat(1),
            BLACK,
            0.0,
            &[[0.0, 0.0], [8.0, 0.0], [0.0, 8.0]],
        )
        .unwrap();
        let back = b.round_trip();
        assert_eq!(&back.colors[..], &b.doc.colors[..], "{encoding:?}");
    }
}

#[test]
fn the_encoder_refuses_what_the_format_cannot_hold() {
    let mut out = Grow::reserve(4096).expect("reserve");
    let mut b = Build::new(8, 8).unwrap();
    b.polygon(
        Kind::FillPolygon,
        BLACK,
        BLACK,
        0.0,
        &[[0.0, 0.0], [5000.0, 0.0], [0.0, 1.0]],
    )
    .unwrap();
    assert_eq!(
        encode(&b.doc, &mut out),
        Err(TvgError::OutOfRange { value: 5000.0 })
    );
    let mut b = Build::new(8, 8).unwrap();
    let many = [[1.0, 1.0, 1.0, 1.0]; 65];
    b.rects(Kind::OutlineFillRects, BLACK, BLACK, 1.0, &many)
        .unwrap();
    assert_eq!(
        encode(&b.doc, &mut out),
        Err(TvgError::TooMany { count: 65 })
    );
    let mut b = Build::new(8, 8).unwrap();
    b.doc.header.range = Range::Reduced;
    b.doc.header.width = 257;
    assert_eq!(
        encode(&b.doc, &mut out),
        Err(TvgError::OutOfRange { value: 257.0 })
    );
}

#[test]
fn every_prefix_of_a_file_fails_cleanly_and_the_whole_decodes() {
    let bytes = everything().bytes();
    let mut d = doc();
    for n in 0..bytes.len() {
        assert!(decode(&bytes[..n], &mut d).is_err(), "prefix {n} decoded");
    }
    decode(&bytes, &mut d).expect("whole");
    // Trailing bytes are not part of the image.
    let mut tail = bytes.clone();
    tail.extend_from_slice(b"metadata");
    decode(&tail, &mut d).expect("with a tail");
}

#[test]
fn flipped_bits_never_panic() {
    let bytes = everything().bytes();
    let mut d = doc();
    let mut raster = crate::Raster::reserve(64 * 64, 1 << 16).expect("reserve");
    let mut out = vec![0u8; 32 * 32];
    let mut seed = 0x9e37_79b9u32;
    for _ in 0..4000 {
        let mut m = bytes.clone();
        for _ in 0..3 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let at = seed as usize % m.len();
            m[at] ^= 1 << (seed >> 29);
        }
        if decode(&m, &mut d).is_ok() {
            let _ = raster.mask(&d, [32, 32], &mut out, 32);
        }
    }
}
