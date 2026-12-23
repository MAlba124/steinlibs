use super::*;

fn header_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[kani::proof]
#[kani::unwind(10)]
fn dir_entries_monotonic_and_bounded() {
    let raw: [u8; 24] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let base = slice.as_ptr() as usize;

    let mut iter = entries(slice);
    let mut cursor = 0usize;
    let mut steps = 0usize;
    let max_steps = len / PACK_HEAD;
    let mut saw_empty_name = false;

    while let Some(entry) = iter.next() {
        steps += 1;
        assert!(steps <= max_steps);
        let expected_len = u16::from_ne_bytes([slice[cursor], slice[cursor + 1]]) as usize;
        let expected_kind = type_of(slice[cursor + 2]);
        let name_start = cursor + PACK_HEAD;
        let name_end = name_start + expected_len;
        assert!(name_end <= len);
        assert!(entry.name.len() == expected_len);
        assert!(entry.name.as_ptr() as usize == base + name_start);
        assert!(entry.kind == expected_kind);

        cursor = name_end;
        assert!(iter.bytes.len() == len - cursor);
        if entry.name.is_empty() {
            saw_empty_name = true;
        }
    }

    let rem = iter.bytes;
    assert!(rem.len() == len - cursor);
    if rem.len() >= PACK_HEAD {
        let needed = u16::from_ne_bytes([rem[0], rem[1]]) as usize;
        assert!(PACK_HEAD + needed > rem.len());
    }
    // Fused after None.
    assert!(iter.next().is_none());
    assert!(iter.bytes.len() == rem.len());

    kani::cover!(steps >= 2, "two entries");
    kani::cover!(saw_empty_name, "zero length name");
    kani::cover!(
        !rem.is_empty() && rem.len() < PACK_HEAD,
        "short header tail"
    );
    kani::cover!(rem.len() >= PACK_HEAD, "truncated body tail");
}

#[kani::proof]
#[kani::unwind(10)]
fn dir_entries_decode_round_trip_and_abi_codes() {
    let raw_code: u8 = kani::any();
    let decoded_kind = type_of(raw_code);
    let expected_kind = match raw_code {
        libc::DT_FIFO => FileType::Fifo,
        libc::DT_CHR => FileType::CharacterDevice,
        libc::DT_DIR => FileType::Directory,
        libc::DT_BLK => FileType::BlockDevice,
        libc::DT_REG => FileType::RegularFile,
        libc::DT_LNK => FileType::Symlink,
        libc::DT_SOCK => FileType::Socket,
        _ => FileType::Unknown,
    };
    assert!(decoded_kind == expected_kind);
    let reencoded = type_code(decoded_kind);
    let known = matches!(
        raw_code,
        libc::DT_FIFO
            | libc::DT_CHR
            | libc::DT_DIR
            | libc::DT_BLK
            | libc::DT_REG
            | libc::DT_LNK
            | libc::DT_SOCK
    );
    if known {
        assert!(reencoded == raw_code);
    } else {
        assert!(reencoded == libc::DT_UNKNOWN);
    }

    let first_bytes: [u8; 8] = kani::any();
    let first_len: usize = kani::any();
    kani::assume(first_len <= first_bytes.len());
    let first_kind = type_of(kani::any());

    let second_bytes: [u8; 8] = kani::any();
    let second_len: usize = kani::any();
    kani::assume(second_len <= second_bytes.len());
    let second_kind = type_of(kani::any());

    let mut packed = [0u8; 2 * (PACK_HEAD + 8)];
    let first_end = PACK_HEAD + first_len;
    packed[0..2].copy_from_slice(&(first_len as u16).to_ne_bytes());
    packed[2] = type_code(first_kind);
    packed[PACK_HEAD..first_end].copy_from_slice(&first_bytes[..first_len]);

    let second_end = first_end + PACK_HEAD + second_len;
    packed[first_end..first_end + 2].copy_from_slice(&(second_len as u16).to_ne_bytes());
    packed[first_end + 2] = type_code(second_kind);
    packed[first_end + PACK_HEAD..second_end].copy_from_slice(&second_bytes[..second_len]);

    let mut iter = entries(&packed[..second_end]);
    let got_first = iter.next();
    assert!(got_first.is_some());
    if let Some(entry) = got_first {
        assert!(entry.kind == first_kind);
        assert!(entry.name == &first_bytes[..first_len]);
    }
    let got_second = iter.next();
    assert!(got_second.is_some());
    if let Some(entry) = got_second {
        assert!(entry.kind == second_kind);
        assert!(entry.name == &second_bytes[..second_len]);
    }
    assert!(iter.next().is_none());
    assert!(iter.bytes.is_empty());
}

