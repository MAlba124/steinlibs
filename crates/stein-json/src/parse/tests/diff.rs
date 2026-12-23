//! Differential tests. The lane parser, its counter and `parse_vec` must
//! agree with the byte at a time original on every input: the same nodes,
//! or the same error at the same byte. Inputs are the generated corpora,
//! their truncations and corruptions, random documents, and strings built
//! to put every kind of trouble on every lane offset.

use std::string::String;
use std::sync::LazyLock;
use std::vec;
use std::vec::Vec;

use fearless_simd::Level;

use super::corpus::{self, Rng};
use crate::oracle;
use crate::parse::{count_at, parse_at};
use crate::{ErrorKind, Node};

/// Every SIMD level the host runs and the scalar fallback.
static LEVELS: LazyLock<Vec<Level>> = LazyLock::new(crate::test_levels);

fn shown(src: &[u8]) -> String {
    let s = String::from_utf8_lossy(&src[..src.len().min(120)]);
    if src.len() > 120 {
        std::format!("{s}... ({} bytes)", src.len())
    } else {
        s.into_owned()
    }
}

/// Every entry point at every level agrees with the oracle on `src`.
fn same(src: &[u8]) {
    let want = oracle::count(src);
    // A node takes at least one byte, so this always holds them all.
    let cap = src.len() + 1;
    let mut a = vec![Node::EMPTY; cap];
    let mut b = vec![Node::EMPTY; cap];
    let ra = oracle::parse(src, &mut a);
    if let Ok(n) = ra {
        assert_eq!(want, Ok(n));
    }
    for &level in LEVELS.iter() {
        let counted = count_at(level, src);
        assert_eq!(counted, want, "count at {level:?} of {}", shown(src));
        let rb = parse_at(level, src, &mut b).map(|d| d.nodes().len());
        assert_eq!(rb, ra, "parse at {level:?} of {}", shown(src));
        if let Ok(n) = ra {
            assert!(a[..n] == b[..n], "nodes at {level:?} of {}", shown(src));
        }
        #[cfg(feature = "alloc")]
        same_vec(level, src, ra, &a);
    }
}

/// `parse_vec` at `level` gives the oracle's result `ra` and nodes `want`.
#[cfg(feature = "alloc")]
fn same_vec(level: Level, src: &[u8], ra: Result<usize, crate::JsonError>, want: &[Node]) {
    let mut v = Vec::new();
    let rv = crate::parse::parse_vec_at(level, src, &mut v).map(|d| d.nodes().len());
    assert_eq!(rv, ra, "parse_vec at {level:?} of {}", shown(src));
    if let Ok(n) = ra {
        assert!(
            v[..n] == want[..n],
            "vec nodes at {level:?} of {}",
            shown(src)
        );
    }
}

/// A slice too short fails at the same node either way, at every level.
fn short(src: &[u8]) {
    let Ok(n) = oracle::count(src) else {
        return;
    };
    for len in [0, 1, n / 2, n.saturating_sub(1)] {
        if len >= n {
            continue;
        }
        let mut a = vec![Node::EMPTY; len];
        let mut b = vec![Node::EMPTY; len];
        let ra = oracle::parse(src, &mut a);
        assert_eq!(ra.map_err(|e| e.kind), Err(ErrorKind::TooManyNodes));
        for &level in LEVELS.iter() {
            let rb = parse_at(level, src, &mut b).map(|d| d.nodes().len());
            assert_eq!(rb, ra, "{len} nodes at {level:?} for {}", shown(src));
        }
    }
}

/// Each test level dispatches as itself, so a run at it is not quietly
/// raised to a better one, and the scalar fallback is among them.
#[test]
fn levels_dispatch_as_named() {
    assert!(LEVELS.last().is_some_and(|level| level.is_fallback()));
    #[cfg(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64"))]
    assert!(LEVELS.len() >= 2, "a vector level besides the fallback");
    for &level in LEVELS.iter() {
        let ran = fearless_simd::dispatch!(level, simd => fearless_simd::Simd::level(simd));
        assert_eq!(
            core::mem::discriminant(&ran),
            core::mem::discriminant(&level),
            "{level:?} ran as {ran:?}"
        );
    }
}

#[test]
fn corpora_agree() {
    for c in corpus::small() {
        same(c.text.as_bytes());
        short(c.text.as_bytes());
    }
}

/// Every prefix of the small documents and a spread of the larger ones.
#[test]
fn truncations_agree() {
    for c in corpus::small() {
        let src = c.text.as_bytes();
        let step = (src.len() / 400).max(1);
        for cut in (0..src.len()).step_by(step) {
            same(&src[..cut]);
        }
        for cut in src.len().saturating_sub(80)..src.len() {
            same(&src[..cut]);
        }
    }
}

const ALPHABET: &[u8] = b"{}[]\",:\\u0 \n\xff\xc3\x01ent-.9";

