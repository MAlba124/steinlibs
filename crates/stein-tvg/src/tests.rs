//! Whole documents drawn, each through the encoder and decoder first.

use crate::build::*;
use crate::doc::{Doc, Gradient, Header, Kind, Range, Style};
use crate::{Raster, TvgError};

const PI: f32 = core::f32::consts::PI;

fn raster() -> Raster {
    Raster::reserve(256 * 256, 1 << 16).expect("reserve")
}

fn mask(doc: &Doc, size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size) as usize];
    raster()
        .mask(doc, [size, size], &mut out, size as usize)
        .expect("drawn");
    out
}

fn rgba(doc: &Doc, size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    raster()
        .rgba(doc, [size, size], &mut out, size as usize * 4)
        .expect("drawn");
    out
}

/// Covered area in pixels.
fn area(m: &[u8]) -> f32 {
    m.iter().map(|v| f32::from(*v) / 255.0).sum()
}

fn px(img: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * size + x) * 4) as usize;
    [img[i], img[i + 1], img[i + 2], img[i + 3]]
}

/// A circle of radius 12 around (16, 16) as two half circle arcs.
fn disc() -> Build {
    let mut b = Build::new(32, 32).unwrap();
    b.fill(
        BLACK,
        &[(
            [4.0, 16.0],
            &[
                circle(12.0, false, false, [28.0, 16.0]),
                circle(12.0, false, false, [4.0, 16.0]),
            ],
        )],
    )
    .unwrap();
    b
}

#[test]
fn an_arc_disc_has_the_area_of_a_circle_at_any_size() {
    let doc = disc().round_trip();
    let one = area(&mask(&doc, 32));
    assert!((one - PI * 144.0).abs() < PI * 144.0 * 0.005, "{one}");
    let two = area(&mask(&doc, 64));
    assert!(
        (two - 4.0 * one).abs() < one * 0.01,
        "{two} at twice the size"
    );
}

#[test]
fn a_cubic_circle_matches_the_arc_one() {
    // Four cubics with the usual 0.5523 handle make a circle within 0.03%.
    let k = 12.0 * 0.552_284_8;
    let (cx, cy, r) = (16.0, 16.0, 12.0);
    let nodes = [
        cubic([cx + r, cy + k], [cx + k, cy + r], [cx, cy + r]),
        cubic([cx - k, cy + r], [cx - r, cy + k], [cx - r, cy]),
        cubic([cx - r, cy - k], [cx - k, cy - r], [cx, cy - r]),
        cubic([cx + k, cy - r], [cx + r, cy - k], [cx + r, cy]),
    ];
    let mut b = Build::new(32, 32).unwrap();
    b.fill(BLACK, &[([cx + r, cy], &nodes)]).unwrap();
    let cubics = mask(&b.round_trip(), 32);
    let arcs = mask(&disc().round_trip(), 32);
    let worst = cubics
        .iter()
        .zip(&arcs)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(worst <= 3, "differ by {worst} of 255");
}

#[test]
fn a_line_has_round_caps_and_its_width() {
    let mut b = Build::new(32, 32).unwrap();
    b.polygon(
        Kind::DrawLineStrip,
        BLACK,
        BLACK,
        4.0,
        &[[8.0, 16.0], [24.0, 16.0]],
    )
    .unwrap();
    let a = area(&mask(&b.round_trip(), 32));
    let want = 16.0 * 4.0 + PI * 4.0;
    assert!((a - want).abs() < 0.3, "{a} vs {want}");
}

#[test]
fn a_hairline_draws_one_pixel_wide() {
    let mut b = Build::new(32, 32).unwrap();
    b.polygon(
        Kind::DrawLineStrip,
        BLACK,
        BLACK,
        0.0625,
        &[[-4.0, 8.5], [40.0, 8.5]],
    )
    .unwrap();
    let m = mask(&b.round_trip(), 32);
    for x in 0..32 {
        let column: u32 = (0..32).map(|y| u32::from(m[y * 32 + x])).sum();
        assert_eq!(column, 255, "column {x}");
    }
}

