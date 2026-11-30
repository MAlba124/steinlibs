//! DEFLATE both ways, and the two containers that wrap it.
//!
//! No allocation in either direction, and the caller owns every byte of
//! storage.
//!
//! # Decoding
//!
//! The caller supplies the output buffer, and that buffer *is*
//! the history window: a back reference reaches into bytes already produced,
//! so the whole output has to stay put while decoding continues. That is what
//! removes the separate 32 KiB window every other decoder carries, and it is
//! why the output buffer cannot be a rolling one.
//!
//! The cost of that choice is that the caller has to know how big the result
//! will be, or cap it. For the case this exists for, an HTTP body, both are
//! true: there is a `Content-Length`, and a body without a bound has to be
//! capped anyway or a server can fill memory.
//!
//! # Encoding
//!
//! [`Deflater`] is a state machine over two slices, input in and
//! compressed bytes out, of any sizes, that holds its window, hash table
//! and pending block in one value of fixed size. It streams, it flushes,
//! and a call does only as much work as its slices allow, so a server can
//! compress a piece per step. [`Frame`] puts the zlib or gzip container
//! around it. See [`deflate`] for what the output depends on and how much
//! it can grow.
//!
//! # Why this is not a dependency
//!
//! Every DEFLATE crate in the ecosystem allocates. `miniz_oxide`, `flate2` and
//! `yazi` own their window and grow their output; `zune-inflate` is
//! whole-buffer only and hands back a `Vec`. None of them fit a crate that
//! cannot allocate.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod deflate;
pub mod frame;
pub mod huff;
pub mod inflate;
mod lut;
pub mod wrap;

pub use deflate::{Deflater, Flush, Level, Taken};
pub use frame::Frame;
pub use huff::Table;
pub use inflate::{Step, inflate};
pub use wrap::{Format, adler32, crc32, decode, gunzip, sniff, unzlib};

/// What went wrong, and how far in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlateError {
    pub kind: ErrorKind,
    /// Bytes of input consumed before the failure.
    pub at: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// A block type of 3, which the format reserves and never defines.
    BadBlock,
    /// A stored block whose length and complement disagree, which is the
    /// format's own check that the header was not corrupted.
    BadStoredLength,
    /// Code lengths that do not form a complete prefix code.
    BadCodeLengths,
    /// A symbol no table maps.
    BadSymbol,
    /// A back reference pointing before the start of the output.
    BadDistance,
    /// The output buffer filled before the stream ended.
    OutputFull,
    /// The input ended mid stream.
    Truncated,
    /// Not a container this understands.
    BadHeader,
    /// The trailing checksum does not match what was decoded.
    BadChecksum,
    /// The trailing length does not match what was decoded.
    BadLength,
}

impl FlateError {
    #[inline]
    pub fn new(kind: ErrorKind, at: usize) -> FlateError {
        FlateError {
            kind,
            at: at.min(u32::MAX as usize) as u32,
        }
    }
}

impl core::fmt::Display for FlateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let what = match self.kind {
            ErrorKind::BadBlock => "reserved block type",
            ErrorKind::BadStoredLength => "stored block length does not match its complement",
            ErrorKind::BadCodeLengths => "code lengths do not form a prefix code",
            ErrorKind::BadSymbol => "no table maps that symbol",
            ErrorKind::BadDistance => "back reference points before the output",
            ErrorKind::OutputFull => "the output buffer filled",
            ErrorKind::Truncated => "the input ended mid stream",
            ErrorKind::BadHeader => "not a container this understands",
            ErrorKind::BadChecksum => "checksum mismatch",
            ErrorKind::BadLength => "length mismatch",
        };
        write!(f, "{what} at input byte {}", self.at)
    }
}

/// The largest back reference DEFLATE can express, and so the most output that
/// has to stay reachable behind the write cursor.
pub const WINDOW: usize = 32 * 1024;
