//! The GPU painter against the software painter, pixel for pixel. Runs on
//! llvmpipe with validation on, or on the device STEIN_GPU_ADAPTER indexes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_gpu::{Adapter, GpuError};
use stein_layout::Rect;
use stein_shell::Blend;
use stein_shell::gpu::{GpuPaint, PaintError};
use stein_shell::image::{ImageTable, NO_IMAGES};
use stein_shell::paint::{Atlas, Backdrop, Images, paint_regions, paint_regions_on};
use stein_ui::draw::{ImageId, Quad, Shape};

fn adapter() -> Adapter {
    match std::env::var("STEIN_GPU_ADAPTER")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(i) => Adapter::Index(i),
        None => Adapter::Software,
    }
}

fn open() -> Option<GpuPaint> {
    match GpuPaint::open(adapter()) {
        Ok(g) => {
            assert!(
                g.gpu().caps().validation,
                "run inside `nix develop` for the validation layer"
            );
            Some(g)
        }
        Err(PaintError::Gpu(GpuError::NoAdapter)) => {
            eprintln!("skipped: no llvmpipe on this machine");
            None
        }
        Err(e) => panic!("open: {e}"),
    }
}

/// xorshift64, reproducible without a crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn f(&mut self, lo: f32, hi: f32) -> f32 {
        let u = (self.next() >> 40) as f32 / (1u64 << 24) as f32;
        lo + u * (hi - lo)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.next() as usize % from.len()]
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect {
        min: [x, y],
        max: [x + w, y + h],
    }
}

const NO_CLIP: Rect = Rect {
    min: [f32::MIN, f32::MIN],
    max: [f32::MAX, f32::MAX],
};

fn clip(rng: &mut Rng, w: f32, h: f32) -> Rect {
    if rng.next().is_multiple_of(4) {
        return NO_CLIP;
    }
    let (x, y) = (rng.f(-5.0, w * 0.6), rng.f(-5.0, h * 0.6));
    rect(x, y, rng.f(0.0, w), rng.f(0.0, h))
}

fn glyph(rng: &mut Rng, w: f32, h: f32, atlas: [u32; 2]) -> Quad {
    let (aw, ah) = (atlas[0] as f32, atlas[1] as f32);
    let gw = rng.f(1.0, 14.0).round();
    let gh = rng.f(1.0, 12.0).round();
    let u = rng.f(0.0, (aw - gw).max(0.0)).round();
    let v = rng.f(0.0, (ah - gh).max(0.0)).round();
    let (x, y) = (rng.f(-8.0, w + 2.0), rng.f(-8.0, h + 2.0));
    // Any top byte, 0 and 255 whole and the rest scaling the coverage, in both painters.
    let color = rng.next() as u32;
    Quad::textured(
        rect(x, y, gw, gh),
        clip(rng, w, h),
        color,
        [u / aw, v / ah, gw / aw, gh / ah],
    )
}

fn solid(rng: &mut Rng, w: f32, h: f32) -> Quad {
    let (x, y) = (rng.f(-20.0, w), rng.f(-20.0, h));
    let size = [rng.f(0.0, w * 0.5), rng.f(0.0, h * 0.5)];
    // Zero area, opaque old style XRGB, opaque, and translucent.
    let size = if rng.next().is_multiple_of(16) {
        [0.0, size[1]]
    } else {
        size
    };
    let translucent = (rng.next() % 254 + 1) as u32;
    let alpha = rng.pick(&[0u32, 0xff, translucent]);
    let color = (rng.next() as u32 & 0x00ff_ffff) | alpha << 24;
    Quad::solid(rect(x, y, size[0], size[1]), clip(rng, w, h), color)
}

/// A fill with random corners, sometimes a ring, sometimes blurred.
fn shaped(rng: &mut Rng, w: f32, h: f32) -> Quad {
    let radius = [0, 1, 2, 3].map(|_| (rng.next() % 32) as u8);
    let stroke = match rng.next() % 3 {
        0 => (rng.next() % 5 + 1) as u8,
        _ => 0,
    };
    // Now and then soft, a shadow
    let blur = match rng.next() % 4 {
        0 => (rng.next() % 24 + 1) as u8,
        _ => 0,
    };
    let mut q = solid(rng, w, h).shaped(Shape {
        radius,
        stroke,
        blur,
    });
    if q.shape.is_none() {
        q.shape = Shape::PILL;
    }
    q
}

/// A frame of glyphs, fills and shaped fills in random order over a random
/// atlas.
fn scene(seed: u64, w: u32, h: u32, n: usize) -> (Vec<Quad>, Vec<u8>, [u32; 2]) {
    let mut rng = Rng(seed);
    let size = [64u32, 32];
    // Runs of empty and full coverage as well as everything between.
    let atlas: Vec<u8> = (0..size[0] * size[1])
        .map(|_| match rng.next() % 4 {
            0 => 0,
            1 => 255,
            _ => rng.next() as u8,
        })
        .collect();
    let (fw, fh) = (w as f32, h as f32);
    let quads = (0..n)
        .map(|_| match rng.next() % 4 {
            0 => solid(&mut rng, fw, fh),
            1 => shaped(&mut rng, fw, fh),
            _ => glyph(&mut rng, fw, fh, size),
        })
        .collect();
    (quads, atlas, size)
}

