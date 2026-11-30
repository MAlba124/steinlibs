//! The parser. One pass, an explicit stack, nodes out in document order.

use crate::doc::Doc;
use crate::{BencodeError, ErrorKind, Kind, Node, Span};

/// Deepest nesting accepted. A torrent file is four deep and a DHT message
/// three, so this is far above anything honest and far below the stack.
pub const MAX_DEPTH: usize = 32;

/// How many nodes `src` needs, so the caller can size the slice. The count
/// covers the first value only, like [`parse_prefix`].
pub fn count(src: &[u8]) -> Result<usize, BencodeError> {
    let mut p = Parser::new(src, Sink::counting());
    p.run()?;
    Ok(p.sink.len)
}

/// Parse a whole document. Anything after the root value is an error.
pub fn parse<'a>(src: &'a [u8], nodes: &'a mut [Node]) -> Result<Doc<'a>, BencodeError> {
    let doc = parse_prefix(src, nodes)?;
    if doc.used() < src.len() {
        return Err(err(ErrorKind::Trailing, doc.used()));
    }
    Ok(doc)
}

/// Parse one value and stop. [`Doc::used`] says where it ended, for a
/// message that carries raw bytes after its dictionary.
pub fn parse_prefix<'a>(src: &'a [u8], nodes: &'a mut [Node]) -> Result<Doc<'a>, BencodeError> {
    if src.len() > u32::MAX as usize {
        return Err(err(ErrorKind::TooLarge, 0));
    }
    let mut p = Parser::new(src, Sink::filling(nodes));
    p.run()?;
    let len = p.sink.len;
    let used = p.pos;
    Ok(Doc::new(src, &p.sink.nodes[..len], used))
}

#[inline]
fn err(kind: ErrorKind, at: usize) -> BencodeError {
    BencodeError {
        kind,
        at: at as u32,
    }
}

/// An open container.
#[derive(Clone, Copy)]
struct Open {
    node: u32,
    at: u32,
    dict: bool,
    count: u32,
}

const CLOSED: Open = Open {
    node: 0,
    at: 0,
    dict: false,
    count: 0,
};

/// Where nodes go. Counting writes nothing and never runs out.
struct Sink<'a> {
    nodes: &'a mut [Node],
    len: usize,
    counting: bool,
}

impl<'a> Sink<'a> {
    fn counting() -> Sink<'static> {
        Sink {
            nodes: &mut [],
            len: 0,
            counting: true,
        }
    }

    fn filling(nodes: &'a mut [Node]) -> Sink<'a> {
        Sink {
            nodes,
            len: 0,
            counting: false,
        }
    }

    /// Append a node. A leaf's subtree is itself; a container is patched
    /// by [`Sink::close`] once its extent is known.
    fn push(&mut self, kind: Kind, span: Span, at: usize) -> Result<u32, BencodeError> {
        let i = self.len;
        if i >= u32::MAX as usize {
            return Err(err(ErrorKind::TooManyNodes, at));
        }
        self.len += 1;
        if self.counting {
            return Ok(i as u32);
        }
        let Some(slot) = self.nodes.get_mut(i) else {
            return Err(err(ErrorKind::TooManyNodes, at));
        };
        *slot = Node {
            kind,
            span,
            end: i as u32 + 1,
        };
        Ok(i as u32)
    }

    fn close(&mut self, i: u32, span: Span) {
        if self.counting {
            return;
        }
        if let Some(n) = self.nodes.get_mut(i as usize) {
            n.span = span;
            n.end = self.len as u32;
        }
    }
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    stack: [Open; MAX_DEPTH],
    depth: usize,
    sink: Sink<'a>,
}

