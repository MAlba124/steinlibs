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

fn raw_family_of(bytes: &[u8]) -> Option<i32> {
    if bytes.len() < 2 {
        return None;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        Some(i32::from(u16::from_ne_bytes([bytes[0], bytes[1]])))
    }
    #[cfg(target_vendor = "apple")]
    {
        Some(i32::from(bytes[1]))
    }
}

#[kani::proof]
fn queue_addr_of_round_trip_and_bounds() {
    // Round-trip against OS sockaddr ABI via rustix at an unaligned offset with trailing bytes.
    let is_v6: bool = kani::any();
    let port: u16 = kani::any();
    let expected = if is_v6 {
        let ip: [u8; 16] = kani::any();
        let flow: u32 = kani::any();
        let scope: u32 = kani::any();
        SocketAddr::V6(std::net::SocketAddrV6::new(ip.into(), port, flow, scope))
    } else {
        let ip: [u8; 4] = kani::any();
        SocketAddr::from((ip, port))
    };

    let os_addr = rustix::net::SocketAddrAny::from(expected);
    let addr_len = os_addr.addr_len() as usize;
    let offset: usize = kani::any();
    let extra: usize = kani::any();
    kani::assume(offset < 8);
    kani::assume(extra <= 12);

    let mut encoded: [u8; 48] = kani::any();
    // SAFETY: `os_addr` holds `addr_len` initialized bytes and `offset + addr_len <= 36`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            os_addr.as_ptr().cast::<u8>(),
            encoded.as_mut_ptr().add(offset),
            addr_len,
        );
    }
    let decoded = addr_of(&encoded[offset..offset + addr_len + extra]);
    assert!(decoded == Some(expected));

    // Arbitrary bytes check without calling the SUT's own `family_of`.
    let raw_buf: [u8; 36] = kani::any();
    let raw_len: usize = kani::any();
    kani::assume(raw_len <= 28);
    let raw_slice = &raw_buf[offset..offset + raw_len];
    let parsed = addr_of(raw_slice);
    let raw_family = raw_family_of(raw_slice);

    match raw_family {
        Some(libc::AF_INET) => assert!(parsed.is_some() == (raw_len >= 8)),
        Some(libc::AF_INET6) => assert!(parsed.is_some() == (raw_len >= 28)),
        _ => assert!(parsed.is_none()),
    }

    kani::cover!(!is_v6 && offset % 2 != 0, "unaligned ipv4 round trip");
    kani::cover!(is_v6 && offset % 4 != 0, "unaligned ipv6 round trip");
    kani::cover!(extra > 0, "trailing bytes past sockaddr");
    kani::cover!(
        raw_family == Some(libc::AF_INET) && raw_len < 8,
        "truncated ipv4 rejected"
    );
    kani::cover!(
        raw_family == Some(libc::AF_INET6) && raw_len < 28,
        "truncated ipv6 rejected"
    );
    kani::cover!(
        raw_len >= 28 && !matches!(raw_family, Some(libc::AF_INET | libc::AF_INET6)),
        "unknown family rejected"
    );
}

#[kani::proof]
fn queue_statx_of_unaligned_and_bounds() {
    let backing: [u8; STATX_LEN + 12] = kani::any();
    let offset: usize = kani::any();
    let len: usize = kani::any();
    kani::assume(offset < 8);
    kani::assume(len <= STATX_LEN + 4);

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

    kani::cover!(
        parsed.is_some() && offset % align_of::<Statx>() != 0,
        "unaligned statx"
    );
    kani::cover!(len > STATX_LEN, "trailing bytes past statx");
    kani::cover!(parsed.is_none(), "truncated statx");
}

