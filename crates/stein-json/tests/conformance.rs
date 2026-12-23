//! RFC 8259 conformance, SIMD lane boundary, writer, and Doc reader edge-case tests.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_json::{ErrorKind, Kind, MAX_DEPTH, Node, ROOT, count, parse, write};

/// The nodes of `src`, or its error, on which every entry point must agree.
fn parse_owned(src: &[u8]) -> Result<Vec<Node>, stein_json::JsonError> {
    // One node takes a byte at least, so the table never runs out.
    let mut nodes = vec![Node::EMPTY; src.len() + 1];
    let parsed = parse(src, &mut nodes).map(|doc| doc.nodes().to_vec());
    assert_eq!(count(src), parsed.as_ref().map(Vec::len).map_err(|e| *e));
    #[cfg(feature = "alloc")]
    {
        let mut grown = Vec::new();
        let by_vec = stein_json::parse_vec(src, &mut grown).map(|doc| doc.nodes().to_vec());
        assert_eq!(by_vec, parsed, "parse_vec differs on {src:?}");
    }
    parsed
}

#[test]
fn rfc8259_valid_scalars_escapes_and_surrogates() {
    let scalars: &[(&[u8], Kind)] = &[
        (b"null", Kind::Null),
        (b"true", Kind::True),
        (b"false", Kind::False),
        (b"0", Kind::Number),
        (b"-0", Kind::Number),
        (b"0.0", Kind::Number),
        (b"-0.0", Kind::Number),
        (b"0e0", Kind::Number),
        (b"0e+0", Kind::Number),
        (b"0e-0", Kind::Number),
        (b"1.00", Kind::Number),
        (b"1e00", Kind::Number),
        (b"1E+007", Kind::Number),
        (b"-1234567890.0987654321e-42", Kind::Number),
        (b"\"\"", Kind::String),
        (b"\"\\u0000\"", Kind::String),
    ];
    for (sample, kind) in scalars {
        // Alone, in space, and as an element, where numbers take another path.
        let wrapped: [(Vec<u8>, usize); 3] = [
            (sample.to_vec(), 0),
            ([b" \t\r\n", *sample, b" \t\r\n"].concat(), 0),
            ([b"[", *sample, b" , ", *sample, b"]"].concat(), 2),
        ];
        for (src, index) in &wrapped {
            let mut nodes = [Node::EMPTY; 3];
            let doc = parse(src, &mut nodes).unwrap();
            assert_eq!(doc.nodes(), parse_owned(src).unwrap());
            assert_eq!(doc.nodes().len(), index + 1, "{src:?}");
            let node = *index as u32;
            assert_eq!(doc.kind(node), Some(*kind), "{src:?}");
            assert_eq!(doc.raw(node), *sample, "{src:?}");
        }
    }

    let empty_object = parse_owned(b" \t\r\n{\t\r\n }\t\r\n").unwrap();
    let empty_array = parse_owned(b" \t\r\n[\t\r\n ]\t\r\n").unwrap();
    assert_eq!(
        (empty_object.len(), empty_object[0].kind()),
        (1, Kind::Object)
    );
    assert_eq!((empty_array.len(), empty_array[0].kind()), (1, Kind::Array));
    let kinds = |src: &[u8]| -> Vec<Kind> {
        parse_owned(src)
            .unwrap()
            .iter()
            .map(|node| node.kind())
            .collect()
    };
    assert_eq!(
        kinds(b"[[],{},\"\",0,true,false,null]"),
        [
            Kind::Array,
            Kind::Array,
            Kind::Object,
            Kind::String,
            Kind::Number,
            Kind::True,
            Kind::False,
            Kind::Null
        ]
    );
    assert_eq!(kinds(b"{\"a\":1,\"a\":2}").len(), 5);

    let cases: &[(&[u8], &str)] = &[
        (b"\"\\u0000\"", "\0"),
        (b"\"\\b\\f\\n\\r\\t\\/\\\\\\\"\"", "\u{8}\u{c}\n\r\t/\\\""),
        (b"\"\x7f\"", "\x7f"),
        (b"\"\\ud800\\udc00\"", "\u{10000}"),
        (b"\"\\uDBFF\\uDFFF\"", "\u{10FFFF}"),
        (b"\"\\uD83D\\ude00\"", "\u{1F600}"),
        (b"\"\\ufffe\\uFFFF\"", "\u{FFFE}\u{FFFF}"),
    ];
    let mut nodes = [Node::EMPTY; 4];
    let mut decode_buf = [0u8; 32];
    for (raw_json, expected) in cases {
        let doc = parse(raw_json, &mut nodes).unwrap();
        let text = doc.text(ROOT).unwrap();
        assert_eq!(text.get(&mut decode_buf), Ok(*expected));
        assert!(text.eq_str(expected));
    }
}

