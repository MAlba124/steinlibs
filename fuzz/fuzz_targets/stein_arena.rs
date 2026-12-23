//! stein-arena against plain models, under ASan: the arena, the growing list, text,
//! the interner and the bump allocator hold what was put in and refuse past their room.

#![no_main]

use std::collections::HashMap;

use libfuzzer_sys::fuzz_target;
use stein_arena::bump::Bump;
use stein_arena::interner::Interner;
use stein_arena::text::Text;
use stein_arena::{Arena, ArenaError, Grow, Span};

/// Bytes off the front of the input, zero once it runs out.
struct Ops<'a>(&'a [u8]);

impl<'a> Ops<'a> {
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }

    fn u16(&mut self) -> usize {
        usize::from(u16::from_le_bytes([self.u8(), self.u8()]))
    }

    fn bytes(&mut self, max: usize) -> &'a [u8] {
        let n = usize::from(self.u8()).min(max).min(self.0.len());
        let (b, rest) = self.0.split_at(n);
        self.0 = rest;
        b
    }

    fn more(&self) -> bool {
        !self.0.is_empty()
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    let mut ops = Ops(rest);
    let cap = 1 + usize::from(which >> 3) * 1000;
    match which % 6 {
        0 => arena(&mut ops, cap),
        1 => grow(&mut ops, cap),
        2 => text(&mut ops, cap),
        3 => interner(&mut ops, cap),
        4 => bump(&mut ops, cap),
        _ => allocator(&mut ops, cap),
    }
});

fn arena(ops: &mut Ops<'_>, cap: usize) {
    let a = Arena::reserve(cap);
    assert!(a.is_ok(), "reserving {cap}");
    let Ok(mut a) = a else {
        return;
    };
    let cap = a.capacity();
    // A one byte list takes one page, which is the page size.
    let page = Grow::<u8>::reserve(1).map_or(4096, |g| g.capacity());
    // None where the arena holds bytes never written since the last reset.
    let mut model: Vec<Option<u8>> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    while ops.more() {
        match ops.u8() % 6 {
            0 | 1 => {
                let b = ops.bytes(255);
                match a.push_bytes(b) {
                    Ok(s) => {
                        assert_eq!(
                            s,
                            Span {
                                at: model.len(),
                                len: b.len()
                            }
                        );
                        model.extend(b.iter().map(|x| Some(*x)));
                        spans.push(s);
                    }
                    Err(e) => {
                        assert!(matches!(e, ArenaError::Full { .. }) && model.len() + b.len() > cap)
                    }
                }
            }
            2 => {
                let len = ops.u16();
                // Powers of two only, as the allocator requires. Spans are offsets.
                let align = 1usize << (ops.u8() % 17);
                let at = model.len().next_multiple_of(align);
                match a.alloc(len, align) {
                    Ok(s) => {
                        assert_eq!(s, Span { at, len });
                        let fill = ops.u8();
                        a.bytes_mut(s).fill(fill);
                        model.resize(at, None);
                        model.resize(at + len, Some(fill));
                        spans.push(s);
                    }
                    Err(_) => assert!(at + len > cap, "{len} at {align} refused with room"),
                }
            }
            3 => {
                let s = Span {
                    at: ops.u16(),
                    len: ops.u16(),
                };
                let got = a.bytes(s);
                match model.get(s.at..s.at + s.len) {
                    Some(want) => {
                        assert_eq!(got.len(), s.len);
                        assert!(got.iter().zip(want).all(|(g, w)| w.is_none_or(|w| w == *g)));
                    }
                    None => assert!(got.is_empty(), "{s:?} past the end read"),
                }
            }
            4 => {
                a.reset();
                model.clear();
                spans.clear();
            }
            _ => {
                let keep = ops.u16();
                a.shrink(keep);
                let keep = keep.min(cap).next_multiple_of(page);
                if keep < cap {
                    model.truncate(keep);
                }
                spans.retain(|s| s.at + s.len <= model.len());
            }
        }
        assert_eq!(a.len(), model.len());
        for s in &spans {
            let got = a.bytes(*s);
            let want = &model[s.at..s.at + s.len];
            assert!(
                got.iter().zip(want).all(|(g, w)| w.is_none_or(|w| w == *g)),
                "{s:?} changed"
            );
        }
    }
}

