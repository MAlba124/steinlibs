//! Against zlib, both ways, through Python's `zlib` and `gzip` modules and
//! the `gzip` program. What this crate writes they decode, sync flushed
//! prefixes included, and what they write this crate decodes.
//!
//! Ignored by default, it needs nix and fetches both on first use:
//!
//! ```text
//! cargo test -p stein-flate --test interop -- --ignored --nocapture
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use stein_flate::deflate::{Small, Standard};
use stein_flate::wrap::Format;
use stein_flate::{Deflater, Flush, Frame, Level, Step, gunzip, inflate, unzlib};

const LEVELS: [Level; 4] = [Level::Fastest, Level::Fast, Level::Default, Level::High];
const FORMATS: [(Format, &str); 3] = [
    (Format::Raw, "raw"),
    (Format::Zlib, "zlib"),
    (Format::Gzip, "gz"),
];

/// The other side. Checks every stream in the directory against its plain
/// file, then writes its own streams of every plain file for the way back.
const SCRIPT: &str = r#"
import glob, gzip, os, subprocess, sys, zlib
d = sys.argv[1]
WBITS = {'raw': -15, 'zlib': 15, 'gz': 31}
checks = 0
for path in sorted(glob.glob(os.path.join(d, '*.ours.*'))):
    if path.endswith('.marks'):
        continue
    stem, _, tail = os.path.basename(path).partition('.ours.')
    fmt = tail.rsplit('.', 1)[-1]
    plain = open(os.path.join(d, stem + '.plain'), 'rb').read()
    packed = open(path, 'rb').read()
    o = zlib.decompressobj(WBITS[fmt])
    got = o.decompress(packed) + o.flush()
    assert got == plain, path
    assert o.eof and o.unused_data == b'', path
    checks += 1
    # In small pieces, the way a socket may deliver it.
    step = 1 if len(packed) < 20000 else 37
    o = zlib.decompressobj(WBITS[fmt])
    got = b''.join(o.decompress(packed[i:i + step]) for i in range(0, len(packed), step))
    assert got + o.flush() == plain, path
    checks += 1
    for line in open(path + '.marks'):
        at, n = map(int, line.split())
        o = zlib.decompressobj(WBITS[fmt])
        assert o.decompress(packed[:n]) == plain[:at], (path, at)
        assert packed[n - 4:n] == b'\x00\x00\xff\xff', (path, at)
        checks += 1
    if fmt == 'gz':
        assert gzip.decompress(packed) == plain, path
        assert subprocess.run(['gzip', '-t', path]).returncode == 0, path
        out = subprocess.run(['gzip', '-dc', path], stdout=subprocess.PIPE).stdout
        assert out == plain, path
        checks += 3
theirs = 0
for path in sorted(glob.glob(os.path.join(d, '*.plain'))):
    plain = open(path, 'rb').read()
    stem = path[:-len('.plain')]
    for level in (0, 1, 6, 9):
        for fmt, wbits in WBITS.items():
            for how, mode in (('whole', None), ('sync', zlib.Z_SYNC_FLUSH), ('full', zlib.Z_FULL_FLUSH)):
                c = zlib.compressobj(level, zlib.DEFLATED, wbits)
                if mode is None:
                    out = c.compress(plain)
                else:
                    cut = len(plain) // 3
                    out = c.compress(plain[:cut]) + c.flush(mode)
                    out += c.compress(plain[cut:2 * cut]) + c.flush(mode) + c.compress(plain[2 * cut:])
                out += c.flush()
                open('%s.theirs.%d.%s.%s' % (stem, level, how, fmt), 'wb').write(out)
                theirs += 1
    for level in (1, 6, 9):
        out = subprocess.run(['gzip', '-%d' % level, '-c', path], stdout=subprocess.PIPE).stdout
        open('%s.theirs.%d.cli.gz' % (stem, level), 'wb').write(out)
        theirs += 1
print('ok', checks, 'checks,', theirs, 'streams written')
"#;

fn noise(seed: u32, n: usize) -> Vec<u8> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (s >> 24) as u8
        })
        .collect()
}

/// Short and long, text and binary, what compresses and what does not.
fn corpus() -> Vec<(String, Vec<u8>)> {
    let exe = std::env::current_exe().unwrap();
    let mut binary = std::fs::read(exe).unwrap();
    binary.truncate(400_000);
    let source: Vec<u8> = [
        &include_bytes!("../src/deflate.rs")[..],
        include_bytes!("../src/deflate/lz.rs"),
        include_bytes!("../src/inflate.rs"),
        include_bytes!("../src/wrap.rs"),
        include_bytes!("../src/lut.rs"),
        include_bytes!("../src/huff.rs"),
    ]
    .concat();
    let mut mixed = source[..30_000].to_vec();
    mixed.extend(noise(7, 40_000));
    mixed.extend(vec![0u8; 70_000]);
    mixed.extend_from_slice(&source[..50_000]);
    vec![
        ("empty".into(), Vec::new()),
        ("one".into(), vec![b'x']),
        ("hello".into(), b"hello, hello, hello world".to_vec()),
        ("zeros".into(), vec![0u8; 100_000]),
        ("noise".into(), noise(1, 70_000)),
        (
            "edge".into(),
            source.iter().copied().cycle().take(65_536).collect(),
        ),
        ("source".into(), source),
        ("binary".into(), binary),
        ("mixed".into(), mixed),
    ]
}

