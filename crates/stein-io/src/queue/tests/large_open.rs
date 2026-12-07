//! Every open takes a file past 4 GiB. A 32-bit kernel refuses one opened without
//! `O_LARGEFILE` with `EOVERFLOW`, a 64-bit kernel adds the flag itself.

use super::*;

#[test]
fn a_32_bit_open_asks_for_large_files_unless_o_path() {
    let plain = OFlags::RDONLY | OFlags::CLOEXEC;
    let path = OFlags::PATH | OFlags::DIRECTORY;
    if cfg!(target_pointer_width = "32") {
        assert!(!OFlags::LARGEFILE.is_empty());
        assert_eq!(wide_open(plain), plain | OFlags::LARGEFILE);
    } else {
        assert_eq!(wide_open(plain), plain);
    }
    assert_eq!(
        wide_open(path),
        path,
        "openat2 refuses O_PATH beside anything else"
    );
}

fn every_open_takes_a_file_past_four_gib(want: Want) {
    let mut q = queue(want);
    let p = tmp("large-open", want);
    let file = std::fs::File::create(&p).expect("create");
    file.set_len((1 << 32) + 1).expect("grow");
    drop(file);
    let mut name = path(&p);
    let open = Op::Open {
        dir: CWD,
        path: mem(&mut name),
        flags: OFlags::RDONLY | OFlags::CLOEXEC,
        mode: Mode::empty(),
    };
    let open2 = |flags: OFlags, name: &mut Vec<u8>| Op::Open2 {
        dir: CWD,
        path: mem(name),
        flags,
        mode: Mode::empty(),
        resolve: ResolveFlags::empty(),
    };
    let plain = open2(OFlags::RDONLY | OFlags::CLOEXEC, &mut name);
    let bare = open2(OFlags::PATH | OFlags::CLOEXEC, &mut name);
    for (user, op) in [(1, open), (3, plain), (5, bare)] {
        let fd = one(&mut q, op, user)
            .result()
            .unwrap_or_else(|e| panic!("{want:?} open {user} {e:?}"));
        assert_eq!(close(&mut q, fd as RawFd, user + 1).result(), Ok(0));
    }
    let _ = std::fs::remove_file(&p);
}

both!(every_open_takes_a_file_past_four_gib);