#[test]
fn a_translucent_polyline_does_not_darken_at_its_joints() {
    let mut b = Build::new(32, 32).unwrap();
    let half = b.color([0.0, 0.0, 0.0, 0.5]).unwrap();
    b.stroke(
        half,
        3.0,
        &[(
            [4.0, 4.0],
            &[line(28.0, 4.0), line(28.0, 28.0), line(4.0, 16.0)],
        )],
    )
    .unwrap();
    let m = mask(&b.round_trip(), 32);
    assert_eq!(m.iter().max(), Some(&128));
    // The corner pixel is inside both segments' caps.
    assert_eq!(m[4 * 32 + 27], 128);
}

#[test]
fn colours_leave_as_straight_alpha_and_the_mask_is_their_alpha() {
    let mut b = Build::new(16, 16).unwrap();
    let red = b.color([1.0, 0.0, 0.0, 0.5]).unwrap();
    b.rects(Kind::FillRects, red, BLACK, 0.0, &[[4.0, 4.0, 8.0, 8.0]])
        .unwrap();
    let doc = b.round_trip();
    let img = rgba(&doc, 16);
    assert_eq!(px(&img, 16, 8, 8), [255, 0, 0, 128]);
    assert_eq!(px(&img, 16, 1, 1), [0, 0, 0, 0]);
    let m = mask(&doc, 16);
    for (i, a) in m.iter().enumerate() {
        assert_eq!(*a, img[i * 4 + 3]);
    }
}

#[test]
fn later_commands_paint_over_earlier_ones() {
    let mut b = Build::new(16, 16).unwrap();
    let red = b.color([1.0, 0.0, 0.0, 1.0]).unwrap();
    let blue = b.color([0.0, 0.0, 1.0, 1.0]).unwrap();
    b.rects(Kind::FillRects, red, BLACK, 0.0, &[[0.0, 0.0, 10.0, 10.0]])
        .unwrap();
    b.rects(Kind::FillRects, blue, BLACK, 0.0, &[[6.0, 6.0, 10.0, 10.0]])
        .unwrap();
    let img = rgba(&b.round_trip(), 16);
    assert_eq!(px(&img, 16, 3, 3), [255, 0, 0, 255]);
    assert_eq!(px(&img, 16, 8, 8), [0, 0, 255, 255]);
}

#[test]
fn gradients_blend_in_linear_light() {
    let mut b = Build::new(64, 4).unwrap();
    b.doc.colors[0] = [0.0, 0.0, 0.0, 1.0];
    b.color([1.0, 1.0, 1.0, 1.0]).unwrap();
    let lin = Style::Linear(Gradient {
        from: [0.0, 0.0],
        to: [64.0, 0.0],
        colors: [0, 1],
    });
    b.rects(Kind::FillRects, lin, BLACK, 0.0, &[[0.0, 0.0, 64.0, 4.0]])
        .unwrap();
    let mut out = vec![0u8; 64 * 4 * 4];
    raster()
        .rgba(&b.round_trip(), [64, 4], &mut out, 256)
        .expect("drawn");
    // Halfway in linear light is 0.5 ^ (1 / 2.2) in sRGB, not 128.
    let mid = out[32 * 4];
    let want = (0.5f32 * 64.5 / 64.0).powf(1.0 / 2.2) * 255.0;
    assert!((f32::from(mid) - want).abs() <= 1.5, "{mid} vs {want}");
    assert!(out[0] < 70, "dark at the start {}", out[0]);
    assert!(out[63 * 4] > 250);
}

#[test]
fn a_radial_gradient_runs_from_its_centre_out_to_its_radius() {
    let mut b = Build::new(32, 32).unwrap();
    b.color([1.0, 1.0, 1.0, 1.0]).unwrap();
    let rad = Style::Radial(Gradient {
        from: [16.0, 16.0],
        to: [24.0, 16.0],
        colors: [1, 0],
    });
    b.rects(Kind::FillRects, rad, BLACK, 0.0, &[[0.0, 0.0, 32.0, 32.0]])
        .unwrap();
    let img = rgba(&b.round_trip(), 32);
    assert!(px(&img, 32, 16, 16)[0] > 240, "white in the middle");
    assert_eq!(px(&img, 32, 2, 2)[0], 0, "black past the radius");
    assert!(
        px(&img, 32, 20, 16)[0] > px(&img, 32, 22, 16)[0],
        "falls outward"
    );
}