impl<'a> Parser<'a> {
    fn new(src: &'a [u8], sink: Sink<'a>) -> Parser<'a> {
        Parser {
            src,
            pos: 0,
            stack: [CLOSED; MAX_DEPTH],
            depth: 0,
            sink,
        }
    }

    /// Step until the root value is complete: something has been emitted
    /// and nothing is left open.
    fn run(&mut self) -> Result<(), BencodeError> {
        while self.depth > 0 || self.sink.len == 0 {
            self.step()?;
        }
        Ok(())
    }

    /// The state machine: a match on the byte at the cursor.
    fn step(&mut self) -> Result<(), BencodeError> {
        let at = self.pos;
        let Some(&b) = self.src.get(at) else {
            return Err(err(ErrorKind::Truncated, at));
        };
        match b {
            b'e' => self.close(at),
            b'i' => self.int(at),
            b'l' | b'd' => self.open(b == b'd', at),
            b'0'..=b'9' => self.string(at),
            _ => Err(err(ErrorKind::BadByte, at)),
        }
    }

    /// Account a value against the container it lands in. Every even child
    /// of a dictionary is a key and has to be a string.
    fn slot(&mut self, kind: Kind, at: usize) -> Result<(), BencodeError> {
        let Some(top) = self
            .depth
            .checked_sub(1)
            .and_then(|d| self.stack.get_mut(d))
        else {
            return Ok(());
        };
        if top.dict && top.count % 2 == 0 && kind != Kind::Bytes {
            return Err(err(ErrorKind::BadKey, at));
        }
        top.count += 1;
        Ok(())
    }

    fn leaf(&mut self, kind: Kind, span: Span, at: usize) -> Result<(), BencodeError> {
        self.slot(kind, at)?;
        self.sink.push(kind, span, at)?;
        Ok(())
    }

    fn open(&mut self, dict: bool, at: usize) -> Result<(), BencodeError> {
        let kind = if dict { Kind::Dict } else { Kind::List };
        self.slot(kind, at)?;
        let Some(slot) = self.stack.get_mut(self.depth) else {
            return Err(err(ErrorKind::TooDeep, at));
        };
        let span = Span {
            at: at as u32,
            len: 0,
        };
        let node = self.sink.push(kind, span, at)?;
        *slot = Open {
            node,
            at: at as u32,
            dict,
            count: 0,
        };
        self.depth += 1;
        self.pos = at + 1;
        Ok(())
    }

    fn close(&mut self, at: usize) -> Result<(), BencodeError> {
        let Some(top) = self.depth.checked_sub(1).and_then(|d| self.stack.get(d)) else {
            return Err(err(ErrorKind::StrayEnd, at));
        };
        let top = *top;
        if top.dict && top.count % 2 == 1 {
            return Err(err(ErrorKind::OddDict, at));
        }
        self.depth -= 1;
        self.pos = at + 1;
        let span = Span {
            at: top.at,
            len: self.pos as u32 - top.at,
        };
        self.sink.close(top.node, span);
        Ok(())
    }

    /// `i` at `at`. The node's span is the digits with their sign.
    fn int(&mut self, at: usize) -> Result<(), BencodeError> {
        let start = at + 1;
        let neg = self.src.get(start) == Some(&b'-');
        let digits = start + usize::from(neg);
        let (end, value) = decimal(self.src, digits);
        if end == digits {
            return Err(err(ErrorKind::BadInt, start));
        }
        match self.src.get(end) {
            None => return Err(err(ErrorKind::Truncated, end)),
            Some(b'e') => {}
            Some(_) => return Err(err(ErrorKind::BadInt, end)),
        }
        let leading_zero = end - digits > 1 && self.src.get(digits) == Some(&b'0');
        let neg_zero = neg && value == Some(0);
        let fits = match value {
            Some(v) if neg => v <= i64::MIN.unsigned_abs(),
            Some(v) => v <= i64::MAX as u64,
            None => false,
        };
        if leading_zero || neg_zero || !fits {
            return Err(err(ErrorKind::BadInt, start));
        }
        self.pos = end + 1;
        let span = Span {
            at: start as u32,
            len: (end - start) as u32,
        };
        self.leaf(Kind::Int, span, at)
    }

    /// `<len>:` at `at`. The node's span is the payload.
    fn string(&mut self, at: usize) -> Result<(), BencodeError> {
        let (colon, len) = decimal(self.src, at);
        if colon - at > 1 && self.src.get(at) == Some(&b'0') {
            return Err(err(ErrorKind::BadLength, at));
        }
        match self.src.get(colon) {
            None => return Err(err(ErrorKind::Truncated, colon)),
            Some(b':') => {}
            Some(_) => return Err(err(ErrorKind::BadLength, colon)),
        }
        let len = len
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(err(ErrorKind::BadLength, at))?;
        let start = colon + 1;
        let end = start + len as usize;
        if end > self.src.len() {
            return Err(err(ErrorKind::Truncated, start));
        }
        self.pos = end;
        let span = Span {
            at: start as u32,
            len,
        };
        self.leaf(Kind::Bytes, span, at)
    }
}

/// Read decimal digits from `at`. Returns where they stop and their value,
/// or `None` for a value that overflows.
fn decimal(src: &[u8], at: usize) -> (usize, Option<u64>) {
    let mut end = at;
    let mut value = Some(0u64);
    while let Some(d) = src.get(end).filter(|b| b.is_ascii_digit()) {
        value = value
            .and_then(|v| v.checked_mul(10))
            .and_then(|v| v.checked_add(u64::from(d - b'0')));
        end += 1;
    }
    (end, value)
}

#[cfg(test)]
mod tests;