#[kani::proof]
fn queue_slot_peer_bounds_and_modes() {
    let mut side = Side::new();
    let storage_len = size_of::<rustix::net::addr::SocketAddrStorage>();
    assert!(storage_len == ADDR_LEN);
    assert!(storage_len >= 32);

    let raw_head: [u8; 32] = kani::any();
    let tail_fill: u8 = kani::any();
    // SAFETY: `side.name` is `storage_len` bytes of plain storage.
    unsafe {
        let base = (&mut side.name as *mut rustix::net::addr::SocketAddrStorage).cast::<u8>();
        core::ptr::write_bytes(base, tail_fill, storage_len);
        core::ptr::copy_nonoverlapping(raw_head.as_ptr(), base, raw_head.len());
    }

    // Independent lengths ensure `RecvFrom` and `Accept` read their own field.
    let msg_namelen: libc::socklen_t = kani::any();
    let accept_namelen: libc::socklen_t = kani::any();
    side.hdr.msg_namelen = msg_namelen;
    side.namelen = accept_namelen;

    let res: i32 = kani::any();
    let choice: u8 = kani::any();
    kani::assume(choice < 6);
    let op = match choice {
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
        3 => Op::SendTo {
            fd: Fd::Raw(0),
            mem: Mem::EMPTY,
            to: SocketAddr::from(([127, 0, 0, 1], 80)),
        },
        4 => Op::Connect {
            fd: Fd::Raw(0),
            to: SocketAddr::from(([127, 0, 0, 1], 80)),
        },
        _ => Op::Recv {
            fd: Fd::Raw(0),
            mem: Mem::EMPTY,
        },
    };

    let got = slot::peer(&op, &side, res);
    let active_len = match op {
        Op::RecvFrom { .. } if res >= 0 => Some(msg_namelen),
        Op::Accept { multi: false, .. } if res >= 0 => Some(accept_namelen),
        _ => None,
    };
    let valid_len = active_len.filter(|&len| len >= 2 && (len as usize) <= storage_len);

    match valid_len {
        None => assert!(got.is_none()),
        Some(len) => {
            let prefix = (len as usize).min(raw_head.len());
            assert!(got == addr_of(&raw_head[..prefix]));
        }
    }

    kani::cover!(
        matches!(op, Op::RecvFrom { .. }) && got.is_some() && msg_namelen != accept_namelen,
        "recvfrom reads msg_namelen"
    );
    kani::cover!(
        matches!(op, Op::Accept { multi: false, .. })
            && got.is_some()
            && msg_namelen != accept_namelen,
        "accept reads side.namelen"
    );
    kani::cover!(
        matches!(op, Op::RecvFrom { .. }) && res < 0,
        "negative result ignored"
    );
    kani::cover!(
        active_len.is_some_and(|len| len < 2),
        "short namelen rejected"
    );
    kani::cover!(
        active_len.is_some_and(|len| len as usize == storage_len),
        "exact storage_len accepted"
    );
    kani::cover!(
        active_len.is_some_and(|len| len as usize > storage_len),
        "oversized namelen rejected"
    );
    kani::cover!(
        matches!(op, Op::Accept { multi: true, .. }) && res >= 0,
        "multishot accept ignored"
    );
}

