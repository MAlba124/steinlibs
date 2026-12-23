//! stein-json against the byte at a time parser it replaced: count, parse and parse_vec give
//! the oracle's nodes or its error at the same byte, and a slice too short fails at the same
//! node. A document that parses reads back through every reader without a panic, each string
//! decodes into a buffer of its raw length, and written again with `write::string` it parses
//! back to the same text.

#![no_main]

use libfuzzer_sys::fuzz_target;
use stein_json::{Doc, ErrorKind, Kind, Node, count, oracle, parse, parse_vec, write};

fuzz_target!(|src: &[u8]| {
    let want = oracle::count(src);
    assert_eq!(count(src), want, "count");
    // a node takes at least a byte, so this holds them all
    let cap = src.len() + 1;
    let mut a = vec![Node::EMPTY; cap];
    let mut b = vec![Node::EMPTY; cap];
    let ra = oracle::parse(src, &mut a);
    let rb = parse(src, &mut b).map(|d| d.nodes().len());
    assert_eq!(rb, ra, "parse");
    let mut v = Vec::new();
    let rv = parse_vec(src, &mut v).map(|d| d.nodes().len());
    assert_eq!(rv, ra, "parse_vec");
    let Ok(n) = ra else {
        return;
    };
    assert_eq!(want, Ok(n));
    assert!(a[..n] == b[..n], "nodes");
    assert!(v[..n] == a[..n], "vec nodes");
    short(src, n);
    let doc = parse(src, &mut b);
    assert!(doc.is_ok(), "a second parse");
    if let Ok(doc) = doc {
        read(&doc);
    }
});

/// A slice too short fails at the same node as the oracle, for want of nodes.
fn short(src: &[u8], n: usize) {
    for len in [0, n / 2, n - 1] {
        let mut a = vec![Node::EMPTY; len];
        let mut b = vec![Node::EMPTY; len];
        let ra = oracle::parse(src, &mut a);
        let rb = parse(src, &mut b).map(|d| d.nodes().len());
        assert_eq!(rb, ra, "{len} of {n} nodes");
        assert_eq!(ra.map_err(|e| e.kind()), Err(ErrorKind::TooManyNodes));
    }
}

/// Every node through the readers that fit its kind.
fn read(doc: &Doc<'_>) {
    let mut buf = Vec::new();
    let mut u32_vec = Vec::new();
    let mut raw_nodes = Vec::new();
    // The end of the root child being walked.
    let mut child_end = 1;
    for idx in 0..doc.nodes().len() as u32 {
        let Some(node) = doc.node(idx) else {
            continue;
        };
        // Every leaf and the children of the root, so each byte is read twice at most.
        let root_child = idx == child_end;
        if root_child {
            child_end = node.end();
        }
        if root_child || node.end() == idx + 1 {
            reparse(doc, idx, &mut raw_nodes);
        }
        match node.kind() {
            Kind::String => string(doc, idx, &mut buf),
            Kind::Number => {
                assert!(doc.number(idx).is_some(), "node {idx} has its literal");
                let (_, _, _) = (doc.i64(idx), doc.u64(idx), doc.f64(idx));
            }
            Kind::Array => array(doc, idx, &mut u32_vec),
            Kind::Object => object(doc, idx, &mut buf),
            Kind::True | Kind::False => {
                assert_eq!(doc.bool(idx), Some(node.kind() == Kind::True));
            }
            Kind::Null => assert!(doc.is_null(idx)),
        }
    }
}

/// The raw slice of a value parses to its own subtree.
fn reparse(doc: &Doc<'_>, idx: u32, nodes: &mut Vec<Node>) {
    let raw = doc.raw(idx);
    let sub = parse_vec(raw, nodes);
    assert!(sub.is_ok(), "node {idx} raw slice must reparse");
    let (Ok(sub), Some(top)) = (sub, doc.node(idx)) else {
        return;
    };
    let own = &doc.nodes()[idx as usize..top.end() as usize];
    assert_eq!(sub.nodes().len(), own.len());
    // A string's raw slice starts at its quote, one before its span.
    let base = top.span().at() - u32::from(top.kind() == Kind::String);
    for (part, whole) in sub.nodes().iter().zip(own) {
        assert_eq!(part.kind(), whole.kind());
        assert_eq!(part.is_escaped(), whole.is_escaped());
        assert_eq!(part.end() + idx, whole.end());
        assert_eq!(part.span().at() + base, whole.span().at());
        assert_eq!(part.span().len(), whole.span().len());
    }
}