#[test]
fn rfc8259_invalid_whitespace_bom_and_punctuation() {
    let invalid_docs: &[(&[u8], ErrorKind, u32)] = &[
        (b"", ErrorKind::Truncated, 0),
        (b"   \t\r\n", ErrorKind::Truncated, 6),
        (b"\xef\xbb\xbf{}", ErrorKind::BadByte, 0),
        (b"\x0b1", ErrorKind::BadByte, 0),
        (b"\x0c1", ErrorKind::BadByte, 0),
        (b"\xc2\xa01", ErrorKind::BadByte, 0),
        (b"'hello'", ErrorKind::BadByte, 0),
        (b"{a:1}", ErrorKind::BadKey, 1),
        (b"{'a':1}", ErrorKind::BadKey, 1),
        (b"{\"a\":1,}", ErrorKind::BadKey, 7),
        (b"[1,]", ErrorKind::BadByte, 3),
        (b"[,1]", ErrorKind::BadByte, 1),
        (b"[1,,2]", ErrorKind::BadByte, 3),
        (b"{\"a\":1 \"b\":2}", ErrorKind::BadByte, 7),
        (b"{\"a\":}", ErrorKind::BadByte, 5),
        (b"{\"a\"}", ErrorKind::BadByte, 4),
        (b"// comment\n1", ErrorKind::BadByte, 0),
        (b"/* comment */1", ErrorKind::BadByte, 0),
        (b"1 2", ErrorKind::Trailing, 2),
        (b"true false", ErrorKind::Trailing, 5),
        (b"null\x00", ErrorKind::Trailing, 4),
        (b"NaN", ErrorKind::BadByte, 0),
        (b"Infinity", ErrorKind::BadByte, 0),
        (b"-Infinity", ErrorKind::BadNumber, 0),
        (b"trve", ErrorKind::BadLiteral, 0),
        (b"[falsy]", ErrorKind::BadLiteral, 1),
        (b"nul1", ErrorKind::BadLiteral, 0),
        (b"tru", ErrorKind::Truncated, 0),
        (b"[nul]", ErrorKind::BadLiteral, 1),
        (b"TRUE", ErrorKind::BadByte, 0),
        (b"NULL", ErrorKind::BadByte, 0),
    ];
    for (sample, kind, at) in invalid_docs {
        assert_eq!(error_of(sample), (*kind, *at), "sample={sample:?}");
    }
}

