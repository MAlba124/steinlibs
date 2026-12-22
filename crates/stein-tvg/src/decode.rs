//! Bytes into a [`Doc`]. Every read is bounds checked, so any input either
//! decodes or fails with the byte it failed at, and never panics.

use crate::TvgError;
use crate::doc::{
    ColorEncoding, Command, Doc, Gradient, Header, Kind, Node, Op, Point, Range, Segment, Style,
};

pub const MAGIC: [u8; 2] = [0x72, 0x56];

/// Clears `doc` and fills it from `bytes`. Bytes after the end of document
/// command are not part of the image and are left alone.
pub fn decode(bytes: &[u8], doc: &mut Doc) -> Result<(), TvgError> {
    doc.clear();
    let mut rd = Reader {
        bytes,
        at: 0,
        header: Header::default(),
    };
    rd.header = header(&mut rd)?;
    doc.header = rd.header;
    colors(&mut rd, doc)?;
    while let Some(cmd) = command(&mut rd, doc)? {
        doc.commands.push(cmd)?;
    }
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    header: Header,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, TvgError> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or(TvgError::Truncated { at: self.at })?;
        self.at += 1;
        Ok(b)
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], TvgError> {
        let src = self
            .bytes
            .get(self.at..self.at + N)
            .ok_or(TvgError::Truncated { at: self.at })?;
        let mut out = [0u8; N];
        out.copy_from_slice(src);
        self.at += N;
        Ok(out)
    }

    fn varuint(&mut self) -> Result<u32, TvgError> {
        let start = self.at;
        let mut out = 0u32;
        for i in 0..5 {
            let b = self.byte()?;
            if i == 4 && b & 0xf0 != 0 {
                return Err(TvgError::BadVarUInt { at: start });
            }
            out |= u32::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err(TvgError::BadVarUInt { at: start })
    }

    /// A count stored as value minus one.
    fn count(&mut self) -> Result<usize, TvgError> {
        Ok(self.varuint()? as usize + 1)
    }

    fn unit(&mut self) -> Result<f32, TvgError> {
        let raw = match self.header.range {
            Range::Reduced => i32::from(i8::from_le_bytes(self.take()?)),
            Range::Default => i32::from(i16::from_le_bytes(self.take()?)),
            Range::Enhanced => i32::from_le_bytes(self.take()?),
        };
        Ok(raw as f32 / (1u32 << self.header.scale) as f32)
    }

    fn point(&mut self) -> Result<Point, TvgError> {
        Ok([self.unit()?, self.unit()?])
    }
}

fn header(rd: &mut Reader) -> Result<Header, TvgError> {
    if rd.take::<2>().map_err(|_| TvgError::BadMagic)? != MAGIC {
        return Err(TvgError::BadMagic);
    }
    let version = rd.byte()?;
    if version != 1 {
        return Err(TvgError::BadVersion(version));
    }
    let flags = rd.byte()?;
    let encoding = match (flags >> 4) & 3 {
        0 => ColorEncoding::Rgba8888,
        1 => ColorEncoding::Rgb565,
        2 => ColorEncoding::RgbaF32,
        _ => ColorEncoding::Custom,
    };
    let range = match flags >> 6 {
        0 => Range::Default,
        1 => Range::Reduced,
        2 => Range::Enhanced,
        _ => return Err(TvgError::BadRange),
    };
    let mut size = [0u32; 2];
    for side in &mut size {
        let raw = match range {
            Range::Reduced => u32::from(rd.byte()?),
            Range::Default => u32::from(u16::from_le_bytes(rd.take()?)),
            Range::Enhanced => u32::from_le_bytes(rd.take()?),
        };
        // Zero is the largest size the field could not otherwise hold.
        *side = match (raw, range) {
            (0, Range::Enhanced) => return Err(TvgError::SizeOverflow),
            (0, _) => 1 << range.bits(),
            (v, _) => v,
        };
    }
    Ok(Header {
        scale: flags & 0x0f,
        encoding,
        range,
        width: size[0],
        height: size[1],
    })
}

fn colors(rd: &mut Reader, doc: &mut Doc) -> Result<(), TvgError> {
    let n = rd.varuint()?;
    for _ in 0..n {
        let c = match rd.header.encoding {
            ColorEncoding::Rgba8888 => rd.take::<4>()?.map(|v| f32::from(v) / 255.0),
            ColorEncoding::Rgb565 => {
                let v = u16::from_le_bytes(rd.take()?);
                let r = f32::from(v & 0x1f) / 31.0;
                let g = f32::from((v >> 5) & 0x3f) / 63.0;
                let b = f32::from(v >> 11) / 31.0;
                [r, g, b, 1.0]
            }
            ColorEncoding::RgbaF32 => {
                let mut c = [0.0; 4];
                for v in &mut c {
                    *v = f32::from_le_bytes(rd.take()?);
                }
                c
            }
            ColorEncoding::Custom => return Err(TvgError::CustomColors),
        };
        doc.colors.push(c)?;
    }
    Ok(())
}

