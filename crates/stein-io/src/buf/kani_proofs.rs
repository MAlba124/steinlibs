use super::*;

fn check_bufs_invariants(bufs: &Bufs<'_>) {
    let count = bufs.count as usize;
    let reserved = bufs.reserved as usize;
    assert!(reserved <= count);
    assert!(bufs.free_len as usize <= count - reserved);

    let mut in_free = [false; 4];
    let mut free_idx = 0usize;
    while free_idx < bufs.free_len as usize {
        let index = bufs.free[free_idx] as usize;
        assert!(index >= reserved && index < count);
        assert!(!in_free[index]);
        in_free[index] = true;
        assert!(bufs.state[index] == FREE);
        free_idx += 1;
    }

    assert!(bufs.idle_len as usize <= reserved);
    let mut in_idle = [false; 4];
    let mut idle_idx = 0usize;
    while idle_idx < bufs.idle_len as usize {
        let index = bufs.free[count - reserved + idle_idx] as usize;
        assert!(index < reserved);
        assert!(!in_idle[index]);
        in_idle[index] = true;
        idle_idx += 1;
    }

    let mut index = 0usize;
    while index < count {
        let state = bufs.state[index];
        assert!(state == FREE || state == CALLER || state == KERNEL || state == IDLE);
        assert!(in_idle[index] == (state == IDLE));
        if index < reserved {
            assert!(!in_free[index]);
        } else {
            assert!(in_free[index] == (state == FREE));
        }

        // Pointer bounds check for every buffer index.
        let span = bufs.span(index as u16);
        assert!(span.is_some());
        if let Some((at, len)) = span {
            assert!(len == bufs.size as usize);
            assert!(at.checked_add(len).is_some());
            assert!(at + len <= bufs.mem.len());
        }
        index += 1;
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn bufs_partition_and_ownership_transitions() {
    let count: usize = kani::any();
    kani::assume((1..=4).contains(&count));
    let size: u32 = kani::any();
    kani::assume((1..=16).contains(&size));

    let mut mem = [0u8; 64];
    let mut free = [0u16; 4];
    let mut state = [0u8; 4];

    let total_bytes = count * size as usize;
    let bufs_res = Bufs::new(
        &mut mem[..total_bytes],
        &mut free[..count],
        &mut state[..count],
        size,
    );
    assert!(bufs_res.is_ok());
    let Ok(mut bufs) = bufs_res else {
        return;
    };

    let reserved: u16 = kani::any();
    kani::assume(reserved <= count as u16);
    assert!(bufs.reserve(reserved).is_ok());
    check_bufs_invariants(&bufs);

    let mut step = 0usize;
    while step < 4 {
        let action: u8 = kani::any();
        let target: u16 = kani::any();
        kani::assume(target < count as u16);
        let prev_state = bufs.state[target as usize];
        let is_ring = target < bufs.reserved;

        match action % 10 {
            0 => {
                // Only returns !ring_at(i) && FREE -> CALLER.
                let was_empty = bufs.free_len == 0;
                match bufs.take() {
                    Ok(id) => {
                        assert!(!was_empty);
                        assert!(!bufs.ring_at(id.index));
                        assert!(bufs.state[id.index as usize] == CALLER);
                        assert!(bufs.bytes(&id).len() == size as usize);
                    }
                    Err(_) => {
                        assert!(was_empty);
                    }
                }
            }
            1 => {
                // Only transitions ring_at(i) && FREE -> CALLER.
                let ok = bufs.claim(target);
                assert!(ok == (is_ring && prev_state == FREE));
                if ok {
                    assert!(bufs.state[target as usize] == CALLER);
                } else {
                    assert!(bufs.state[target as usize] == prev_state);
                }
            }
            2 => {
                // Only transitions CALLER -> KERNEL.
                let minted = bufs.mint(target);
                let lent = bufs.lend(minted);
                assert!(lent.is_some() == (prev_state == CALLER));
                if lent.is_some() {
                    assert!(bufs.state[target as usize] == KERNEL);
                } else {
                    assert!(bufs.state[target as usize] == prev_state);
                }
            }
            3 => {
                // Only transitions CALLER -> FREE.
                let minted = bufs.mint(target);
                let ok = bufs.release(minted);
                assert!(ok == (prev_state == CALLER));
                if ok {
                    assert!(bufs.state[target as usize] == FREE);
                } else {
                    assert!(bufs.state[target as usize] == prev_state);
                }
            }
            4 => {
                // Pops non-ring FREE -> KERNEL, and only refuses when none is free.
                let was_empty = bufs.free_len == 0;
                match bufs.take_lent() {
                    Ok(index) => {
                        assert!(!was_empty);
                        assert!(!bufs.ring_at(index));
                        assert!(bufs.state[index as usize] == KERNEL);
                    }
                    Err(_) => assert!(was_empty),
                }
                kani::cover!(was_empty, "no buffer to lend");
            }
            5 => {
                // Transitions KERNEL -> CALLER and leaves other states unchanged.
                let landed = bufs.land(target);
                assert!(landed.index == target);
                if prev_state == KERNEL {
                    assert!(bufs.state[target as usize] == CALLER);
                } else {
                    assert!(bufs.state[target as usize] == prev_state);
                }
            }
            6 => {
                // Whoever holds it, CALLER or KERNEL -> FREE, once.
                let freed = bufs.free(target);
                assert!(freed == (prev_state == CALLER || prev_state == KERNEL));
                let now = if freed { FREE } else { prev_state };
                assert!(bufs.state[target as usize] == now);
                kani::cover!(prev_state == KERNEL, "taken back from the kernel");
                kani::cover!(!freed, "a second free");
            }
            7 => {
                // Only transitions ring_at(i) && FREE -> IDLE.
                let ok = bufs.rest(target);
                assert!(ok == (is_ring && prev_state == FREE));
                let now = if ok { IDLE } else { prev_state };
                assert!(bufs.state[target as usize] == now);
            }
            8 => {
                // IDLE -> FREE, the last one first, and only none when none is idle.
                let idle = bufs.idle();
                let woken = bufs.wake();
                assert!(woken.is_some() == (idle > 0));
                if let Some(index) = woken {
                    assert!(bufs.ring_at(index) && bufs.state[index as usize] == FREE);
                    assert!(bufs.idle() == idle - 1);
                }
                kani::cover!(woken.is_some(), "an idle buffer goes to the ring");
            }
            _ => {
                // Succeeds iff none of 0..count is held and new_reserved <= count.
                let new_reserved: u16 = kani::any();
                kani::assume(new_reserved <= count as u16 + 1);
                let mut all_free = true;
                let mut scan = 0usize;
                while scan < count {
                    if bufs.state[scan] != FREE && bufs.state[scan] != IDLE {
                        all_free = false;
                    }
                    scan += 1;
                }
                let ok = bufs.reserve(new_reserved).is_ok();
                assert!(ok == (new_reserved <= count as u16 && all_free));
            }
        }
        check_bufs_invariants(&bufs);
        step += 1;
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn bufs_stamp_isolation_and_copy_bounds() {
    let before: [u8; 32] = kani::any();
    let mut mem_a = before;
    let mut free_a = [0u16; 4];
    let mut state_a = [0u8; 4];
    let arena_a_res = Bufs::new(&mut mem_a, &mut free_a, &mut state_a, 8);
    assert!(arena_a_res.is_ok());
    let Ok(mut arena_a) = arena_a_res else {
        return;
    };

    let mut mem_b = [0u8; 16];
    let mut free_b = [0u16; 2];
    let mut state_b = [0u8; 2];
    let arena_b_res = Bufs::new(&mut mem_b, &mut free_b, &mut state_b, 8);
    assert!(arena_b_res.is_ok());
    let Ok(mut arena_b) = arena_b_res else {
        return;
    };

    let id_a1_res = arena_a.take();
    assert!(id_a1_res.is_ok());
    let Ok(id_a1) = id_a1_res else {
        return;
    };
    let id_a2_res = arena_a.take();
    assert!(id_a2_res.is_ok());
    let Ok(id_a2) = id_a2_res else {
        return;
    };
    let foreign_res = arena_b.take();
    assert!(foreign_res.is_ok());
    let Ok(foreign_id) = foreign_res else {
        return;
    };

    // Foreign stamp is completely isolated from arena_a.
    assert!(arena_a.owner(&foreign_id).is_none());
    assert!(arena_a.bytes(&foreign_id).is_empty());
    assert!(arena_a.bytes_mut(&foreign_id).is_empty());
    assert!(arena_a.copy_range(&id_a1, 0, &foreign_id, 0, 8) == 0);
    assert!(arena_a.copy_range(&foreign_id, 0, &id_a1, 0, 8) == 0);
    assert!(!arena_a.release(BufId {
        index: foreign_id.index,
        stamp: foreign_id.stamp,
    }));
    assert!(
        arena_a
            .lend(BufId {
                index: foreign_id.index,
                stamp: foreign_id.stamp,
            })
            .is_none()
    );

    // Any offsets and length copy what fits both buffers, and nothing outside.
    let dst_at: usize = kani::any();
    let src_at: usize = kani::any();
    let copy_len: usize = kani::any();
    let same_buf: bool = kani::any();
    let copied = if same_buf {
        arena_a.copy_range(&id_a1, dst_at, &id_a1, src_at, copy_len)
    } else {
        arena_a.copy_range(&id_a1, dst_at, &id_a2, src_at, copy_len)
    };
    let room = 8usize
        .saturating_sub(src_at)
        .min(8usize.saturating_sub(dst_at));
    assert!(copied == copy_len.min(room));
    kani::cover!(copied == 8);
    let source = if same_buf { &id_a1 } else { &id_a2 };
    let dst_start = arena_a.span(id_a1.index).map_or(0, |(at, _)| at) + dst_at.min(8);
    let src_start = arena_a.span(source.index).map_or(0, |(at, _)| at) + src_at.min(8);
    // One symbolic byte stands for all of them.
    let probe: usize = kani::any();
    kani::assume(probe < 32);
    let copied_to = probe >= dst_start && probe - dst_start < copied;
    let expected = match copied_to {
        true => before[src_start + (probe - dst_start)],
        false => before[probe],
    };
    // SAFETY: inside the arena, and nothing writes it meanwhile.
    assert!(unsafe { arena_a.mem.at(probe).read() } == expected);

    // Non-CALLER buffer returns empty views and 0 copied bytes.
    let lent_idx = arena_a.lend(id_a2);
    assert!(lent_idx.is_some());
    let kernel_id = arena_a.mint(lent_idx.unwrap_or(0));
    assert!(arena_a.bytes(&kernel_id).is_empty());
    assert!(arena_a.bytes_mut(&kernel_id).is_empty());
    assert!(arena_a.copy_range(&id_a1, 0, &kernel_id, 0, 4) == 0);
    assert!(arena_a.copy_range(&kernel_id, 0, &id_a1, 0, 4) == 0);

    // Release foreign_id cleanly from its own arena.
    assert!(arena_b.release(foreign_id));
}
