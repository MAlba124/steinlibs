#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

#[test]
fn bit_order_is_msb_first() {
    let mut b = [0u8; 2];
    set(&mut b, 0);
    assert_eq!(b, [0x80, 0]);
    set(&mut b, 9);
    assert_eq!(b, [0x80, 0x40]);
    assert!(get(&b, 0));
    assert!(!get(&b, 1));
    assert!(get(&b, 9));
    assert!(!get(&b, 99));
    clear(&mut b, 0);
    assert_eq!(b, [0, 0x40]);
    assert_eq!(count(&b), 1);
    clear(&mut b, 99);
}

#[test]
fn sizes_and_spare_bits() {
    assert_eq!(len_for(0), 0);
    assert_eq!(len_for(1), 1);
    assert_eq!(len_for(8), 1);
    assert_eq!(len_for(9), 2);
    assert!(spare_clear(&[0xff], 8));
    assert!(spare_clear(&[0xfe], 7));
    assert!(!spare_clear(&[0xff], 7));
    assert!(spare_clear(&[0xff, 0x80], 9));
    assert!(!spare_clear(&[0xff, 0xc0], 9));
    assert!(spare_clear(&[], 0));
}

#[test]
fn interest() {
    assert!(any_missing(&[0x80], &[0x00]));
    assert!(!any_missing(&[0x80], &[0x80]));
    assert!(!any_missing(&[0x00], &[0xff]));
    assert!(any_missing(&[0x01, 0x80], &[0x01, 0x00]));
}