#[test]
fn rfc8259_mismatched_and_unclosed_brackets() {
    let broken: &[(&[u8], ErrorKind, u32)] = &[
        (b"]", ErrorKind::BadByte, 0),
        (b"}", ErrorKind::BadByte, 0),
        (b"[}", ErrorKind::BadByte, 1),
        (b"[1}", ErrorKind::BadByte, 2),
        (b"{]", ErrorKind::BadKey, 1),
        (b"{\"a\":1]", ErrorKind::BadByte, 6),
        (b"[{\"a\":[1}]", ErrorKind::BadByte, 8),
        (b"[[1]}", ErrorKind::BadByte, 4),
        (b"{\"a\":{}]", ErrorKind::BadByte, 7),
        (b"[1]]", ErrorKind::Trailing, 3),
        (b"{}}", ErrorKind::Trailing, 2),
        (b"[", ErrorKind::Truncated, 1),
        (b"[ ", ErrorKind::Truncated, 2),
        (b"[1", ErrorKind::Truncated, 2),
        (b"[1,", ErrorKind::Truncated, 3),
        (b"[[1]", ErrorKind::Truncated, 4),
        (b"{\"a\":1", ErrorKind::Truncated, 6),
        (b"{\"a\":", ErrorKind::Truncated, 5),
        (b"{\"a\":{}", ErrorKind::Truncated, 7),
    ];
    for (sample, kind, at) in broken {
        let err = parse_owned(sample).unwrap_err();
        assert_eq!((err.kind(), err.at()), (*kind, *at), "sample={sample:?}");
    }

    let whole: &[u8] = br#"{"key":[1,-2.5e3,"a\u00e9\n",{"in":[true,false,null]},[]],"z":{}}"#;
    assert!(parse_owned(whole).is_ok());
    for cut in 0..whole.len() {
        assert!(parse_owned(&whole[..cut]).is_err(), "cut at {cut} parsed");
    }
}

#[test]
fn rfc8259_invalid_numbers() {
    // Broken inside the token, so the error is at its start.
    let broken = [
        "-",
        "--1",
        "-.5",
        "-Infinity",
        "1.",
        "-1.",
        "0.",
        "1.e1",
        "1.E-1",
        "1e",
        "1E",
        "1e+",
        "1e-",
        "1e+a",
        "1..2",
    ];
    // A whole number up to the byte at the offset, which cannot follow it.
    let cut_short = [
        ("01", 1),
        ("-01", 2),
        ("00", 1),
        ("-00", 2),
        ("0x10", 1),
        ("1_000", 1),
        ("1e1.5", 3),
        ("1e1e1", 3),
    ];
    let no_number = ["+1", "+0", ".5"];
    let samples = broken
        .iter()
        .map(|sample| (*sample, ErrorKind::BadNumber, ErrorKind::BadNumber, 0))
        .chain(
            cut_short
                .iter()
                .map(|(sample, at)| (*sample, ErrorKind::Trailing, ErrorKind::BadByte, *at)),
        )
        .chain(
            no_number
                .iter()
                .map(|sample| (*sample, ErrorKind::BadByte, ErrorKind::BadByte, 0)),
        );
    for (sample, at_root, in_array, at) in samples {
        assert_eq!(error_of(sample.as_bytes()), (at_root, at), "{sample}");
        let wrapped = format!("[{sample}]");
        assert_eq!(
            error_of(wrapped.as_bytes()),
            (in_array, at + 1),
            "{wrapped}"
        );
    }
}

/// The kind and offset of the error in `src`.
fn error_of(src: &[u8]) -> (ErrorKind, u32) {
    let error = parse_owned(src).unwrap_err();
    (error.kind(), error.at())
}