#[kani::proof]
#[kani::unwind(6)]
fn dir_bulk_written_unaligned_and_bounds() {
    // Null pointer with zero length must never dereference.
    let zero_count: usize = kani::any();
    kani::assume(zero_count <= 4);
    assert!(bulk::written(core::ptr::null(), 0, zero_count) == 0);

    // Structured two-record check against `bulk::walk` at an unaligned offset.
    let mut structured = [0u8; 96];
    let offset: usize = kani::any();
    kani::assume(offset < 8);
    let rec_a: usize = kani::any();
    let rec_b: usize = kani::any();
    let tail: usize = kani::any();
    kani::assume((bulk::TYPE_AT..=40).contains(&rec_a));
    kani::assume((bulk::TYPE_AT..=40).contains(&rec_b));
    kani::assume(tail <= 8);

    let slice_len = rec_a + rec_b + tail;
    let slice = &mut structured[offset..offset + slice_len];
    slice[0..4].copy_from_slice(&(rec_a as u32).to_ne_bytes());
    slice[rec_a..rec_a + 4].copy_from_slice(&(rec_b as u32).to_ne_bytes());
    if tail >= bulk::LEN {
        // Malformed trailing header (size < LEN) must stop cleanly at rec_a + rec_b.
        slice[rec_a + rec_b..rec_a + rec_b + 4].copy_from_slice(&2u32.to_ne_bytes());
    }

    let used_two = bulk::written(slice.as_ptr(), slice.len(), 2);
    assert!(used_two == rec_a + rec_b);
    let used_three = bulk::written(slice.as_ptr(), slice.len(), 3);
    assert!(used_three == rec_a + rec_b);
    let walked_bytes: usize = bulk::walk(slice, 3).map(|(_, size)| size).sum();
    assert!(walked_bytes == used_three);

    // Arbitrary bytes never read out of bounds and stay <= len.
    let raw: [u8; 40] = kani::any();
    let raw_len: usize = kani::any();
    let count: usize = kani::any();
    kani::assume(raw_len <= 32);
    kani::assume(count <= 4);
    let raw_slice = &raw[offset..offset + raw_len];
    let raw_used = bulk::written(raw_slice.as_ptr(), raw_slice.len(), count);
    assert!(raw_used <= raw_slice.len());

    kani::cover!(
        offset % align_of::<u32>() != 0 && used_two == rec_a + rec_b,
        "unaligned u32 read"
    );
    kani::cover!(tail == 0, "exact full consume");
    kani::cover!(tail >= bulk::LEN, "stopped on malformed third header");
    kani::cover!(raw_used < raw_slice.len() && count > 0, "raw early stop");
}

#[kani::proof]
#[kani::unwind(5)]
fn dir_bulk_walk_monotonic_and_bounded() {
    let raw: [u8; 104] = kani::any();
    let len: usize = kani::any();
    let count: usize = kani::any();
    kani::assume(len <= raw.len());
    kani::assume(count <= 3);

    let slice = &raw[..len];
    let mut prev_end = 0usize;
    let mut steps = 0usize;
    let mut iter = bulk::walk(slice, count);
    while let Some((at, size)) = iter.next() {
        steps += 1;
        assert!(steps <= count);
        assert!(at == prev_end);
        assert!(size >= bulk::TYPE_AT);
        assert!(at.checked_add(size).is_some_and(|end| end <= slice.len()));
        assert!(size == header_u32(slice, at) as usize);
        prev_end = at + size;
    }
    assert!(prev_end <= slice.len());
    assert!(iter.next().is_none());

    let mut stopped_small = false;
    let mut stopped_oob = false;
    if steps < count {
        let rem = slice.len() - prev_end;
        if rem >= bulk::LEN {
            let next_size = header_u32(slice, prev_end) as usize;
            let too_small = next_size < bulk::TYPE_AT;
            let too_big = prev_end
                .checked_add(next_size)
                .is_none_or(|end| end > slice.len());
            assert!(too_small || too_big);
            stopped_small = too_small;
            stopped_oob = too_big;
        }
    }

    kani::cover!(steps == 3, "three bulk records");
    kani::cover!(stopped_small, "stopped on size below type_at");
    kani::cover!(stopped_oob, "stopped on oversized record");
}

