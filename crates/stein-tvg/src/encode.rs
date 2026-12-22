//! A [`Doc`] into bytes, the inverse of [`crate::decode()`]. Coordinates are
//! rounded to the header's scale and must fit its range.

use stein_arena::Grow;

use crate::TvgError;
use crate::decode::MAGIC;
use crate::doc::{ColorEncoding, Command, Doc, Header, Kind, Point, Range, Style};

/// Appends the encoded `doc` to `out`.
pub fn encode(doc: &Doc, out: &mut Grow<u8>) -> Result<(), TvgError> {
    let mut wr = Writer {
        out,
        header: doc.header,
    };
    header(&mut wr)?;
    wr.varuint(table_len(doc.colors.len())?)?;
    for c in doc.colors.iter() {
        color(&mut wr, *c)?;
    }
    for cmd in doc.commands.iter() {
        command(&mut wr, doc, cmd)?;
    }
    wr.out.push(0)?;
    Ok(())
}

struct Writer<'a> {
    out: &'a mut Grow<u8>,
    header: Header,
}

impl Writer<'_> {
    fn bytes(&mut self, b: &[u8]) -> Result<(), TvgError> {
        Ok(self.out.extend_from_slice(b)?)
    }

    fn varuint(&mut self, mut v: u32) -> Result<(), TvgError> {
        while v >= 0x80 {
            self.out.push(0x80 | (v & 0x7f) as u8)?;
            v >>= 7;
        }
        Ok(self.out.push(v as u8)?)
    }

    fn count(&mut self, n: usize) -> Result<(), TvgError> {
        let v = n.checked_sub(1).ok_or(TvgError::TooMany { count: 0 })?;
        self.varuint(table_len(v)?)
    }

    fn unit(&mut self, value: f32) -> Result<(), TvgError> {
        let scaled = (f64::from(value) * f64::from(1u32 << self.header.scale)).round();
        let half = (1i64 << (self.header.range.bits() - 1)) as f64;
        if !(scaled >= -half && scaled < half) {
            return Err(TvgError::OutOfRange { value });
        }
        let raw = scaled as i32;
        match self.header.range {
            Range::Reduced => self.bytes(&(raw as i8).to_le_bytes()),
            Range::Default => self.bytes(&(raw as i16).to_le_bytes()),
            Range::Enhanced => self.bytes(&raw.to_le_bytes()),
        }
    }

    fn point(&mut self, p: Point) -> Result<(), TvgError> {
        self.unit(p[0])?;
        self.unit(p[1])
    }
}

fn table_len(n: usize) -> Result<u32, TvgError> {
    u32::try_from(n).map_err(|_| TvgError::TooMany { count: n })
}

fn header(wr: &mut Writer) -> Result<(), TvgError> {
    let h = wr.header;
    if h.encoding == ColorEncoding::Custom {
        return Err(TvgError::CustomColors);
    }
    wr.bytes(&MAGIC)?;
    wr.bytes(&[
        1,
        (h.scale & 0x0f) | (h.encoding as u8) << 4 | (h.range as u8) << 6,
    ])?;
    let max = 1u64 << h.range.bits();
    for side in [h.width, h.height] {
        let v = u64::from(side);
        if v == 0 || v > max || (h.range == Range::Enhanced && v == max) {
            return Err(TvgError::OutOfRange { value: side as f32 });
        }
        // The largest size is written as zero.
        let raw = if v == max { 0 } else { v };
        match h.range {
            Range::Reduced => wr.bytes(&[raw as u8])?,
            Range::Default => wr.bytes(&(raw as u16).to_le_bytes())?,
            Range::Enhanced => wr.bytes(&(raw as u32).to_le_bytes())?,
        }
    }
    Ok(())
}

fn color(wr: &mut Writer, c: [f32; 4]) -> Result<(), TvgError> {
    let q = |v: f32, max: f32| (v.clamp(0.0, 1.0) * max).round() as u16;
    match wr.header.encoding {
        ColorEncoding::Rgba8888 => wr.bytes(&c.map(|v| q(v, 255.0) as u8)),
        ColorEncoding::Rgb565 => {
            let v = q(c[0], 31.0) | q(c[1], 63.0) << 5 | q(c[2], 31.0) << 11;
            wr.bytes(&v.to_le_bytes())
        }
        ColorEncoding::RgbaF32 => c.iter().try_for_each(|v| wr.bytes(&v.to_le_bytes())),
        ColorEncoding::Custom => Err(TvgError::CustomColors),
    }
}

fn style(wr: &mut Writer, s: &Style) -> Result<(), TvgError> {
    match s {
        Style::Flat(i) => wr.varuint(*i),
        Style::Linear(g) | Style::Radial(g) => {
            wr.point(g.from)?;
            wr.point(g.to)?;
            wr.varuint(g.colors[0])?;
            wr.varuint(g.colors[1])
        }
    }
}

fn command(wr: &mut Writer, doc: &Doc, cmd: &Command) -> Result<(), TvgError> {
    let kind = cmd.kind;
    let primary = if kind.fills() { &cmd.fill } else { &cmd.line };
    wr.out.push(kind as u8 | primary.kind() << 6)?;
    let count = cmd.count as usize;
    if kind.outline() {
        if count == 0 || count > 64 {
            return Err(TvgError::TooMany { count });
        }
        wr.out.push((count - 1) as u8 | cmd.line.kind() << 6)?;
        style(wr, &cmd.fill)?;
        style(wr, &cmd.line)?;
        wr.unit(cmd.line_width)?;
    } else {
        wr.count(count)?;
        style(wr, primary)?;
        if kind.strokes() {
            wr.unit(cmd.line_width)?;
        }
    }
    body(wr, doc, cmd)
}

fn body(wr: &mut Writer, doc: &Doc, cmd: &Command) -> Result<(), TvgError> {
    match cmd.kind {
        Kind::FillRects | Kind::OutlineFillRects => {
            for r in &doc.rects[Doc::range(cmd.first, cmd.count, doc.rects.len())?] {
                r.iter().try_for_each(|v| wr.unit(*v))?;
            }
            Ok(())
        }
        Kind::FillPath | Kind::DrawLinePath | Kind::OutlineFillPath => path(wr, doc, cmd),
        kind => {
            let n = if kind == Kind::DrawLines {
                cmd.count.saturating_mul(2)
            } else {
                cmd.count
            };
            for p in &doc.points[Doc::range(cmd.first, n, doc.points.len())?] {
                wr.point(*p)?;
            }
            Ok(())
        }
    }
}

fn path(wr: &mut Writer, doc: &Doc, cmd: &Command) -> Result<(), TvgError> {
    let segments = &doc.segments[Doc::range(cmd.first, cmd.count, doc.segments.len())?];
    for seg in segments {
        wr.count(seg.count as usize)?;
    }
    for seg in segments {
        wr.point(seg.start)?;
        for node in &doc.nodes[Doc::range(seg.first, seg.count, doc.nodes.len())?] {
            wr.out
                .push(node.op as u8 | u8::from(node.width.is_some()) << 4)?;
            if let Some(w) = node.width {
                wr.unit(w)?;
            }
            if node.op.arc() {
                wr.out
                    .push(u8::from(node.large) | u8::from(node.sweep) << 1)?;
            }
            for v in doc.node_values(node)? {
                wr.unit(*v)?;
            }
        }
    }
    Ok(())
}
