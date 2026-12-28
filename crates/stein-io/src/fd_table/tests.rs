//! A table reads as empty where nothing was written, keeps its entries when it grows, and
//! takes memory only for the pages written.
#![allow(clippy::expect_used)]

use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Count {
    low: u32,
    high: u64,
}

// SAFETY: two integers.
unsafe impl Entry for Count {
    const EMPTY: Count = Count { low: 0, high: 0 };
}

fn count(value: u32) -> Count {
    Count {
        low: value,
        high: u64::from(value) << 32,
    }
}

#[test]
fn a_table_starts_empty_and_covers_what_it_was_asked_to() {
    let table = FdTable::<Count>::with_len(100).expect("a table");
    assert_eq!((table.len(), table.room()), (100, LEAST_ROOM));
    assert!(table.iter().all(|entry| *entry == Count::EMPTY));
    let none = FdTable::<Count>::with_len(0).expect("a table");
    assert_eq!((none.len(), none.room()), (0, 0), "mapped for nothing");
}

#[test]
fn a_table_grows_in_place_up_to_its_room() {
    let mut table = FdTable::with_len(4).expect("a table");
    let place = table.as_ptr();
    table[3] = count(3);
    table.cover(LEAST_ROOM).expect("room");
    assert_eq!((table.as_ptr(), table.len()), (place, LEAST_ROOM));
    assert_eq!((table[3], table[4]), (count(3), Count::EMPTY));
    table.cover(10).expect("nothing to do");
    assert_eq!(table.len(), LEAST_ROOM, "the table shrank");
}

#[test]
fn a_table_past_its_room_moves_with_its_entries() {
    let mut table = FdTable::with_len(LEAST_ROOM).expect("a table");
    let last = LEAST_ROOM - 1;
    for number in [0, 7, last] {
        table[number] = count(number as u32 + 1);
    }
    table.cover(LEAST_ROOM + 1).expect("more room");
    assert_eq!(
        (table.len(), table.room()),
        (LEAST_ROOM + 1, 2 * LEAST_ROOM)
    );
    for (number, entry) in table.iter().enumerate() {
        let want = match number {
            0 | 7 => count(number as u32 + 1),
            _ if number == last => count(number as u32 + 1),
            _ => Count::EMPTY,
        };
        assert_eq!(*entry, want, "number {number}");
    }
}

#[test]
fn a_table_that_cannot_grow_stays_as_it_was() {
    let mut table = FdTable::with_len(8).expect("a table");
    table[5] = count(5);
    let place = table.as_ptr();
    for len in [usize::MAX, usize::MAX / 2, isize::MAX as usize / 16] {
        assert!(table.cover(len).is_err(), "{len} entries");
    }
    assert_eq!((table.as_ptr(), table.len()), (place, 8));
    assert_eq!(table[5], count(5));
}

#[cfg(feature = "driver")]
#[test]
fn a_cut_table_grows_back_empty() {
    let mut table = FdTable::with_len(8).expect("a table");
    table.fill(count(9));
    table.truncate(3);
    table.truncate(6);
    assert_eq!(table.len(), 3);
    table.cover(8).expect("room");
    assert_eq!(
        (table[2], table[3], table[7]),
        (count(9), Count::EMPTY, Count::EMPTY)
    );
}

/// Miri has no `mincore`.
#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn only_the_pages_written_take_memory() {
    let resident =
        |table: &FdTable<Count>, number: usize| page_resident((&raw const table[number]).cast());
    let mut table = FdTable::with_len(LEAST_ROOM).expect("a table");
    let far = LEAST_ROOM - 1;
    assert_eq!(resident(&table, 0), Some(false));
    table[far] = count(1);
    assert_eq!(resident(&table, far), Some(true));
    assert_eq!(resident(&table, 0), Some(false));
    table.cover(LEAST_ROOM + 1).expect("more room");
    assert_eq!(resident(&table, far), Some(true));
    assert_eq!(
        resident(&table, 0),
        Some(false),
        "an empty entry was copied"
    );
}