#[test]
fn rfc8259_invalid_strings_escapes_and_utf8() {
    for control_byte in 0x00u8..=0x1f {
        let raw = [b'"', b'a', control_byte, b'b', b'"'];
        let err = parse_owned(&raw).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Control, "byte={control_byte:#x}");
        assert_eq!(err.at(), 2, "byte={control_byte:#x}");
    }

    let bad_escapes: &[&[u8]] = &[
        b"\"\\'\"",
        b"\"\\a\"",
        b"\"\\0\"",
        b"\"\\v\"",
        b"\"\\x41\"",
        b"\"\\U00000041\"",
        b"\"\\u{41}\"",
        b"\"\\u\"",
        b"\"\\u1\"",
        b"\"\\u12\"",
        b"\"\\u123\"",
        b"\"\\u123g\"",
        b"\"\\ud800\"",
        b"\"\\udbff\"",
        b"\"\\udc00\"",
        b"\"\\udfff\"",
        b"\"\\udc00\\ud800\"",
        b"\"\\ud800\\u0041\"",
        b"\"\\ud800\\Udc00\"",
        b"\"\\ud800\\n\"",
        b"\"\\ud800\\udc0\"",
        b"\"\\ud800\\udc0g\"",
    ];
    for sample in bad_escapes {
        // At the backslash of the escape, the first one of a pair.
        assert_eq!(error_of(sample), (ErrorKind::BadEscape, 1), "{sample:?}");
        let mut later = b"[\"ab\\n".to_vec();
        later.extend_from_slice(&sample[1..]);
        later.push(b']');
        assert_eq!(error_of(&later), (ErrorKind::BadEscape, 6), "{later:?}");
    }
    // An escaped quote closes nothing, so the string runs off the end.
    assert_eq!(error_of(b"\"\\\""), (ErrorKind::Truncated, 3));

    let bad_utf8: &[(&[u8], u32)] = &[
        (b"\"\x80\"", 1),
        (b"\"\xff\"", 1),
        (b"\"\xc0\xaf\"", 1),
        (b"\"\xe0\x80\xaf\"", 1),
        (b"\"\xf0\x80\x80\xaf\"", 1),
        (b"\"\xed\xa0\x80\"", 1),
        (b"\"\xed\xbf\xbf\"", 1),
        (b"\"\xf4\x90\x80\x80\"", 1),
        (b"\"\xc3\"", 1),
        (b"\"\xe6\x97\"", 1),
        (b"\"\xf0\x9f\x98\"", 1),
        (b"\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\xff\"", 33),
        (b"\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\xff\"", 32),
        (b"\"\\n\xff\"", 3),
        (b"\"\xff\\n\"", 1),
    ];
    for (sample, expected_at) in bad_utf8 {
        let err = parse_owned(sample).unwrap_err();
        assert_eq!(
            (err.kind(), err.at()),
            (ErrorKind::Utf8, *expected_at),
            "sample={sample:?}"
        );
    }
}

#[test]
fn mixed_container_nesting_enforces_exact_max_depth() {
    let build_nested = |depth: usize| -> String {
        let mut out = String::new();
        for level in 0..depth {
            if level % 2 == 0 {
                out.push_str("{\"k\":");
            } else {
                out.push('[');
            }
        }
        out.push('0');
        for level in (0..depth).rev() {
            out.push(if level % 2 == 0 { '}' } else { ']' });
        }
        out
    };

    let at_limit = build_nested(MAX_DEPTH);
    assert!(parse_owned(at_limit.as_bytes()).is_ok());

    let past_limit = build_nested(MAX_DEPTH + 1);
    let err = parse_owned(past_limit.as_bytes()).unwrap_err();
    // Every object level is five bytes and every array level one.
    let too_deep = (MAX_DEPTH / 2 * 6) as u32;
    assert_eq!((err.kind(), err.at()), (ErrorKind::TooDeep, too_deep));
}

