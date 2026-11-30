//! Reading a parsed document. Everything is an index into the node table.

use crate::{Kind, Node, Span};

/// The root value is always the first node.
pub const ROOT: u32 = 0;

/// A parsed value: the bytes, plus where everything is in them.
#[derive(Clone, Copy, Debug)]
pub struct Doc<'a> {
    src: &'a [u8],
    nodes: &'a [Node],
    used: usize,
}

impl<'a> Doc<'a> {
    pub(crate) fn new(src: &'a [u8], nodes: &'a [Node], used: usize) -> Doc<'a> {
        Doc { src, nodes, used }
    }

    pub fn src(&self) -> &'a [u8] {
        self.src
    }

    pub fn nodes(&self) -> &'a [Node] {
        self.nodes
    }

    /// Bytes of the source the root value occupies.
    pub fn used(&self) -> usize {
        self.used
    }

    #[inline]
    pub fn node(&self, i: u32) -> Option<Node> {
        self.nodes.get(i as usize).copied()
    }

    #[inline]
    pub fn kind(&self, i: u32) -> Option<Kind> {
        self.node(i).map(|n| n.kind)
    }

    /// The payload of a string.
    pub fn bytes(&self, i: u32) -> Option<&'a [u8]> {
        let n = self.node(i)?;
        (n.kind == Kind::Bytes).then(|| n.span.of(self.src))
    }

    /// A string that is UTF-8.
    pub fn str(&self, i: u32) -> Option<&'a str> {
        core::str::from_utf8(self.bytes(i)?).ok()
    }

    /// The value of an integer. Validated at parse time, so this cannot
    /// overflow; `None` means the node is not an integer.
    pub fn int(&self, i: u32) -> Option<i64> {
        let n = self.node(i)?;
        if n.kind != Kind::Int {
            return None;
        }
        let digits = n.span.of(self.src);
        let (neg, digits) = match digits.split_first() {
            Some((b'-', rest)) => (true, rest),
            _ => (false, digits),
        };
        let mag = digits.iter().fold(0u64, |v, d| {
            v.wrapping_mul(10).wrapping_add(u64::from(d - b'0'))
        });
        Some(if neg {
            0i64.wrapping_sub_unsigned(mag)
        } else {
            mag as i64
        })
    }

    /// The whole encoding of any value, container or leaf. For the `info`
    /// dictionary these are the bytes the infohash is taken over.
    pub fn raw(&self, i: u32) -> &'a [u8] {
        let Some(n) = self.node(i) else {
            return &[];
        };
        let span = match n.kind {
            Kind::List | Kind::Dict => n.span,
            // `i` before the digits, `e` after.
            Kind::Int => Span {
                at: n.span.at - 1,
                len: n.span.len + 2,
            },
            // The decimal length and the colon before the payload.
            Kind::Bytes => {
                let prefix = 1 + decimal_len(n.span.len);
                Span {
                    at: n.span.at - prefix,
                    len: n.span.len + prefix,
                }
            }
        };
        span.of(self.src)
    }

    /// The direct children of a list, or the keys and values of a dictionary
    /// in turn. Empty for a leaf.
    pub fn children(&self, i: u32) -> Children<'a> {
        let end = self.node(i).map_or(i, |n| n.end);
        Children {
            nodes: self.nodes,
            at: i + 1,
            end,
        }
    }

    /// The key and value pairs of a dictionary. Empty for anything else.
    pub fn entries(&self, i: u32) -> Entries<'a> {
        let children = match self.kind(i) {
            Some(Kind::Dict) => self.children(i),
            _ => Children {
                nodes: self.nodes,
                at: i,
                end: i,
            },
        };
        Entries { children }
    }

    /// The value under `key` in dictionary `i`. A linear scan, which beats
    /// a search on the handful of keys these dictionaries hold. The last
    /// match wins when a key repeats.
    pub fn get(&self, i: u32, key: &[u8]) -> Option<u32> {
        self.entries(i)
            .filter(|&(k, _)| self.bytes(k) == Some(key))
            .last()
            .map(|(_, v)| v)
    }

    /// [`Doc::get`] narrowed to a kind.
    pub fn get_kind(&self, i: u32, key: &[u8], kind: Kind) -> Option<u32> {
        self.get(i, key).filter(|&v| self.kind(v) == Some(kind))
    }

    pub fn get_bytes(&self, i: u32, key: &[u8]) -> Option<&'a [u8]> {
        self.bytes(self.get(i, key)?)
    }

    pub fn get_str(&self, i: u32, key: &[u8]) -> Option<&'a str> {
        self.str(self.get(i, key)?)
    }

    pub fn get_int(&self, i: u32, key: &[u8]) -> Option<i64> {
        self.int(self.get(i, key)?)
    }
}

fn decimal_len(mut v: u32) -> u32 {
    let mut n = 1;
    while v >= 10 {
        v /= 10;
        n += 1;
    }
    n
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
