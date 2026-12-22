//! Paths into polylines in pixel space, each point carrying the line radius
//! there. Curves and arcs become chords within [`TOLERANCE`] pixels.
//!
//! Arc geometry follows the reference SDK: the centre sits on the side the
//! large and sweep flags pick, a radius too small for the chord grows to
//! fit, and an ellipse is a circle in a rotated and squashed frame.

use stein_arena::Grow;

use crate::TvgError;
use crate::doc::{Doc, Node, Op, Point, Segment};

/// Largest distance in pixels between a curve and its chords. Chords run
/// inside a curve, so this is also how much a filled shape thins, and 0.02
/// keeps a disc's area within 0.3%.
const TOLERANCE: f32 = 0.02;
const MAX_CURVE_STEPS: u32 = 256;
const MAX_ARC_STEPS: u32 = 1024;

/// Document units to pixels.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Xform {
    pub scale: [f32; 2],
    /// Line widths scale by the geometric mean of the two axes.
    pub stroke: f32,
}

impl Xform {
    pub fn new(scale: [f32; 2]) -> Xform {
        Xform {
            scale,
            stroke: (scale[0] * scale[1]).sqrt(),
        }
    }

    fn px(&self, p: Point) -> Point {
        [p[0] * self.scale[0], p[1] * self.scale[1]]
    }

    /// Pixel radius of a line `width` units wide. Thinner than a pixel draws
    /// one pixel wide, as the spec asks.
    fn radius(&self, width: f32) -> f32 {
        (width * self.stroke * 0.5).max(0.5)
    }
}

/// Polylines. Contour `i` is `pts[ends[i-1]..ends[i]]`, and `radius[k]` is
/// the line radius at `pts[k]`.
pub(crate) struct Lines {
    pub pts: Grow<Point>,
    pub radius: Grow<f32>,
    pub ends: Grow<u32>,
}

impl Lines {
    pub fn reserve(cap: usize) -> Result<Lines, TvgError> {
        Ok(Lines {
            pts: Grow::reserve(cap)?,
            radius: Grow::reserve(cap)?,
            ends: Grow::reserve(cap)?,
        })
    }

    pub fn clear(&mut self) {
        self.pts.clear();
        self.radius.clear();
        self.ends.clear();
    }

    pub fn contours(&self) -> impl Iterator<Item = core::ops::Range<usize>> + '_ {
        let mut start = 0usize;
        self.ends.iter().map(move |end| {
            let r = start..*end as usize;
            start = *end as usize;
            r
        })
    }

    fn push(&mut self, p: Point, radius: f32) -> Result<(), TvgError> {
        self.pts.push(p)?;
        Ok(self.radius.push(radius)?)
    }

    fn end(&mut self) -> Result<(), TvgError> {
        let n = u32::try_from(self.pts.len()).map_err(|_| TvgError::TooMany {
            count: self.pts.len(),
        })?;
        if self.ends.last().copied().unwrap_or(0) < n {
            self.ends.push(n)?;
        }
        Ok(())
    }

    /// One contour through `points`, back to the first when `closed`.
    pub fn polygon(
        &mut self,
        points: &[Point],
        closed: bool,
        width: f32,
        xf: Xform,
    ) -> Result<(), TvgError> {
        let r = xf.radius(width);
        for p in points {
            self.push(xf.px(*p), r)?;
        }
        if let (true, Some(p)) = (closed, points.first()) {
            self.push(xf.px(*p), r)?;
        }
        self.end()
    }

    /// The outline of a rectangle as a closed contour.
    pub fn rect(&mut self, r: [f32; 4], width: f32, xf: Xform) -> Result<(), TvgError> {
        let [x, y, w, h] = r;
        self.polygon(
            &[[x, y], [x + w, y], [x + w, y + h], [x, y + h]],
            true,
            width,
            xf,
        )
    }

    /// Every segment of a path, one contour each.
    pub fn path(
        &mut self,
        doc: &Doc,
        segments: &[Segment],
        width: f32,
        xf: Xform,
    ) -> Result<(), TvgError> {
        for seg in segments {
            let nodes = &doc.nodes[Doc::range(seg.first, seg.count, doc.nodes.len())?];
            let mut pen = Pen {
                lines: self,
                xf,
                start: seg.start,
                cur: seg.start,
                width,
            };
            pen.lines.push(xf.px(seg.start), xf.radius(width))?;
            for node in nodes {
                pen.node(doc, node)?;
            }
            self.end()?;
        }
        Ok(())
    }
}

