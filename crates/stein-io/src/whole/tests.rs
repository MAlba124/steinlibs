//! Whole files on both backends, through the same calls the public helpers make.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use super::*;
use crate::queue::Backend;

/// The driver of one call on `backend`.
fn own_on(backend: Backend) -> Result<Io, WholeError> {
    Ok(Io::with_backend(Storage::new(4, 4), PATH_BYTES, backend)?)
}

/// The backends this machine starts.
fn drivers() -> Vec<(Backend, Io)> {
    [Backend::Uring, Backend::READINESS]
        .into_iter()
        .filter_map(|b| own_on(b).ok().map(|io| (b, io)))
        .collect()
}

fn scratch(name: &str, back: Backend) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "stein-io-whole-{}-{name}-{back:?}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn bytes(p: &std::path::Path) -> &[u8] {
    p.as_os_str().as_bytes()
}

/// Every byte value, in a length that is no multiple of the chunk.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn a_file_reads_back_whole_in_any_chunk() {
    assert!(!drivers().is_empty(), "no backend started");
    for (back, mut io) in drivers() {
        let d = scratch("read", back);
        for (len, chunk) in [(0, 64), (1, 64), (5000, 64), (5000, 7), (70_000, 1 << 26)] {
            let path = d.join(format!("f{len}-{chunk}"));
            let want = pattern(len);
            std::fs::write(&path, &want).expect("seed");
            let got = read_in(&mut io, bytes(&path), chunk).expect("read");
            assert!(got == want, "{back:?} {len} bytes in chunks of {chunk}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn a_write_creates_then_truncates() {
    for (back, mut io) in drivers() {
        let d = scratch("write", back);
        let path = d.join("out");
        let long = pattern(9000);
        write_in(&mut io, bytes(&path), long.clone().into_boxed_slice(), 1000).expect("write");
        assert!(std::fs::read(&path).expect("read back") == long, "{back:?}");
        write_in(&mut io, bytes(&path), Box::from(&b"short"[..]), 1000).expect("rewrite");
        assert_eq!(
            std::fs::read(&path).expect("read back"),
            b"short",
            "{back:?} truncates"
        );
        write_in(&mut io, bytes(&path), Box::default(), 1000).expect("empty");
        assert_eq!(std::fs::metadata(&path).expect("meta").len(), 0);
        let got = read_in(&mut io, bytes(&path), CHUNK).expect("read");
        assert!(got.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn failures_name_the_op_and_errno() {
    for (back, mut io) in drivers() {
        let d = scratch("fail", back);
        let missing = d.join("missing");
        match read_in(&mut io, bytes(&missing), CHUNK) {
            Err(WholeError::Os { op, errno }) => {
                assert_eq!((op, errno), (Kind::Open, Errno::NOENT), "{back:?}");
            }
            other => panic!("{back:?} read of a missing file gave {other:?}"),
        }
        let deep = d.join("no/such/dir/file");
        assert!(matches!(
            write_in(&mut io, bytes(&deep), Box::from(&b"x"[..]), CHUNK),
            Err(WholeError::Os {
                op: Kind::Open,
                errno: Errno::NOENT
            })
        ));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn a_directory_is_made_once() {
    for (back, mut io) in drivers() {
        let d = scratch("mkdir", back);
        let sub = d.join("sub");
        mkdir_in(&mut io, bytes(&sub), Mode::from_raw_mode(0o755)).expect("mkdir");
        assert!(std::fs::metadata(&sub).expect("made").is_dir(), "{back:?}");
        assert!(matches!(
            mkdir_in(&mut io, bytes(&sub), Mode::from_raw_mode(0o755)),
            Err(WholeError::Os {
                op: Kind::Mkdir,
                errno: Errno::EXIST
            })
        ));
        let orphan = d.join("none/sub");
        assert!(matches!(
            mkdir_in(&mut io, bytes(&orphan), Mode::from_raw_mode(0o755)),
            Err(WholeError::Os {
                op: Kind::Mkdir,
                errno: Errno::NOENT
            })
        ));
        // A file goes in the new directory.
        let file = sub.join("f");
        write_in(&mut io, bytes(&file), Box::from(&b"in"[..]), CHUNK).expect("write");
        assert_eq!(read_in(&mut io, bytes(&file), CHUNK).expect("read"), b"in");
        assert_eq!(io.in_flight(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// The public calls, on whichever backend starts.
#[test]
fn the_public_helpers_round_trip() {
    let d = scratch("public", Backend::Uring);
    let path = d.join("p");
    write(bytes(&path), pattern(3000)).expect("write");
    assert_eq!(read(bytes(&path)).expect("read"), pattern(3000));
    mkdir(bytes(&d.join("m")), Mode::from_raw_mode(0o700)).expect("mkdir");
    let _ = std::fs::remove_dir_all(&d);
}

/// A file longer than the address space is refused, not read into a wrapped length.
#[cfg(target_pointer_width = "32")]
#[test]
fn a_file_past_the_address_space_is_too_large() {
    let size = (1u64 << 32) + 70;
    for (back, mut io) in drivers() {
        let d = scratch("large", back);
        let path = d.join("sparse");
        std::fs::File::create(&path)
            .and_then(|file| file.set_len(size))
            .expect("sparse file");
        match read_in(&mut io, bytes(&path), 64) {
            Err(WholeError::TooLarge { size: refused }) => assert_eq!(refused, size, "{back:?}"),
            other => panic!("{back:?} read of a sparse file past usize gave {other:?}"),
        }
        assert_eq!(io.in_flight(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// A `/proc` file states size zero, yet holds bytes. They are read to the end, a driver
/// buffer at a time, so a file longer than one buffer comes back whole too.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_proc_file_that_states_no_size_reads_whole() {
    for (path, size) in [
        ("/proc/self/cmdline", PATH_BYTES),
        ("/proc/self/mountinfo", 512),
    ] {
        let want = std::fs::read(path).expect("std read");
        assert!(want.len() > 64, "{path} is too short to tell");
        let stated = std::fs::metadata(path).expect("meta").len();
        assert_eq!(stated, 0, "{path} states a size");
        for back in [Backend::Uring, Backend::READINESS] {
            let Ok(mut io) = Io::with_backend(Storage::new(4, 4), size, back) else {
                continue;
            };
            let got = read_in(&mut io, path.as_bytes(), CHUNK).expect("read");
            assert_eq!(got, want, "{back:?} {path} in {size} byte buffers");
            assert_eq!(io.bufs().available(), 4, "{back:?} a buffer leaked");
        }
    }
    let mounts = std::fs::read("/proc/self/mountinfo").expect("std read");
    assert!(mounts.len() > 512, "the mount table fits one buffer");
}

/// A sysfs attribute states a page as its size and holds a few bytes. The stat size is only
/// a hint, so what the file holds comes back, as with `std::fs::read`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_sysfs_file_that_states_more_than_it_holds_reads_whole() {
    let path = "/sys/class/net/lo/mtu";
    let Ok(want) = std::fs::read(path) else {
        return;
    };
    let stated = std::fs::metadata(path).expect("meta").len();
    assert!(
        stated > want.len() as u64,
        "{path} states no more than it holds"
    );
    for (back, mut io) in drivers() {
        let got = read_in(&mut io, path.as_bytes(), CHUNK).expect("read");
        assert_eq!(got, want, "{back:?}");
        assert_eq!(io.in_flight(), 0, "{back:?}");
    }
}

/// A file whose stat size memory cannot hold is refused with `TooLarge`, not an abort. A
/// sparse file of a size past any address space where the filesystem takes one, else of
/// 15 TiB, past any test machine's memory unless the kernel overcommits always.
#[test]
fn a_file_memory_cannot_hold_is_too_large() {
    let always = std::fs::read("/proc/sys/vm/overcommit_memory").is_ok_and(|m| m.starts_with(b"1"));
    for (back, mut io) in drivers() {
        let d = scratch("huge", back);
        let path = d.join("sparse");
        let file = std::fs::File::create(&path).expect("create");
        let past_any = 1u64 << 60;
        let sizes = [past_any, 15 << 40];
        let size = sizes
            .into_iter()
            .filter(|size| *size == past_any || !always)
            .find(|size| file.set_len(*size).is_ok());
        drop(file);
        if let Some(size) = size {
            match read_in(&mut io, bytes(&path), CHUNK) {
                Err(WholeError::TooLarge { size: refused }) => {
                    assert_eq!(refused, size, "{back:?}");
                }
                other => panic!("{back:?} read of a sparse file of {size} bytes gave {other:?}"),
            }
            assert_eq!(io.in_flight(), 0, "{back:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// The region of a read comes zeroed from the allocator, or `TooLarge` when it refuses.
#[test]
fn a_region_past_memory_is_refused() {
    assert_eq!(&*zeroed(3).expect("three bytes"), &[0, 0, 0]);
    assert!(zeroed(0).expect("empty").is_empty());
    // Miri aborts on resource exhaustion rather than returning null from alloc_zeroed.
    #[cfg(not(miri))]
    assert!(matches!(
        zeroed(1u64 << 60),
        Err(WholeError::TooLarge { size: refused }) if refused == 1u64 << 60
    ));
    assert!(matches!(
        zeroed(u64::MAX),
        Err(WholeError::TooLarge { size: refused }) if refused == u64::MAX
    ));
}

#[test]
fn pure_zeroed_allocates_and_rejects_overflow() {
    assert!(zeroed(0).expect("empty").is_empty());
    let single = zeroed(1).expect("one byte");
    assert_eq!(&*single, &[0]);
    let page = zeroed(4096).expect("page");
    assert_eq!(page.len(), 4096);
    assert!(page.iter().all(|byte| *byte == 0));

    let past_isize = (isize::MAX as u64).saturating_add(1);
    for size in [past_isize, u64::MAX] {
        assert!(
            matches!(zeroed(size), Err(WholeError::TooLarge { size: refused }) if refused == size),
            "{size} bytes"
        );
    }
}
