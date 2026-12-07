# stein-json

JSON, RFC 8259, as a flat node table over the caller's bytes.

```text
bytes -> parse -> Node[] -> get(root, "name") -> text -> unescape
```

A parse walks the input once and writes one `Node` per value, in document order, into a
slice the caller supplies, or with the `alloc` feature into a `Vec` it grows and reuses
(`parse_vec`). A subtree is a contiguous run and a sibling is one jump. Nothing is copied
or decoded up front. A string is a span of its source between the quotes, a number the
span of its literal. A string with no escapes reads back as a `&str` into the input. One
with escapes is decoded on request into a buffer the caller passes, or compared in place
without one.

```rust
use stein_json::{Node, ROOT, count, parse};

let src = br#"{"name": "DP-3", "scale": 2, "tags": ["a", "b\/c"]}"#;
assert_eq!(count(src), Ok(9));
let mut nodes = [Node::EMPTY; 9];
let doc = parse(src, &mut nodes).expect("valid JSON");
assert_eq!(doc.get_str(ROOT, "name"), Some("DP-3"));
assert_eq!(doc.get_i64(ROOT, "scale"), Some(2));
let tags = doc.get(ROOT, "tags").expect("tags is there");
let second = doc.index(tags, 1).expect("two tags");
let mut buf = [0u8; 8];
assert_eq!(doc.text(second).expect("a string").get(&mut buf), Ok("b/c"));
```

`write` escapes strings the other way, into a caller's buffer, for building small
documents.

## Strict and bounded

The whole grammar is checked. Strings are UTF-8 with no raw control bytes and well formed
escapes, surrogate pairs included, and anything after the root value other than whitespace
is an error. An error names its kind and the byte it was found at.

Hostile input is an error, never a panic, a stack overflow or an unbounded allocation.
Nesting is a fixed stack of `MAX_DEPTH` (128) levels with no recursion. Input is at most
`u32::MAX` bytes. A document never has more nodes than its input has bytes, so a slice of
`src.len()` nodes always fits, and `count` gives the exact number. A node is 16 bytes.
`parse_vec` grows its vector by doubling from 256 nodes and never shrinks it, so it holds at
most twice the nodes of the largest document it has parsed.

## Costs

Reading is by node index, and every walk is linear in what it walks.

- `Doc::get` scans every entry of the object and compares each key, so a lookup costs the
  whole object. A key may repeat, and the last one wins.
- `Doc::index` and `Doc::len` walk the siblings, jumping each subtree in one step.
- `Doc::str` and `Doc::get_str` borrow and return `None` for a string with escapes,
  which `Doc::text` reads.

## Features and SIMD

Strings, whitespace and number arrays are scanned 32 bytes at a time through
`fearless_simd`, at a level picked once per call, which puts a document of several
megabytes through in a few milliseconds.

- `std`, on by default: the level is the best the CPU has, detected at run time. Implies
  `alloc`.
- `alloc`: `parse_vec` and `Doc::u32s`.

Without `std` the crate is `no_std` and the level is the one the target guarantees at
compile time, SSE2 on x86-64 and Neon on aarch64, raised by `-C target-cpu` or
`-C target-feature`. Targets with no vector unit run plain scalar lanes. Without `alloc`
nothing allocates.

`no_std`, no `unsafe`. The minimum supported Rust version is 1.100.

Licensed under the MIT license, see `LICENSE`.