#[kani::proof]
fn queue_check_shape_paths_and_statx() {
    let mut first_buf: [u8; 8] = kani::any();
    let first_len: usize = kani::any();
    kani::assume(first_len <= first_buf.len());
    let first_mem = if first_len == 0 {
        Mem::EMPTY
    } else {
        // SAFETY: `first_buf` stays alive for this proof and is not mutated.
        unsafe { Mem::raw(first_buf.as_mut_ptr(), first_len) }
    };
    let first_ok = first_len == 0 || first_buf[first_len - 1] == 0;

    let path_choice: u8 = kani::any();
    kani::assume(path_choice < 4);
    let path_op = match path_choice {
        0 => Op::Open {
            dir: CWD,
            path: first_mem,
            flags: OFlags::RDONLY,
            mode: Mode::empty(),
        },
        1 => Op::Open2 {
            dir: CWD,
            path: first_mem,
            flags: OFlags::RDONLY,
            mode: Mode::empty(),
            resolve: ResolveFlags::empty(),
        },
        2 => Op::Unlink {
            dir: CWD,
            path: first_mem,
            rmdir: kani::any(),
        },
        _ => Op::Mkdir {
            dir: CWD,
            path: first_mem,
            mode: Mode::empty(),
        },
    };
    match check_shape(&path_op) {
        Ok(()) => assert!(first_ok),
        Err(IoError::PathTooLong { len, max }) => {
            assert!(!first_ok);
            assert!(len == first_len && max == first_len);
        }
        Err(_) => assert!(false),
    }

    let mut second_buf: [u8; 8] = kani::any();
    let second_len: usize = kani::any();
    kani::assume(second_len <= second_buf.len());
    let second_mem = if second_len == 0 {
        Mem::EMPTY
    } else {
        // SAFETY: `second_buf` stays alive for this proof and is not mutated.
        unsafe { Mem::raw(second_buf.as_mut_ptr(), second_len) }
    };
    let second_ok = second_len == 0 || second_buf[second_len - 1] == 0;
    let rename_op = Op::Rename {
        from_dir: CWD,
        from: first_mem,
        to_dir: CWD,
        to: second_mem,
    };
    match check_shape(&rename_op) {
        Ok(()) => assert!(first_ok && second_ok),
        Err(IoError::PathTooLong { .. }) => assert!(!first_ok || !second_ok),
        Err(_) => assert!(false),
    }

    let mut out_dummy = 0u8;
    let out_len: usize = kani::any();
    kani::assume(out_len <= STATX_LEN + 16);
    let out_mem = if out_len == 0 {
        Mem::EMPTY
    } else {
        // SAFETY: `check_shape` inspects only `out.len()`.
        unsafe { Mem::raw(&raw mut out_dummy, out_len) }
    };
    let statx_op = Op::Statx {
        dir: CWD,
        path: first_mem,
        out: out_mem,
        follow: kani::any(),
    };
    match check_shape(&statx_op) {
        Ok(()) => assert!(out_len >= STATX_LEN && first_ok),
        Err(IoError::OutOfRegion { at, len, size }) => {
            assert!(out_len < STATX_LEN);
            assert!(at == 0 && len == STATX_LEN && size == out_len);
        }
        Err(IoError::PathTooLong { len, max }) => {
            assert!(out_len >= STATX_LEN && !first_ok);
            assert!(len == first_len && max == first_len);
        }
        Err(_) => assert!(false),
    }

    kani::cover!(first_len == 0, "empty path accepted");
    kani::cover!(first_len > 0 && first_ok, "nul terminated path");
    kani::cover!(first_ok && !second_ok, "rename second path invalid");
    kani::cover!(
        out_len < STATX_LEN && !first_ok,
        "statx short out before path"
    );
}

#[kani::proof]
fn queue_check_shape_futex_rw_and_recvmsg() {
    assert!(check_shape(&Op::Nop).is_ok());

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
    match check_shape(&futex_op) {
        Ok(()) => assert!(word_len >= 4 && align_off == 0),
        Err(IoError::OutOfRegion { at, len, size }) => {
            assert!(word_len < 4 || align_off != 0);
            assert!(at == 0 && len == 4 && size == word_len);
        }
        Err(_) => assert!(false),
    }

    let mut rw_dummy = 0u8;
    let rw_len: u32 = kani::any();
    // SAFETY: `check_shape` inspects only `mem.len()`.
    let rw_mem = unsafe { Mem::raw(&raw mut rw_dummy, rw_len as usize) };
    let rw_choice: u8 = kani::any();
    kani::assume(rw_choice < 4);
    let rw_op = match rw_choice {
        0 => Op::Read {
            fd: Fd::Raw(0),
            mem: rw_mem,
            at: 0,
        },
        1 => Op::Write {
            fd: Fd::Raw(0),
            mem: rw_mem,
            at: 0,
        },
        2 => Op::Recv {
            fd: Fd::Raw(0),
            mem: rw_mem,
        },
        _ => Op::RecvAll {
            fd: Fd::Raw(0),
            mem: rw_mem,
        },
    };
    match check_shape(&rw_op) {
        Ok(()) => assert!(rw_len <= MAX_RW_COUNT),
        Err(IoError::TooLong { len, max }) => {
            assert!(rw_len > MAX_RW_COUNT);
            assert!(len == rw_len as usize && max == MAX_RW_COUNT as usize);
        }
        Err(_) => assert!(false),
    }

    let named: bool = kani::any();
    let control: u32 = kani::any();
    let msg_op = Op::RecvMsgMulti {
        fd: Fd::Raw(0),
        group: Group(0),
        name: named,
        control,
    };
    let max_control = i32::MAX as usize - crate::msg::OUT_LEN - if named { ADDR_LEN } else { 0 };
    match check_shape(&msg_op) {
        Ok(()) => assert!((control as usize) <= max_control),
        Err(IoError::ControlTooLong { len, max }) => {
            assert!((control as usize) > max_control);
            assert!(len == control as usize && max == max_control);
        }
        Err(_) => assert!(false),
    }

    kani::cover!(word_len >= 4 && align_off != 0, "unaligned futex");
    kani::cover!(rw_len == MAX_RW_COUNT, "rw exact limit accepted");
    kani::cover!(rw_len == MAX_RW_COUNT + 1, "rw past limit rejected");
    kani::cover!(
        named && (control as usize) == max_control,
        "named recvmsg max"
    );
    kani::cover!(
        !named && (control as usize) > max_control,
        "unnamed recvmsg overflow"
    );
}

