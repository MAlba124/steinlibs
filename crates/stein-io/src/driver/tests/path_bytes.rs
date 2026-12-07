//! Path bytes the driver copies into a buffer for the kernel, which reads them as a C string.

use super::*;

fn check_a_path_with_a_nul_inside_is_refused(back: Backend) {
    driver!(io, back, ops = 8, bufs = 4, size = 1024);
    let d = std::env::temp_dir().join(format!("stein-io-nul-{}-{back:?}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("dir");
    let real = d.join("real");
    std::fs::write(&real, b"kept").expect("seed");
    let real = path_bytes(&real);
    let mut cut = real.clone();
    cut.extend_from_slice(b"\0.missing");
    let at = real.len();
    let nul = |r: Result<OpId, IoError>| matches!(r, Err(IoError::NulInPath { at: found }) if found == at);
    assert!(nul(io.open(&cut)), "{back:?} open");
    assert!(nul(io.open_rw(&cut)), "{back:?} open_rw");
    assert!(nul(io.stat(&cut)), "{back:?} stat");
    assert!(nul(io.unlink(CWD, &cut, false)), "{back:?} unlink");
    assert!(
        nul(io.mkdir(CWD, &cut, crate::Mode::from_raw_mode(0o700))),
        "{back:?} mkdir"
    );
    assert!(
        nul(io.rename(CWD, &cut, CWD, b"elsewhere")),
        "{back:?} rename from"
    );
    let mut to = b"elsewhere".to_vec();
    to.push(0);
    let tail = to.len() - 1;
    assert!(
        matches!(io.rename(CWD, &real, CWD, &to), Err(IoError::NulInPath { at }) if at == tail),
        "{back:?} rename to"
    );
    assert_eq!(
        io.bufs().available(),
        4,
        "{back:?} a refused path kept its buffer"
    );
    assert_eq!(io.in_flight(), 0, "{back:?}");
    assert_eq!(std::fs::read(d.join("real")).expect("still there"), b"kept");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_path_with_a_nul_inside_is_refused() {
    for back in backends() {
        check_a_path_with_a_nul_inside_is_refused(back);
    }
}

/// A rename holds two paths and two NULs, so a buffer of one byte has no room for it,
/// empty paths or not, and keeps its buffer.
fn check_a_rename_on_one_byte_buffers_is_refused(back: Backend) {
    driver!(io, back, ops = 8, bufs = 4, size = 1);
    let refused = io.rename(CWD, b"", CWD, b"");
    assert!(
        matches!(refused, Err(IoError::TooLong { len: 2, max: 1 })),
        "{back:?} {refused:?}"
    );
    assert_eq!(
        io.bufs().available(),
        4,
        "{back:?} a refused rename kept its buffer"
    );
}

#[test]
fn a_rename_on_one_byte_buffers_is_refused() {
    for back in backends() {
        check_a_rename_on_one_byte_buffers_is_refused(back);
    }
}
