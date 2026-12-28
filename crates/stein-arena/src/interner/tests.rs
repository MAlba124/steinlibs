#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

#[test]
fn the_same_string_gets_the_same_id_once() {
    let mut i = Interner::reserve(1 << 20).expect("interner");
    let a = i.intern("alpha").unwrap();
    let b = i.intern("beta").unwrap();
    let a2 = i.intern("alpha").unwrap();
    assert_eq!(a, a2);
    assert_ne!(a, b);
    assert_eq!(i.len(), 2);
    assert_eq!(i.get(a), "alpha");
    assert_eq!(i.get(b), "beta");
}

#[test]
fn ids_are_dense_and_first_sight_ordered() {
    let mut i = Interner::reserve(1 << 20).expect("interner");
    for (n, s) in ["z", "a", "m"].iter().enumerate() {
        assert_eq!(i.intern(s).unwrap(), n as u32);
    }
}

#[test]
fn an_unknown_id_reads_empty() {
    let i = Interner::reserve(1 << 20).expect("interner");
    assert_eq!(i.get(123), "");
}

#[test]
fn unicode_round_trips() {
    let mut i = Interner::reserve(1 << 20).expect("interner");
    let id = i.intern("smörgåsbord::<核心>").unwrap();
    assert_eq!(i.get(id), "smörgåsbord::<核心>");
    let empty = i.intern("").unwrap();
    assert_eq!(i.get(empty), "");
    assert_ne!(id, empty);
}

#[test]
fn a_hundred_thousand_symbols_stay_resolvable() {
    let count = if cfg!(miri) { 200 } else { 100_000u32 };
    let mut i = Interner::reserve(1 << 24).expect("interner");
    let mut ids = Vec::new();
    for n in 0..count {
        ids.push(
            i.intern(&format!("symbol::number_{n}<u{}>", n % 7))
                .unwrap(),
        );
    }
    assert_eq!(i.len(), count as usize);
    for (n, id) in ids.iter().enumerate() {
        assert_eq!(i.get(*id), format!("symbol::number_{n}<u{}>", n as u32 % 7));
    }
    // Re-interning finds, not duplicates.
    for n in 0..count {
        let again = i
            .intern(&format!("symbol::number_{n}<u{}>", n % 7))
            .unwrap();
        assert_eq!(again, ids[n as usize]);
    }
    assert_eq!(i.len(), count as usize);
}

#[test]
fn default_cap_respects_target_bounds() {
    let expected = match (cfg!(miri), cfg!(target_pointer_width = "64")) {
        (true, _) => 1 << 20,
        (false, true) => 1 << 30,
        (false, false) => 64 << 20,
    };
    assert_eq!(Interner::DEFAULT_CAP, expected);
}

#[test]
fn default_interner_is_usable_at_default_cap() {
    let mut interner = Interner::new().expect("default interner");
    assert_eq!(interner.bytes.capacity(), Interner::DEFAULT_CAP);
    assert!(interner.is_empty());
    let first_id = interner.intern("hello").expect("intern first");
    let second_id = interner.intern("world").expect("intern second");
    let repeat_id = interner.intern("hello").expect("intern repeat");
    assert_eq!(first_id, repeat_id);
    assert_ne!(first_id, second_id);
    assert_eq!(interner.len(), 2);
    assert_eq!(interner.get(first_id), "hello");
    assert_eq!(interner.get(second_id), "world");
}

#[test]
fn keys_apart_only_in_trailing_nuls_hash_apart() {
    let mut seen = std::collections::HashSet::new();
    for first in 0..128u8 {
        for len in 1..=24 {
            let mut key = vec![0; len];
            key[0] = first;
            // Not by the length alone, that puts them in neighbouring slots.
            assert!(
                seen.insert(hash(&key) >> 8),
                "{first} then {} nuls",
                len - 1
            );
        }
    }
}

/// A word equal to the state zeroes the multiply, which must not forget what came before.
#[test]
fn a_word_equal_to_the_state_keeps_the_prefix() {
    let count = if cfg!(miri) { 100 } else { 10_000u64 };
    let mut seen = std::collections::HashSet::new();
    for head in 0..count {
        let state = step(start(16), head);
        let key = [head.to_le_bytes(), state.to_le_bytes()].concat();
        assert!(seen.insert(hash(&key)), "head {head}");
    }
}
