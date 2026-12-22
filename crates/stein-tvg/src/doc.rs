//! A TinyVG document as flat tables.
//!
//! Commands hold index ranges, never pointers, into the shared tables:
//!
//! ```text
//! FillPolygon, DrawLineLoop, DrawLineStrip, OutlineFillPolygon  points[first..first+count]
//! DrawLines                                                     points[first..first+2*count], start end pairs
//! FillRects, OutlineFillRects                                   rects[first..first+count]
//! FillPath, DrawLinePath, OutlineFillPath                       segments[first..first+count]
//! ```
//!
//! A segment owns `nodes[first..first+count]`, and a node's numbers sit at
//! `values[at..at+op.values()]` in file order.

use stein_arena::Grow;

use crate::TvgError;

pub type Point = [f32; 2];
/// Red, green, blue, alpha from 0 to 1, straight alpha. sRGB, or scRGB for
/// [`ColorEncoding::RgbaF32`], which may leave 0 to 1.
pub type Color = [f32; 4];
/// x, y, width, height.
pub type Rect = [f32; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorEncoding {
    Rgba8888 = 0,
    Rgb565 = 1,
    RgbaF32 = 2,
    Custom = 3,
}

/// Bits per coordinate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Default = 0,
    Reduced = 1,
    Enhanced = 2,
}

impl Range {
    pub fn bits(self) -> u32 {
        match self {
            Range::Reduced => 8,
            Range::Default => 16,
            Range::Enhanced => 32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Fraction bits of a coordinate, 0 to 15.
    pub scale: u8,
    pub encoding: ColorEncoding,
    pub range: Range,
    /// In display units, 1/96 inch.
    pub width: u32,
    pub height: u32,
}

impl Default for Header {
    fn default() -> Self {
        Header {
            scale: 0,
            encoding: ColorEncoding::Rgba8888,
            range: Range::Default,
            width: 0,
            height: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gradient {
    pub from: Point,
    pub to: Point,
    pub colors: [u32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Style {
    Flat(u32),
    Linear(Gradient),
    Radial(Gradient),
}

impl Style {
    pub(crate) fn kind(&self) -> u8 {
        match self {
            Style::Flat(_) => 0,
            Style::Linear(_) => 1,
            Style::Radial(_) => 2,
        }
    }
}

/// Command index as in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    FillPolygon = 1,
    FillRects = 2,
    FillPath = 3,
    DrawLines = 4,
    DrawLineLoop = 5,
    DrawLineStrip = 6,
    DrawLinePath = 7,
    OutlineFillPolygon = 8,
    OutlineFillRects = 9,
    OutlineFillPath = 10,
}

impl Kind {
    pub fn from_index(index: u8) -> Option<Kind> {
        Some(match index {
            1 => Kind::FillPolygon,
            2 => Kind::FillRects,
            3 => Kind::FillPath,
            4 => Kind::DrawLines,
            5 => Kind::DrawLineLoop,
            6 => Kind::DrawLineStrip,
            7 => Kind::DrawLinePath,
            8 => Kind::OutlineFillPolygon,
            9 => Kind::OutlineFillRects,
            10 => Kind::OutlineFillPath,
            _ => return None,
        })
    }

    pub fn fills(self) -> bool {
        !matches!(
            self,
            Kind::DrawLines | Kind::DrawLineLoop | Kind::DrawLineStrip | Kind::DrawLinePath
        )
    }

    pub fn strokes(self) -> bool {
        !matches!(self, Kind::FillPolygon | Kind::FillRects | Kind::FillPath)
    }

    pub fn outline(self) -> bool {
        self.fills() && self.strokes()
    }
}

/// One draw command. `fill` is used when [`Kind::fills`], `line` and
/// `line_width` when [`Kind::strokes`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Command {
    pub kind: Kind,
    pub fill: Style,
    pub line: Style,
    pub line_width: f32,
    pub first: u32,
    pub count: u32,
}

/// Path instruction as in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Line = 0,
    Horizontal = 1,
    Vertical = 2,
    Cubic = 3,
    ArcCircle = 4,
    ArcEllipse = 5,
    Close = 6,
    Quadratic = 7,
}

impl Op {
    pub fn from_index(index: u8) -> Op {
        match index & 7 {
            0 => Op::Line,
            1 => Op::Horizontal,
            2 => Op::Vertical,
            3 => Op::Cubic,
            4 => Op::ArcCircle,
            5 => Op::ArcEllipse,
            6 => Op::Close,
            _ => Op::Quadratic,
        }
    }

    /// Numbers the node keeps in `values`. Circle: radius x y. Ellipse:
    /// radius_x radius_y rotation x y. Cubic: c0 c1 end. Quadratic: c end.
    pub fn values(self) -> usize {
        match self {
            Op::Close => 0,
            Op::Horizontal | Op::Vertical => 1,
            Op::Line => 2,
            Op::ArcCircle => 3,
            Op::Quadratic => 4,
            Op::ArcEllipse => 5,
            Op::Cubic => 6,
        }
    }

    pub(crate) fn arc(self) -> bool {
        matches!(self, Op::ArcCircle | Op::ArcEllipse)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Node {
    pub op: Op,
    /// Arcs only.
    pub large: bool,
    pub sweep: bool,
    /// A new line width from this node on.
    pub width: Option<f32>,
    pub at: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub start: Point,
    pub first: u32,
    pub count: u32,
}

pub struct Doc {
    pub header: Header,
    pub colors: Grow<Color>,
    pub commands: Grow<Command>,
    pub points: Grow<Point>,
    pub rects: Grow<Rect>,
    pub segments: Grow<Segment>,
    pub nodes: Grow<Node>,
    pub values: Grow<f32>,
}

impl Doc {
    /// Every table reserves room for `cap` elements, values for six times
    /// that. Address space only, committed as it fills.
    pub fn reserve(cap: usize) -> Result<Doc, TvgError> {
        Ok(Doc {
            header: Header::default(),
            colors: Grow::reserve(cap)?,
            commands: Grow::reserve(cap)?,
            points: Grow::reserve(cap)?,
            rects: Grow::reserve(cap)?,
            segments: Grow::reserve(cap)?,
            nodes: Grow::reserve(cap)?,
            values: Grow::reserve(cap.saturating_mul(6))?,
        })
    }

    pub fn clear(&mut self) {
        self.header = Header::default();
        self.colors.clear();
        self.commands.clear();
        self.points.clear();
        self.rects.clear();
        self.segments.clear();
        self.nodes.clear();
        self.values.clear();
    }

    /// The numbers of `node`, or an error when it points past `values`.
    pub fn node_values(&self, node: &Node) -> Result<&[f32], TvgError> {
        let at = node.at as usize;
        self.values
            .get(at..at + node.op.values())
            .ok_or(TvgError::BadIndex)
    }

    /// The `first..first+count` range of a table with `len` elements.
    pub(crate) fn range(
        first: u32,
        count: u32,
        len: usize,
    ) -> Result<core::ops::Range<usize>, TvgError> {
        let lo = first as usize;
        let hi = lo + count as usize;
        if hi > len {
            Err(TvgError::BadIndex)
        } else {
            Ok(lo..hi)
        }
    }
}