/// Array readers, `u32s` and `u32s_into` against the elements read one by one.
fn array(doc: &Doc<'_>, idx: u32, u32_vec: &mut Vec<u32>) {
    let len = doc.len(idx);
    assert_eq!(doc.children(idx).count(), len);
    assert!(doc.index(idx, len.saturating_sub(1)).is_some() || len == 0);
    assert!(doc.index(idx, len).is_none());
    // `u64` takes a sign or leading zeros nowhere a JSON number has them.
    let decoded: Vec<u32> = doc
        .children(idx)
        .map_while(|child| doc.u64(child).and_then(|value| u32::try_from(value).ok()))
        .collect();
    let want = (decoded.len() == len).then_some(len);
    assert_eq!(doc.u32s(idx, u32_vec), want);
    assert_eq!(*u32_vec, decoded, "the elements before the trouble");
    let mut fixed = vec![0u32; len];
    assert_eq!(doc.u32s_into(idx, &mut fixed), want);
    assert_eq!(fixed[..decoded.len()], decoded);
    if len > 0 {
        assert_eq!(doc.u32s_into(idx, &mut fixed[..len - 1]), None);
    }
}

/// A string decodes into its raw length, compares equal to what it decoded to, and goes
/// through the writer and back unchanged.
fn string(doc: &Doc<'_>, i: u32, buf: &mut Vec<u8>) {
    let Some(t) = doc.text(i) else {
        return;
    };
    // an escape is never shorter than what it stands for
    buf.clear();
    buf.resize(t.raw().len(), 0);
    let decoded = t.get(buf);
    assert!(decoded.is_ok(), "node {i} decodes into its raw length");
    let Ok(s) = decoded else {
        return;
    };
    assert!(t.eq_str(s), "node {i} equals its own text");
    assert_eq!(t.as_str().is_some(), !t.is_escaped());
    let mut out = vec![0u8; s.len() * 6 + 2];
    let wrote = write::string(&mut out, 0, s);
    assert!(wrote.is_ok(), "six bytes a byte and the quotes always fit");
    let Ok(end) = wrote else {
        return;
    };
    let mut exact = vec![0u8; end];
    assert_eq!(write::string(&mut exact, 0, s), Ok(end));
    assert_eq!(&exact[..end], &out[..end]);
    assert_eq!(write::string(&mut exact[..end - 1], 0, s), Err(write::Full));
    let mut nodes = [Node::EMPTY; 1];
    let back = parse(&out[..end], &mut nodes);
    assert!(back.is_ok(), "written {:?} does not parse", &out[..end]);
    if let Ok(back) = back {
        let again = back.text(0);
        assert!(
            again.is_some_and(|a| a.eq_str(s)),
            "{s:?} written and read back"
        );
    }
}

/// Every key finds a value at or after its own entry, the last of a repeated key wins.
fn object(doc: &Doc<'_>, i: u32, buf: &mut Vec<u8>) {
    let pairs = doc.entries(i).count();
    assert_eq!(pairs, doc.len(i));
    assert_eq!(doc.children(i).count(), 2 * pairs);
    for (k, v) in doc.entries(i) {
        let t = doc.text(k);
        assert!(t.is_some(), "key {k} is a string");
        let Some(t) = t else {
            return;
        };
        buf.clear();
        buf.resize(t.raw().len(), 0);
        let decoded = t.get(buf);
        assert!(decoded.is_ok(), "key {k} decodes");
        let Ok(key) = decoded else {
            return;
        };
        let found = doc.get(i, key);
        assert!(
            found.is_some_and(|f| f >= v),
            "key {key:?} finds its last value"
        );
    }
}