#[kani::proof]
fn queue_free_slot_retirement_and_reuse() {
    let mut slots = [Slot::new(), Slot::new(), Slot::new()];
    let target_index: u32 = kani::any();
    kani::assume(target_index < 3);

    let prev_gen: u32 = kani::any();
    let prev_free: u32 = kani::any();
    let prev_retired: u32 = kani::any();
    kani::assume(prev_retired < u32::MAX);

    let other_gen: u32 = kani::any();
    let other_index = ((target_index + 1) % 3) as usize;
    slots[other_index].generation = other_gen;
    slots[other_index].state = State::Flying;

    let slot = &mut slots[target_index as usize];
    slot.generation = prev_gen;
    slot.state = match kani::any::<u8>() % 3 {
        0 => State::Flying,
        1 => State::Queued,
        _ => State::Done,
    };
    slot.op = Op::Timeout {
        after: Duration::from_secs(1),
    };
    #[cfg(uring)]
    {
        slot.behind = match kani::any::<u8>() % 3 {
            0 => Behind::None,
            1 => Behind::Op,
            _ => Behind::Cancel,
        };
    }
    #[cfg(not(uring))]
    {
        slot.behind = if kani::any() {
            Behind::Op
        } else {
            Behind::None
        };
    }
    slot.member = match kani::any::<u8>() % 4 {
        0 => Member::Free,
        1 => Member::Held,
        2 => Member::HeldMissed,
        _ => Member::Started { misses: 2 },
    };
    slot.after_chain = kani::any();
    slot.void = kani::any();
    slot.heap_pos = kani::any();
    slot.next = kani::any();

    let mut free = prev_free;
    let mut retired = prev_retired;
    free_slot(&mut slots, &mut free, &mut retired, target_index);

    let cleared = &slots[target_index as usize];
    assert!(cleared.state == State::Free);
    assert!(matches!(cleared.op, Op::Nop));
    assert!(cleared.behind == Behind::None);
    assert!(cleared.member == Member::Free);
    assert!(!cleared.after_chain);
    assert!(!cleared.void);
    assert!(cleared.heap_pos == NONE);
    assert!(cleared.generation == prev_gen.wrapping_add(1));

    if prev_gen == u32::MAX {
        assert!(cleared.generation == 0);
        assert!(cleared.next == NONE);
        assert!(retired == prev_retired + 1);
        assert!(free == prev_free);
    } else {
        assert!(cleared.generation != 0);
        assert!(cleared.next == prev_free);
        assert!(free == target_index);
        assert!(retired == prev_retired);
    }

    // Untouched slot keeps its state and generation.
    assert!(slots[other_index].generation == other_gen);
    assert!(slots[other_index].state == State::Flying);

    kani::cover!(prev_gen == u32::MAX, "generation wrapped and retired slot");
    kani::cover!(prev_gen != u32::MAX, "reused slot pushed to free list");
}

