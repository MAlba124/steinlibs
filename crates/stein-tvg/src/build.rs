//! Documents for tests, pushed straight into the tables.

use stein_arena::Grow;

use crate::doc::{Color, Command, Doc, Header, Kind, Node, Op, Point, Rect, Segment, Style};
use crate::{decode, encode};

/// One path node for [`Build::path`].
#[derive(Clone, Copy, Debug)]
pub struct Nd {
    op: Op,
    large: bool,
    sweep: bool,
    width: Option<f32>,
    v: [f32; 6],
}

fn nd(op: Op, vals: &[f32]) -> Nd {
    let mut v = [0.0; 6];
    v[..vals.len()].copy_from_slice(vals);
    Nd { op, large: false, sweep: false, width: None, v }
}

pub fn line(x: f32, y: f32) -> Nd {
    nd(Op::Line, &[x, y])
}
pub fn hor(x: f32) -> Nd {
    nd(Op::Horizontal, &[x])
}
pub fn ver(y: f32) -> Nd {
    nd(Op::Vertical, &[y])
}
pub fn cubic(c0: Point, c1: Point, end: Point) -> Nd {
    nd(Op::Cubic, &[c0[0], c0[1], c1[0], c1[1], end[0], end[1]])
}
pub fn quad(c: Point, end: Point) -> Nd {
    nd(Op::Quadratic, &[c[0], c[1], end[0], end[1]])
}
pub fn circle(radius: f32, large: bool, sweep: bool, to: Point) -> Nd {
    Nd { large, sweep, ..nd(Op::ArcCircle, &[radius, to[0], to[1]]) }
}
pub fn ellipse(radius: [f32; 2], rotation: f32, large: bool, sweep: bool, to: Point) -> Nd {
    Nd { large, sweep, ..nd(Op::ArcEllipse, &[radius[0], radius[1], rotation, to[0], to[1]]) }
}
pub fn close() -> Nd {
    nd(Op::Close, &[])
}

impl Nd {
    pub fn w(self, width: f32) -> Nd {
        Nd { width: Some(width), ..self }
    }
}

pub struct Build {
    pub doc: Doc,
}

pub const BLACK: Style = Style::Flat(0);

impl Build {
    /// A `width` by `height` document at scale 4, default range, colour 0 opaque black.
    pub fn new(width: u32, height: u32) -> Build {
        let mut doc = Doc::reserve(4096).expect("reserve");
        doc.header = Header { scale: 4, width, height, ..Header::default() };
        doc.colors.push([0.0, 0.0, 0.0, 1.0]).expect("room");
        Build { doc }
    }

    pub fn color(&mut self, c: Color) -> Style {
        self.doc.colors.push(c).expect("room");
        Style::Flat(self.doc.colors.len() as u32 - 1)
    }

    fn command(&mut self, kind: Kind, fill: Style, line: Style, line_width: f32, first: usize, count: usize) {
        let cmd = Command { kind, fill, line, line_width, first: first as u32, count: count as u32 };
        self.doc.commands.push(cmd).expect("room");
    }

    /// FillPolygon, DrawLineLoop, DrawLineStrip or OutlineFillPolygon.
    pub fn polygon(&mut self, kind: Kind, fill: Style, line: Style, line_width: f32, pts: &[Point]) {
        let first = self.doc.points.len();
        self.doc.points.extend_from_slice(pts).expect("room");
        self.command(kind, fill, line, line_width, first, pts.len());
    }

    pub fn lines(&mut self, line: Style, line_width: f32, pairs: &[[Point; 2]]) {
        let first = self.doc.points.len();
        for p in pairs {
            self.doc.points.extend_from_slice(p).expect("room");
        }
        self.command(Kind::DrawLines, BLACK, line, line_width, first, pairs.len());
    }

    pub fn rects(&mut self, kind: Kind, fill: Style, line: Style, line_width: f32, rects: &[Rect]) {
        let first = self.doc.rects.len();
        self.doc.rects.extend_from_slice(rects).expect("room");
        self.command(kind, fill, line, line_width, first, rects.len());
    }

    /// FillPath, DrawLinePath or OutlineFillPath over `segments`.
    pub fn path(&mut self, kind: Kind, fill: Style, line: Style, line_width: f32, segments: &[(Point, &[Nd])]) {
        let first = self.doc.segments.len();
        for (start, nodes) in segments {
            let node_first = self.doc.nodes.len() as u32;
            for n in *nodes {
                let at = self.doc.values.len() as u32;
                self.doc.values.extend_from_slice(&n.v[..n.op.values()]).expect("room");
                let node = Node { op: n.op, large: n.large, sweep: n.sweep, width: n.width, at };
                self.doc.nodes.push(node).expect("room");
            }
            let seg = Segment { start: *start, first: node_first, count: nodes.len() as u32 };
            self.doc.segments.push(seg).expect("room");
        }
        self.command(kind, fill, line, line_width, first, segments.len());
    }

    pub fn fill(&mut self, style: Style, segments: &[(Point, &[Nd])]) {
        self.path(Kind::FillPath, style, BLACK, 0.0, segments);
    }

    pub fn stroke(&mut self, style: Style, width: f32, segments: &[(Point, &[Nd])]) {
        self.path(Kind::DrawLinePath, BLACK, style, width, segments);
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut out = Grow::reserve(1 << 20).expect("reserve");
        encode(&self.doc, &mut out).expect("encodes");
        out.to_vec()
    }

    /// Through the encoder and back, so every render test also exercises both.
    pub fn round_trip(&self) -> Doc {
        let mut doc = Doc::reserve(4096).expect("reserve");
        decode(&self.bytes(), &mut doc).expect("decodes");
        doc
    }
}