struct Pen<'a> {
    lines: &'a mut Lines,
    xf: Xform,
    start: Point,
    cur: Point,
    /// Line width at `cur`, in document units.
    width: f32,
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

impl Pen<'_> {
    /// A point at `t` of the way from the last width to `to_width`.
    fn emit(&mut self, p: Point, t: f32, to_width: f32) -> Result<(), TvgError> {
        let w = lerp(self.width, to_width, t);
        self.lines.push(self.xf.px(p), self.xf.radius(w))
    }

    fn node(&mut self, doc: &Doc, node: &Node) -> Result<(), TvgError> {
        let v = doc.node_values(node)?;
        let to_width = node.width.unwrap_or(self.width);
        let end = match node.op {
            Op::Line => [v[0], v[1]],
            Op::Horizontal => [v[0], self.cur[1]],
            Op::Vertical => [self.cur[0], v[0]],
            Op::Close => self.start,
            Op::Quadratic => {
                self.quadratic([v[0], v[1]], [v[2], v[3]], to_width)?;
                [v[2], v[3]]
            }
            Op::Cubic => {
                self.cubic([v[0], v[1]], [v[2], v[3]], [v[4], v[5]], to_width)?;
                [v[4], v[5]]
            }
            Op::ArcCircle => {
                let target = [v[1], v[2]];
                let shape = ArcShape {
                    frame: Frame::IDENTITY,
                    radius: v[0],
                    pixels: v[0].abs() * self.xf.stroke,
                };
                self.arc(shape, node.large, node.sweep, target, to_width)?;
                target
            }
            Op::ArcEllipse => {
                let target = [v[3], v[4]];
                // A flat ellipse is its chord.
                if let Some(frame) = Frame::new(self.cur, target, v[0], v[1], v[2]) {
                    let pixels = v[0].abs().max(v[1].abs()) * frame.up * self.xf.stroke;
                    let shape = ArcShape {
                        radius: v[0] * frame.up,
                        frame,
                        pixels,
                    };
                    self.arc(shape, node.large, node.sweep, target, to_width)?;
                }
                target
            }
        };
        self.emit(end, 1.0, to_width)?;
        self.cur = end;
        self.width = to_width;
        Ok(())
    }

    fn quadratic(&mut self, c: Point, end: Point, to_width: f32) -> Result<(), TvgError> {
        let p0 = self.cur;
        let [q0, q1, q2] = [p0, c, end].map(|p| self.xf.px(p));
        // Chord error of a quadratic is |P0 - 2P1 + P2| / 8, falling as 1/n^2.
        let dev = (q0[0] - 2.0 * q1[0] + q2[0]).hypot(q0[1] - 2.0 * q1[1] + q2[1]) * 0.125;
        let n = steps(dev);
        for i in 1..n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let at = |k: usize| u * u * p0[k] + 2.0 * u * t * c[k] + t * t * end[k];
            self.emit([at(0), at(1)], t, to_width)?;
        }
        Ok(())
    }

    fn cubic(&mut self, c0: Point, c1: Point, end: Point, to_width: f32) -> Result<(), TvgError> {
        let p0 = self.cur;
        let [q0, q1, q2, q3] = [p0, c0, c1, end].map(|p| self.xf.px(p));
        let d0 = (q0[0] - 2.0 * q1[0] + q2[0]).hypot(q0[1] - 2.0 * q1[1] + q2[1]);
        let d1 = (q1[0] - 2.0 * q2[0] + q3[0]).hypot(q1[1] - 2.0 * q2[1] + q3[1]);
        // Bounded by 3/4 of the larger second difference.
        let n = steps(d0.max(d1) * 0.75);
        for i in 1..n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            let at = |k: usize| a * p0[k] + b * c0[k] + c * c1[k] + d * end[k];
            self.emit([at(0), at(1)], t, to_width)?;
        }
        Ok(())
    }

    /// An arc from `cur` to `target`, the inner points only.
    fn arc(
        &mut self,
        shape: ArcShape,
        large: bool,
        sweep: bool,
        target: Point,
        to_width: f32,
    ) -> Result<(), TvgError> {
        let p0 = self.cur;
        if (p0[0] - target[0]).abs() <= 1e-5 && (p0[1] - target[1]).abs() <= 1e-5 {
            return Ok(());
        }
        let frame = &shape.frame;
        let arc = Arc::new(frame.to(p0), frame.to(target), shape.radius, large, sweep);
        let n = arc_steps(shape.pixels, arc.sweep);
        for i in 1..n {
            let t = i as f32 / n as f32;
            let p = frame.back(arc.at(t));
            self.emit(p, t, to_width)?;
        }
        Ok(())
    }
}

