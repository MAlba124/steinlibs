//! JSON, RFC 8259, as a flat node table over the caller's bytes.
//!
//! ```text
//! bytes -> parse -> Node[] -> get(root, "name") -> text -> unescape
//! ```
//!
//! A parse walks the input once and writes one [`Node`] per value into a
//! slice the caller supplies, or with the `alloc` feature a `Vec` it
//! grows and reuses ([`parse_vec`]), in document order, so a subtree is a
//! contiguous run and a sibling is one jump. Nothing is copied or decoded
//! up front: a string is a span of its source between the quotes, a
//! number the span of its literal. A string with no escapes reads back as
//! a `&str` into the input; one with escapes is decoded on request into a
//! buffer the caller passes, or compared in place without one.
//!
//! Strict: the whole grammar is checked, strings are UTF-8 with no raw
//! control bytes and well formed escapes, surrogate pairs included, and
//! anything after the root value is an error. Nesting is a fixed stack of
//! [`MAX_DEPTH`], so hostile input is an error rather than a stack overflow.
//!
//! [`write`](mod@write) escapes strings the other way, for building small documents.
//!
//! Strings, whitespace and number arrays are scanned 32 bytes at a time
//! through `fearless_simd`, at the level picked once per call, which
//! puts a document of several megabytes through in a few milliseconds.
//! With the `std` feature, on by default, the level is the best the CPU
//! has, detected at run time. Without it the level is the one the target
//! guarantees at compile time, SSE2 on x86-64 and Neon on aarch64, raised
//! by `-C target-cpu` or `-C target-feature`, and plain scalar lanes on
//! targets with no vector unit.
//!
//! `no_std`, no `unsafe`, and no allocation without the `alloc` feature.

#![no_std]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

#[cfg(test)]
extern crate std;

#[cfg(feature = "alloc")]
extern crate alloc;

use core::fmt;

use fearless_simd::Level;

pub mod doc;
/// The byte at a time parser the lane one must agree with, for the tests and
/// the fuzz target.
#[cfg(any(test, feature = "oracle"))]
#[doc(hidden)]
pub mod oracle;
pub mod parse;
pub mod text;
pub mod write;

pub use doc::{Children, Doc, Entries, ROOT};
#[cfg(feature = "alloc")]
pub use parse::parse_vec;
pub use parse::{MAX_DEPTH, count, parse};
pub use text::Text;

/// The SIMD level a call runs at. Detected at run time when
/// `fearless_simd` has `std`, the target's compile time level otherwise.
#[inline]
pub(crate) fn simd_level() -> Level {
    Level::try_detect().unwrap_or_else(Level::baseline)
}

/// A range of the source. `u32` keeps a [`Node`] at sixteen bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    at: u32,
    len: u32,
}

impl Span {
    pub const EMPTY: Span = Span { at: 0, len: 0 };

    /// The offset of the first byte in the source.
    #[inline]
    pub const fn at(self) -> u32 {
        self.at
    }

    /// How many bytes it covers.
    #[inline]
    pub const fn len(self) -> u32 {
        self.len
    }

    /// It covers no bytes.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// The bytes. Out of range reads empty rather than panicking.
    #[inline]
    pub fn of<'a>(&self, src: &'a [u8]) -> &'a [u8] {
        let at = self.at as usize;
        src.get(at..at + self.len as usize).unwrap_or(&[])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Null,
    False,
    True,
    Number,
    String,
    Array,
    Object,
}

/// One value. Sixteen bytes, read through accessors so the layout can
/// change without breaking callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    kind: Kind,
    escaped: bool,
    span: Span,
    end: u32,
}

const _: () = assert!(core::mem::size_of::<Node>() == 16);

impl Node {
    pub const EMPTY: Node = Node {
        kind: Kind::Null,
        escaped: false,
        span: Span::EMPTY,
        end: 0,
    };

    /// What sort of value it is.
    #[inline]
    pub const fn kind(self) -> Kind {
        self.kind
    }

    /// A string holds at least one escape, so its source is not its text.
    /// Always false for other kinds.
    #[inline]
    pub const fn is_escaped(self) -> bool {
        self.escaped
    }

    /// Where it is in the source. [`Kind::String`] between the quotes,
    /// [`Kind::Number`] and the literals the token, containers from the
    /// bracket through its match.
    #[inline]
    pub const fn span(self) -> Span {
        self.span
    }

    /// One past the last node of this subtree. The children of node `i`
    /// are `nodes[i + 1..end]` and its next sibling is at `end`.
    #[inline]
    pub const fn end(self) -> u32 {
        self.end
    }
}

/// What went wrong, and the byte it went wrong at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonError {
    kind: ErrorKind,
    at: u32,
}

impl JsonError {
    /// What went wrong.
    #[inline]
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The offset into the input of the byte the parse stopped at. For
    /// [`ErrorKind::TooLarge`] it is 0.
    #[inline]
    pub const fn at(&self) -> u32 {
        self.at
    }
}

/// Why a parse failed. New kinds may be added in a minor release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The input ended inside a value.
    Truncated,
    /// A byte that starts no value, or is not the punctuation expected.
    BadByte,
    /// `tru`, `nul` and the like.
    BadLiteral,
    /// A number that breaks the grammar: `01`, `1.`, `-`, `1e`.
    BadNumber,
    /// A raw control byte in a string, which must be escaped.
    Control,
    /// An unknown escape, bad hex, or a surrogate without its pair.
    BadEscape,
    /// A string that is not UTF-8.
    Utf8,
    /// An object key that is not a string.
    BadKey,
    /// Bytes after the root value.
    Trailing,
    /// Nesting past [`MAX_DEPTH`].
    TooDeep,
    /// More values than the node slice holds.
    TooManyNodes,
    /// Input past what a `u32` span can address.
    TooLarge,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.kind {
            ErrorKind::Truncated => "input ends inside a value",
            ErrorKind::BadByte => "unexpected byte",
            ErrorKind::BadLiteral => "bad literal",
            ErrorKind::BadNumber => "bad number",
            ErrorKind::Control => "raw control byte in a string",
            ErrorKind::BadEscape => "bad escape",
            ErrorKind::Utf8 => "string is not UTF-8",
            ErrorKind::BadKey => "object key is not a string",
            ErrorKind::Trailing => "bytes after the value",
            ErrorKind::TooDeep => "nesting too deep",
            ErrorKind::TooManyNodes => "more values than nodes",
            ErrorKind::TooLarge => "input too large",
        };
        write!(f, "json: {what} at byte {}", self.at)
    }
}

impl core::error::Error for JsonError {}
