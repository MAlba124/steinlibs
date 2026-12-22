//! A TinyVG file to a PNG, for looking at what was authored.
//!
//! ```text
//! cargo run --release -p stein-tvg --example render -- icon.tvg out.png [WxH]
//! ```
//!
//! Without a size it draws at the document's own size. `--mask` writes the
//! coverage mask as grey instead of the colours.

use std::process::ExitCode;

use stein_tvg::{Doc, Raster, TvgError, decode};

#[derive(Debug)]
enum RenderError {
    Usage,
    Read(std::io::Error),
    Write(std::io::Error),
    Tvg(TvgError),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::Usage => write!(f, "usage: render IN.tvg OUT.png [WxH] [--mask]"),
            RenderError::Read(e) => write!(f, "read: {e}"),
            RenderError::Write(e) => write!(f, "write: {e}"),
            RenderError::Tvg(e) => write!(f, "tvg: {e}"),
        }
    }
}

impl From<TvgError> for RenderError {
    fn from(e: TvgError) -> Self {
        RenderError::Tvg(e)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("render: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), RenderError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mask = args.iter().any(|a| a == "--mask");
    let plain: Vec<&String> = args.iter().filter(|a| *a != "--mask").collect();
    let (Some(input), Some(output)) = (plain.first(), plain.get(1)) else {
        return Err(RenderError::Usage);
    };
    let bytes = std::fs::read(input).map_err(RenderError::Read)?;
    let mut doc = Doc::reserve(1 << 20)?;
    decode(&bytes, &mut doc)?;
    let size = match plain.get(2).and_then(|s| s.split_once('x')) {
        Some((w, h)) => [
            w.parse().map_err(|_| RenderError::Usage)?,
            h.parse().map_err(|_| RenderError::Usage)?,
        ],
        None => [doc.header.width, doc.header.height],
    };
    let [w, h] = [size[0] as usize, size[1] as usize];
    let mut raster = Raster::reserve(w * h, 1 << 22)?;
    let mut rgba = vec![0u8; w * h * 4];
    if mask {
        let mut m = vec![0u8; w * h];
        raster.mask(&doc, size, &mut m, w)?;
        for (px, a) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(&m) {
            px.copy_from_slice(&[*a, *a, *a, 255]);
        }
    } else {
        raster.rgba(&doc, size, &mut rgba, w * 4)?;
    }
    std::fs::write(output, png(&rgba, size[0], size[1])).map_err(RenderError::Write)
}

/// RGBA8 as a PNG with stored, uncompressed deflate blocks.
fn png(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w as usize * 4 + 1) * h as usize);
    for row in rgba.chunks_exact(w as usize * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(b) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        let n = b.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut s1, mut s2) = (1u32, 0u32);
    for b in &raw {
        s1 = (s1 + u32::from(*b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    z.extend_from_slice(&(s2 << 16 | s1).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = !0u32;
    for b in &out[start..] {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}