/// The stream, and where each sync flush left the plain and packed
/// offsets. Input in pieces, a sync at each third when asked.
fn pack<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    format: Format,
    data: &[u8],
    sync: bool,
) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut f = Frame::new(format);
    let mut out = vec![0u8; Deflater::<W, H, C, S>::bound(data.len(), 2) + 18];
    let (mut at, mut w, mut marks) = (0, 0, Vec::new());
    let third = data.len() / 3;
    loop {
        let stop = [third, 2 * third].into_iter().find(|&s| sync && s > at);
        let end = (at + 4096).min(stop.unwrap_or(data.len()));
        let flush = match end {
            e if e == data.len() => Flush::Finish,
            e if Some(e) == stop => Flush::Sync,
            _ => Flush::None,
        };
        let t = f.deflate(d, &data[at..end], &mut out[w..], flush);
        assert_eq!(t.read, end - at, "the output was sized by the bound");
        at = end;
        w += t.written;
        match (t.step, flush) {
            (Step::Done, _) => break,
            (Step::NeedInput, Flush::Sync) => marks.push((at, w)),
            (Step::NeedInput, _) => {}
            (Step::OutputFull, _) => panic!("the bound did not hold"),
        }
    }
    out.truncate(w);
    (out, marks)
}

fn write_ours(dir: &Path, name: &str, data: &[u8]) -> usize {
    let mut standard = Box::new(Standard::new(Level::Default));
    let mut small = Box::new(Small::new(Level::Default));
    let mut n = 0;
    let levels = LEVELS.into_iter().enumerate();
    let cases = levels.flat_map(|l| FORMATS.map(|f| (l, f)));
    for (((l, level), (format, ext)), sync) in cases.flat_map(|c| [(c, false), (c, true)]) {
        standard.reset(level);
        small.reset(level);
        let a = pack(&mut *standard, format, data, sync);
        let b = pack(&mut *small, format, data, sync);
        let how = if sync { "sync" } else { "whole" };
        for (state, stream) in [("standard", a), ("small", b)] {
            let path = dir.join(format!("{name}.ours.{state}.{l}.{how}.{ext}"));
            save(path, stream);
            n += 1;
        }
    }
    n
}

/// A stream, and beside it where its sync flushes fell.
fn save(path: PathBuf, (bytes, marks): (Vec<u8>, Vec<(usize, usize)>)) {
    std::fs::write(&path, bytes).unwrap();
    let text = marks.iter().fold(String::new(), |mut s, (at, w)| {
        writeln!(s, "{at} {w}").unwrap();
        s
    });
    let mut marks_path = path.into_os_string();
    marks_path.push(".marks");
    std::fs::write(marks_path, text).unwrap();
}

/// Decode one of their streams with this crate and hold it to the plain
/// bytes.
fn read_theirs(path: &Path, plain: &[u8]) {
    let packed = std::fs::read(path).unwrap();
    let mut out = vec![0u8; plain.len()];
    let ext = path.extension().unwrap().to_str().unwrap();
    let got = match ext {
        "raw" => inflate(&packed, &mut out),
        "zlib" => unzlib(&packed, &mut out),
        _ => gunzip(&packed, &mut out),
    };
    assert_eq!(got, Ok(plain.len()), "{}", path.display());
    assert!(out == plain, "{} decoded wrong", path.display());
}

#[test]
#[ignore = "needs nix for python3 and gzip"]
fn zlib_decodes_what_this_writes_and_this_decodes_what_zlib_writes() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("flate-interop");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let corpus = corpus();
    let mut ours = 0;
    for (name, data) in &corpus {
        std::fs::write(dir.join(format!("{name}.plain")), data).unwrap();
        ours += write_ours(&dir, name, data);
    }
    let script = dir.join("check.py");
    std::fs::write(&script, SCRIPT).unwrap();
    let run = Command::new("nix")
        .args(["shell", "nixpkgs#python3", "nixpkgs#gzip", "-c", "python3"])
        .arg(&script)
        .arg(&dir)
        .output()
        .expect("nix runs");
    let said = String::from_utf8_lossy(&run.stdout);
    let errors = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "their side failed: {said}\n{errors}");
    assert!(said.starts_with("ok "), "{said}");
    let mut theirs = 0;
    for (name, data) in &corpus {
        let prefix = format!("{name}.theirs.");
        let files = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
        for path in files.filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(&prefix)
        }) {
            read_theirs(&path, data);
            theirs += 1;
        }
    }
    eprintln!("{ours} of our streams, their side said: {}", said.trim());
    eprintln!("{theirs} of their streams decoded here");
    assert!(theirs >= corpus.len() * 39);
    let _ = std::fs::remove_dir_all(&dir);
}