fn mutate(rng: &mut Rng, src: &mut Vec<u8>) {
    for _ in 0..rng.below(4) + 1 {
        if src.is_empty() {
            return;
        }
        let i = rng.below(src.len());
        match rng.below(3) {
            0 => src[i] = rng.next() as u8,
            1 => {
                src.remove(i);
            }
            _ => src.insert(i, ALPHABET[rng.below(ALPHABET.len())]),
        }
    }
}

#[test]
fn mutations_agree() {
    let mut rng = Rng(11);
    let base: Vec<Vec<u8>> = corpus::small()
        .into_iter()
        .map(|c| c.text.into_bytes())
        .collect();
    for round in 0..3000 {
        let mut src = base[round % base.len()].clone();
        if src.len() > 4000 {
            // Corrupt a window so the error lands in varied context.
            let at = rng.below(src.len() - 3000);
            src = src[at..at + 3000].to_vec();
        }
        mutate(&mut rng, &mut src);
        same(&src);
    }
}

const PIECES: &[&str] = &[
    "plain",
    " ",
    "é",
    "日本",
    "😀",
    "\\n",
    "\\\"",
    "\\\\",
    "\\/",
    "\\b",
    "\\f",
    "\\r",
    "\\t",
    "\\u0041",
    "\\u00e9",
    "\\ud83d\\ude00",
    "\\uD83D\\uDE00",
    "0123456789abcdef",
    "\t",
    "\u{7f}",
];

fn ws(rng: &mut Rng, out: &mut Vec<u8>) {
    let n = match rng.below(8) {
        0 => rng.below(70),
        1..=4 => rng.below(3),
        _ => 0,
    };
    for _ in 0..n {
        out.push(b" \n\t\r"[rng.below(4)]);
    }
}

fn gen_string(rng: &mut Rng, out: &mut Vec<u8>) {
    out.push(b'"');
    for _ in 0..rng.below(12) {
        out.extend_from_slice(PIECES[rng.below(PIECES.len())].as_bytes());
    }
    out.push(b'"');
}

fn gen_number(rng: &mut Rng, out: &mut Vec<u8>) {
    let s = match rng.below(8) {
        0 => "0",
        1 => "-0",
        2 => "12345678901234567890",
        3 => "1.5",
        4 => "-1.25e+10",
        5 => "1E-2",
        6 => "3e5",
        _ => "7",
    };
    out.extend_from_slice(s.as_bytes());
}

/// A random valid value, `depth` levels of containers at most.
fn gen_value(rng: &mut Rng, depth: usize, out: &mut Vec<u8>) {
    ws(rng, out);
    match rng.below(if depth == 0 { 5 } else { 7 }) {
        0 => out.extend_from_slice(b"null"),
        1 => out.extend_from_slice(b"true"),
        2 => out.extend_from_slice(b"false"),
        3 => gen_number(rng, out),
        4 => gen_string(rng, out),
        5 => {
            out.push(b'[');
            let n = rng.below(5);
            for i in 0..n {
                if i > 0 {
                    ws(rng, out);
                    out.push(b',');
                }
                gen_value(rng, depth - 1, out);
            }
            ws(rng, out);
            out.push(b']');
        }
        _ => {
            out.push(b'{');
            let n = rng.below(5);
            for i in 0..n {
                if i > 0 {
                    ws(rng, out);
                    out.push(b',');
                }
                ws(rng, out);
                gen_string(rng, out);
                ws(rng, out);
                out.push(b':');
                gen_value(rng, depth - 1, out);
            }
            ws(rng, out);
            out.push(b'}');
        }
    }
    ws(rng, out);
}

#[test]
fn random_documents_agree() {
    let mut rng = Rng(12);
    for _ in 0..4000 {
        let mut src = Vec::new();
        gen_value(&mut rng, 4, &mut src);
        same(&src);
        short(&src);
        mutate(&mut rng, &mut src);
        same(&src);
    }
}

#[test]
fn nesting_agrees() {
    for depth in [1, 31, 32, 33, 127, 128, 129, 130, 300] {
        let mut s = String::new();
        for d in 0..depth {
            s.push(if d % 3 == 0 { '{' } else { '[' });
            if d % 3 == 0 {
                s.push_str("\"k\":");
            }
        }
        s.push('1');
        for d in (0..depth).rev() {
            s.push(if d % 3 == 0 { '}' } else { ']' });
        }
        same(s.as_bytes());
        same(&s.as_bytes()[..s.len() / 2]);
        same(&"[".repeat(depth).into_bytes());
    }
}

/// A string of `len` plain bytes with `bad` written over offset `at`, in a
/// document and on its own.
fn string_with(len: usize, at: usize, bad: &[u8]) -> Vec<u8> {
    let mut s = vec![b'a'; len];
    for (k, &b) in bad.iter().enumerate() {
        if let Some(slot) = s.get_mut(at + k) {
            *slot = b;
        }
    }
    let mut doc = Vec::from(&b"{\"key\":\""[..]);
    doc.extend_from_slice(&s);
    doc.extend_from_slice(b"\",\"n\":1}");
    doc
}