fn grow(ops: &mut Ops<'_>, cap: usize) {
    let g = Grow::<u32>::reserve(cap);
    assert!(g.is_ok(), "reserving {cap}");
    let Ok(mut g) = g else {
        return;
    };
    assert!(g.capacity() >= cap);
    let mut model: Vec<u32> = Vec::new();
    while ops.more() {
        match ops.u8() % 5 {
            0 | 1 => {
                let v = u32::from(ops.u8()) << 8 | u32::from(ops.u8());
                let fits = model.len() < g.capacity();
                assert_eq!(g.push(v).is_ok(), fits);
                if fits {
                    model.push(v);
                }
            }
            2 => {
                let n = ops.u16();
                let vs: Vec<u32> = (0..n as u32).collect();
                let fits = model.len() + n <= g.capacity();
                assert_eq!(g.extend_from_slice(&vs).is_ok(), fits);
                if fits {
                    model.extend_from_slice(&vs);
                }
            }
            3 => assert_eq!(g.pop(), model.pop()),
            _ => {
                let n = ops.u16();
                g.truncate(n);
                model.truncate(n);
            }
        }
        assert_eq!(g.as_slice(), model.as_slice());
    }
}

fn text(ops: &mut Ops<'_>, cap: usize) {
    let t = Text::reserve(cap);
    assert!(t.is_ok(), "reserving {cap}");
    let Ok(mut t) = t else {
        return;
    };
    let room = t.capacity();
    let mut valid: Vec<u8> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    while ops.more() {
        match ops.u8() % 5 {
            0 | 1 => {
                let b = ops.bytes(64);
                let fits = valid.len() + pending.len() + b.len() <= room;
                assert_eq!(t.push(b).is_ok(), fits);
                if fits {
                    pending.extend_from_slice(b);
                }
            }
            2 => {
                let ok = core::str::from_utf8(&pending).is_ok();
                assert_eq!(t.commit().is_ok(), ok);
                if ok {
                    valid.append(&mut pending);
                }
            }
            3 => {
                t.discard();
                pending.clear();
            }
            _ => {
                let n = ops.u16() % (valid.len() + 2);
                let boundary = n > valid.len()
                    || core::str::from_utf8(&valid).is_ok_and(|s| s.is_char_boundary(n));
                assert_eq!(t.truncate(n), boundary);
                if boundary {
                    pending.clear();
                    valid.truncate(n);
                }
            }
        }
        assert_eq!(t.as_bytes(), valid.as_slice());
        assert_eq!(t.pending(), pending.as_slice());
        assert!(core::str::from_utf8(t.as_bytes()).is_ok());
    }
}

fn interner(ops: &mut Ops<'_>, cap: usize) {
    let i = Interner::reserve(cap);
    assert!(i.is_ok(), "reserving {cap}");
    let Ok(mut i) = i else {
        return;
    };
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut by_id: Vec<String> = Vec::new();
    while ops.more() {
        let b = ops.bytes(32);
        let s = String::from_utf8_lossy(b).into_owned();
        match i.intern(&s) {
            Ok(id) => {
                let want = *ids.entry(s.clone()).or_insert_with(|| {
                    by_id.push(s.clone());
                    by_id.len() as u32 - 1
                });
                assert_eq!(id, want, "{s:?}");
            }
            Err(_) => assert!(!ids.contains_key(&s), "a known string refused"),
        }
        assert_eq!(i.len(), by_id.len());
    }
    for (id, s) in by_id.iter().enumerate() {
        assert_eq!(i.get(id as u32), s);
    }
    assert_eq!(i.get(by_id.len() as u32), "");
}

fn bump(ops: &mut Ops<'_>, cap: usize) {
    let b = Bump::reserve(cap);
    assert!(b.is_ok(), "reserving {cap}");
    let Ok(mut b) = b else {
        return;
    };
    // Empty, so this is the base address.
    let base = b.alloc_raw(0, 1).map_or(0, |p| p.as_ptr().addr());
    for _ in 0..4 {
        round(ops, &b, base);
        b.reset();
        assert!(b.is_empty());
        if !ops.more() {
            break;
        }
    }
}