#[test]
fn digit_runs_simd_lane_boundaries_and_bad_tokens() {
    let base_valid = "[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24]";
    let valid_nodes = parse_owned(base_valid.as_bytes()).unwrap();
    let mut nodes = vec![Node::EMPTY; valid_nodes.len()];
    let doc = parse(base_valid.as_bytes(), &mut nodes).unwrap();
    let mut decoded = [0u32; 25];
    assert_eq!(doc.u32s_into(ROOT, &mut decoded), Some(25));
    for (idx, val) in decoded.iter().enumerate() {
        assert_eq!(*val, idx as u32);
    }

    // Every byte offset of a token within a 32 byte block, twice over. Two digits in the
    // first number move the rest to the other parity.
    for offset in 0..64usize {
        let mut prefix = String::new();
        if offset % 2 == 1 {
            prefix.push_str("10,");
        }
        while prefix.len() < offset {
            prefix.push_str(&format!("{},", prefix.len() % 10));
        }
        // An offset of one has no room for a number and its comma.
        if prefix.len() != offset {
            continue;
        }
        let before: Vec<&str> = prefix.split_terminator(',').collect();
        let after = [
            "1", "23", "3", "4", "5", "678", "7", "8", "9", "0", "1", "2", "3", "4",
        ];

        for valid_mid in ["0", "42", "-7", "0.5", "1e2", "4294967295", "4294967296"] {
            let input = format!("[{prefix}{valid_mid},{}]", after.join(","));
            assert_numbers(&input, &[&before[..], &[valid_mid], &after].concat());
        }
        for invalid_mid in ["00", "01", "09", "-01", "1.", "1e", "1a", "", ","] {
            let input = format!("[{prefix}{invalid_mid},{}]", after.join(","));
            assert!(parse_owned(input.as_bytes()).is_err(), "input={input}");
        }
    }
}

/// `input` is an array of exactly the numbers in `want`, as written.
fn assert_numbers(input: &str, want: &[&str]) {
    let mut nodes = parse_owned(input.as_bytes()).unwrap();
    let doc = parse(input.as_bytes(), &mut nodes).unwrap();
    assert_eq!(doc.len(ROOT), want.len(), "input={input}");
    let read: Vec<&str> = doc
        .children(ROOT)
        .map(|index| doc.number(index).unwrap())
        .collect();
    assert_eq!(read, want, "input={input}");
}

#[test]
fn doc_readers_numbers_escaped_keys_and_raw_roundtrip() {
    let src = concat!(
        "{",
        "\"min_i64\":-9223372036854775808,",
        "\"max_i64\":9223372036854775807,",
        "\"max_u64\":18446744073709551615,",
        "\"over_u64\":18446744073709551616,",
        "\"neg_zero\":-0,",
        "\"neg_zero_f\":-0.0,",
        "\"huge_pos\":1e500,",
        "\"huge_neg\":-1e500,",
        "\"tiny\":1e-500,",
        "\"dup\":1,",
        "\"d\\u0075p\":2,",
        "\"k\\ud83d\\ude00\":\"v\\/1\",",
        "\"arr\":[0,4294967295,1]",
        "}"
    )
    .as_bytes();

    let needed = count(src).unwrap();
    let mut nodes = vec![Node::EMPTY; needed];
    let doc = parse(src, &mut nodes).unwrap();

    assert_eq!(doc.get_i64(ROOT, "min_i64"), Some(i64::MIN));
    assert_eq!(doc.get_i64(ROOT, "max_i64"), Some(i64::MAX));
    assert_eq!(doc.u64(doc.get(ROOT, "max_u64").unwrap()), Some(u64::MAX));
    assert_eq!(doc.i64(doc.get(ROOT, "max_u64").unwrap()), None);
    assert_eq!(doc.u64(doc.get(ROOT, "over_u64").unwrap()), None);
    assert_eq!(doc.get_i64(ROOT, "neg_zero"), Some(0));
    assert_eq!(doc.u64(doc.get(ROOT, "neg_zero").unwrap()), None);

    let neg_zero_f = doc.f64(doc.get(ROOT, "neg_zero_f").unwrap()).unwrap();
    assert_eq!(neg_zero_f, 0.0);
    assert!(neg_zero_f.is_sign_negative());
    assert_eq!(
        doc.f64(doc.get(ROOT, "huge_pos").unwrap()),
        Some(f64::INFINITY)
    );
    assert_eq!(
        doc.f64(doc.get(ROOT, "huge_neg").unwrap()),
        Some(f64::NEG_INFINITY)
    );
    assert_eq!(doc.f64(doc.get(ROOT, "tiny").unwrap()), Some(0.0));

    assert_eq!(doc.get_i64(ROOT, "dup"), Some(2));
    let emoji_text = doc.get_text(ROOT, "k\u{1F600}").unwrap();
    assert!(emoji_text.eq_str("v/1"));
    assert_eq!(doc.get_str(ROOT, "k\u{1F600}"), None);

    // Every node's raw slice is itself valid JSON of the same kind.
    let mut sub_nodes = vec![Node::EMPTY; needed];
    for idx in 0..doc.nodes().len() as u32 {
        let raw_slice = doc.raw(idx);
        let sub = parse(raw_slice, &mut sub_nodes).unwrap();
        assert_eq!(sub.kind(ROOT), doc.kind(idx));
    }
}

