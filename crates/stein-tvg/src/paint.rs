//! A [`Doc`] onto pixels, command by command.
//!
//! ```text
//! command ──flatten──► Lines ──fill / stroke──► coverage ──style──► canvas
//! ```
//!
//! The canvas is premultiplied linear light, blended source over as the
//! spec's blend function does, with sRGB taken as a 2.2 power curve like the
//! spec. It leaves as straight alpha sRGB bytes, or as alpha alone for a
//! mask to tint.

use stein_arena::Grow;

use crate::TvgError;
use crate::doc::{Color, Command, Doc, Kind, Point, Style};
use crate::flatten::{Lines, Xform};
use crate::raster::{self, Bbox};

const GAMMA: f32 = 2.2;

/// Scratch for drawing. Grows to the largest image drawn and stays there.
pub struct Raster {
    accum: Grow<f32>,
    cover: Grow<f32>,
    canvas: Grow<[f32; 4]>,
    lines: Lines,
    size: [usize; 2],
}

impl Raster {
    /// Room for images of up to `max_pixels` and paths of up to
    /// `max_points` flattened points. Address space only.
    pub fn reserve(max_pixels: usize, max_points: usize) -> Result<Raster, TvgError> {
        Ok(Raster {
            accum: Grow::reserve(max_pixels.saturating_mul(2).saturating_add(4096))?,
            cover: Grow::reserve(max_pixels)?,
            canvas: Grow::reserve(max_pixels)?,
            lines: Lines::reserve(max_points)?,
            size: [0, 0],
        })
    }

    /// Coverage, 0 to 255, of `doc` drawn `size` pixels large, into `out`
    /// with rows `stride` bytes apart. Colours count only through their alpha.
    pub fn mask(
        &mut self,
        doc: &Doc,
        size: [u32; 2],
        out: &mut [u8],
        stride: usize,
    ) -> Result<(), TvgError> {
        self.draw(doc, size)?;
        let [w, h] = self.size;
        check(out.len(), h, stride, w)?;
        for y in 0..h {
            let src = &self.canvas[y * w..(y + 1) * w];
            for (dst, px) in out[y * stride..y * stride + w].iter_mut().zip(src) {
                *dst = byte(px[3]);
            }
        }
        Ok(())
    }

    /// `doc` drawn `size` pixels large into `out` as straight alpha sRGB
    /// RGBA, rows `stride` bytes apart.
    pub fn rgba(
        &mut self,
        doc: &Doc,
        size: [u32; 2],
        out: &mut [u8],
        stride: usize,
    ) -> Result<(), TvgError> {
        self.draw(doc, size)?;
        let [w, h] = self.size;
        check(out.len(), h, stride, w * 4)?;
        for y in 0..h {
            let src = &self.canvas[y * w..(y + 1) * w];
            for (dst, px) in out[y * stride..y * stride + w * 4]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src)
            {
                dst.copy_from_slice(&straight(*px));
            }
        }
        Ok(())
    }

    fn draw(&mut self, doc: &Doc, size: [u32; 2]) -> Result<(), TvgError> {
        let [hw, hh] = [doc.header.width, doc.header.height];
        if hw == 0 || hh == 0 {
            return Err(TvgError::OutOfRange { value: 0.0 });
        }
        let [w, h] = [size[0] as usize, size[1] as usize];
        let n = w
            .checked_mul(h)
            .ok_or(TvgError::TooMany { count: usize::MAX })?;
        fit(&mut self.canvas, n, [0.0; 4])?;
        fit(&mut self.cover, n, 0.0)?;
        fit(&mut self.accum, (w + 2) * h, 0.0)?;
        self.canvas[..n].fill([0.0; 4]);
        self.size = [w, h];
        let xf = Xform::new([size[0] as f32 / hw as f32, size[1] as f32 / hh as f32]);
        for cmd in doc.commands.iter() {
            self.command(doc, cmd, xf)?;
        }
        Ok(())
    }

    fn command(&mut self, doc: &Doc, cmd: &Command, xf: Xform) -> Result<(), TvgError> {
        let lw = cmd.line_width;
        match cmd.kind {
            Kind::FillRects | Kind::OutlineFillRects => {
                for r in &doc.rects[Doc::range(cmd.first, cmd.count, doc.rects.len())?] {
                    self.lines.clear();
                    self.lines.rect(*r, lw, xf)?;
                    self.paint(doc, cmd, xf);
                }
                return Ok(());
            }
            Kind::FillPath | Kind::DrawLinePath | Kind::OutlineFillPath => {
                self.lines.clear();
                let segments = &doc.segments[Doc::range(cmd.first, cmd.count, doc.segments.len())?];
                self.lines.path(doc, segments, lw, xf)?;
            }
            Kind::DrawLines => {
                self.lines.clear();
                let pts = &doc.points
                    [Doc::range(cmd.first, cmd.count.saturating_mul(2), doc.points.len())?];
                for pair in pts.as_chunks::<2>().0 {
                    self.lines.polygon(pair, false, lw, xf)?;
                }
            }
            kind => {
                self.lines.clear();
                let pts = &doc.points[Doc::range(cmd.first, cmd.count, doc.points.len())?];
                let closed = kind != Kind::DrawLineStrip;
                self.lines.polygon(pts, closed, lw, xf)?;
            }
        }
        self.paint(doc, cmd, xf);
        Ok(())
    }

    /// The fill, then the outline, of what is in `lines`.
    fn paint(&mut self, doc: &Doc, cmd: &Command, xf: Xform) {
        if cmd.kind.fills()
            && let Some(b) = raster::fill(&self.lines, &mut self.accum, &mut self.cover, self.size)
        {
            self.composite(doc, &cmd.fill, b, xf);
        }
        if cmd.kind.strokes()
            && let Some(b) = raster::stroke(&self.lines, &mut self.cover, self.size)
        {
            self.composite(doc, &cmd.line, b, xf);
        }
    }

    /// `style` through `cover` onto the canvas, source over.
    fn composite(&mut self, doc: &Doc, style: &Style, b: Bbox, xf: Xform) {
        let paint = Paint::new(doc, style);
        let w = self.size[0];
        for y in b.y0..b.y1 {
            for x in b.x0..b.x1 {
                let c = self.cover[y * w + x];
                if c <= 0.0 {
                    continue;
                }
                let at = [
                    (x as f32 + 0.5) / xf.scale[0],
                    (y as f32 + 0.5) / xf.scale[1],
                ];
                let src = paint.at(at);
                let a = src[3] * c;
                let dst = &mut self.canvas[y * w + x];
                for k in 0..3 {
                    dst[k] = src[k] * a + dst[k] * (1.0 - a);
                }
                dst[3] = a + dst[3] * (1.0 - a);
            }
        }
    }
}

