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
}

#[kani::proof]
#[kani::unwind(10)]
fn msg_parse_no_panic_and_slices_in_bounds() {
    let raw: [u8; HEAD + 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let base = slice.as_ptr() as usize;
    let end = base + slice.len();

    if let Some(parsed) = parse(slice) {
        assert!(parsed.from.is_none());
        let pay_ptr = parsed.payload.as_ptr() as usize;
        let pay_end = pay_ptr + parsed.payload.len();
        assert!(pay_ptr >= base && pay_end <= end);
        assert!(payload_len(slice) == Some(parsed.payload.len() as u32));

        let mut iter = parsed.controls;
        while let Some(ctrl) = iter.next() {
            let data_ptr = ctrl.data.as_ptr() as usize;
            let data_end = data_ptr + ctrl.data.len();
            assert!(data_ptr >= base && data_end <= end);
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn msg_parse_named_no_panic_and_slices_in_bounds() {
    let raw: [u8; HEAD_NAMED + 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());

    let slice = &raw[..len];
    let base = slice.as_ptr() as usize;
    let end = base + slice.len();

    if let Some(parsed) = parse_named(slice) {
        let pay_ptr = parsed.payload.as_ptr() as usize;
        let pay_end = pay_ptr + parsed.payload.len();
        assert!(pay_ptr >= base && pay_end <= end);
        assert!(payload_len_at(slice, HEAD_NAMED) == Some(parsed.payload.len() as u32));

        let mut iter = parsed.controls;
        while let Some(ctrl) = iter.next() {
            let data_ptr = ctrl.data.as_ptr() as usize;
            let data_end = data_ptr + ctrl.data.len();
            assert!(data_ptr >= base && data_end <= end);
        }
    }
}
