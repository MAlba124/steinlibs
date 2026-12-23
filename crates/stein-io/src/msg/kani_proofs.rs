use super::*;

#[kani::proof]
#[kani::unwind(66)]
fn msg_encode_round_trip_and_zero_padding() {
    let mut room: [u8; CONTROL_ROOM] = kani::any();
    let room_len: usize = kani::any();
    kani::assume(room_len <= CONTROL_ROOM);

    let data_buf: [u8; CONTROL_ROOM] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= CONTROL_ROOM);

    let ctrl = Control {
        level: kani::any(),
        kind: kani::any(),
        data: &data_buf[..data_len],
    };

    let result = encode(&mut room[..room_len], ctrl);
    let expected_padded = (CMSG_HDR + data_len).next_multiple_of(CMSG_ALIGN);

    kani::cover!(result.is_none(), "no room");
    kani::cover!(
        result.is_some_and(|padded| padded > CMSG_HDR + data_len),
        "padded"
    );
    match result {
        Some(padded) => {
            assert!(padded == expected_padded);
            assert!(padded % CMSG_ALIGN == 0);
            assert!(padded <= room_len);

            let decoded = first(&room[..padded]);
            assert!(decoded == Some(ctrl));

            let mut iter = controls(&room[..padded]);
            assert!(iter.next() == Some(ctrl));
            assert!(iter.next().is_none());

            // Padding bytes between data end and aligned end are zeroed.
            let mut pad_idx = CMSG_HDR + data_len;
            while pad_idx < padded {
                assert!(room[pad_idx] == 0);
                pad_idx += 1;
            }
        }
        None => {
            assert!(expected_padded > room_len);
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn msg_controls_monotonic_and_bounded() {
    let room: [u8; CONTROL_ROOM] = kani::any();
    let room_len: usize = kani::any();
    kani::assume(room_len <= CONTROL_ROOM);

    let slice = &room[..room_len];
    let base = slice.as_ptr() as usize;
    let end = base + slice.len();

    let mut iter = controls(slice);
    let mut steps = 0usize;
    let max_steps = CONTROL_ROOM / CMSG_ALIGN;
    let mut prev_len = iter.room.len();

    while let Some(ctrl) = iter.next() {
        steps += 1;
        assert!(steps <= max_steps);
        assert!(iter.room.len() < prev_len);
        prev_len = iter.room.len();

        let data_ptr = ctrl.data.as_ptr() as usize;
        let data_end = data_ptr + ctrl.data.len();
        assert!(data_ptr >= base && data_end <= end);
    }
    assert!(iter.room.is_empty());
    kani::cover!(steps >= 2, "two controls");
}

/// The `u32` of the header at `at`.
fn header_word(raw: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]])
}

/// A buffer parses exactly if its payload can start in it, and every field is where the
/// header says. `raw` is longer than `head`.
fn check_parsed(raw: &[u8], len: usize, head: usize, parsed: Option<Msg<'_>>) {
    assert!(parsed.is_some() == (len >= head));
    let Some(parsed) = parsed else { return };
    let stated = header_word(raw, 8) as usize;
    assert!(parsed.payload.as_ptr() == raw[head..].as_ptr());
    assert!(parsed.payload.len() == stated.min(len - head));
    assert!(parsed.flags == header_word(raw, 12));

    let control_len = (header_word(raw, 4) as usize).min(CONTROL_ROOM);
    let room = &raw[head - CONTROL_ROOM..][..control_len];
    assert!(parsed.controls.room.as_ptr() == room.as_ptr());
    assert!(parsed.controls.room.len() == room.len());
    // By place, not byte by byte.
    let place = |control: Control<'_>| {
        let Control { level, kind, data } = control;
        (level, kind, data.as_ptr(), data.len())
    };
    assert!(parsed.control.map(place) == first(room).map(place));
    kani::cover!(!parsed.payload.is_empty() && parsed.control.is_some());
}

#[kani::proof]
#[kani::unwind(10)]
fn msg_parse_returns_what_the_header_says() {
    let raw: [u8; HEAD + 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let parsed = parse(&raw[..len]);
    check_parsed(&raw, len, HEAD, parsed);
    if let Some(parsed) = parsed {
        assert!(parsed.from.is_none());
        assert!(payload_len(&raw[..len]) == Some(parsed.payload.len() as u32));
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn msg_parse_named_returns_what_the_header_says() {
    let raw: [u8; HEAD_NAMED + 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let parsed = parse_named(&raw[..len]);
    check_parsed(&raw, len, HEAD_NAMED, parsed);
    if let Some(parsed) = parsed {
        // An IPv4 name, spelled out here. Others only have to agree on the family.
        let name = &raw[OUT_LEN..];
        let name_len = (header_word(&raw, 0) as usize).min(NAME_ROOM);
        let family = i32::from(u16::from_ne_bytes([name[0], name[1]]));
        if name_len >= 8 && family == libc::AF_INET {
            let port = u16::from_be_bytes([name[2], name[3]]);
            let ip = [name[4], name[5], name[6], name[7]];
            assert!(parsed.from == Some(SocketAddr::from((ip, port))));
        }
        if name_len == 0 || (family != libc::AF_INET && family != libc::AF_INET6) {
            assert!(parsed.from.is_none());
        }
        kani::cover!(parsed.from.is_some());
    }
}
