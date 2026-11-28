//! Documents built in code, pushed straight into the tables.
//!
//! What a converter needs, an SVG through usvg into TinyVG at build time:
//! colours deduplicated into the table, then commands appended in paint
//! order, then [`Build::to_bytes`] or [`Build::encode`]. Nothing is
//! checked against the header's range until encoding, which rounds every
//! coordinate to the scale and refuses one that does not fit.
//!
//! ```
//! use stein_tvg::build::{Build, close, line};
//!
//! let mut b = Build::new(24, 24)?;
//! let accent = b.color([1.0, 0.5, 0.25, 1.0])?;
//! b.fill(accent, &[([4.0, 4.0], &[line(20.0, 4.0), line(12.0, 20.0), close()])])?;
//! let bytes = b.to_bytes()?;
//! assert_eq!(&bytes[..2], &[0x72, 0x56]);
//! # Ok::<(), stein_tvg::TvgError>(())
//! ```

use stein_arena::Grow;

use crate::TvgError;
use crate::doc::{Color, Command, Doc, Header, Kind, Node, Op, Point, Rect, Segment, Style};
use crate::encode;

/// One node of a path for [`Build::path`], made by [`line()`], [`hor`],
/// [`ver`], [`cubic`], [`quad`], [`circle`], [`ellipse`] or [`close`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathNode {
    op: Op,
    large: bool,
    sweep: bool,
    width: Option<f32>,
    v: [f32; 6],
}

const fn node(op: Op, vals: [f32; 6]) -> PathNode {
    PathNode {
        op,
        large: false,
        sweep: false,
        width: None,
        v: vals,
    }
}

/// A line to `x`, `y`.
pub const fn line(x: f32, y: f32) -> PathNode {
    node(Op::Line, [x, y, 0.0, 0.0, 0.0, 0.0])
}

/// A horizontal line to `x`.
pub const fn hor(x: f32) -> PathNode {
    node(Op::Horizontal, [x, 0.0, 0.0, 0.0, 0.0, 0.0])
}

/// A vertical line to `y`.
pub const fn ver(y: f32) -> PathNode {
    node(Op::Vertical, [y, 0.0, 0.0, 0.0, 0.0, 0.0])
}

/// A cubic Bezier through controls `c0`, `c1` to `end`.
pub const fn cubic(c0: Point, c1: Point, end: Point) -> PathNode {
    node(Op::Cubic, [c0[0], c0[1], c1[0], c1[1], end[0], end[1]])
}

/// A quadratic Bezier through control `c` to `end`.
pub const fn quad(c: Point, end: Point) -> PathNode {
    node(Op::Quadratic, [c[0], c[1], end[0], end[1], 0.0, 0.0])
}

/// A circular arc of `radius` to `to`, the SVG arc flags as `large` and `sweep`.
pub const fn circle(radius: f32, large: bool, sweep: bool, to: Point) -> PathNode {
    PathNode {
        large,
        sweep,
        ..node(Op::ArcCircle, [radius, to[0], to[1], 0.0, 0.0, 0.0])
    }
}

/// An elliptic arc of `radius` turned by `rotation` degrees to `to`.
pub const fn ellipse(
    radius: [f32; 2],
    rotation: f32,
    large: bool,
    sweep: bool,
    to: Point,
) -> PathNode {
    PathNode {
        large,
        sweep,
        ..node(
            Op::ArcEllipse,
            [radius[0], radius[1], rotation, to[0], to[1], 0.0],
        )
    }
}

/// Back to the segment's start.
pub const fn close() -> PathNode {
    node(Op::Close, [0.0; 6])
}

impl PathNode {
    /// The same node, with the line width changing to `width` from it on.
    pub const fn w(mut self, width: f32) -> PathNode {
        self.width = Some(width);
        self
    }
}

/// A [`Doc`] being built. The tables are public, so anything the methods do
/// not cover can be pushed directly.
pub struct Build {
    pub doc: Doc,
}

/// Colour 0, opaque black, which every [`Build`] starts with. Also the style
/// a command passes for the side it does not draw.
pub const BLACK: Style = Style::Flat(0);

/// Room every table reserves, in elements. Address space, committed as it fills.
const TABLE_ROOM: usize = 1 << 16;

impl Build {
    /// A `width` by `height` document at scale 4, sixteenth units in the
    /// default range, with colour 0 opaque black.
    pub fn new(width: u32, height: u32) -> Result<Build, TvgError> {
        Build::with_header(Header {
            scale: 4,
            width,
            height,
            ..Header::default()
        })
    }

    /// A document with `header`, with colour 0 opaque black.
    pub fn with_header(header: Header) -> Result<Build, TvgError> {
        let mut doc = Doc::reserve(TABLE_ROOM)?;
        doc.header = header;
        doc.colors.push([0.0, 0.0, 0.0, 1.0])?;
        Ok(Build { doc })
    }