/// Per channel differences, the top byte only where it is alpha.
fn diff(bd: Backdrop, a: u32, b: u32) -> u8 {
    let shifts: &[u32] = match bd {
        Backdrop::Opaque => &[0, 8, 16],
        Backdrop::Clear => &[0, 8, 16, 24],
    };
    shifts
        .iter()
        .map(|s| ((a >> s) as u8).abs_diff((b >> s) as u8))
        .max()
        .unwrap_or(0)
}

/// How many real blends land on each pixel: translucent fills, and glyph
/// texels with coverage strictly between 0 and 255. Each blend rounds to 8
/// bits in both painters and may land one level apart, and an earlier
/// difference is carried at most unchanged, so N blends bound the gap at N.
/// Opaque writes are exact in both and would reset it, which this ignores,
/// so the bound is loose there. A shaped quad's edge pixel counts twice: its
/// coverage is float arithmetic in both and may round to a byte one apart
/// before the blend rounds again.
fn blend_counts(quads: &[Quad], atlas: &Atlas<'_>, w: u32, h: u32) -> Vec<u8> {
    let mut counts = vec![0u8; (w * h) as usize];
    let mut one = vec![0u32; (w * h) as usize];
    for q in quads {
        let alpha = q.color >> 24;
        let glyph = q.is_textured();
        let shaped = !glyph && !q.shape.is_none();
        if shaped {
            let mut probe = *q;
            probe.color = 0xffff_ffff;
            one.fill(0);
            stein_shell::paint::paint(Blend::Scalar, &mut one, w as usize, &[probe], atlas);
            let translucent = alpha != 0 && alpha != 255;
            for (c, &p) in counts.iter_mut().zip(&one) {
                let v = p & 0xff;
                let edge = v > 0 && v < 255;
                let blends = 2 * u8::from(edge) + u8::from(translucent && v > 0);
                *c = c.saturating_add(blends);
            }
            continue;
        }
        if !glyph && (alpha == 0 || alpha == 255) {
            continue;
        }
        // White over black shows where the quad blended: a fill leaves
        // anything above zero, a glyph leaves its coverage.
        let mut probe = *q;
        probe.color = alpha << 24 | 0x00ff_ffff;
        one.fill(0);
        stein_shell::paint::paint(Blend::Scalar, &mut one, w as usize, &[probe], atlas);
        tally(&mut counts, &one, glyph);
    }
    counts
}

fn tally(counts: &mut [u8], probe: &[u32], glyph: bool) {
    for (c, &p) in counts.iter_mut().zip(probe) {
        let v = (p & 0xff) as u8;
        let blended = if glyph { v > 0 && v < 255 } else { v > 0 };
        *c = c.saturating_add(u8::from(blended));
    }
}

/// Paint `regions` with both painters over the same garbage and compare,
/// within the blend bound above. Returns how many pixels were not exact.
fn compare(g: &mut GpuPaint, seed: u64, size: [u32; 2], n: usize, regions: &[[u32; 4]]) -> usize {
    compare_on(g, Backdrop::Opaque, seed, size, n, regions)
}

/// [`compare`] over `bd`.
fn compare_on(
    g: &mut GpuPaint,
    bd: Backdrop,
    seed: u64,
    [w, h]: [u32; 2],
    n: usize,
    regions: &[[u32; 4]],
) -> usize {
    let (quads, atlas_px, size) = scene(seed, w, h, n);
    let atlas = Atlas {
        pixels: &atlas_px,
        size,
        images: Images::NONE,
    };
    let mut rng = Rng(seed ^ 0x5555);
    let garbage: Vec<u32> = (0..w * h).map(|_| rng.next() as u32).collect();
    let mut soft = garbage.clone();
    let mut hard = garbage;
    paint_regions_on(
        Blend::Scalar,
        bd,
        &mut soft,
        w as usize,
        &quads,
        &atlas,
        regions,
    );
    g.paint_on(bd, &mut hard, w as usize, [w, h], &quads, &atlas, regions)
        .unwrap();
    let counts = blend_counts(&quads, &atlas, w, h);
    let mut inexact = 0;
    for (i, ((s, d), &blends)) in soft.iter().zip(&hard).zip(&counts).enumerate() {
        let off = diff(bd, *s, *d);
        let (x, y) = (i % w as usize, i / w as usize);
        assert!(
            off <= blends.max(1),
            "pixel {x},{y}: software {s:#010x} gpu {d:#010x}, {blends} blends"
        );
        inexact += usize::from(off > 0);
    }
    inexact
}