fn write_bulk_record(
    dst: &mut [u8],
    returned: u32,
    offset: i32,
    name_len: u32,
    vtype: Option<u32>,
    name_bytes: &[u8],
) -> usize {
    let body_start = if vtype.is_some() {
        bulk::TYPE_AT + 4
    } else {
        bulk::TYPE_AT
    };
    let total = body_start + name_bytes.len();
    dst[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    dst[bulk::LEN..bulk::LEN + 4].copy_from_slice(&returned.to_ne_bytes());
    dst[bulk::NAME_AT..bulk::NAME_AT + 4].copy_from_slice(&offset.to_ne_bytes());
    dst[bulk::NAME_AT + 4..bulk::NAME_AT + 8].copy_from_slice(&name_len.to_ne_bytes());
    if let Some(kind) = vtype {
        dst[bulk::TYPE_AT..bulk::TYPE_AT + 4].copy_from_slice(&kind.to_ne_bytes());
    }
    dst[body_start..total].copy_from_slice(name_bytes);
    total
}

#[kani::proof]
#[kani::unwind(6)]
fn dir_bulk_records_decodes_valid_and_filters_dots() {
    let vtype: u32 = kani::any();
    let expected_kind = match vtype {
        1 => FileType::RegularFile,
        2 => FileType::Directory,
        3 => FileType::BlockDevice,
        4 => FileType::CharacterDevice,
        5 => FileType::Symlink,
        6 => FileType::Socket,
        7 => FileType::Fifo,
        _ => FileType::Unknown,
    };
    assert!(bulk::kind_of(vtype) == expected_kind);

    // Record 0 varies across valid, dot, and malformed cases. Record 1 is always valid.
    let mut buf = [0u8; 96];
    let mode: u8 = kani::any();
    kani::assume(mode < 6);
    let both = bulk::ATTR_CMN_NAME | bulk::ATTR_CMN_OBJTYPE;
    let valid_off = (bulk::TYPE_AT + 4 - bulk::NAME_AT) as i32;

    let first_size = match mode {
        // Valid regular entry.
        0 => write_bulk_record(&mut buf, both, valid_off, 4, Some(1), b"abc\0"),
        // Dot entry must be filtered.
        1 => write_bulk_record(&mut buf, both, valid_off, 2, Some(2), b".\0"),
        // Dot-dot entry must be filtered.
        2 => write_bulk_record(&mut buf, both, valid_off, 3, Some(2), b"..\0"),
        // Missing ATTR_CMN_NAME must be rejected.
        3 => write_bulk_record(
            &mut buf,
            bulk::ATTR_CMN_OBJTYPE,
            valid_off,
            4,
            Some(1),
            b"abc\0",
        ),
        // Negative offset aliasing the header must be rejected.
        4 => write_bulk_record(&mut buf, both, -24, 4, Some(1), b"abc\0"),
        // Missing NUL terminator must be rejected.
        _ => write_bulk_record(&mut buf, both, valid_off, 4, Some(1), b"abcd"),
    };

    let second_has_type: bool = kani::any();
    let second_returned = if second_has_type {
        both
    } else {
        bulk::ATTR_CMN_NAME
    };
    let second_off = if second_has_type {
        valid_off
    } else {
        (bulk::TYPE_AT - bulk::NAME_AT) as i32
    };
    let second_vtype_val: u32 = kani::any();
    kani::assume(second_vtype_val <= 8);
    let second_expected_kind = match second_vtype_val {
        1 => FileType::RegularFile,
        2 => FileType::Directory,
        3 => FileType::BlockDevice,
        4 => FileType::CharacterDevice,
        5 => FileType::Symlink,
        6 => FileType::Socket,
        7 => FileType::Fifo,
        _ => FileType::Unknown,
    };
    let second_vtype = second_has_type.then_some(second_vtype_val);
    let second_size = write_bulk_record(
        &mut buf[first_size..],
        second_returned,
        second_off,
        5,
        second_vtype,
        b"file\0",
    );
    let total = first_size + second_size;

    let mut iter = bulk::records(&buf[..total], 2);
    if mode == 0 {
        let first = iter.next();
        assert!(first.is_some());
        if let Some(entry) = first {
            assert!(entry.name == b"abc");
            assert!(entry.kind == FileType::RegularFile);
            assert!(PACK_HEAD + entry.name.len() <= first_size);
        }
    }
    let second = iter.next();
    assert!(second.is_some());
    if let Some(entry) = second {
        assert!(entry.name == b"file");
        let want_kind = if second_has_type {
            second_expected_kind
        } else {
            FileType::Unknown
        };
        assert!(entry.kind == want_kind);
        assert!(PACK_HEAD + entry.name.len() <= second_size);
    }
    assert!(iter.next().is_none());

    kani::cover!(mode == 0, "yielded both records");
    kani::cover!(mode == 1, "filtered single dot and continued");
    kani::cover!(mode == 2, "filtered double dot and continued");
    kani::cover!(mode == 3, "rejected missing name attr");
    kani::cover!(mode == 4, "rejected header-aliasing offset");
    kani::cover!(mode == 5, "rejected non-nul name");
}

#[kani::proof]
#[kani::unwind(3)]
fn dir_bulk_records_arbitrary_bytes_in_bounds() {
    let raw: [u8; 44] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let base = slice.as_ptr() as usize;
    let end = base + slice.len();
    let mut yielded = false;

    for entry in bulk::records(slice, 1) {
        yielded = true;
        assert!(!entry.name.is_empty());
        assert!(entry.name != b"." && entry.name != b"..");
        let name_ptr = entry.name.as_ptr() as usize;
        let name_end = name_ptr + entry.name.len();
        assert!(name_ptr >= base && name_end < end);
        assert!(slice[name_end - base] == 0);
        // Apple `pack` relies on packed entry being strictly shorter than the kernel record.
        assert!(PACK_HEAD + entry.name.len() <= slice.len());
    }

    kani::cover!(yielded, "arbitrary buffer yielded valid entry");
    kani::cover!(!yielded, "arbitrary buffer yielded nothing");
}
