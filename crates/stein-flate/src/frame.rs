//! The gzip and zlib containers, written.
//!
//! The other half of [`crate::wrap`]. A container is a header before the
//! DEFLATE stream and a checksum of the plain bytes after it, so framing
//! is a few bytes of state beside the encoder and not part of it:
//!
//! ```text
//!  head --> body, the encoder's calls passed through --> tail --> done
//! ```
//!
//! [`Frame`] is that state. It is small and belongs to one stream, while
//! the [`Deflater`] it drives is large and can go back to a pool when the
//! stream is done.
//!
//! The gzip header carries no name and no time, so the same input gives
//! the same bytes.

use crate::deflate::{Deflater, Flush, Level, Taken};
use crate::inflate::Step;
use crate::wrap::{ADLER32_INIT, CRC32_INIT, Format, GZIP_TRAILER, ZLIB_TRAILER, adler32, crc32};

/// Magic, CM, FLG, MTIME, XFL and OS, with no optional field.
pub const GZIP_HEADER: usize = 10;
/// CMF and FLG.
pub const ZLIB_HEADER: usize = 2;

/// The only compression method either container defines, RFC 1952 2.3.1.
const DEFLATE: u8 = 8;
/// OS 255, unknown. The output should not say what machine made it.
const OS_UNKNOWN: u8 = 255;

/// A gzip header, RFC 1952 2.3.1. No flags, MTIME zero for no time
/// stamp, and XFL saying which end of the levels was used, if either.
pub const fn gzip_head(level: Level) -> [u8; GZIP_HEADER] {
    let xfl = match level {
        Level::Fastest => 4,
        Level::High => 2,
        _ => 0,
    };
    [0x1f, 0x8b, DEFLATE, 0, 0, 0, 0, 0, xfl, OS_UNKNOWN]
}

/// A gzip trailer, the CRC-32 of the plain bytes and their count modulo
/// 2^32, both little endian.
pub const fn gzip_tail(crc: u32, size: u32) -> [u8; GZIP_TRAILER] {
    let (c, s) = (crc.to_le_bytes(), size.to_le_bytes());
    [c[0], c[1], c[2], c[3], s[0], s[1], s[2], s[3]]
}

/// A zlib header, RFC 1950 2.2, for a window of `window` bytes, a power
/// of two from 256 to 32 KiB. CINFO is its logarithm less eight, FLEVEL
/// the level, and FCHECK makes the two bytes a multiple of 31.
pub const fn zlib_head(window: usize, level: Level) -> [u8; ZLIB_HEADER] {
    let cinfo = (window.trailing_zeros() as u8).saturating_sub(8) & 7;
    let cmf = DEFLATE | (cinfo << 4);
    let flg = (level as u8) << 6;
    let rem = (((cmf as u16) << 8) | flg as u16) % 31;
    let fcheck = ((31 - rem) % 31) as u8;
    [cmf, flg | fcheck]
}

/// A zlib trailer, the Adler-32 of the plain bytes, big endian.
pub const fn zlib_tail(adler: u32) -> [u8; ZLIB_TRAILER] {
    adler.to_be_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Head,
    Body,
    Tail,
    Done,
}

/// The container around one stream.
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    format: Format,
    part: Part,
    /// The checksum of the plain bytes so far.
    check: u32,
    /// Their count, modulo 2^32.
    size: u32,
    /// The header or the trailer on its way out.
    buf: [u8; GZIP_HEADER],
    len: u8,
    sent: u8,
}

impl Frame {
    pub const fn new(format: Format) -> Frame {
        Frame {
            format,
            part: Part::Head,
            check: match format {
                Format::Zlib => ADLER32_INIT,
                _ => CRC32_INIT,
            },
            size: 0,
            buf: [0; GZIP_HEADER],
            len: 0,
            sent: 0,
        }
    }

    /// Bytes a container adds around the DEFLATE stream.
    pub const fn overhead(format: Format) -> usize {
        match format {
            Format::Raw => 0,
            Format::Zlib => ZLIB_HEADER + ZLIB_TRAILER,
            Format::Gzip => GZIP_HEADER + GZIP_TRAILER,
        }
    }

    /// [`Deflater::deflate`] with the container around it. The same
    /// encoder has to be passed for the whole stream, freshly made or
    /// reset.
    pub fn deflate<const W: usize, const H: usize, const C: usize, const S: usize>(
        &mut self,
        d: &mut Deflater<W, H, C, S>,
        input: &[u8],
        out: &mut [u8],
        flush: Flush,
    ) -> Taken {
        let mut t = Taken {
            read: 0,
            written: 0,
            step: Step::OutputFull,
        };
        if self.part == Part::Head {
            self.head(d);
        }
        if !self.send(out, &mut t.written) {
            return t;
        }
        if self.part == Part::Body {
            self.body(d, input, out, flush, &mut t);
        }
        if self.part == Part::Body || !self.send(out, &mut t.written) {
            return t;
        }
        self.part = Part::Done;
        t.step = Step::Done;
        t
    }

    fn load(&mut self, bytes: &[u8], next: Part) {
        self.buf[..bytes.len()].copy_from_slice(bytes);
        self.len = bytes.len() as u8;
        self.sent = 0;
        self.part = next;
    }

    fn head<const W: usize, const H: usize, const C: usize, const S: usize>(
        &mut self,
        d: &Deflater<W, H, C, S>,
    ) {
        match self.format {
            Format::Raw => self.load(&[], Part::Body),
            Format::Zlib => self.load(&zlib_head(W / 2, d.level()), Part::Body),
            Format::Gzip => self.load(&gzip_head(d.level()), Part::Body),
        }
    }

    /// Write what is left of the header or trailer. True once it is out.
    fn send(&mut self, out: &mut [u8], at: &mut usize) -> bool {
        let rest = &self.buf[usize::from(self.sent)..usize::from(self.len)];
        let n = rest.len().min(out.len().saturating_sub(*at));
        if let Some(dst) = out.get_mut(*at..*at + n) {
            dst.copy_from_slice(&rest[..n]);
        }
        *at += n;
        self.sent += n as u8;
        self.sent == self.len
    }

    fn body<const W: usize, const H: usize, const C: usize, const S: usize>(
        &mut self,
        d: &mut Deflater<W, H, C, S>,
        input: &[u8],
        out: &mut [u8],
        flush: Flush,
        t: &mut Taken,
    ) {
        let room = out.get_mut(t.written..).unwrap_or(&mut []);
        let got = d.deflate(input, room, flush);
        let taken = input.get(..got.read).unwrap_or(&[]);
        self.check = match self.format {
            Format::Raw => 0,
            Format::Zlib => adler32(self.check, taken),
            Format::Gzip => crc32(self.check, taken),
        };
        self.size = self.size.wrapping_add(got.read as u32);
        t.read = got.read;
        t.written += got.written;
        t.step = got.step;
        if got.step != Step::Done {
            return;
        }
        t.step = Step::OutputFull;
        match self.format {
            Format::Raw => self.load(&[], Part::Tail),
            Format::Zlib => self.load(&zlib_tail(self.check), Part::Tail),
            Format::Gzip => self.load(&gzip_tail(self.check, self.size), Part::Tail),
        }
    }
}

#[cfg(test)]
mod tests;
