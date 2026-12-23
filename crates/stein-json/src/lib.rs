#![doc = include_str!("../README.md")]
#![no_std]
#![warn(missing_docs)]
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

/// Every level this host can run, best first, then the scalar fallback,
/// each normalised so a dispatch on it runs that level and no better one.
#[cfg(test)]
pub(crate) fn test_levels() -> std::vec::Vec<Level> {
    let detected = simd_level();
    let mut levels = std::vec::Vec::new();
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        levels.extend(detected.as_avx512().map(Level::Avx512));
        levels.extend(detected.as_avx2().map(Level::Avx2));
        levels.extend(detected.as_sse4_2().map(Level::Sse4_2));
        levels.extend(detected.as_sse2().map(Level::Sse2));
    }
    #[cfg(target_arch = "aarch64")]
    levels.extend(detected.as_neon().map(Level::Neon));
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    levels.extend(detected.as_wasm_simd128().map(Level::WasmSimd128));
    levels.push(Level::fallback());
    levels
}

/// A range of the source. `u32` keeps a [`Node`] at sixteen bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    at: u32,
    len: u32,
}

impl Span {
    /// No bytes at the start of the source.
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

    /// The bytes. Out of range reads empty rather than panicking, on
    /// 32-bit targets too.
    #[inline]
    pub fn of<'a>(&self, src: &'a [u8]) -> &'a [u8] {
        let at = self.at as usize;
        let end = at.checked_add(self.len as usize);
        end.and_then(|end| src.get(at..end)).unwrap_or(&[])
    }
}

/// The kinds of value in the JSON grammar. The grammar is fixed, so this
/// list is complete and may be matched exhaustively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// `null`.
    Null,
    /// `false`.
    False,
    /// `true`.
    True,
    /// A number literal, kept as written and read by [`Doc::number`] and
    /// the typed readers.
    Number,
    /// A string, read by [`Doc::text`].
    String,
    /// An array. Its children are its elements.
    Array,
    /// An object. Its children are its keys and values in turn.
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
    /// A `null` with an empty span, to fill a node slice before a parse.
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
    /// A misspelled literal, `trve` or `nul1`.
    BadLiteral,
    /// A number that breaks the grammar: `1.`, `-`, `1e`. The second digit of `01`
    /// is an unexpected byte or trailing data instead.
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