#[test]
fn full_frames_match_the_software_painter() {
    let Some(mut g) = open() else { return };
    for (seed, size) in [(1, [157, 93]), (2, [64, 64]), (3, [301, 17])] {
        let inexact = compare(&mut g, seed, size, 600, &[[0, 0, size[0], size[1]]]);
        let total = size[0] * size[1];
        eprintln!("{size:?}: {inexact} of {total} pixels not exact");
    }
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// Over a clear backdrop both paint premultiplied ARGB, alpha included.
#[test]
fn a_clear_backdrop_matches_the_software_painter() {
    let Some(mut g) = open() else { return };
    for (seed, size) in [(21, [157, 93]), (22, [64, 64])] {
        compare_on(
            &mut g,
            Backdrop::Clear,
            seed,
            size,
            600,
            &[[0, 0, size[0], size[1]]],
        );
    }
    compare_on(
        &mut g,
        Backdrop::Clear,
        23,
        [157, 93],
        400,
        &[[10, 10, 30, 20], [0, 88, 157, 5]],
    );
    assert_eq!(g.gpu().validation_errors(), 0);
}

#[test]
fn partial_regions_leave_the_rest_alone() {
    let Some(mut g) = open() else { return };
    let regions = [[10, 10, 30, 20], [100, 50, 40, 30], [0, 88, 157, 5]];
    compare(&mut g, 7, [157, 93], 400, &regions);
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// More quads than the first ring holds, a bigger atlas, a resize.
#[test]
fn the_painter_grows_with_the_frame() {
    let Some(mut g) = open() else { return };
    compare(&mut g, 11, [200, 120], 20_000, &[[0, 0, 200, 120]]);
    compare(&mut g, 12, [90, 300], 50, &[[0, 0, 90, 300]]);
    assert_eq!(g.gpu().validation_errors(), 0);
}

#[test]
fn a_short_buffer_is_refused() {
    let Some(mut g) = open() else { return };
    let mut px = vec![0u32; 10];
    let atlas = Atlas {
        pixels: &[],
        size: [0, 0],
        images: Images::NONE,
    };
    let r = g.paint(&mut px, 4, [4, 4], &[], &atlas, &[[0, 0, 4, 4]]);
    assert_eq!(r, Err(PaintError::ShortBuffer));
}

/// RGBA texels with fully clear, fully opaque and translucent alpha.
fn texels(seed: u64, n: usize) -> Vec<u8> {
    let mut rng = Rng(seed);
    (0..n)
        .flat_map(|_| {
            let mid = rng.next() as u8;
            let a = rng.pick(&[0u8, 255, 255, mid]);
            [rng.next() as u8, rng.next() as u8, rng.next() as u8, a]
        })
        .collect()
}

/// Image quads at 1:1 and scaled by whole numbers, some tinted, some
/// clipped, painted by both painters. Each pixel blends one texel once, and
/// the tint multiplies in 8 bits on the CPU and in float on the GPU, so two
/// levels apart is the bound.
fn compare_images(g: &mut GpuPaint, pixels: &[u8], version: u64) {
    let (w, h) = (96u32, 64u32);
    let size = [16u32, 8];
    let images = Images {
        pixels,
        size,
        version,
        table: &NO_IMAGES,
    };
    let atlas = Atlas {
        pixels: &[],
        size: [0, 0],
        images,
    };
    let half = [0.0, 0.0, 0.5, 1.0];
    let quads = [
        Quad::image(
            rect(2.0, 2.0, 16.0, 8.0),
            NO_CLIP,
            0xffff_ffff,
            [0.0, 0.0, 1.0, 1.0],
        ),
        Quad::image(
            rect(20.0, 2.0, 32.0, 16.0),
            NO_CLIP,
            0xffff_ffff,
            [0.0, 0.0, 1.0, 1.0],
        ),
        Quad::image(rect(2.0, 30.0, 24.0, 24.0), NO_CLIP, 0xff80_c040, half),
        Quad::image(
            rect(40.0, 30.0, 48.0, 24.0),
            rect(50.0, 35.0, 20.0, 10.0),
            0x80ff_ffff,
            [0.5, 0.0, 0.5, 1.0],
        ),
        Quad::image(
            rect(60.0, 2.0, 32.0, 16.0),
            NO_CLIP,
            0,
            [0.0, 0.0, 1.0, 1.0],
        ),
    ];
    let garbage: Vec<u32> = {
        let mut rng = Rng(version);
        (0..w * h).map(|_| rng.next() as u32).collect()
    };
    let (mut soft, mut hard) = (garbage.clone(), garbage);
    let all = [[0, 0, w, h]];
    paint_regions(Blend::Scalar, &mut soft, w as usize, &quads, &atlas, &all);
    g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    for (i, (s, d)) in soft.iter().zip(&hard).enumerate() {
        let (x, y) = (i % w as usize, i / w as usize);
        assert!(
            diff(Backdrop::Opaque, *s, *d) <= 2,
            "pixel {x},{y}: software {s:#010x} gpu {d:#010x}"
        );
    }
}

#[test]
fn images_match_the_software_painter() {
    let Some(mut g) = open() else { return };
    compare_images(&mut g, &texels(21, 16 * 8), 1);
    // New pixels under a new version must reach the GPU, the old texture
    // would fail the comparison.
    compare_images(&mut g, &texels(22, 16 * 8), 2);
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// Picture quads of two images, at 1:1, scaled up and down by fractions,
/// a sub rect, tinted, translucent, clipped and rounded, painted by both
/// painters over the same garbage. Returns the largest channel gap.
fn compare_pictures(g: &mut GpuPaint, table: &ImageTable, ids: [ImageId; 2], seed: u64) -> u8 {
    let [first, second] = ids;
    let quads = [
        Quad::picture(
            rect(2.0, 2.0, 16.0, 12.0),
            NO_CLIP,
            0xffff_ffff,
            first,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(20.0, 2.0, 37.0, 29.0),
            NO_CLIP,
            0xffff_ffff,
            first,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(60.0, 2.5, 9.0, 7.0),
            NO_CLIP,
            0xffff_ffff,
            second,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(2.0, 40.0, 50.0, 50.0),
            NO_CLIP,
            0xff80_c040,
            second,
            [0.25, 0.25, 0.5, 0.5],
        ),
        Quad::picture(
            rect(60.0, 40.0, 48.0, 30.0),
            rect(70.0, 45.0, 20.0, 15.0),
            0x80ff_ffff,
            first,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(110.0, 10.0, 44.0, 44.0),
            NO_CLIP,
            0xffff_ffff,
            second,
            Quad::WHOLE,
        )
        .shaped(Shape::round(9)),
        Quad::picture(
            rect(110.5, 60.25, 40.0, 50.0),
            NO_CLIP,
            0,
            first,
            [0.5, 0.0, 0.5, 1.0],
        ),
    ];
    compare_quads(g, table, &quads, seed)
}

/// `quads` painted by both painters over the same garbage on a 160 by 120
/// canvas. Returns the largest channel gap.
fn compare_quads(g: &mut GpuPaint, table: &ImageTable, quads: &[Quad], seed: u64) -> u8 {
    let (w, h) = (160u32, 120u32);
    let images = Images {
        table,
        ..Images::NONE
    };
    let atlas = Atlas {
        pixels: &[],
        size: [0, 0],
        images,
    };
    let garbage: Vec<u32> = {
        let mut rng = Rng(seed);
        (0..w * h).map(|_| rng.next() as u32).collect()
    };
    let (mut soft, mut hard) = (garbage.clone(), garbage);
    let all = [[0, 0, w, h]];
    paint_regions(Blend::Scalar, &mut soft, w as usize, quads, &atlas, &all);
    g.paint(&mut hard, w as usize, [w, h], quads, &atlas, &all)
        .unwrap();
    let mut worst = 0;
    for (index, (software, gpu)) in soft.iter().zip(&hard).enumerate() {
        let (column, row) = (index % w as usize, index / w as usize);
        let gap = diff(Backdrop::Opaque, *software, *gpu);
        // The filter weights are 8 bit on the GPU and float here, then the
        // tint and blend each round once more
        assert!(
            gap <= 3,
            "pixel {column},{row}: software {software:#010x} gpu {gpu:#010x}"
        );
        worst = worst.max(gap);
    }
    worst
}

#[test]
fn pictures_match_the_software_painter() {
    let Some(mut g) = open() else { return };
    let mut table = ImageTable::new(16, 1 << 20);
    let first = table.create([16, 12], &texels(31, 16 * 12)).unwrap();
    let second = table.create([9, 7], &texels(32, 9 * 7)).unwrap();
    let worst = compare_pictures(&mut g, &table, [first, second], 1);
    eprintln!("pictures: at most {worst} levels apart");
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// Pictures drawn smaller than their image, by whole and fractional
/// factors, squeezed more on one axis than the other, a sub rect, rounded,
/// down to a pixel, so the GPU's trilinear sampler over its blitted mips
/// meets the software painter's over its own.
#[test]
fn minified_pictures_match_the_software_painter() {
    let Some(mut g) = open() else { return };
    let mut table = ImageTable::new(16, 1 << 20);
    let noise = table.create([64, 48], &texels(41, 64 * 48)).unwrap();
    // Smooth, so a small lod difference shows as a small colour one
    let ramp: Vec<u8> = (0..60 * 60)
        .flat_map(|index| {
            let (column, row) = (index % 60, index / 60);
            [(column * 4) as u8, (row * 4) as u8, 128, 255]
        })
        .collect();
    let smooth = table.create([60, 60], &ramp).unwrap();
    let quads = [
        Quad::picture(
            rect(2.0, 2.0, 32.0, 24.0),
            NO_CLIP,
            0xffff_ffff,
            noise,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(40.0, 2.0, 20.0, 15.0),
            NO_CLIP,
            0xffff_ffff,
            noise,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(64.0, 2.0, 31.0, 9.0),
            NO_CLIP,
            0xffff_ffff,
            noise,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(100.0, 2.5, 7.0, 7.0),
            NO_CLIP,
            0xff80_c040,
            noise,
            [0.25, 0.0, 0.5, 0.5],
        ),
        Quad::picture(
            rect(120.0, 2.0, 3.0, 2.0),
            NO_CLIP,
            0xffff_ffff,
            noise,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(130.0, 2.0, 1.0, 1.0),
            NO_CLIP,
            0xffff_ffff,
            noise,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(2.0, 40.0, 37.0, 37.0),
            NO_CLIP,
            0xffff_ffff,
            smooth,
            Quad::WHOLE,
        )
        .shaped(Shape::round(9)),
        Quad::picture(
            rect(50.25, 40.5, 23.0, 41.0),
            NO_CLIP,
            0xffff_ffff,
            smooth,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(80.0, 40.0, 60.0, 60.0),
            rect(90.0, 50.0, 30.0, 30.0),
            0x80ff_ffff,
            smooth,
            Quad::WHOLE,
        ),
        Quad::picture(
            rect(80.0, 105.0, 12.0, 12.0),
            NO_CLIP,
            0xffff_ffff,
            smooth,
            [0.5, 0.5, 0.5, 0.5],
        ),
    ];
    let worst = compare_quads(&mut g, &table, &quads, 7);
    eprintln!("minified pictures: at most {worst} levels apart");
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// One image's bytes go up when it is made, nothing when nothing changed,
/// and a freed slot reused by another image shows the new pixels.
#[test]
fn pictures_upload_once_and_their_slots_are_reused() {
    let Some(mut g) = open() else { return };
    let (w, h) = (40u32, 20u32);
    let all = [[0, 0, w, h]];
    let mut table = ImageTable::new(16, 1 << 20);
    let red = table.create([4, 4], &[255, 0, 0, 255].repeat(16)).unwrap();
    let draw = |g: &mut GpuPaint, table: &ImageTable, id: ImageId| {
        let images = Images {
            table,
            ..Images::NONE
        };
        let atlas = Atlas {
            pixels: &[],
            size: [0, 0],
            images,
        };
        let quad = Quad::picture(
            rect(0.0, 0.0, 8.0, 8.0),
            NO_CLIP,
            0xffff_ffff,
            id,
            Quad::WHOLE,
        );
        let mut px = vec![0u32; (w * h) as usize];
        g.paint(&mut px, w as usize, [w, h], &[quad], &atlas, &all)
            .unwrap();
        px[(4 * w + 4) as usize] & 0xff_ffff
    };
    assert_eq!(draw(&mut g, &table, red), 0xff_0000);
    assert_eq!(g.uploads().images, 1);
    assert_eq!(g.uploads().bytes, 4 * 4 * 4, "that image's bytes, no more");
    assert_eq!(draw(&mut g, &table, red), 0xff_0000);
    assert_eq!(g.uploads().images, 1, "nothing changed, nothing uploaded");

    let green = table.create([2, 2], &[0, 255, 0, 255].repeat(4)).unwrap();
    assert_eq!(draw(&mut g, &table, green), 0x00_ff00);
    assert_eq!(
        g.uploads().bytes,
        4 * 4 * 4 + 2 * 2 * 4,
        "only the new image"
    );
    assert_eq!(g.pictures_held(), 2);

    table.free(red).unwrap();
    let stale = draw(&mut g, &table, red);
    assert_eq!(stale, stein_shell::paint::BG, "a freed id draws nothing");
    assert_eq!(g.pictures_held(), 1, "its texture went");
    let blue = table.create([3, 3], &[0, 0, 255, 255].repeat(9)).unwrap();
    assert_eq!(blue.index(), red.index(), "the slot came back");
    assert_eq!(
        draw(&mut g, &table, blue),
        0x00_00ff,
        "under its new pixels"
    );
    assert_eq!(
        draw(&mut g, &table, red),
        stein_shell::paint::BG,
        "the old id stays stale"
    );
    assert_eq!(g.uploads().images, 3);

    // Another table replaces this one's textures wholesale
    let mut other = ImageTable::new(4, 1 << 10);
    let white = other.create([1, 1], &[255; 4]).unwrap();
    assert_eq!(draw(&mut g, &other, white), 0xff_ffff);
    assert_eq!(g.pictures_held(), 1);
    assert_eq!(draw(&mut g, &NO_IMAGES, white), stein_shell::paint::BG);
    assert_eq!(g.pictures_held(), 0);
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// A scene's own pass fills the canvas red; the quads then draw over it,
/// kept rather than cleared, and a frame where the scene drew nothing is
/// the background again.
#[test]
fn a_scene_pass_shows_under_the_quads() {
    use stein_gpu::{Attachment, Load, MAX_COLOR, Pass, Store};
    use stein_shell::paint::BG;
    let Some(mut g) = open() else { return };
    let (w, h) = (32u32, 16u32);
    let atlas = Atlas {
        pixels: &[],
        size: [0, 0],
        images: Images::NONE,
    };
    let quad = Quad::solid(
        rect(0.0, 0.0, 8.0, 8.0),
        rect(0.0, 0.0, w as f32, h as f32),
        0xff00_ff00,
    );
    let all = [[0, 0, w, h]];
    for drew in [true, false] {
        let b = g.begin_paint([w, h]).unwrap().unwrap();
        if drew {
            let ctx = g.ctx(&b);
            let mut color = [None; MAX_COLOR];
            color[0] = Some(Attachment {
                target: ctx.target,
                load: Load::Clear([1.0, 0.0, 0.0, 1.0]),
                store: Store::Store,
            });
            ctx.cmds.begin_pass(Pass {
                color,
                depth: None,
                size: ctx.size,
            });
            ctx.cmds.end_pass();
        }
        let mut px = vec![0u32; (w * h) as usize];
        g.finish_paint(b, drew, &mut px, w as usize, &[quad], &atlas, &all)
            .unwrap();
        assert_eq!(
            px[0] & 0xff_ffff,
            0x00_ff00,
            "the quad is not over the scene"
        );
        let under = if drew { 0xff_0000 } else { BG };
        assert_eq!(
            px[((h - 1) * w + w - 1) as usize] & 0xff_ffff,
            under,
            "drew {drew}"
        );
    }
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// A frame built through stein-ui: a page with two labels, one under a
/// dialog on layer 1 and one beside it, text pushed after the solve in page
/// order. Returns the frame in paint order and the two label rects.
fn dialog_frame(w: u32, h: u32) -> (Vec<Quad>, Rect, Rect) {
    use stein_layout::{Axis, BoxSpec, Insets, LayoutStorage, Options, SizeSpec};
    use stein_ui::draw::CustomRegion;
    use stein_ui::{Input, Ui, UiStorage, WidgetState};
    const N: usize = 16;
    let blank = Quad::solid(Rect::default(), Rect::default(), 0);
    let (mut key, mut parent, mut subtree, mut stack) =
        ([0u64; N], [0u32; N], [0u32; N], [0u32; N]);
    let (mut size, mut axis) = ([[SizeSpec::px(0.0); 2]; N], [Axis::X; N]);
    let (mut measured, mut computed, mut content) =
        ([[0.0f32; 2]; N], [[0.0f32; 2]; N], [[0.0f32; 2]; N]);
    let (mut pad, mut opts) = ([Insets::ZERO; N], [Options::default(); N]);
    let (mut rects, mut clips) = ([Rect::default(); N], [Rect::default(); N]);
    let (mut skeys, mut stouched) = ([0u64; N], [0u32; N]);
    let mut svalues: [Option<WidgetState>; N] = [None; N];
    let (mut quads, mut prev) = ([blank; 64], [blank; 64]);
    let region = CustomRegion {
        key: 0,
        rect: Rect::default(),
        clip: Rect::default(),
    };
    let (mut custom, mut kstack, mut fill) = ([region; 1], [0u64; N], [0u32; N]);
    let mut shape = [Shape::NONE; N];
    let storage = UiStorage {
        layout: LayoutStorage {
            key: &mut key,
            parent: &mut parent,
            subtree_end: &mut subtree,
            size: &mut size,
            axis: &mut axis,
            measured: &mut measured,
            pad: &mut pad,
            opts: &mut opts,
            computed: &mut computed,
            content: &mut content,
            rect: &mut rects,
            clip: &mut clips,
            stack: &mut stack,
        },
        state_keys: &mut skeys,
        state_values: &mut svalues,
        state_touched: &mut stouched,
        quads: &mut quads,
        prev_quads: &mut prev,
        custom: &mut custom,
        key_stack: &mut kstack,
        fill: &mut fill,
        shape: &mut shape,
    };
    let mut ui = Ui::new(storage).unwrap();
    ui.begin_frame(Input::default(), [w as f32, h as f32]);
    let label = BoxSpec::leaf().w(SizeSpec::px(20.0)).h(SizeSpec::px(10.0));
    ui.open(
        1,
        BoxSpec::container(Axis::Y).fill().pad(4.0).gap(30.0),
        0xff10_2030,
    )
    .unwrap();
    ui.leaf(2, label, 0).unwrap();
    let covered = ui.last_index();
    ui.leaf(3, label, 0).unwrap();
    let beside = ui.last_index();
    let base = ui.set_layer(1).unwrap();
    let dialog = BoxSpec::leaf()
        .w(SizeSpec::px(40.0))
        .h(SizeSpec::px(24.0))
        .floating([-4.0, -4.0]);
    ui.leaf(4, dialog, 0xff20_c040).unwrap();
    ui.shape(Shape::round(4));
    ui.set_layer(base).unwrap();
    ui.close().unwrap();
    ui.end_frame().unwrap();
    for i in [covered, beside] {
        let (r, c) = ui.geometry_of(i).unwrap();
        ui.push_quad(Quad::textured(r, c, 0xffff_ffff, [0.0, 0.0, 1.0, 1.0]).on(ui.layer_of(i)));
    }
    ui.finish();
    let (under, side) = (
        ui.geometry_of(covered).unwrap().0,
        ui.geometry_of(beside).unwrap().0,
    );
    (ui.quads().to_vec(), under, side)
}

/// Text pushed after the solve stays under a dialog on a higher layer, in
/// both painters, and the text beside the dialog still shows.
#[test]
fn a_dialog_covers_the_text_under_it_in_both_painters() {
    let (w, h) = (64u32, 64u32);
    let (quads, under, beside) = dialog_frame(w, h);
    let coverage = [255u8; 16];
    let atlas = Atlas {
        pixels: &coverage,
        size: [4, 4],
        images: Images::NONE,
    };
    let all = [[0, 0, w, h]];
    // A glyph maps texels one to one, so the 4 by 4 patch lands at the top left.
    let at = |px: &[u32], r: Rect| {
        px[(r.min[1] as u32 + 1) as usize * w as usize + r.min[0] as usize + 1] & 0xff_ffff
    };
    let mut soft = vec![0u32; (w * h) as usize];
    paint_regions(Blend::Scalar, &mut soft, w as usize, &quads, &atlas, &all);
    assert_eq!(
        at(&soft, under),
        0x20_c040,
        "software: the dialog is over the text"
    );
    assert_eq!(
        at(&soft, beside),
        0xff_ffff,
        "software: the text beside it shows"
    );
    let Some(mut g) = open() else { return };
    let mut hard = vec![0u32; (w * h) as usize];
    g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    assert_eq!(
        at(&hard, under),
        0x20_c040,
        "gpu: the dialog is over the text"
    );
    assert_eq!(
        at(&hard, beside),
        0xff_ffff,
        "gpu: the text beside it shows"
    );
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// Stripes on layer 0 and a frost quad over the right half on layer 1. The
/// left half matches the software painter, the right is the stripes'
/// grey under a light tint with no stripe left, and in software it is the
/// fallback tint. A frame after it without glass is plain again.
#[test]
fn a_frost_quad_blurs_the_layers_below_it() {
    let (w, h) = (128u32, 64u32);
    let mut quads: Vec<Quad> = (0..16)
        .map(|index| {
            Quad::solid(
                rect(index as f32 * 8.0, 0.0, 4.0, h as f32),
                NO_CLIP,
                0xffff_ffff,
            )
        })
        .collect();
    quads.insert(
        0,
        Quad::solid(rect(0.0, 0.0, w as f32, h as f32), NO_CLIP, 0xff00_0000),
    );
    let tint = 0x20ff_0000;
    quads.push(Quad::frost(rect(64.0, 0.0, 64.0, h as f32), NO_CLIP, tint).on(1));
    let atlas = Atlas {
        pixels: &[],
        size: [0, 0],
        images: Images::NONE,
    };
    let all = [[0, 0, w, h]];
    let mut soft = vec![0u32; (w * h) as usize];
    paint_regions(Blend::Scalar, &mut soft, w as usize, &quads, &atlas, &all);
    let fallback = stein_ui::draw::frost_fallback(tint) >> 24;
    assert_eq!(
        (soft[(30 * w + 100) as usize] >> 16) & 0xff,
        fallback,
        "software: the fallback tint over black"
    );
    let Some(mut g) = open() else { return };
    let mut hard = vec![0u32; (w * h) as usize];
    g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    for y in [5, 30, 60] {
        for x in 0..64 {
            let at = (y * w + x) as usize;
            assert_eq!(
                hard[at] & 0xff_ffff,
                soft[at] & 0xff_ffff,
                "under nothing at {x},{y}"
            );
        }
        // Grey 128 tinted an eighth of the way to red, the blur's edge left out
        for x in 72..104 {
            let px = hard[(y * w + x) as usize];
            let (red, green, blue) = ((px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff);
            assert!(
                green.abs_diff(blue) <= 1 && green.abs_diff(112) <= 6,
                "frosted at {x},{y}: {px:#08x}"
            );
            assert!(red.abs_diff(144) <= 6, "tinted at {x},{y}: {px:#08x}");
        }
    }
    assert_eq!(g.blurs(), 1);
    // Only the glass changed, what is under it is kept
    let last = quads.len() - 1;
    quads[last].color = 0x30ff_0000;
    g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    assert_eq!(g.blurs(), 1, "the base is kept");
    let px = hard[(30 * w + 90) as usize];
    assert!(
        ((px >> 16) & 0xff).abs_diff(150) <= 6,
        "the new tint over the kept blur: {px:#08x}"
    );
    quads[1].color = 0xff00_ff00;
    g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    assert_eq!(g.blurs(), 2, "a change under the glass blurs again");
    quads.pop();
    g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    paint_regions(Blend::Scalar, &mut soft, w as usize, &quads, &atlas, &all);
    assert_eq!(
        hard.iter().map(|px| px & 0xff_ffff).collect::<Vec<_>>(),
        soft.iter().map(|px| px & 0xff_ffff).collect::<Vec<_>>(),
        "no glass, plain frame"
    );
    assert_eq!(g.gpu().validation_errors(), 0);
}

#[test]
fn frost_runs_start_stages_and_grow_damage_near_them() {
    use stein_shell::gpu::{Stages, grow_damage};
    let quads = [
        Quad::solid(rect(0.0, 0.0, 10.0, 10.0), NO_CLIP, 1),
        Quad::solid(rect(0.0, 0.0, 10.0, 10.0), NO_CLIP, 2).on(1),
        Quad::frost(rect(500.0, 0.0, 100.0, 50.0), NO_CLIP, 3).on(2),
        Quad::solid(rect(0.0, 0.0, 10.0, 10.0), NO_CLIP, 4).on(2),
    ];
    assert_eq!(Stages::of(&quads).starts(), [2]);
    assert_eq!(Stages::of(&quads[..2]).first(), None);
    let glass = Quad::frost(rect(0.0, 0.0, 10.0, 10.0), NO_CLIP, 3);
    let plain = quads[0];
    let runs = [
        plain, glass, glass, plain, glass, plain, plain, glass, glass,
    ];
    assert_eq!(
        Stages::of(&runs).starts(),
        [1, 4, 7],
        "a run shares one stage"
    );
    let mut out = Vec::new();
    grow_damage(&[[0, 0, 10, 10]], &quads[2..], [800, 600], &mut out);
    assert_eq!(out, [[0, 0, 10, 10]], "far from the glass");
    grow_damage(&[[450, 60, 10, 10]], &quads[2..], [800, 600], &mut out);
    assert_eq!(
        out,
        [[450, 60, 10, 10], [500, 0, 100, 50]],
        "near it, the glass repaints"
    );
}

/// A frost quad drawn between two plain ones blurs only the first, a
/// second run after the next plain quad blurs both, and a faded glass lets
/// what is under it show through.
#[test]
fn each_frost_run_blurs_what_was_painted_before_it() {
    let (w, h) = (96u32, 48u32);
    let atlas = Atlas {
        pixels: &[],
        size: [0, 0],
        images: Images::NONE,
    };
    let all = [[0, 0, w, h]];
    let black = Quad::solid(rect(0.0, 0.0, w as f32, h as f32), NO_CLIP, 0xff00_0000);
    let red = Quad::solid(rect(0.0, 0.0, 48.0, h as f32), NO_CLIP, 0xffff_0000);
    let blue = Quad::solid(rect(48.0, 0.0, 48.0, h as f32), NO_CLIP, 0xff00_00ff);
    let tint = 0x0100_0000;
    let left = Quad::frost(rect(8.0, 8.0, 32.0, 32.0), NO_CLIP, tint);
    let right = Quad::frost(rect(56.0, 8.0, 32.0, 32.0), NO_CLIP, tint);
    let Some(mut g) = open() else { return };
    let mut px = vec![0u32; (w * h) as usize];
    // Blue is painted after the left glass, so it is not in it
    let quads = [black, red, left, blue, right];
    g.paint(&mut px, w as usize, [w, h], &quads, &atlas, &all)
        .unwrap();
    assert_eq!(g.blurs(), 2, "two runs, two blurs");
    let at = |px: &[u32], x: u32, y: u32| px[(y * w + x) as usize];
    let channel = |pixel: u32, shift: u32| (pixel >> shift) & 0xff;
    let inside_left = at(&px, 24, 24);
    assert!(
        channel(inside_left, 16) > 200 && channel(inside_left, 0) < 40,
        "left sees red alone: {inside_left:#x}"
    );
    let inside_right = at(&px, 72, 24);
    assert!(
        channel(inside_right, 0) > 200,
        "right sees blue: {inside_right:#x}"
    );
    // Half faded, the blue under the right glass shows through
    let faded = [black, red, blue, right.faded(0.5)];
    g.paint(&mut px, w as usize, [w, h], &faded, &atlas, &all)
        .unwrap();
    let half = at(&px, 72, 24);
    assert!(channel(half, 0) > 200, "blue under half glass: {half:#x}");
    let gone = [black, red, blue, right.faded(0.0)];
    g.paint(&mut px, w as usize, [w, h], &gone, &atlas, &all)
        .unwrap();
    assert_eq!(
        at(&px, 60, 24) & 0xff_ffff,
        0x00_00ff,
        "fully faded glass leaves the frame as it was"
    );
    assert_eq!(g.gpu().validation_errors(), 0);
}

/// A glyph at half alpha covers half as much as a whole one, in both painters alike.
#[test]
fn a_glyph_fades_with_its_colour_alpha() {
    let (w, h) = (16u32, 8u32);
    let coverage = [255u8; 16];
    let atlas = Atlas {
        pixels: &coverage,
        size: [4, 4],
        images: Images::NONE,
    };
    let all = [[0, 0, w, h]];
    let glyph = |color: u32| {
        Quad::textured(
            rect(2.0, 2.0, 4.0, 4.0),
            NO_CLIP,
            color,
            [0.0, 0.0, 1.0, 1.0],
        )
    };
    let black = Quad::solid(rect(0.0, 0.0, w as f32, h as f32), NO_CLIP, 0xff00_0000);
    let Some(mut g) = open() else { return };
    for (alpha, want) in [(0x00u32, 255u32), (0xff, 255), (0x80, 128), (0x20, 32)] {
        let quads = [black, glyph(alpha << 24 | 0x00ff_ffff)];
        let mut soft = vec![0u32; (w * h) as usize];
        paint_regions(Blend::Scalar, &mut soft, w as usize, &quads, &atlas, &all);
        let mut hard = vec![0u32; (w * h) as usize];
        g.paint(&mut hard, w as usize, [w, h], &quads, &atlas, &all)
            .unwrap();
        let at = (3 * w + 3) as usize;
        assert!(
            (soft[at] & 0xff).abs_diff(want) <= 1,
            "software at {alpha:#x}: {:#x}",
            soft[at]
        );
        assert!(
            (hard[at] & 0xff).abs_diff(want) <= 1,
            "gpu at {alpha:#x}: {:#x}",
            hard[at]
        );
    }
    assert_eq!(g.gpu().validation_errors(), 0);
}