fn style(rd: &mut Reader, doc: &Doc, kind: u8) -> Result<Style, TvgError> {
    let at = rd.at;
    let index = |rd: &mut Reader| -> Result<u32, TvgError> {
        let at = rd.at;
        let i = rd.varuint()?;
        if i as usize >= doc.colors.len() {
            return Err(TvgError::BadColorIndex { at, index: i });
        }
        Ok(i)
    };
    match kind {
        0 => Ok(Style::Flat(index(rd)?)),
        1 | 2 => {
            let from = rd.point()?;
            let to = rd.point()?;
            let colors = [index(rd)?, index(rd)?];
            let g = Gradient { from, to, colors };
            Ok(if kind == 1 {
                Style::Linear(g)
            } else {
                Style::Radial(g)
            })
        }
        _ => Err(TvgError::BadStyle { at }),
    }
}

fn table_index(len: usize) -> Result<u32, TvgError> {
    u32::try_from(len).map_err(|_| TvgError::TooMany { count: len })
}

fn command(rd: &mut Reader, doc: &mut Doc) -> Result<Option<Command>, TvgError> {
    let at = rd.at;
    let byte = rd.byte()?;
    if byte & 0x3f == 0 {
        return Ok(None);
    }
    let kind = Kind::from_index(byte & 0x3f).ok_or(TvgError::BadCommand { at, byte })?;
    let primary = byte >> 6;
    let mut cmd = Command {
        kind,
        fill: Style::Flat(0),
        line: Style::Flat(0),
        line_width: 0.0,
        first: 0,
        count: 0,
    };
    let count = if kind.outline() {
        let packed = rd.byte()?;
        cmd.fill = style(rd, doc, primary)?;
        cmd.line = style(rd, doc, packed >> 6)?;
        cmd.line_width = rd.unit()?;
        usize::from(packed & 0x3f) + 1
    } else {
        let count = rd.count()?;
        if kind.fills() {
            cmd.fill = style(rd, doc, primary)?;
        } else {
            cmd.line = style(rd, doc, primary)?;
            cmd.line_width = rd.unit()?;
        }
        count
    };
    cmd.count = table_index(count)?;
    cmd.first = body(rd, doc, kind, count)?;
    Ok(Some(cmd))
}

/// The command's elements into their table. Returns where they start.
fn body(rd: &mut Reader, doc: &mut Doc, kind: Kind, count: usize) -> Result<u32, TvgError> {
    match kind {
        Kind::FillRects | Kind::OutlineFillRects => {
            let first = table_index(doc.rects.len())?;
            for _ in 0..count {
                let at = rd.at;
                let r = [rd.unit()?, rd.unit()?, rd.unit()?, rd.unit()?];
                if r[2] <= 0.0 || r[3] <= 0.0 {
                    return Err(TvgError::BadRect { at });
                }
                doc.rects.push(r)?;
            }
            Ok(first)
        }
        Kind::FillPath | Kind::DrawLinePath | Kind::OutlineFillPath => path(rd, doc, count),
        _ => {
            let first = table_index(doc.points.len())?;
            let points = if kind == Kind::DrawLines {
                count * 2
            } else {
                count
            };
            for _ in 0..points {
                let p = rd.point()?;
                doc.points.push(p)?;
            }
            Ok(first)
        }
    }
}

/// All segment lengths come first, then each segment's start and nodes.
fn path(rd: &mut Reader, doc: &mut Doc, segments: usize) -> Result<u32, TvgError> {
    let first = table_index(doc.segments.len())?;
    for _ in 0..segments {
        let count = table_index(rd.count()?)?;
        doc.segments.push(Segment {
            start: [0.0, 0.0],
            first: 0,
            count,
        })?;
    }
    for i in first as usize..first as usize + segments {
        let start = rd.point()?;
        let node_first = table_index(doc.nodes.len())?;
        let count = doc.segments[i].count;
        for _ in 0..count {
            let n = node(rd, doc)?;
            doc.nodes.push(n)?;
        }
        doc.segments[i].start = start;
        doc.segments[i].first = node_first;
    }
    Ok(first)
}

fn node(rd: &mut Reader, doc: &mut Doc) -> Result<Node, TvgError> {
    let tag = rd.byte()?;
    let op = Op::from_index(tag);
    let width = if tag & 0x10 != 0 {
        Some(rd.unit()?)
    } else {
        None
    };
    let flags = if op.arc() { rd.byte()? } else { 0 };
    let at = table_index(doc.values.len())?;
    for _ in 0..op.values() {
        let v = rd.unit()?;
        doc.values.push(v)?;
    }
    Ok(Node {
        op,
        large: flags & 1 != 0,
        sweep: flags & 2 != 0,
        width,
        at,
    })
}

#[cfg(test)]
mod tests;