const BAD: &[&[u8]] = &[
    b"\x01",
    b"\x1f",
    b"\x7f",
    b"\xff",
    b"\xc3",
    b"\xc3\xa9",
    b"\xe6\x97\xa5",
    b"\xf0\x9f\x98\x80",
    b"\xc0\x80",
    b"\xed\xa0\x80",
    b"\x80",
    b"\xf5\x80\x80\x80",
    b"\\",
    b"\\n",
    b"\\x",
    b"\\u",
    b"\\u00",
    b"\\u00e9",
    b"\\ud800",
    b"\\ud800\\udc00",
    b"\\udc00",
    b"\"",
    b"\\\"",
];

/// Every kind of trouble at every offset of strings around the lane
/// boundaries, and truncated at every point.
#[test]
fn lane_offsets_agree() {
    let mut lens: Vec<usize> = (0..=40).collect();
    lens.extend(58..=70);
    lens.extend([95, 96, 97, 127, 128, 129, 1000]);
    for &len in &lens {
        for bad in BAD {
            for at in (0..len.min(40)).chain(len.saturating_sub(6)..len + 1) {
                same(&string_with(len, at, bad));
            }
        }
        let doc = string_with(len, 0, b"");
        for cut in 0..doc.len() {
            same(&doc[..cut]);
        }
    }
}

#[test]
fn long_strings_agree() {
    let mut rng = Rng(13);
    for k in [0usize, 1, 7, 31, 32, 33, 64, 500] {
        let mut s = String::from("[\"");
        for i in 0..100_000 {
            if k > 0 && i % k == 0 {
                s.push_str(PIECES[rng.below(PIECES.len())]);
            } else {
                s.push('x');
            }
        }
        s.push_str("\"]");
        same(s.as_bytes());
        let mut bytes = s.into_bytes();
        bytes[50_000] = 0x02;
        same(&bytes);
        bytes[40_000] = 0xff;
        same(&bytes);
    }
}

/// A token at every byte offset of two blocks, after a run of digits and commas of either
/// parity, with digits on both sides.
#[test]
fn digit_runs_agree_at_every_offset() {
    let after = "1,23,3,4,5,678,7,8,9,0,1,2,3,4";
    for offset in (0..64usize).filter(|offset| *offset != 1) {
        let prefix = match offset % 2 {
            0 => "7,".repeat(offset / 2),
            _ => std::format!("10,{}", "7,".repeat((offset - 3) / 2)),
        };
        for (token, valid) in [
            ("0", true),
            ("42", true),
            ("-7", true),
            ("0.5", true),
            ("1e2", true),
            ("4294967296", true),
            ("00", false),
            ("-01", false),
            ("1.", false),
            ("1a", false),
            ("", false),
            (",", false),
        ] {
            let src = std::format!("[{prefix}{token},{after}]");
            same(src.as_bytes());
            assert_eq!(oracle::count(src.as_bytes()).is_ok(), valid, "{src}");
        }
    }
}

#[test]
fn numbers_and_whitespace_agree() {
    for n in [
        "0",
        "-0",
        "-",
        "1.",
        "1.e5",
        ".5",
        "1e",
        "1e+",
        "1E5",
        "-1.5E-7",
        "01",
        "00",
        "-01",
        "1e5.5",
        "1+1",
        "9".repeat(400).as_str(),
        "+1",
        "1 ",
        " 1",
        "1_",
        "0x10",
        "1e1e1",
        "--1",
        "1..2",
    ] {
        same(n.as_bytes());
        same(std::format!("[{n},{n}]").as_bytes());
        same(std::format!("{{\"a\":{n}}}").as_bytes());
    }
    for run in [0usize, 1, 2, 31, 32, 33, 63, 64, 65, 200] {
        let sp = " ".repeat(run);
        let nl = "\n\t\r ".repeat(run / 4 + 1);
        for w in [&sp, &nl] {
            same(std::format!("{w}[{w}1{w},{w}\"a\"{w}]{w}").as_bytes());
            same(std::format!("{w}{{{w}\"a\"{w}:{w}true{w}}}{w}").as_bytes());
            same(w.as_bytes());
            same(std::format!("{w}\x0b1").as_bytes());
            same(std::format!("[1{w}").as_bytes());
        }
    }
    for lit in [
        "t", "tr", "tru", "true", "trux", "nul", "null", "nulL", "f", "fals", "false",
    ] {
        same(lit.as_bytes());
        same(std::format!("[{lit}]").as_bytes());
    }
    same(b"");
    same(b"]");
    same(b"}");
    same(b",");
    same(b"[1,]");
    same(b"{\"a\":1,}");
    same(b"{\"a\" 1}");
    same(b"{1:2}");
    same(b"[1 2]");
    same(b"\"a\" \"b\"");
}