    /// The index of `c` in the colour table, added if it is not there yet.
    pub fn color_index(&mut self, c: Color) -> Result<u32, TvgError> {
        if let Some(i) = self.doc.colors.iter().position(|have| *have == c) {
            return Ok(i as u32);
        }
        self.doc.colors.push(c)?;
        Ok(self.doc.colors.len() as u32 - 1)
    }

    /// A flat style of `c`.
    pub fn color(&mut self, c: Color) -> Result<Style, TvgError> {
        Ok(Style::Flat(self.color_index(c)?))
    }

    fn command(
        &mut self,
        kind: Kind,
        fill: Style,
        line: Style,
        line_width: f32,
        first: usize,
        count: usize,
    ) -> Result<(), TvgError> {
        let cmd = Command {
            kind,
            fill,
            line,
            line_width,
            first: first as u32,
            count: count as u32,
        };
        Ok(self.doc.commands.push(cmd)?)
    }

    /// FillPolygon, DrawLineLoop, DrawLineStrip or OutlineFillPolygon over `pts`.
    pub fn polygon(
        &mut self,
        kind: Kind,
        fill: Style,
        line: Style,
        line_width: f32,
        pts: &[Point],
    ) -> Result<(), TvgError> {
        let first = self.doc.points.len();
        self.doc.points.extend_from_slice(pts)?;
        self.command(kind, fill, line, line_width, first, pts.len())
    }

    /// DrawLines, one line per start and end pair.
    pub fn lines(
        &mut self,
        line: Style,
        line_width: f32,
        pairs: &[[Point; 2]],
    ) -> Result<(), TvgError> {
        let first = self.doc.points.len();
        for p in pairs {
            self.doc.points.extend_from_slice(p)?;
        }
        self.command(Kind::DrawLines, BLACK, line, line_width, first, pairs.len())
    }

    /// FillRects or OutlineFillRects, each rect x, y, width, height.
    pub fn rects(
        &mut self,
        kind: Kind,
        fill: Style,
        line: Style,
        line_width: f32,
        rects: &[Rect],
    ) -> Result<(), TvgError> {
        let first = self.doc.rects.len();
        self.doc.rects.extend_from_slice(rects)?;
        self.command(kind, fill, line, line_width, first, rects.len())
    }

    /// FillPath, DrawLinePath or OutlineFillPath over `segments`, each a
    /// start point and its nodes. Filled even-odd, as TinyVG fills.
    pub fn path(
        &mut self,
        kind: Kind,
        fill: Style,
        line: Style,
        line_width: f32,
        segments: &[(Point, &[PathNode])],
    ) -> Result<(), TvgError> {
        let first = self.doc.segments.len();
        for (start, nodes) in segments {
            let node_first = self.doc.nodes.len() as u32;
            for n in *nodes {
                let at = self.doc.values.len() as u32;
                self.doc.values.extend_from_slice(&n.v[..n.op.values()])?;
                let node = Node {
                    op: n.op,
                    large: n.large,
                    sweep: n.sweep,
                    width: n.width,
                    at,
                };
                self.doc.nodes.push(node)?;
            }
            let seg = Segment {
                start: *start,
                first: node_first,
                count: nodes.len() as u32,
            };
            self.doc.segments.push(seg)?;
        }
        self.command(kind, fill, line, line_width, first, segments.len())
    }

    /// A filled path.
    pub fn fill(
        &mut self,
        style: Style,
        segments: &[(Point, &[PathNode])],
    ) -> Result<(), TvgError> {
        self.path(Kind::FillPath, style, BLACK, 0.0, segments)
    }

    /// A stroked path, `width` wide with round caps and joins.
    pub fn stroke(
        &mut self,
        style: Style,
        width: f32,
        segments: &[(Point, &[PathNode])],
    ) -> Result<(), TvgError> {
        self.path(Kind::DrawLinePath, BLACK, style, width, segments)
    }

    /// Append the encoded document to `out`.
    pub fn encode(&self, out: &mut Grow<u8>) -> Result<(), TvgError> {
        encode(&self.doc, out)
    }

    /// The encoded document. Reserves address space for up to a mebibyte.
    pub fn to_bytes(&self) -> Result<Vec<u8>, TvgError> {
        let mut out = Grow::reserve(1 << 20)?;
        self.encode(&mut out)?;
        Ok(out.to_vec())
    }

    /// The document built so far.
    pub fn into_doc(self) -> Doc {
        self.doc
    }
}

#[cfg(test)]
impl Build {
    pub fn bytes(&self) -> Vec<u8> {
        self.to_bytes().expect("encodes")
    }

    /// Through the encoder and back, so every render test also exercises both.
    pub fn round_trip(&self) -> Doc {
        let mut doc = Doc::reserve(4096).expect("reserve");
        crate::decode(&self.bytes(), &mut doc).expect("decodes");
        doc
    }
}
