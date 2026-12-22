//! Coverage of filled contours and round capped lines, 0 to 1 per pixel.
//!
//! Fills deposit each edge's signed area into an accumulation grid, the
//! method of Raph Levien's font-rs, and a prefix sum along each row gives
//! the winding weighted coverage. TinyVG fills by the even-odd rule, so the
//! sum is folded: |w| mod 2, mirrored above 1.
//!
//! A line between two points is the capsule a disc sweeps along it, the
//! disc's radius changing linearly when the two ends differ. Its coverage at
//! a pixel centre is `clamp(0.5 - d)` for the exact signed distance `d`, and
//! the lines of one command are one shape, the largest coverage of any.

use crate::doc::Point;
use crate::flatten::Lines;

/// Pixels `x0..x1` by `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bbox {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl Bbox {
    /// Pixels touching `[min, max]` grown by `pad`, within `size`.
    fn around(min: Point, max: Point, pad: f32, size: [usize; 2]) -> Option<Bbox> {
        let clamp = |v: f32, hi: usize| v.clamp(0.0, hi as f32) as usize;
        let b = Bbox {
            x0: clamp((min[0] - pad).floor(), size[0]),
            y0: clamp((min[1] - pad).floor(), size[1]),
            x1: clamp((max[0] + pad).ceil(), size[0]),
            y1: clamp((max[1] + pad).ceil(), size[1]),
        };
        (b.x0 < b.x1 && b.y0 < b.y1).then_some(b)
    }
}

fn extent(points: &[Point]) -> Option<(Point, Point)> {
    let first = *points.first()?;
    let mut min = first;
    let mut max = first;
    for p in points {
        min = [min[0].min(p[0]), min[1].min(p[1])];
        max = [max[0].max(p[0]), max[1].max(p[1])];
    }
    (min[0].is_finite() && min[1].is_finite() && max[0].is_finite() && max[1].is_finite())
        .then_some((min, max))
}

/// Even-odd coverage of every contour, each closed back to its start, into
/// `cover` (`size[0]` wide). `accum` is `size[0] + 2` wide, the two guard
/// columns taking writes clamped from either side. Returns what changed.
pub(crate) fn fill(
    lines: &Lines,
    accum: &mut [f32],
    cover: &mut [f32],
    size: [usize; 2],
) -> Option<Bbox> {
    let (min, max) = extent(&lines.pts)?;
    let b = Bbox::around(min, max, 0.0, size)?;
    let stride = size[0] + 2;
    for y in b.y0..b.y1 {
        accum[y * stride + b.x0..y * stride + b.x1 + 1].fill(0.0);
    }
    for range in lines.contours() {
        let pts = &lines.pts[range];
        let Some(&last) = pts.last() else { continue };
        let mut prev = last;
        for p in pts {
            accumulate(accum, stride, size[1], prev, *p);
            prev = *p;
        }
    }
    for y in b.y0..b.y1 {
        let mut acc = 0.0f32;
        for x in b.x0..b.x1 {
            acc += accum[y * stride + x];
            cover[y * size[0] + x] = even_odd(acc);
        }
    }
    Some(b)
}

fn even_odd(winding: f32) -> f32 {
    let w = winding.abs() % 2.0;
    if w > 1.0 { 2.0 - w } else { w }
}

/// Coverage of every segment of every contour as one shape into `cover`.
pub(crate) fn stroke(lines: &Lines, cover: &mut [f32], size: [usize; 2]) -> Option<Bbox> {
    let (min, max) = extent(&lines.pts)?;
    let widest = lines.radius.iter().fold(0.0f32, |m, r| m.max(*r));
    let b = Bbox::around(min, max, widest + 1.0, size)?;
    for y in b.y0..b.y1 {
        cover[y * size[0] + b.x0..y * size[0] + b.x1].fill(0.0);
    }
    for range in lines.contours() {
        let pts = &lines.pts[range.clone()];
        let radius = &lines.radius[range];
        for i in 1..pts.len() {
            capsule(cover, size, pts[i - 1], pts[i], radius[i - 1], radius[i]);
        }
    }
    Some(b)
}

fn capsule(cover: &mut [f32], size: [usize; 2], a: Point, b: Point, ra: f32, rb: f32) {
    let min = [a[0].min(b[0]), a[1].min(b[1])];
    let max = [a[0].max(b[0]), a[1].max(b[1])];
    let Some(bb) = Bbox::around(min, max, ra.max(rb) + 1.0, size) else {
        return;
    };
    for y in bb.y0..bb.y1 {
        let row = &mut cover[y * size[0]..(y + 1) * size[0]];
        for (x, c) in row.iter_mut().enumerate().take(bb.x1).skip(bb.x0) {
            let d = capsule_distance([x as f32 + 0.5, y as f32 + 0.5], a, b, ra, rb);
            *c = c.max((0.5 - d).clamp(0.0, 1.0));
        }
    }
}

