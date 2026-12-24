use super::*;

const MOST: usize = 3;

/// Elements dropped, by the byte each holds.
static mut DROPS: [u8; MOST] = [0; MOST];

struct Counted(u8);

impl Drop for Counted {
    fn drop(&mut self) {
        // SAFETY: Kani runs one thread, and no reference to it is held.
        unsafe { DROPS[self.0 as usize] += 1 };
    }
}

fn drops(at: usize) -> u8 {
    // SAFETY: as above.
    unsafe { DROPS[at] }
}

fn boxed(len: usize) -> Box<[Counted]> {
    match len {
        0 => Box::new([]),
        1 => Box::new([Counted(0)]),
        2 => Box::new([Counted(0), Counted(1)]),
        _ => Box::new([Counted(0), Counted(1), Counted(2)]),
    }
}

/// `at` is the element or the end, never past it, and each element is the one written there.
fn check_at(pinned: &Pinned<Counted>, base: *mut Counted, len: usize) {
    assert!(pinned.len() == len);
    let index: usize = kani::any();
    let at = pinned.at(index);
    assert!(at == base.wrapping_add(if index < len { index } else { len }));
    if index < len {
        // SAFETY: below the length, so a live element nothing writes.
        assert!(unsafe { (*at).0 } as usize == index);
    }
    kani::cover!(
        index > len && len == MOST,
        "an index past the end stays at it"
    );
    kani::cover!(index == 0 && len == 0, "the end of nothing");
}

#[kani::proof]
#[kani::unwind(5)]
fn pinned_owned_memory_is_freed_once_unless_leaked() {
    let len: usize = kani::any();
    kani::assume(len <= MOST);
    let mut made = boxed(len);
    let base = made.as_mut_ptr();
    let mut pinned = Pinned::new(made);
    check_at(&pinned, base, len);
    let leaked: bool = kani::any();
    if leaked {
        pinned.leak();
        check_at(&pinned, base, len);
    }
    drop(pinned);

    let probe: usize = kani::any();
    kani::assume(probe < MOST);
    assert!(drops(probe) == u8::from(probe < len && !leaked));
    if leaked {
        // What the kernel may still write is still there, freed here to show it.
        // SAFETY: the box taken apart above, which the leak left alone.
        drop(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(base, len)) });
        assert!(drops(probe) == u8::from(probe < len));
    }
    kani::cover!(leaked && len == MOST, "leaked");
    kani::cover!(!leaked && len == 0, "an empty box is freed");
}

#[kani::proof]
#[kani::unwind(5)]
fn pinned_lent_memory_is_never_freed() {
    let len: usize = kani::any();
    kani::assume(len <= MOST);
    let mut held = [Counted(0), Counted(1), Counted(2)];
    let base = held.as_mut_ptr();
    let viewed: bool = kani::any();
    let pinned = if viewed {
        // SAFETY: `len` elements of `held`, which outlives the view.
        unsafe { Pinned::view(NonNull::new_unchecked(base), len) }
    } else {
        Pinned::borrowed(&mut held[..len])
    };
    check_at(&pinned, base, len);
    drop(pinned);

    let probe: usize = kani::any();
    kani::assume(probe < MOST);
    assert!(drops(probe) == 0);
    drop(held);
    assert!(drops(probe) == 1);
    kani::cover!(viewed && len == MOST, "a view");
    kani::cover!(!viewed && len == 1, "a borrow of a part");
}