#[kani::proof]
fn queue_ring_geometry_bounds_and_alignment() {
    let raw_page: libc::c_long = kani::any();
    let page_bytes = normalize_page_size(raw_page);
    assert!(page_bytes >= PAGE);
    assert!(page_bytes <= u32::MAX as usize);
    assert!(page_bytes.is_power_of_two());
    if let Ok(raw_usize) = usize::try_from(raw_page)
        && raw_usize >= PAGE
        && raw_usize <= u32::MAX as usize
        && raw_usize.is_power_of_two()
    {
        assert!(page_bytes == raw_usize);
    } else {
        assert!(page_bytes == PAGE);
    }

    let entries: u16 = kani::any();
    let entries_ok = valid_ring_entries(entries);
    assert!(entries_ok == (entries != 0 && entries.is_power_of_two() && entries <= 1 << 15));

    // Check `ring_pages_for` on both normalized page sizes and arbitrary tiny/zero page sizes.
    let any_entries: usize = kani::any();
    let any_page: usize = kani::any();
    let pages_any = ring_pages_for(any_entries, any_page);
    if any_page < RING_ENTRY {
        assert!(pages_any == any_entries);
    }

    let pages_norm = ring_pages_for(any_entries, page_bytes);
    let per_page = page_bytes / RING_ENTRY;
    assert!(per_page >= 256);
    if any_entries == 0 {
        assert!(pages_norm == 0);
    } else {
        assert!(pages_norm >= 1);
        let lower = u128::from((pages_norm - 1) as u64) * u128::from(per_page as u64);
        let upper = u128::from(pages_norm as u64) * u128::from(per_page as u64);
        assert!(lower < u128::from(any_entries as u64));
        assert!(u128::from(any_entries as u64) <= upper);
    }

    let addr: usize = kani::any();
    let group_ok = valid_ring_group(addr, entries, page_bytes);
    assert!(group_ok == (addr != 0 && entries_ok && addr.is_multiple_of(page_bytes)));

    let used_pages: usize = kani::any();
    let total_pages: usize = kani::any();
    let planned = plan_ring_slice(used_pages, total_pages, entries, page_bytes);
    let need_pages = ring_pages_for(entries as usize, page_bytes);
    let fits = entries_ok
        && used_pages
            .checked_add(need_pages)
            .is_some_and(|end| end <= total_pages);
    assert!(planned.is_ok() == fits);
    if let Ok(slice) = planned {
        assert!(slice.page_offset == used_pages);
        assert!(slice.pages == need_pages);
        assert!(slice.pages >= 1);
        assert!(slice.page_offset + slice.pages <= total_pages);
        assert!(slice.byte_len == slice.pages * page_bytes);
        assert!(slice.byte_len.is_multiple_of(page_bytes));
        assert!(slice.byte_len >= entries as usize * RING_ENTRY);
    }

    kani::cover!(page_bytes > PAGE, "non-4k power of two page size");
    kani::cover!(group_ok, "valid ring group");
    kani::cover!(planned.is_ok(), "planned ring slice");
    kani::cover!(!entries_ok, "invalid ring entries rejected");
    kani::cover!(
        entries_ok && planned.is_err(),
        "insufficient ring pages rejected"
    );
}

#[kani::proof]
fn queue_value_types_mem_key_and_cqe() {
    let base_addr: usize = kani::any();
    let mem_len: u32 = kani::any();
    let fixed: u16 = kani::any();
    let tag: u64 = kani::any();
    let mem = Mem {
        ptr: core::ptr::without_provenance_mut(base_addr),
        len: mem_len,
        fixed,
        tag,
    };

    let at: usize = kani::any();
    let req_len: usize = kani::any();
    let sub = mem.part(at, req_len);
    let clamped_at = at.min(mem_len as usize);
    let clamped_len = req_len.min(mem_len as usize - clamped_at);
    assert!(sub.ptr() == mem.ptr().wrapping_add(clamped_at));
    assert!(sub.len() == clamped_len);
    assert!(sub.is_empty() == (clamped_len == 0));
    assert!(clamped_at + sub.len() <= mem.len());
    assert!(sub.fixed() == mem.fixed());
    assert!(sub.tag == tag);

    let slot_idx: u32 = kani::any();
    let generation: u32 = kani::any();
    let key = Key::new(slot_idx, generation);
    assert!(key.slot() == slot_idx);
    assert!(key.generation() == generation);
    let raw_key: u64 = kani::any();
    let roundtrip = Key(raw_key);
    assert!(Key::new(roundtrip.slot(), roundtrip.generation()) == roundtrip);

    let res: i32 = kani::any();
    let flags: u32 = kani::any();
    let cqe = Cqe {
        user: kani::any(),
        res,
        flags,
        addr: None,
    };
    assert!(cqe.more() == (flags & F_MORE != 0));
    assert!(cqe.is_posted() == (flags & F_POSTED != 0));
    assert!(cqe.buffer() == (flags & F_BUFFER != 0).then_some((flags >> 16) as u16));
    match cqe.result() {
        Ok(val) => {
            assert!(res >= 0);
            assert!(val == res as u32);
        }
        Err(errno) => {
            assert!(res < 0);
            match res.checked_neg() {
                Some(code) if (1..4096).contains(&code) => {
                    assert!(errno == Errno::from_raw_os_error(code));
                }
                _ => {
                    assert!(errno == Errno::IO);
                }
            }
        }
    }

    kani::cover!(res == i32::MIN, "cqe i32 min maps to eio");
    kani::cover!(res == -4096, "cqe out of range negative maps to eio");
    kani::cover!(res < 0 && res > -4096, "cqe valid negated errno");
    kani::cover!(res >= 0, "cqe non-negative result");
    kani::cover!(cqe.buffer().is_some() && cqe.more(), "cqe buffer with more");
    kani::cover!(cqe.is_posted(), "cqe posted");
    kani::cover!(at > mem_len as usize, "mem part offset clamped");
}