fn dot(u: Point, v: Point) -> f32 {
    u[0] * v[0] + u[1] * v[1]
}

/// Signed distance to the capsule from `a` with radius `ra` to `b` with
/// `rb`. Inigo Quilez's exact uneven capsule, plus the cases it divides by
/// zero on: coincident ends, and one end's disc swallowing the other.
pub(crate) fn capsule_distance(p: Point, a: Point, b: Point, ra: f32, rb: f32) -> f32 {
    let pa = [p[0] - a[0], p[1] - a[1]];
    let pb = [b[0] - a[0], b[1] - a[1]];
    let h = dot(pb, pb);
    let step = ra - rb;
    if h <= step * step || h <= 1e-12 {
        let to_b = (p[0] - b[0]).hypot(p[1] - b[1]);
        return (pa[0].hypot(pa[1]) - ra).min(to_b - rb);
    }
    let q = [(pa[0] * pb[1] - pa[1] * pb[0]).abs() / h, dot(pa, pb) / h];
    let c = [(h - step * step).sqrt(), step];
    let k = c[0] * q[1] - c[1] * q[0];
    let n = dot(q, q);
    if k < 0.0 {
        (h * n).sqrt() - ra
    } else if k > c[0] {
        (h * (n + 1.0 - 2.0 * q[1])).sqrt() - rb
    } else {
        dot(c, q) - ra
    }
}

/// Deposits one edge's signed area. Raster space, y down, origin at the
/// grid's corner.
fn accumulate(a: &mut [f32], stride: usize, h: usize, p0: Point, p1: Point) {
    let ([x0, y0], [x1, y1]) = (p0, p1);
    if !(y0 - y1).is_finite() || (y0 - y1).abs() < f32::EPSILON {
        return;
    }
    let (dir, ax, ay, bx, by) = if y0 < y1 {
        (1.0f32, x0, y0, x1, y1)
    } else {
        (-1.0f32, x1, y1, x0, y0)
    };
    let dxdy = (bx - ax) / (by - ay);
    if !dxdy.is_finite() {
        return;
    }
    let mut x = ax;
    let y_start = if ay < 0.0 {
        x -= ay * dxdy;
        0
    } else {
        ay as usize
    };
    let y_end = (by.ceil().max(0.0) as usize).min(h);
    for y in y_start..y_end {
        let dy = ((y + 1) as f32).min(by) - (y as f32).max(ay);
        let xnext = x + dxdy * dy;
        scatter(a, y * stride, stride, x, xnext, dy * dir);
        x = xnext;
    }
}

/// Adds `v` at `col` of a row, clamped into the guard columns.
#[inline]
fn add(a: &mut [f32], base: usize, stride: usize, col: i32, v: f32) {
    let c = if col < 0 {
        0
    } else {
        (col as usize).min(stride - 1)
    };
    a[base + c] += v;
}

/// One scanline's share of an edge, split across the columns it spans.
fn scatter(a: &mut [f32], base: usize, stride: usize, x: f32, xnext: f32, d: f32) {
    let (lo, hi) = if x < xnext { (x, xnext) } else { (xnext, x) };
    let lo_floor = lo.floor();
    let lo_i = lo_floor as i32;
    let hi_ceil = hi.ceil();
    let hi_i = hi_ceil as i32;
    if hi_i <= lo_i + 1 {
        let xmf = 0.5 * (x + xnext) - lo_floor;
        add(a, base, stride, lo_i, d - d * xmf);
        add(a, base, stride, lo_i + 1, d * xmf);
        return;
    }
    let s = (hi - lo).recip();
    let lo_f = lo - lo_floor;
    let a0 = 0.5 * s * (1.0 - lo_f) * (1.0 - lo_f);
    let hi_f = hi - hi_ceil + 1.0;
    let am = 0.5 * s * hi_f * hi_f;
    add(a, base, stride, lo_i, d * a0);
    if hi_i == lo_i + 2 {
        add(a, base, stride, lo_i + 1, d * (1.0 - a0 - am));
    } else {
        let a1 = s * (1.5 - lo_f);
        add(a, base, stride, lo_i + 1, d * (a1 - a0));
        for xi in lo_i + 2..hi_i - 1 {
            add(a, base, stride, xi, d * s);
        }
        let a2 = a1 + (hi_i - lo_i - 3) as f32 * s;
        add(a, base, stride, hi_i - 1, d * (1.0 - a2 - am));
    }
    add(a, base, stride, hi_i, d * am);
}

#[cfg(test)]
mod tests;
