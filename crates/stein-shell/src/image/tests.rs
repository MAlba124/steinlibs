#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

fn rgba(size: [u32; 2], fill: u8) -> Vec<u8> {
    vec![fill; size[0] as usize * size[1] as usize * 4]
}

#[test]
fn create_get_and_free() {
    let mut table = ImageTable::new(8, 1 << 20);
    let id = table.create([3, 2], &rgba([3, 2], 7)).unwrap();
    assert!(!id.is_none());
    let image = table.get(id).unwrap();
    assert_eq!(image.size, [3, 2]);
    assert_eq!(image.pixels, &rgba([3, 2], 7)[..]);
    assert_eq!(
        (table.len(), table.bytes()),
        (1, 24 + 4),
        "3 by 2 and its 1 by 1 mip"
    );
    table.free(id).unwrap();
    assert!(table.get(id).is_none(), "stale once freed");
    assert_eq!((table.len(), table.bytes()), (0, 0));
    assert_eq!(table.free(id), Err(ImageError::Stale(id)), "freed twice");
    assert_eq!(
        table.free(ImageId::NONE),
        Err(ImageError::Stale(ImageId::NONE))
    );
}

#[test]
fn a_freed_slot_is_reused_under_a_new_generation() {
    let mut table = ImageTable::new(8, 1 << 20);
    let first = table.create([1, 1], &rgba([1, 1], 1)).unwrap();
    let second = table.create([1, 1], &rgba([1, 1], 2)).unwrap();
    table.free(first).unwrap();
    let third = table.create([2, 1], &rgba([2, 1], 3)).unwrap();
    assert_eq!(third.index(), first.index(), "the slot came back");
    assert_ne!(third, first, "under another id");
    assert!(table.get(first).is_none(), "the old id stays stale");
    assert_eq!(table.get(third).unwrap().pixels[0], 3);
    assert_eq!(table.get(second).unwrap().pixels[0], 2);
    assert_eq!(table.slots(), 2, "no slot was added");
}

#[test]
fn bad_sizes_and_short_pixels_are_refused() {
    let mut table = ImageTable::new(8, u64::MAX);
    assert_eq!(table.create([0, 4], &[]), Err(ImageError::Empty));
    assert_eq!(table.create([4, 0], &[]), Err(ImageError::Empty));
    let wide = [MAX_SIDE + 1, 1];
    assert_eq!(
        table.create(wide, &[]),
        Err(ImageError::TooLarge { size: wide })
    );
    assert_eq!(
        table.create([2, 2], &[0; 15]),
        Err(ImageError::ShortPixels { need: 16, got: 15 })
    );
    assert!(table.is_empty());
}

#[test]
fn the_count_and_byte_caps_refuse_and_free_makes_room() {
    let mut table = ImageTable::new(2, 1 << 20);
    let first = table.create([1, 1], &rgba([1, 1], 0)).unwrap();
    table.create([1, 1], &rgba([1, 1], 0)).unwrap();
    assert_eq!(
        table.create([1, 1], &rgba([1, 1], 0)),
        Err(ImageError::Full { max: 2 })
    );
    table.free(first).unwrap();
    table.create([1, 1], &rgba([1, 1], 0)).unwrap();

    // 4 by 4 costs 64 + 16 + 4, 3 by 4 costs 48 + 8 + 4, 3 by 3 costs 36 + 4
    let mut budget = ImageTable::new(8, 124);
    let big = budget.create([4, 4], &rgba([4, 4], 0)).unwrap();
    assert_eq!(
        budget.create([3, 4], &rgba([3, 4], 0)),
        Err(ImageError::OverBudget { need: 60, free: 40 })
    );
    budget.create([3, 3], &rgba([3, 3], 0)).unwrap();
    assert_eq!(budget.bytes(), 124, "exactly the budget fits");
    budget.free(big).unwrap();
    budget.create([3, 4], &rgba([3, 4], 0)).unwrap();
    assert_eq!(
        ImageTable::new(u32::MAX, 0).max_images(),
        MAX_IMAGES,
        "clamped"
    );
}