fn empty_groups() -> core::mem::ManuallyDrop<Groups> {
    macro_rules! holds64 {
        ($expr:expr) => {
            [
                $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr,
                $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr,
                $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr,
                $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr,
                $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr, $expr,
                $expr, $expr, $expr, $expr,
            ]
        };
    }
    core::mem::ManuallyDrop::new(Groups {
        entry: [None; GROUPS],
        ops: [0; GROUPS],
        holds: holds64!(Holds::new()),
    })
}

#[kani::proof]
#[kani::unwind(8)]
fn queue_groups_ended_and_drop_index() {
    let mut groups = empty_groups();

    let group_idx: usize = if kani::any() { 0 } else { GROUPS - 1 };
    let initial_ops: u32 = kani::any();
    kani::assume(initial_ops <= 2);
    let removed: bool = kani::any();

    groups.entry[group_idx] = Some(GroupEntry {
        ring: core::ptr::null_mut(),
        entries: 2,
        tail: 0,
        head: 0,
        removed,
    });
    groups.ops[group_idx] = initial_ops;
    groups.holds[group_idx].reset(2);
    assert!(groups.holds[group_idx].insert(7, 0x1000, 16));

    // Non-group ops and out-of-range group ids are no-ops.
    groups.ended(&Op::Nop);
    groups.ended(&Op::RecvMulti {
        fd: Fd::Raw(0),
        group: Group(GROUPS as u16),
    });
    assert!(groups.ops[group_idx] == initial_ops);
    assert!(groups.entry[group_idx].is_some());
    assert!(groups.holds[group_idx].len() == 1);

    let op = if kani::any() {
        Op::RecvMulti {
            fd: Fd::Raw(0),
            group: Group(group_idx as u16),
        }
    } else {
        Op::RecvMsgMulti {
            fd: Fd::Raw(0),
            group: Group(group_idx as u16),
            name: false,
            control: 0,
        }
    };

    groups.ended(&op);
    let after_first = initial_ops.saturating_sub(1);
    assert!(groups.ops[group_idx] == after_first);

    let dropped_after_first = removed && after_first == 0;
    assert!(groups.entry[group_idx].is_none() == dropped_after_first);
    assert!(groups.holds[group_idx].len() == usize::from(!dropped_after_first));

    // Second op ending drops a removed group that started with 2 ops.
    if initial_ops == 2 {
        groups.ended(&op);
        assert!(groups.ops[group_idx] == 0);
        assert!(groups.entry[group_idx].is_none() == removed);
        assert!(groups.holds[group_idx].len() == usize::from(!removed));
    }

    // Drop the single allocated `Holds` entry without looping over 64 empty entries.
    drop(core::mem::replace(
        &mut groups.holds[group_idx],
        Holds::new(),
    ));

    kani::cover!(
        removed && initial_ops == 2,
        "removed group waits for last op"
    );
    kani::cover!(removed && initial_ops == 0, "zero ops does not underflow");
    kani::cover!(
        !removed && initial_ops == 1,
        "active group retained at zero ops"
    );
}