fn check(len: usize, rows: usize, stride: usize, row: usize) -> Result<(), TvgError> {
    if rows == 0 || row == 0 {
        return Ok(());
    }
    if stride < row {
        return Err(TvgError::OutputTooSmall {
            need: row,
            have: stride,
        });
    }
    let need = (rows - 1) * stride + row;
    if len < need {
        Err(TvgError::OutputTooSmall { need, have: len })
    } else {
        Ok(())
    }
}

fn fit<T: Copy>(g: &mut Grow<T>, n: usize, zero: T) -> Result<(), TvgError> {
    while g.len() < n {
        g.push(zero)?;
    }
    Ok(())
}

fn byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// sRGB to linear light. Sign kept for scRGB values below zero.
fn linear(v: f32) -> f32 {
    v.signum() * v.abs().powf(GAMMA)
}

fn straight(px: [f32; 4]) -> [u8; 4] {
    let a = px[3];
    if a <= 0.0 {
        return [0; 4];
    }
    let encode = |v: f32| byte((v / a).max(0.0).powf(1.0 / GAMMA));
    [encode(px[0]), encode(px[1]), encode(px[2]), byte(a)]
}

/// A style resolved to linear colours.
enum Paint {
    Flat(Color),
    Linear {
        from: Point,
        dir: Point,
        len2: f32,
        colors: [Color; 2],
    },
    Radial {
        from: Point,
        radius: f32,
        colors: [Color; 2],
    },
}

impl Paint {
    fn new(doc: &Doc, style: &Style) -> Paint {
        let color = |i: u32| {
            let c = doc.colors.get(i as usize).copied().unwrap_or([0.0; 4]);
            [
                linear(c[0]),
                linear(c[1]),
                linear(c[2]),
                c[3].clamp(0.0, 1.0),
            ]
        };
        match style {
            Style::Flat(i) => Paint::Flat(color(*i)),
            Style::Linear(g) => {
                let dir = [g.to[0] - g.from[0], g.to[1] - g.from[1]];
                let colors = [color(g.colors[0]), color(g.colors[1])];
                Paint::Linear {
                    from: g.from,
                    dir,
                    len2: dir[0] * dir[0] + dir[1] * dir[1],
                    colors,
                }
            }
            Style::Radial(g) => {
                let radius = (g.to[0] - g.from[0]).hypot(g.to[1] - g.from[1]);
                Paint::Radial {
                    from: g.from,
                    radius,
                    colors: [color(g.colors[0]), color(g.colors[1])],
                }
            }
        }
    }

    /// Linear colour at `p` in document units.
    fn at(&self, p: Point) -> Color {
        match self {
            Paint::Flat(c) => *c,
            Paint::Linear {
                from,
                dir,
                len2,
                colors,
            } => {
                let t = if *len2 > 0.0 {
                    ((p[0] - from[0]) * dir[0] + (p[1] - from[1]) * dir[1]) / len2
                } else {
                    0.0
                };
                mix(colors, t)
            }
            Paint::Radial {
                from,
                radius,
                colors,
            } => {
                let t = if *radius > 0.0 {
                    (p[0] - from[0]).hypot(p[1] - from[1]) / radius
                } else {
                    1.0
                };
                mix(colors, t)
            }
        }
    }
}

fn mix(c: &[Color; 2], t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let mut out = [0.0; 4];
    for k in 0..4 {
        out[k] = c[0][k] + (c[1][k] - c[0][k]) * t;
    }
    out
}
