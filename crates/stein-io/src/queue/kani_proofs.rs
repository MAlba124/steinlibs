use super::*;

fn word_ne(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_ne(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}

#[kani::proof]
fn queue_addr_of_unaligned_and_exact_fields() {
    let backing: [u8; 36] = kani::any();
    let offset: usize = kani::any();
    let len: usize = kani::any();
    kani::assume(offset < 8);
    kani::assume(len <= 28);

    let slice = &backing[offset..offset + len];
    let parsed = addr_of(slice);

    let Some(family) = family_of(slice) else {
        assert!(len < 2);
        assert!(parsed.is_none());
        return;
    };

    match family {
        libc::AF_INET => {
            assert!(parsed.is_some() == (len >= 8));
            if let Some(addr) = parsed {
                let port = u16::from_be_bytes([slice[2], slice[3]]);
                let ip = [slice[4], slice[5], slice[6], slice[7]];
                assert!(addr == SocketAddr::from((ip, port)));
            }
        }
        libc::AF_INET6 => {
            assert!(parsed.is_some() == (len >= 28));
            if let Some(addr) = parsed {
                let port = u16::from_be_bytes([slice[2], slice[3]]);
                let flow = word_ne(slice, 4);
                let mut ip = [0u8; 16];
                ip.copy_from_slice(&slice[8..24]);
                let scope = word_ne(slice, 24);
                let expected =
                    SocketAddr::V6(std::net::SocketAddrV6::new(ip.into(), port, flow, scope));
                assert!(addr == expected);
            }
        }
        _ => {
            assert!(parsed.is_none());
        }
    }

    kani::cover!(
        matches!(parsed, Some(SocketAddr::V4(_))) && offset != 0,
        "unaligned ipv4"
    );
    kani::cover!(
        matches!(parsed, Some(SocketAddr::V6(_))) && offset != 0,
        "unaligned ipv6"
    );
    kani::cover!(parsed.is_none() && len >= 2, "truncated or unknown family");
}

#[kani::proof]
fn queue_statx_of_unaligned_and_bounds() {
    let backing: [u8; STATX_LEN + 8] = kani::any();
    let offset: usize = kani::any();
    let len: usize = kani::any();
    kani::assume(offset < 8);
    kani::assume(len <= STATX_LEN);

    let slice = &backing[offset..offset + len];
    let parsed = statx_of(slice);
    assert!(parsed.is_some() == (len >= size_of::<Statx>()));

    if let Some(statx) = parsed {
        assert!(statx.stx_mask == word_ne(slice, 0));
        assert!(statx.stx_mode == u16::from_ne_bytes([slice[28], slice[29]]));
        assert!(statx.stx_ino == u64_ne(slice, 32));
        assert!(statx.stx_size == u64_ne(slice, 40));
        assert!(statx.stx_mtime.tv_sec == u64_ne(slice, 112).cast_signed());
        assert!(statx.stx_mtime.tv_nsec == word_ne(slice, 120));
        assert!(statx.stx_dev_major == word_ne(slice, 136));
        assert!(statx.stx_dev_minor == word_ne(slice, 140));
        assert!(statx.stx_mnt_id == u64_ne(slice, 144));
    }

    kani::cover!(parsed.is_some() && offset != 0, "unaligned statx");
    kani::cover!(parsed.is_none(), "truncated statx");
}

#[kani::proof]
fn queue_slot_peer_bounds_and_modes() {
    let mut side = Side::new();
    let raw_name: [u8; 32] = kani::any();
    // SAFETY: `SocketAddrStorage` is at least 32 bytes of plain storage.
    unsafe {
        core::ptr::copy_nonoverlapping(
            raw_name.as_ptr(),
            (&mut side.name as *mut rustix::net::addr::SocketAddrStorage).cast::<u8>(),
            raw_name.len(),
        );
    }

    let namelen: libc::socklen_t = kani::any();
    side.hdr.msg_namelen = namelen;
    side.namelen = namelen;

    let res: i32 = kani::any();
    let choice: u8 = kani::any();
    let op = match choice % 4 {
        0 => Op::RecvFrom {
            fd: Fd::Raw(0),
            mem: Mem::EMPTY,
        },
        1 => Op::Accept {
            fd: Fd::Raw(0),
            multi: false,
        },
        2 => Op::Accept {
            fd: Fd::Raw(0),
            multi: true,
        },
        _ => Op::Recv {
            fd: Fd::Raw(0),
            mem: Mem::EMPTY,
        },
    };

    let got = slot::peer(&op, &side, res);
    let eligible = res >= 0 && matches!(op, Op::RecvFrom { .. } | Op::Accept { multi: false, .. });
    let storage_len = size_of::<rustix::net::addr::SocketAddrStorage>();
    let valid_len = namelen >= 2 && (namelen as usize) <= storage_len;

    if !eligible || !valid_len {
        assert!(got.is_none());
    } else {
        let prefix = (namelen as usize).min(raw_name.len());
        assert!(got == addr_of(&raw_name[..prefix]));
    }

    kani::cover!(
        matches!(op, Op::RecvFrom { .. }) && got.is_some(),
        "recvfrom peer"
    );
    kani::cover!(
        matches!(op, Op::Accept { multi: false, .. }) && got.is_some(),
        "accept peer"
    );
    kani::cover!(
        matches!(op, Op::Accept { multi: true, .. }) && res >= 0,
        "multishot accept ignored"
    );
    kani::cover!(
        eligible && (namelen as usize) > storage_len,
        "oversized namelen rejected"
    );
}

#[kani::proof]
fn queue_check_shape_validates_paths_alignment_and_limits() {
    let mut path_buf: [u8; 16] = kani::any();
    let path_len: usize = kani::any();
    kani::assume(path_len <= path_buf.len());
    // SAFETY: `path_buf` lives for this proof and is not aliased mutably.
    let path_mem = unsafe { Mem::raw(path_buf.as_mut_ptr(), path_len) };
    let path_ok = path_len == 0 || path_buf[path_len - 1] == 0;

    let open_op = Op::Open {
        dir: CWD,
        path: path_mem,
        flags: OFlags::RDONLY,
        mode: Mode::empty(),
    };
    assert!(check_shape(&open_op).is_ok() == path_ok);

    let out_len: usize = kani::any();
    kani::assume(out_len <= STATX_LEN + 16);
    // SAFETY: `check_shape` only inspects `out.len()`.
    let out_mem = unsafe { Mem::raw(core::ptr::null_mut(), out_len) };
    let statx_op = Op::Statx {
        dir: CWD,
        path: path_mem,
        out: out_mem,
        follow: kani::any(),
    };
    assert!(check_shape(&statx_op).is_ok() == (out_len >= STATX_LEN && path_ok));

    let mut futex_words = [0u32; 2];
    let align_off: usize = kani::any();
    let word_len: usize = kani::any();
    kani::assume(align_off < 4);
    kani::assume(word_len <= 8 - align_off);
    // SAFETY: lies inside `futex_words`, `check_shape` inspects only alignment and length.
    let word_mem = unsafe {
        Mem::raw(
            futex_words.as_mut_ptr().cast::<u8>().add(align_off),
            word_len,
        )
    };
    let futex_op = Op::FutexWait {
        word: word_mem,
        value: kani::any(),
    };
    assert!(check_shape(&futex_op).is_ok() == (word_len >= 4 && align_off == 0));

    let rw_len: usize = kani::any();
    // SAFETY: `check_shape` inspects only `mem.len()`.
    let rw_mem = unsafe { Mem::raw(core::ptr::null_mut(), rw_len) };
    let read_op = Op::Read {
        fd: Fd::Raw(0),
        mem: rw_mem,
        at: 0,
    };
    assert!(check_shape(&read_op).is_ok() == (rw_mem.len() <= MAX_RW_COUNT as usize));

    let named: bool = kani::any();
    let control: u32 = kani::any();
    let msg_op = Op::RecvMsgMulti {
        fd: Fd::Raw(0),
        group: Group(0),
        name: named,
        control,
    };
    let base_head = crate::msg::OUT_LEN + if named { ADDR_LEN } else { 0 };
    let expected_head = base_head.checked_add(control as usize);
    let head_ok = expected_head.is_some_and(|head| head <= i32::MAX as usize);
    assert!(check_shape(&msg_op).is_ok() == head_ok);

    kani::cover!(path_len > 0 && path_ok, "nul terminated path");
    kani::cover!(!path_ok, "unterminated path");
    kani::cover!(word_len >= 4 && align_off != 0, "unaligned futex");
    kani::cover!(!head_ok, "recvmsg control overflow");
}
