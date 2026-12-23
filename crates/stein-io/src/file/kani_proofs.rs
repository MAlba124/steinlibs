use super::*;

#[kani::proof]
fn file_meta_encode_round_trip_and_tail_untouched() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let dev = {
        let raw_dev: u64 = kani::any();
        let (major, minor) = split_dev(raw_dev);
        assert!(makedev(major, minor) == raw_dev);
        raw_dev
    };
    #[cfg(target_vendor = "apple")]
    let dev = {
        let major: u32 = kani::any::<u8>() as u32;
        let minor: u32 = kani::any::<u32>() & 0x00ff_ffff;
        makedev(major, minor)
    };

    let has_mnt: bool = kani::any();
    let mnt_val: u64 = kani::any();
    let sample = FileMeta {
        mode: kani::any(),
        size: kani::any(),
        mtime_sec: kani::any(),
        mtime_nsec: kani::any(),
        ino: kani::any(),
        dev,
        mnt_id: has_mnt.then_some(mnt_val),
    };

    let before: [u8; META_LEN as usize + 8] = kani::any();
    let mut buf = before;
    let len: usize = kani::any();
    kani::assume(len <= buf.len());

    encode(&sample, &mut buf[..len]);

    let parsed = meta(&buf[..len]);
    let fits = len >= META_LEN as usize;
    assert!(parsed.is_some() == fits);
    if let Some(decoded) = parsed {
        assert!(decoded == sample);
    }

    let probe: usize = kani::any();
    kani::assume(probe < buf.len());
    if probe >= META_LEN as usize || probe >= len {
        assert!(buf[probe] == before[probe]);
    } else if fits {
        let in_gap = (4..28).contains(&probe)
            || (30..32).contains(&probe)
            || (48..112).contains(&probe)
            || (124..136).contains(&probe);
        if in_gap {
            assert!(buf[probe] == 0);
        }
    }

    kani::cover!(!fits, "short buffer");
    kani::cover!(len > META_LEN as usize, "tail preserved");
    kani::cover!(fits && has_mnt, "with mount id");
    kani::cover!(fits && !has_mnt, "without mount id");
}

#[kani::proof]
fn file_meta_arbitrary_bytes_agrees_with_statx() {
    let raw: [u8; crate::queue::STATX_LEN] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let parsed_meta = meta(slice);
    let parsed_statx = crate::queue::statx_of(slice);

    assert!(parsed_meta.is_some() == (len >= META_LEN as usize));
    assert!(parsed_statx.is_some() == (len >= size_of::<Statx>()));

    if let (Some(got_meta), Some(statx)) = (parsed_meta, parsed_statx) {
        assert!(from_statx(&statx) == got_meta);

        let mut out = [0xffu8; META_LEN as usize + 4];
        serialize(&statx, &mut out);
        assert!(meta(&out) == Some(got_meta));
        assert!(out[META_LEN as usize] == 0xff);
    }

    let mode: u16 = kani::any();
    let mode_meta = FileMeta {
        mode,
        ..FileMeta::default()
    };
    assert!(!(mode_meta.is_regular() && mode_meta.is_dir()));
    assert!(mode_meta.is_executable() == (mode & 0o111 != 0));

    kani::cover!(
        parsed_statx.is_some() && parsed_meta.is_some_and(|item| item.mnt_id.is_some()),
        "full statx with mount id"
    );
    kani::cover!(
        parsed_meta.is_some() && parsed_statx.is_none(),
        "meta without full statx"
    );
    kani::cover!(parsed_meta.is_none(), "shorter than meta");
}
