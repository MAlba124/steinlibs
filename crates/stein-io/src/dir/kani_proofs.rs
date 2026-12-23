use super::*;

#[kani::proof]
#[kani::unwind(10)]
fn dir_entries_monotonic_and_bounded() {
    let raw: [u8; 24] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let base = slice.as_ptr() as usize;
    let end = base + slice.len();

    let mut iter = entries(slice);
    let mut steps = 0usize;
    let max_steps = len / PACK_HEAD;
    let mut prev_len = iter.bytes.len();
    let mut saw_empty_name = false;

    while let Some(entry) = iter.next() {
        steps += 1;
        assert!(steps <= max_steps);
        let consumed = PACK_HEAD + entry.name.len();
        assert!(iter.bytes.len() + consumed == prev_len);
        prev_len = iter.bytes.len();

        let name_ptr = entry.name.as_ptr() as usize;
        let name_end = name_ptr + entry.name.len();
        assert!(name_ptr >= base && name_end <= end);
        if entry.name.is_empty() {
            saw_empty_name = true;
        }
    }

    let rem = iter.bytes;
    if rem.len() >= PACK_HEAD {
        let needed = u16::from_ne_bytes([rem[0], rem[1]]) as usize;
        assert!(PACK_HEAD + needed > rem.len());
    }
    kani::cover!(steps >= 2, "two entries");
    kani::cover!(saw_empty_name, "zero length name");
    kani::cover!(!rem.is_empty(), "truncated tail");
}

#[kani::proof]
#[kani::unwind(10)]
fn dir_entries_pack_round_trip_and_type_codes() {
    let raw_code: u8 = kani::any();
    let decoded_kind = type_of(raw_code);
    let reencoded = type_code(decoded_kind);
    let known = matches!(raw_code, 1 | 2 | 4 | 6 | 8 | 10 | 12);
    assert!((reencoded == raw_code) == (known || raw_code == 0));
    assert!((decoded_kind == FileType::Unknown) == !known);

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
    let backing: [u8; 40] = kani::any();
    let offset: usize = kani::any();
    let len: usize = kani::any();
    let count: usize = kani::any();
    kani::assume(offset < 8);
    kani::assume(len <= 32);
    kani::assume(count <= 4);

    let slice = &backing[offset..offset + len];
    let used = bulk::written(slice.as_ptr(), slice.len(), count);
    assert!(used <= slice.len());

    let mut expected = 0usize;
    let mut step = 0usize;
    while step < count {
        let Some(head_end) = expected.checked_add(bulk::LEN) else {
            break;
        };
        if head_end > slice.len() {
            break;
        }
        let size = u32::from_ne_bytes([
            slice[expected],
            slice[expected + 1],
            slice[expected + 2],
            slice[expected + 3],
        ]) as usize;
        let Some(next) = expected.checked_add(size) else {
            break;
        };
        if size < bulk::LEN || next > slice.len() {
            break;
        }
        expected = next;
        step += 1;
    }
    assert!(used == expected);

    kani::cover!(used > 0 && offset != 0, "unaligned read");
    kani::cover!(used == slice.len() && used > 0, "exact full consume");
    kani::cover!(used < slice.len() && count > 0, "stopped early");
}

#[kani::proof]
#[kani::unwind(5)]
fn dir_bulk_walk_monotonic_and_bounded() {
    let raw: [u8; 80] = kani::any();
    let len: usize = kani::any();
    let count: usize = kani::any();
    kani::assume(len <= raw.len());
    kani::assume(count <= 3);

    let slice = &raw[..len];
    let mut prev_end = 0usize;
    let mut steps = 0usize;
    for (at, size) in bulk::walk(slice, count) {
        steps += 1;
        assert!(steps <= count);
        assert!(at == prev_end);
        assert!(size >= bulk::TYPE_AT);
        assert!(at.checked_add(size).is_some_and(|end| end <= slice.len()));
        let header = u32::from_ne_bytes([slice[at], slice[at + 1], slice[at + 2], slice[at + 3]]);
        assert!(size == header as usize);
        prev_end = at + size;
    }
    assert!(prev_end <= slice.len());
    kani::cover!(steps >= 2, "two bulk records");
    kani::cover!(
        steps < count && prev_end < slice.len(),
        "stopped on malformed"
    );
}

#[kani::proof]
#[kani::unwind(3)]
fn dir_bulk_records_safe_and_filters_dots() {
    let vtype: u32 = kani::any();
    let mapped = bulk::kind_of(vtype);
    let known_vtype = (1..=7).contains(&vtype);
    assert!((mapped == FileType::Unknown) == !known_vtype);

    let raw: [u8; 44] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let base = slice.as_ptr() as usize;
    let end = base + slice.len();
    let walked = bulk::walk(slice, 1).count();

    let mut yielded = 0usize;
    let mut saw_typed = false;
    let mut saw_unknown = false;
    for entry in bulk::records(slice, 1) {
        yielded += 1;
        assert!(entry.name != b"." && entry.name != b"..");
        let name_ptr = entry.name.as_ptr() as usize;
        let name_end = name_ptr + entry.name.len();
        assert!(name_ptr >= base && name_end <= end);
        if entry.kind == FileType::Unknown {
            saw_unknown = true;
        } else {
            saw_typed = true;
        }
    }
    assert!(yielded <= walked);
    kani::cover!(saw_typed, "typed entry");
    kani::cover!(saw_unknown, "unknown entry");
    kani::cover!(walked > yielded, "filtered or invalid record");
}