#[test]
fn an_outlined_rectangle_has_its_fill_inside_and_its_line_on_the_edge() {
    let mut b = Build::new(32, 32).unwrap();
    let fill = b.color([0.0, 1.0, 0.0, 1.0]).unwrap();
    let edge = b.color([1.0, 0.0, 1.0, 1.0]).unwrap();
    b.rects(
        Kind::OutlineFillRects,
        fill,
        edge,
        2.0,
        &[[8.0, 8.0, 16.0, 16.0]],
    )
    .unwrap();
    let img = rgba(&b.round_trip(), 32);
    assert_eq!(px(&img, 32, 16, 16), [0, 255, 0, 255]);
    assert_eq!(px(&img, 32, 8, 16), [255, 0, 255, 255]);
    assert_eq!(px(&img, 32, 4, 16)[3], 0);
}

#[test]
fn a_path_with_a_hole_is_cut_by_the_even_odd_rule() {
    let mut b = Build::new(32, 32).unwrap();
    let outer = [hor(28.0), ver(28.0), hor(4.0), close()];
    let inner = [hor(20.0), ver(20.0), hor(12.0), close()];
    b.fill(BLACK, &[([4.0, 4.0], &outer), ([12.0, 12.0], &inner)])
        .unwrap();
    let m = mask(&b.round_trip(), 32);
    assert_eq!(m[16 * 32 + 16], 0);
    assert_eq!(m[6 * 32 + 6], 255);
    assert!((area(&m) - (576.0 - 64.0)).abs() < 0.5);
}

#[test]
fn outputs_that_are_too_small_are_refused() {
    let doc = disc().round_trip();
    let mut r = raster();
    let mut small = vec![0u8; 100];
    assert_eq!(
        r.mask(&doc, [32, 32], &mut small, 32),
        Err(TvgError::OutputTooSmall {
            need: 1024,
            have: 100
        })
    );
    let mut out = vec![0u8; 4096];
    assert_eq!(
        r.rgba(&doc, [32, 32], &mut out, 64),
        Err(TvgError::OutputTooSmall {
            need: 128,
            have: 64
        })
    );
    // A stride wider than a row writes into a part of a bigger image.
    let mut atlas = vec![7u8; 64 * 40];
    r.mask(&doc, [32, 32], &mut atlas[64 * 4 + 8..], 64)
        .expect("into an atlas");
    assert_eq!(atlas[0], 7, "outside is untouched");
    assert_eq!(atlas[64 * (4 + 16) + 8 + 16], 255, "the disc's middle");
}

#[test]
fn the_builder_shares_colours_and_reports_instead_of_panicking() {
    let mut b = Build::new(16, 16).unwrap();
    let red = b.color([1.0, 0.0, 0.0, 1.0]).unwrap();
    assert_eq!(
        b.color([1.0, 0.0, 0.0, 1.0]).unwrap(),
        red,
        "one entry per colour"
    );
    assert_eq!(
        b.color_index([0.0, 0.0, 0.0, 1.0]).unwrap(),
        0,
        "black is colour 0"
    );
    assert_eq!(b.doc.colors.len(), 2);
    b.rects(Kind::FillRects, red, BLACK, 0.0, &[[0.0, 0.0, 9000.0, 4.0]])
        .unwrap();
    assert_eq!(
        b.to_bytes(),
        Err(TvgError::OutOfRange { value: 9000.0 }),
        "past the default range"
    );
    let mut wide = Build::with_header(Header {
        scale: 0,
        range: Range::Enhanced,
        width: 16,
        height: 16,
        ..Header::default()
    })
    .unwrap();
    let red = wide.color([1.0, 0.0, 0.0, 1.0]).unwrap();
    wide.rects(Kind::FillRects, red, BLACK, 0.0, &[[0.0, 0.0, 9000.0, 4.0]])
        .unwrap();
    let mut back = Doc::reserve(64).unwrap();
    crate::decode(&wide.to_bytes().unwrap(), &mut back).unwrap();
    assert_eq!(back.rects[0], [0.0, 0.0, 9000.0, 4.0]);
    let doc = wide.into_doc();
    assert_eq!(doc.commands.len(), 1);
}
