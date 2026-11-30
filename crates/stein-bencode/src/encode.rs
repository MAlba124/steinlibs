//! Writing bencode into a buffer the caller owns.
//!
//! The encoder checks what the parser forgives: dictionary keys must arrive
//! in strictly ascending byte order and every key must get a value, so a
//! message built here is one every client will accept and hash the same way.

use core::fmt;

use crate::Span;
use crate::parse::MAX_DEPTH;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The output buffer is full.
    Full,
    /// Nesting past [`MAX_DEPTH`].
    TooDeep,
    /// A key not greater than the one before it in the same dictionary.
    KeyOrder,
    /// A value written where a dictionary wants a key.
    ExpectedKey,
    /// A key written where a value belongs, or outside a dictionary.
    ExpectedValue,
    /// An end with nothing open.
    Unbalanced,
    /// Finished with a container still open.
    Unclosed,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "output buffer full",
            Self::TooDeep => "nested too deep",
            Self::KeyOrder => "dictionary keys out of order",
            Self::ExpectedKey => "value where a key belongs",
            Self::ExpectedValue => "key where a value belongs",
            Self::Unbalanced => "end with nothing open",
            Self::Unclosed => "container still open",
        })
    }
}

impl core::error::Error for EncodeError {}

#[derive(Clone, Copy)]
struct Open {
    dict: bool,
    count: u32,
    /// The previous key, as a span of the output, for the order check.
    prev: Span,
}

const CLOSED: Open = Open {
    dict: false,
    count: 0,
    prev: Span::EMPTY,
};

pub struct Encoder<'a> {
    out: &'a mut [u8],
    len: usize,
    stack: [Open; MAX_DEPTH],
    depth: usize,
}

impl<'a> Encoder<'a> {
    pub fn new(out: &'a mut [u8]) -> Encoder<'a> {
        Encoder {
            out,
            len: 0,
            stack: [CLOSED; MAX_DEPTH],
            depth: 0,
        }
    }

    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Close out. Everything must be balanced.
    pub fn finish(self) -> Result<usize, EncodeError> {
        if self.depth != 0 {
            return Err(EncodeError::Unclosed);
        }
        Ok(self.len)
    }

    pub fn int(&mut self, v: i64) -> Result<(), EncodeError> {
        self.value()?;
        self.put(b"i")?;
        if v < 0 {
            self.put(b"-")?;
        }
        self.decimal(v.unsigned_abs())?;
        self.put(b"e")
    }

    pub fn bytes(&mut self, b: &[u8]) -> Result<(), EncodeError> {
        self.value()?;
        self.string(b)
    }

    pub fn str(&mut self, s: &str) -> Result<(), EncodeError> {
        self.bytes(s.as_bytes())
    }

    pub fn begin_list(&mut self) -> Result<(), EncodeError> {
        self.begin(false)
    }

    pub fn begin_dict(&mut self) -> Result<(), EncodeError> {
        self.begin(true)
    }

    /// A dictionary key. Must sort strictly after the previous key.
    pub fn key(&mut self, k: &[u8]) -> Result<(), EncodeError> {
        let Some(top) = self.depth.checked_sub(1).and_then(|d| self.stack.get(d)) else {
            return Err(EncodeError::ExpectedValue);
        };
        if !top.dict || top.count % 2 == 1 {
            return Err(EncodeError::ExpectedValue);
        }
        if top.count > 0 && top.prev.of(self.out) >= k {
            return Err(EncodeError::KeyOrder);
        }
        self.string(k)?;
        let prev = Span {
            at: (self.len - k.len()) as u32,
            len: k.len() as u32,
        };
        if let Some(top) = self
            .depth
            .checked_sub(1)
            .and_then(|d| self.stack.get_mut(d))
        {
            top.count += 1;
            top.prev = prev;
        }
        Ok(())
    }

    /// Close the innermost list or dictionary.
    pub fn end(&mut self) -> Result<(), EncodeError> {
        let Some(top) = self.depth.checked_sub(1).and_then(|d| self.stack.get(d)) else {
            return Err(EncodeError::Unbalanced);
        };
        if top.dict && top.count % 2 == 1 {
            return Err(EncodeError::ExpectedValue);
        }
        self.put(b"e")?;
        self.depth -= 1;
        Ok(())
    }

    fn begin(&mut self, dict: bool) -> Result<(), EncodeError> {
        self.value()?;
        let Some(slot) = self.stack.get_mut(self.depth) else {
            return Err(EncodeError::TooDeep);
        };
        *slot = Open {
            dict,
            count: 0,
            prev: Span::EMPTY,
        };
        self.depth += 1;
        self.put(if dict { b"d" } else { b"l" })
    }

    /// Account a value against the open container. In a dictionary it has
    /// to follow a key.
    fn value(&mut self) -> Result<(), EncodeError> {
        let Some(top) = self
            .depth
            .checked_sub(1)
            .and_then(|d| self.stack.get_mut(d))
        else {
            return Ok(());
        };
        if top.dict && top.count % 2 == 0 {
            return Err(EncodeError::ExpectedKey);
        }
        top.count += 1;
        Ok(())
    }

    fn string(&mut self, b: &[u8]) -> Result<(), EncodeError> {
        self.decimal(b.len() as u64)?;
        self.put(b":")?;
        self.put(b)
    }

    fn decimal(&mut self, v: u64) -> Result<(), EncodeError> {
        let mut buf = [0u8; 20];
        let mut at = buf.len() - 1;
        let mut v = v;
        buf[at] = b'0' + (v % 10) as u8;
        v /= 10;
        while v != 0 {
            at -= 1;
            buf[at] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.put(&buf[at..])
    }

    fn put(&mut self, b: &[u8]) -> Result<(), EncodeError> {
        let dst = self
            .out
            .get_mut(self.len..self.len + b.len())
            .ok_or(EncodeError::Full)?;
        dst.copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