#[test]
fn slots_list_live_images_by_index() {
    let mut table = ImageTable::new(8, 1 << 20);
    assert_eq!(table.tag(), 0, "untagged until used");
    let first = table.create([1, 1], &rgba([1, 1], 0)).unwrap();
    let second = table.create([1, 2], &rgba([1, 2], 0)).unwrap();
    assert_ne!(table.tag(), 0);
    table.free(first).unwrap();
    assert!(table.slot(0).is_none());
    let (id, image) = table.slot(1).unwrap();
    assert_eq!((id, image.size), (second, [1, 2]));
    assert!(table.slot(2).is_none());
    assert_ne!(ImageTable::new(1, 1).tag(), table.tag());
    let mut other = ImageTable::new(1, 4);
    other.create([1, 1], &[0; 4]).unwrap();
    assert_ne!(other.tag(), table.tag(), "tables tell apart");
}

#[test]
fn a_chain_costs_about_four_thirds() {
    assert_eq!(chain_bytes([1, 1]), 4);
    assert_eq!(chain_bytes([2, 2]), 16 + 4);
    assert_eq!(chain_bytes([3, 2]), 24 + 4);
    let square = chain_bytes([1024, 1024]);
    let base = 1024 * 1024 * 4;
    assert!(square > base && square * 3 < base * 4 + 16, "{square}");
}

/// Mips halve by the blit rule: an even side averages pairs, an odd one
/// weighs the texels under each new centre, and a side stops at 1.
#[test]
fn mips_halve_down_to_one_texel() {
    let mut table = ImageTable::new(4, 1 << 20);
    // 4 by 2, grey levels 0, 40, 80, 120 along each row, alpha 255
    let row: Vec<u8> = [0u8, 40, 80, 120]
        .iter()
        .flat_map(|&level| [level, level, level, 255])
        .collect();
    let pixels = row.repeat(2);
    let id = table.create([4, 2], &pixels).unwrap();
    let base = table.mip(id, 0).unwrap();
    assert_eq!((base.size, base.pixels), ([4, 2], &pixels[..]));
    let first = table.mip(id, 1).unwrap();
    assert_eq!(first.size, [2, 1]);
    assert_eq!(first.pixels, [20, 20, 20, 255, 100, 100, 100, 255]);
    let last = table.mip(id, 2).unwrap();
    assert_eq!((last.size, last.pixels), ([1, 1], &[60, 60, 60, 255][..]));
    assert_eq!(
        table.mip(id, 9).unwrap().size,
        [1, 1],
        "past the end, the last"
    );

    // 3 wide: the centre of the one texel left sits on the middle one
    let odd = table
        .create([3, 1], &[0, 0, 0, 0, 90, 90, 90, 90, 255, 255, 255, 255])
        .unwrap();
    assert_eq!(table.mip(odd, 1).unwrap().pixels, [90, 90, 90, 90]);
    table.free(id).unwrap();
    assert!(table.mip(id, 1).is_none(), "stale once freed");
}

/// A slot reused by a new image builds a new chain, not the old one's.
#[test]
fn a_reused_slot_gets_its_own_mips() {
    let mut table = ImageTable::new(1, 1 << 20);
    let white = table.create([2, 2], &[255; 16]).unwrap();
    assert_eq!(table.mip(white, 1).unwrap().pixels, [255; 4]);
    table.free(white).unwrap();
    let black = table.create([2, 2], &[0; 16]).unwrap();
    assert_eq!(black.index(), white.index());
    assert_eq!(table.mip(black, 1).unwrap().pixels, [0; 4]);
}

#[test]
fn rgb_is_expanded_opaque_and_refused_like_rgba() {
    let mut table = ImageTable::new(1, 1 << 20);
    let id = table.create_rgb([2, 1], &[1, 2, 3, 4, 5, 6, 99]).unwrap();
    let image = table.get(id).unwrap();
    assert_eq!(image.pixels, [1, 2, 3, 255, 4, 5, 6, 255]);
    assert_eq!(table.bytes(), chain_bytes([2, 1]));
    assert_eq!(
        table.create_rgb([2, 2], &[0; 11]),
        Err(ImageError::ShortPixels { need: 12, got: 11 })
    );
    assert_eq!(
        table.create_rgb([1, 1], &[0; 3]),
        Err(ImageError::Full { max: 1 })
    );
    assert_eq!(table.create_rgb([0, 1], &[]), Err(ImageError::Empty));
}
