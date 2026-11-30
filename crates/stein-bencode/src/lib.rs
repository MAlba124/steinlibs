//! Bencode, the encoding under every torrent file, tracker reply, DHT packet
//! and extension handshake.
//!
//! ```text
//! bytes --> parse --> Node[] --> get(root, "info") --> raw(i) --> sha1
//! ```
//!
//! A parse walks the input once and writes one [`Node`] per value into a
//! slice the caller supplies, in document order, so a subtree is a contiguous
//! run and a sibling is one jump. Nothing is copied: a string is a span into
//! the source, and a container's span is its whole encoding from the opening
//! byte through its `e`. That last part is what BitTorrent needs and what a
//! tree of owned values loses: the infohash is the SHA-1 of the `info`
//! dictionary exactly as it was written, and re-encoding it is a bug that
//! only shows up on the one torrent whose author did not sort their keys.
//!
//! # The grammar
//!
//! - `i<digits>e` is an integer. No leading zeros, no `-0`, must fit in i64.
//! - `<len>:<bytes>` is a string, any bytes at all.
//! - `l...e` is a list. `d...e` is a dictionary of string keys and values.
//!
//! Dictionary keys are meant to be sorted and unique. The parser does not
//! enforce either, because real torrents violate both and the infohash still
//! has to come out right. [`Encoder`] does enforce order on the way out, so
//! nothing written here is a torrent someone else has to be lenient about.
//!
//! # Not recursive
//!
//! Input comes from the network, so nesting depth is a fixed stack of
//! [`MAX_DEPTH`] and a packet deeper than that is an error rather than a
//! stack overflow.

#![no_std]

#[cfg(test)]
extern crate std;

use core::fmt;

pub mod doc;
pub mod encode;
pub mod parse;

pub use doc::{Children, Doc, Entries, ROOT};
pub use encode::{EncodeError, Encoder};
pub use parse::{MAX_DEPTH, count, parse, parse_prefix};

/// A range of the source. `u32` because a metainfo file past four gigabytes
/// is not one, and it keeps a [`Node`] at sixteen bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub at: u32,
    pub len: u32,
}

impl Span {
    pub const EMPTY: Span = Span { at: 0, len: 0 };

    /// The bytes. Out of range reads empty rather than panicking, since a
    /// span from one document applied to another is a caller mistake that
    /// should not take a client down.
    #[inline]
    pub fn of<'a>(&self, src: &'a [u8]) -> &'a [u8] {
        let at = self.at as usize;
        src.get(at..at + self.len as usize).unwrap_or(&[])
    }

    #[inline]
    pub fn end(&self) -> u32 {
        self.at + self.len
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Int,
    Bytes,
    List,
    Dict,
}

/// One value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: Kind,
    /// [`Kind::Int`]: the digits, sign included. [`Kind::Bytes`]: the
    /// payload. [`Kind::List`] and [`Kind::Dict`]: the whole encoding from
    /// `l` or `d` through the closing `e`.
    pub span: Span,
    /// One past the last node of this subtree. The children are
    /// `nodes[i + 1..end]` and the next sibling is at `end`.
    pub end: u32,
}

impl Node {
    pub const EMPTY: Node = Node {
        kind: Kind::Int,
        span: Span::EMPTY,
        end: 0,
    };
}

/// What went wrong, and the byte it went wrong at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BencodeError {
    pub kind: ErrorKind,
    pub at: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input ended inside a value.
    Truncated,
    /// A byte that starts no value.
    BadByte,
    /// `i` followed by something that is not an integer: no digits, a
    /// leading zero, `-0`, or more than i64 holds.
    BadInt,
    /// A string length with a leading zero, or too large to address.
    BadLength,
    /// A dictionary key that is not a string.
    BadKey,
    /// A dictionary closed after a key with no value.
    OddDict,
    /// An `e` with nothing open.
    StrayEnd,
    /// Bytes after the root value, under [`parse()`].
    Trailing,
    /// Nesting past [`MAX_DEPTH`].
    TooDeep,
    /// More values than the node slice holds.
    TooManyNodes,
    /// Input past what a `u32` span can address.
    TooLarge,
}

impl fmt::Display for BencodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.kind {
            ErrorKind::Truncated => "input ends inside a value",
            ErrorKind::BadByte => "not the start of a value",
            ErrorKind::BadInt => "malformed integer",
            ErrorKind::BadLength => "malformed string length",
            ErrorKind::BadKey => "dictionary key is not a string",
            ErrorKind::OddDict => "dictionary key without a value",
            ErrorKind::StrayEnd => "end with nothing open",
            ErrorKind::Trailing => "bytes after the value",
            ErrorKind::TooDeep => "nested too deep",
            ErrorKind::TooManyNodes => "more values than the node table holds",
            ErrorKind::TooLarge => "input too large to address",
        };
        write!(f, "{what} at byte {}", self.at)
    }
}

impl core::error::Error for BencodeError {}