/// A circle in `frame`, `radius` units, and how many pixels across it draws.
struct ArcShape {
    frame: Frame,
    radius: f32,
    pixels: f32,
}

fn steps(deviation: f32) -> u32 {
    if !deviation.is_finite() || deviation <= TOLERANCE {
        return 1;
    }
    ((deviation / TOLERANCE).sqrt().ceil() as u32).clamp(1, MAX_CURVE_STEPS)
}

/// Chords for `angle` radians of a circle `radius` pixels across.
fn arc_steps(radius: f32, angle: f32) -> u32 {
    if radius.is_nan() || radius <= TOLERANCE || !angle.is_finite() {
        return 2;
    }
    let step = 2.0 * (1.0 - TOLERANCE / radius).acos();
    ((angle.abs() / step).ceil() as u32).clamp(2, MAX_ARC_STEPS)
}

fn rotate(p: Point, angle: f32) -> Point {
    let (s, c) = angle.sin_cos();
    [p[0] * c - p[1] * s, p[0] * s + p[1] * c]
}

/// A circular arc by centre, start offset and signed angle.
struct Arc {
    centre: Point,
    from: Point,
    sweep: f32,
}

impl Arc {
    fn new(p0: Point, p1: Point, radius: f32, large: bool, sweep: bool) -> Arc {
        let left = large == sweep;
        let delta = [(p1[0] - p0[0]) * 0.5, (p1[1] - p0[1]) * 0.5];
        let mid = [p0[0] + delta[0], p0[1] + delta[1]];
        let towards = if left {
            [-delta[1], delta[0]]
        } else {
            [delta[1], -delta[0]]
        };
        let len2 = towards[0] * towards[0] + towards[1] * towards[1];
        let mut r = radius;
        if len2 - 0.03 > r * r || r < 0.0 {
            r = len2.sqrt();
        }
        let k = (r * r / len2 - 1.0).max(0.0).sqrt();
        let centre = [mid[0] + towards[0] * k, mid[1] + towards[1] * k];
        let angle = (len2.sqrt() / r).clamp(-1.0, 1.0).asin() * 2.0;
        let arc = if large {
            core::f32::consts::TAU - angle
        } else {
            angle
        };
        Arc {
            centre,
            from: [p0[0] - centre[0], p0[1] - centre[1]],
            sweep: if sweep { -arc } else { arc },
        }
    }

    fn at(&self, t: f32) -> Point {
        let p = rotate(self.from, self.sweep * t);
        [p[0] + self.centre[0], p[1] + self.centre[1]]
    }
}

/// The frame where an ellipse is a circle of its x radius, grown when too
/// small for the chord.
struct Frame {
    to: [[f32; 2]; 2],
    back: [[f32; 2]; 2],
    up: f32,
}

impl Frame {
    const IDENTITY: Frame = Frame {
        to: [[1.0, 0.0], [0.0, 1.0]],
        back: [[1.0, 0.0], [0.0, 1.0]],
        up: 1.0,
    };

    fn new(p0: Point, p1: Point, radius_x: f32, radius_y: f32, rotation: f32) -> Option<Frame> {
        let ratio = radius_x / radius_y;
        if !ratio.is_finite() || ratio == 0.0 {
            return None;
        }
        let min = (p1[0] - p0[0]).hypot(p1[1] - p0[1]) / 2.0;
        let lim = radius_x.hypot(radius_y);
        let up = if lim < min { min / lim } else { 1.0 };
        let (s, c) = (-rotation.to_radians()).sin_cos();
        let rot = [[c, -s], [s, c]];
        Some(Frame {
            to: [
                [rot[0][0] / up, rot[0][1] / up],
                [rot[1][0] / up * ratio, rot[1][1] / up * ratio],
            ],
            back: [
                [rot[1][1] * up, -rot[0][1] / ratio * up],
                [-rot[1][0] * up, rot[0][0] / ratio * up],
            ],
            up,
        })
    }

    fn apply(m: &[[f32; 2]; 2], p: Point) -> Point {
        [
            p[0] * m[0][0] + p[1] * m[0][1],
            p[0] * m[1][0] + p[1] * m[1][1],
        ]
    }

    fn to(&self, p: Point) -> Point {
        Frame::apply(&self.to, p)
    }

    fn back(&self, p: Point) -> Point {
        Frame::apply(&self.back, p)
    }
}

#[cfg(test)]
mod tests;