fn round_words<'a>(
    ops: &mut Ops<'_>,
    bump: &'a Bump,
    base: usize,
    before: usize,
    zeroed: bool,
    words: &mut Vec<(&'a mut [u64], u64)>,
    cursor: &mut Option<usize>,
) {
    let count = usize::from(ops.u8() % 64);
    let fill = if zeroed {
        0x5555_5555_5555_5555
    } else {
        u64::from(ops.u8()) * 0x0101_0101_0101_0101
    };
    let result = if zeroed {
        bump.zeroed::<u64>(count)
    } else {
        bump.alloc_slice(count, fill)
    };
    match result {
        Ok(slice) => {
            assert!(
                slice.as_ptr().addr().is_multiple_of(8),
                "a u64 slice unaligned"
            );
            if zeroed {
                assert!(
                    slice.iter().all(|word| *word == 0),
                    "reused words not cleared"
                );
                slice.fill(fill);
            } else {
                assert!(slice.iter().all(|word| *word == fill));
            }
            *cursor = Some(slice.as_ptr_range().end.addr());
            words.push((slice, fill));
        }
        Err(_) => {
            let at = (base + before).next_multiple_of(8) - base;
            assert!(at + count * 8 > bump.capacity());
        }
    }
}

/// Allocations held together until the round ends, each checked to be intact.
/// Alignment is of the address, `base` plus the offset, so a page aligned base still
/// needs padding for an alignment above the page.
fn round(ops: &mut Ops<'_>, b: &Bump, base: usize) {
    let mut copies: Vec<(&mut [u8], Vec<u8>)> = Vec::new();
    let mut words: Vec<(&mut [u64], u64)> = Vec::new();
    // Address of the cursor, the end of the latest allocation or growth.
    let mut cursor: Option<usize> = None;
    let mut steps = 0;
    while ops.more() && steps < 256 {
        steps += 1;
        let before = b.len();
        match ops.u8() % 7 {
            0 | 1 => {
                let src = ops.bytes(255);
                match b.copy(src) {
                    Ok(d) => {
                        assert_eq!(&*d, src);
                        cursor = Some(d.as_ptr_range().end.addr());
                        copies.push((d, src.to_vec()));
                    }
                    Err(_) => assert!(before + src.len() > b.capacity()),
                }
            }
            2 => {
                let n = usize::from(ops.u8());
                match b.alloc_bytes(n) {
                    Ok(d) => {
                        assert!(d.iter().all(|x| *x == 0), "reused bytes not cleared");
                        d.fill(0xee);
                        cursor = Some(d.as_ptr_range().end.addr());
                        copies.push((d, vec![0xee; n]));
                    }
                    Err(_) => assert!(before + n > b.capacity()),
                }
            }
            3 => round_words(ops, b, base, before, false, &mut words, &mut cursor),
            4 => round_words(ops, b, base, before, true, &mut words, &mut cursor),
            5 => {
                let n = usize::from(ops.u8());
                // Up to 64 KiB, past the page size.
                let align = 1usize << (ops.u8() % 17);
                let at = (base + before).next_multiple_of(align) - base;
                match b.alloc_raw(n, align) {
                    Ok(p) => {
                        assert_eq!(p.as_ptr().addr(), base + at, "{n} at {align} misplaced");
                        assert_eq!(b.len(), at + n);
                        cursor = Some(base + at + n);
                    }
                    Err(_) => assert!(at + n > b.capacity(), "{n} at {align} refused with room"),
                }
            }
            _ => {
                let more = usize::from(ops.u8());
                let Some((d, _)) = copies.last() else {
                    continue;
                };
                let span = d.as_ptr_range();
                let want = cursor == Some(span.end.addr()) && before + more <= b.capacity();
                let grown = b.grow_last(span.start, d.len(), more);
                assert_eq!(
                    grown.map(|start| start.as_ptr().cast_const()),
                    want.then_some(span.start),
                    "growing by {more}"
                );
                if want {
                    cursor = cursor.map(|c| c + more);
                }
                assert_eq!(b.len(), before + if want { more } else { 0 });
            }
        }
    }
    for (d, want) in &copies {
        assert_eq!(
            &**d,
            want.as_slice(),
            "a copy changed under later allocations"
        );
    }
    for (w, init) in &words {
        assert!(
            w.iter().all(|x| x == init),
            "a slice changed under later allocations"
        );
    }
}