#[test]
#[cfg(feature = "alloc")]
fn doc_u32s_reserves_once_and_only_after_a_number() {
    let mut src = String::from("[null,[");
    for idx in 0..5000 {
        if idx > 0 {
            src.push(',');
        }
        src.push('1');
    }
    src.push_str("]]");

    let mut nodes = Vec::new();
    let doc = stein_json::parse_vec(src.as_bytes(), &mut nodes).unwrap();
    let mut out = Vec::new();
    assert_eq!(doc.u32s(ROOT, &mut out), None);
    assert!(out.is_empty());
    assert_eq!(out.capacity(), 0);

    let inner = doc.index(ROOT, 1).unwrap();
    assert_eq!(doc.u32s(inner, &mut out), Some(5000));
    assert_eq!(out.capacity(), 5000, "grew more than once");
    src.insert_str(src.len() - 2, ",null");
    let doc = stein_json::parse_vec(src.as_bytes(), &mut nodes).unwrap();
    let mut late = Vec::new();
    assert_eq!(doc.u32s(doc.index(ROOT, 1).unwrap(), &mut late), None);
    assert_eq!((late.len(), late.capacity()), (5000, 5001));
}

#[test]
fn write_roundtrips_all_control_bytes_and_block_boundaries() {
    let mut all_controls = String::new();
    for code in 0x00u8..=0x7fu8 {
        all_controls.push(char::from(code));
    }
    all_controls.push_str("alpha beta gamma \u{e9} \u{65e5}\u{672c} \u{1F600}");

    let mut out = vec![0u8; all_controls.len() * 6 + 16];
    let end = write::string(&mut out, 0, &all_controls).unwrap();
    let mut nodes = [Node::EMPTY; 1];
    let doc = parse(&out[..end], &mut nodes).unwrap();
    let mut decoded = vec![0u8; all_controls.len() * 6];
    assert_eq!(
        doc.text(ROOT).unwrap().get(&mut decoded),
        Ok(all_controls.as_str())
    );
    assert_eq!(
        write::string(&mut out[..end - 1], 0, &all_controls),
        Err(write::Full)
    );

    let items = [
        "",
        "plain",
        "a\"b\\c\nd\r\t\u{0}\u{1f}",
        "01234567890123456789012345678901\"",
    ];
    let mut arr_out = vec![0u8; 512];
    let arr_end = write::string_array(&mut arr_out, 0, &items).unwrap();
    let mut arr_nodes = [Node::EMPTY; 8];
    let arr_doc = parse(&arr_out[..arr_end], &mut arr_nodes).unwrap();
    assert_eq!(arr_doc.len(ROOT), items.len());
    for (idx, expected) in items.iter().enumerate() {
        let node_idx = arr_doc.index(ROOT, idx).unwrap();
        assert!(arr_doc.text(node_idx).unwrap().eq_str(expected));
    }
    assert_eq!(
        write::string_array(&mut arr_out[..arr_end - 1], 0, &items),
        Err(write::Full)
    );
    let past_end = arr_out.len() + 1;
    assert_eq!(
        write::string_array(&mut arr_out, past_end, &[]),
        Err(write::Full)
    );
}
