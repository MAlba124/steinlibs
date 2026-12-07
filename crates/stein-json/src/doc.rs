//! Reading a parsed document. Everything is an index into the node table.

use crate::text::Text;
use crate::{Kind, Node};

/// The root value is always the first node.
pub const ROOT: u32 = 0;

/// A parsed document: the bytes, plus where everything is in them.
#[derive(Clone, Copy, Debug)]
pub struct Doc<'a> {
    src: &'a [u8],
    nodes: &'a [Node],
}

impl<'a> Doc<'a> {
    pub(crate) fn new(src: &'a [u8], nodes: &'a [Node]) -> Doc<'a> {
        Doc { src, nodes }
    }

    /// The input the document was parsed from.
    pub fn src(&self) -> &'a [u8] {
        self.src
    }

    /// Every node of the document in document order, the root first. A
    /// node's index here is the `u32` every reader takes.
    pub fn nodes(&self) -> &'a [Node] {
        self.nodes
    }

    /// Node `i`, or `None` past the end of the document.
    #[inline]
    pub fn node(&self, i: u32) -> Option<Node> {
        self.nodes.get(i as usize).copied()
    }

    /// The kind of node `i`, or `None` past the end of the document.
    #[inline]
    pub fn kind(&self, i: u32) -> Option<Kind> {
        self.node(i).map(|n| n.kind)
    }

    /// Node `i` is `null`.
    pub fn is_null(&self, i: u32) -> bool {
        self.kind(i) == Some(Kind::Null)
    }

    /// Node `i` as a boolean, `None` when it is not `true` or `false`.
    pub fn bool(&self, i: u32) -> Option<bool> {
        match self.kind(i)? {
            Kind::True => Some(true),
            Kind::False => Some(false),
            _ => None,
        }
    }

    /// A string value, escapes unresolved. `None` for any other kind.
    pub fn text(&self, i: u32) -> Option<Text<'a>> {
        let n = self.node(i)?;
        if n.kind != Kind::String {
            return None;
        }
        // Checked UTF-8 at parse time.
        let raw = core::str::from_utf8(n.span.of(self.src)).ok()?;
        Some(Text::new(raw, n.escaped))
    }

    /// A string that needs no decoding, borrowed from the input. `None` for
    /// one with escapes, even a valid one, which [`Doc::text`] reads.
    pub fn str(&self, i: u32) -> Option<&'a str> {
        self.text(i)?.as_str()
    }

    /// A number's literal as written. `None` for any other kind.
    pub fn number(&self, i: u32) -> Option<&'a str> {
        let n = self.node(i)?;
        if n.kind != Kind::Number {
            return None;
        }
        core::str::from_utf8(n.span.of(self.src)).ok()
    }

    /// A number with no fraction or exponent that fits an `i64`. `-0` reads
    /// as 0.
    pub fn i64(&self, i: u32) -> Option<i64> {
        self.number(i)?.parse().ok()
    }

    /// A number with no sign, fraction or exponent that fits a `u64`.
    pub fn u64(&self, i: u32) -> Option<u64> {
        self.number(i)?.parse().ok()
    }

    /// Any number as the nearest `f64`. A literal past the `f64` range reads
    /// as an infinity, and one too small as zero, so a caller that needs a
    /// finite value checks for it.
    pub fn f64(&self, i: u32) -> Option<f64> {
        self.number(i)?.parse().ok()
    }

    /// Every element of array `i` as a `u32` into `out`. How many were
    /// written, or `None` when `i` is not an array, an element is not a
    /// whole number that fits, or `out` is too short.
    pub fn u32s_into(&self, i: u32, out: &mut [u32]) -> Option<usize> {
        self.decode_u32s(i, out).ok()
    }

    /// [`Doc::u32s_into`] into a vector, which replaces its contents. On
    /// `None` the vector holds the elements decoded before the trouble.
    #[cfg(feature = "alloc")]
    pub fn u32s(&self, i: u32, out: &mut alloc::vec::Vec<u32>) -> Option<usize> {
        out.clear();
        let n = self.node(i)?;
        if n.kind != Kind::Array {
            return None;
        }
        // Every element is one node when they are all numbers.
        out.resize((n.end as usize).saturating_sub(i as usize + 1), 0);
        let decoded = self.decode_u32s(i, out);
        let (Ok(written) | Err(written)) = decoded;
        out.truncate(written);
        decoded.ok()
    }

    /// The elements of array `i` as `u32`s into `out`. `Ok` with how many,
    /// or `Err` with how many were written before the element that was not
    /// a whole number that fits, or did not fit `out`.
    #[inline]
    fn decode_u32s(&self, i: u32, out: &mut [u32]) -> Result<usize, usize> {
        if self.kind(i) != Some(Kind::Array) {
            return Err(0);
        }
        let mut written = 0;
        for child in self.children(i) {
            let node = self.node(child).ok_or(written)?;
            if node.kind != Kind::Number {
                return Err(written);
            }
            *out.get_mut(written).ok_or(written)? =
                digits(node.span.of(self.src)).ok_or(written)?;
            written += 1;
        }
        Ok(written)
    }

    /// The whole encoding of a value as written, a string with its quotes.
    /// Empty past the end of the document.
    pub fn raw(&self, i: u32) -> &'a [u8] {
        let Some(n) = self.node(i) else {
            return &[];
        };
        let span = match n.kind {
            // The quotes around the contents.
            Kind::String => crate::Span {
                at: n.span.at - 1,
                len: n.span.len + 2,
            },
            _ => n.span,
        };
        span.of(self.src)
    }

    /// The elements of an array, or the keys and values of an object in
    /// turn. Empty for anything else, and for an index past the document.
    pub fn children(&self, i: u32) -> Children<'a> {
        let (at, end) = match self.node(i) {
            Some(n) if matches!(n.kind, Kind::Array | Kind::Object) => (i.saturating_add(1), n.end),
            _ => (i, i),
        };
        Children {
            nodes: self.nodes,
            at,
            end,
        }
    }

    /// How many elements an array has, or entries an object, counted by
    /// walking the siblings. 0 for anything else.
    pub fn len(&self, i: u32) -> usize {
        match self.kind(i) {
            Some(Kind::Object) => self.children(i).count() / 2,
            _ => self.children(i).count(),
        }
    }

    /// Element `n` of an array, found by walking `n` siblings. `None` when
    /// `i` is not an array or has `n` elements or fewer.
    pub fn index(&self, i: u32, n: usize) -> Option<u32> {
        match self.kind(i)? {
            Kind::Array => self.children(i).nth(n),
            _ => None,
        }
    }

    /// The key and value pairs of an object. Empty for anything else.
    pub fn entries(&self, i: u32) -> Entries<'a> {
        let children = match self.kind(i) {
            Some(Kind::Object) => self.children(i),
            _ => Children {
                nodes: self.nodes,
                at: i,
                end: i,
            },
        };
        Entries { children }
    }

    /// The value under `key` in object `i`, compared after decoding escapes.
    /// Every entry is scanned, since the last match wins when a key repeats,
    /// so a lookup costs the whole object. `None` when `i` is not an object
    /// or has no such key.
    pub fn get(&self, i: u32, key: &str) -> Option<u32> {
        self.entries(i)
            .filter(|&(k, _)| self.text(k).is_some_and(|t| t.eq_str(key)))
            .last()
            .map(|(_, v)| v)
    }

    /// [`Doc::get`] then [`Doc::text`].
    pub fn get_text(&self, i: u32, key: &str) -> Option<Text<'a>> {
        self.text(self.get(i, key)?)
    }

    /// [`Doc::get`] then [`Doc::str`], so a value with escapes reads as
    /// `None`, the same as a missing key. [`Doc::get_text`] reads it.
    pub fn get_str(&self, i: u32, key: &str) -> Option<&'a str> {
        self.str(self.get(i, key)?)
    }

    /// [`Doc::get`] then [`Doc::i64`].
    pub fn get_i64(&self, i: u32, key: &str) -> Option<i64> {
        self.i64(self.get(i, key)?)
    }

    /// [`Doc::get`] then [`Doc::bool`].
    pub fn get_bool(&self, i: u32, key: &str) -> Option<bool> {
        self.bool(self.get(i, key)?)
    }
}

/// A number literal as a `u32`: digits only, and it must fit.
#[inline]
fn digits(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 10 {
        return None;
    }
    let mut v: u64 = 0;
    for &b in s {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v * 10 + u64::from(d);
    }
    u32::try_from(v).ok()
}

/// Sibling walk: each step jumps over a whole subtree.
#[derive(Clone, Copy)]
pub struct Children<'a> {
    nodes: &'a [Node],
    at: u32,
    end: u32,
}

impl Iterator for Children<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        if self.at >= self.end {
            return None;
        }
        let i = self.at;
        self.at = self.nodes.get(i as usize).map_or(self.end, |n| n.end);
        Some(i)
    }
}

/// Key and value indexes, in the order written.
#[derive(Clone, Copy)]
pub struct Entries<'a> {
    children: Children<'a>,
}

impl Iterator for Entries<'_> {
    type Item = (u32, u32);

    #[inline]
    fn next(&mut self) -> Option<(u32, u32)> {
        let k = self.children.next()?;
        let v = self.children.next()?;
        Some((k, v))
    }
}