/// `&Bump` as an allocator against an exact model of its cursor. Provenance is out of
/// reach here, Miri runs over the crate's own tests cover it.
fn allocator(ops: &mut Ops<'_>, cap: usize) {
    let Ok(mut bump) = Bump::reserve(cap) else {
        return;
    };
    for _ in 0..3 {
        allocator_round(ops, &bump);
        bump.reset();
        assert!(bump.is_empty());
        if !ops.more() {
            break;
        }
    }
}

/// A vec on the bump, its plain twin and the offset its block starts at.
struct Tracked<'a> {
    vec: Vec<u32, &'a Bump>,
    twin: Vec<u32>,
    start: usize,
}

impl Tracked<'_> {
    /// One past the block, `None` while the vec holds none.
    fn end(&self) -> Option<usize> {
        (self.vec.capacity() > 0).then(|| self.start + self.vec.capacity() * 4)
    }
}

/// Reserve room for exactly `extra` more, and check the refusal, the place and the cursor.
fn tracked_reserve(tracked: &mut Tracked<'_>, extra: usize, base: usize, cursor: &mut usize) {
    let bump: &Bump = tracked.vec.allocator();
    let need = tracked.vec.len() + extra;
    if need <= tracked.vec.capacity() {
        assert!(tracked.vec.try_reserve_exact(extra).is_ok());
        return;
    }
    let in_place = tracked.end() == Some(*cursor);
    let start = if in_place {
        tracked.start
    } else {
        cursor.next_multiple_of(4)
    };
    let fits = start + need * 4 <= bump.capacity();
    assert_eq!(
        tracked.vec.try_reserve_exact(extra).is_ok(),
        fits,
        "room for {need} at {start}"
    );
    if fits {
        assert_eq!(tracked.vec.as_ptr().addr() - base, start, "misplaced");
        tracked.start = start;
        *cursor = start + need * 4;
    }
}

fn allocator_round(ops: &mut Ops<'_>, bump: &Bump) {
    let Ok(first) = bump.alloc_raw(0, 1) else {
        return;
    };
    let base = first.as_ptr().addr();
    let mut cursor = 0;
    let mut all: [Tracked<'_>; 3] = core::array::from_fn(|_| Tracked {
        vec: Vec::new_in(bump),
        twin: Vec::new(),
        start: 0,
    });
    let mut steps = 0;
    while ops.more() && steps < 256 {
        steps += 1;
        let which = usize::from(ops.u8() % 3);
        let tracked = &mut all[which];
        let newest = tracked.end() == Some(cursor);
        match ops.u8() % 8 {
            0 | 1 => {
                let extra = 1 + usize::from(ops.u8() % 64);
                tracked_reserve(tracked, extra, base, &mut cursor);
                let val = u32::from(ops.u8());
                while tracked.vec.len() < tracked.vec.capacity() {
                    tracked.vec.push(val);
                    tracked.twin.push(val);
                }
            }
            2 => assert_eq!(tracked.vec.pop(), tracked.twin.pop()),
            3 => {
                let keep = usize::from(ops.u8()) % (tracked.twin.len() + 1);
                tracked.vec.truncate(keep);
                tracked.twin.truncate(keep);
            }
            4 => {
                // Through a box, which shrinks to the length first.
                let vec = core::mem::replace(&mut tracked.vec, Vec::new_in(bump));
                tracked.vec = vec.into_boxed_slice().into_vec();
                assert_eq!(tracked.vec.capacity(), tracked.vec.len());
                if newest {
                    cursor = tracked.start + tracked.vec.len() * 4;
                }
            }
            5 => {
                assert!(bump.alloc_raw(0, 1).is_ok(), "an empty region refused");
            }
            6 => {
                // A fence of any length, so blocks stop being newest and start unaligned.
                let len = usize::from(ops.u8());
                match bump.alloc_bytes(len) {
                    Ok(fence) => {
                        assert!(fence.iter().all(|byte| *byte == 0), "a dirty fence");
                        fence.fill(0xee);
                        cursor += len;
                    }
                    Err(_) => assert!(cursor + len > bump.capacity()),
                }
            }
            _ => {
                tracked.vec = Vec::new_in(bump);
                tracked.twin.clear();
                if newest {
                    cursor = tracked.start;
                }
            }
        }
        assert_eq!(bump.len(), cursor, "the cursor is off the model");
        for tracked in &all {
            assert_eq!(tracked.vec.as_slice(), tracked.twin.as_slice());
        }
    }
}
