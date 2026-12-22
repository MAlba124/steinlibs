use super::*;
use crate::flatten::{Lines, Xform};

const SIZE: [usize; 2] = [16, 16];

fn grids() -> (Vec<f32>, Vec<f32>) {
    (
        vec![0.0; (SIZE[0] + 2) * SIZE[1]],
        vec![0.0; SIZE[0] * SIZE[1]],
    )
}

fn lines(contours: &[&[Point]], width: f32) -> Lines {
    let mut l = Lines::reserve(1024).expect("reserve");
    for c in contours {
        l.polygon(c, false, width, Xform::new([1.0, 1.0]))
            .expect("ok");
    }
    l
}

fn at(cover: &[f32], x: usize, y: usize) -> f32 {
    cover[y * SIZE[0] + x]
}

fn total(cover: &[f32]) -> f32 {
    cover.iter().sum()
}

fn square(x0: f32, y0: f32, x1: f32, y1: f32) -> [Point; 4] {
    [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
}

#[test]
fn a_square_on_half_pixels_covers_exactly() {
    let (mut acc, mut cover) = grids();
    let b = fill(
        &lines(&[&square(2.5, 3.0, 6.5, 7.0)], 0.0),
        &mut acc,
        &mut cover,
        SIZE,
    )
    .expect("drawn");
    assert_eq!(
        b,
        Bbox {
            x0: 2,
            y0: 3,
            x1: 7,
            y1: 7
        }
    );
    assert!((at(&cover, 2, 4) - 0.5).abs() < 1e-5);
    assert!((at(&cover, 4, 4) - 1.0).abs() < 1e-5);
    assert!((at(&cover, 6, 4) - 0.5).abs() < 1e-5);
    assert!((total(&cover) - 16.0).abs() < 1e-4);
}

#[test]
fn even_odd_cuts_holes_whichever_way_they_wind() {
    let outer = square(1.0, 1.0, 13.0, 13.0);
    let mut inner = square(5.0, 5.0, 9.0, 9.0);
    for _ in 0..2 {
        let (mut acc, mut cover) = grids();
        fill(&lines(&[&outer, &inner], 0.0), &mut acc, &mut cover, SIZE).expect("drawn");
        assert_eq!(at(&cover, 7, 7), 0.0, "hole");
        assert!((at(&cover, 3, 3) - 1.0).abs() < 1e-5);
        assert!((total(&cover) - (144.0 - 16.0)).abs() < 1e-3);
        inner.reverse();
    }
}

#[test]
fn a_shape_hanging_off_every_edge_still_covers_what_is_inside() {
    let (mut acc, mut cover) = grids();
    fill(
        &lines(&[&square(-5.0, -5.0, 30.0, 30.0)], 0.0),
        &mut acc,
        &mut cover,
        SIZE,
    )
    .expect("drawn");
    assert!(cover.iter().all(|c| (c - 1.0).abs() < 1e-5));
    let (mut acc, mut cover) = grids();
    assert!(
        fill(
            &lines(&[&square(20.0, 2.0, 30.0, 8.0)], 0.0),
            &mut acc,
            &mut cover,
            SIZE
        )
        .is_none()
    );
}

#[test]
fn a_stale_grid_does_not_leak_into_the_next_fill() {
    let (mut acc, mut cover) = grids();
    fill(
        &lines(&[&square(0.0, 0.0, 16.0, 16.0)], 0.0),
        &mut acc,
        &mut cover,
        SIZE,
    )
    .expect("drawn");
    cover.fill(0.0);
    fill(
        &lines(&[&square(4.0, 4.0, 6.0, 6.0)], 0.0),
        &mut acc,
        &mut cover,
        SIZE,
    )
    .expect("drawn");
    assert!((total(&cover) - 4.0).abs() < 1e-4, "{}", total(&cover));
}

#[test]
fn capsule_distance_is_exact_on_the_easy_cases() {
    let (a, b) = ([0.0, 0.0], [10.0, 0.0]);
    assert!(
        (capsule_distance([5.0, 3.0], a, b, 1.0, 1.0) - 2.0).abs() < 1e-5,
        "beside"
    );
    assert!(
        (capsule_distance([13.0, 0.0], a, b, 1.0, 1.0) - 2.0).abs() < 1e-5,
        "past the end"
    );
    assert!(
        (capsule_distance([5.0, 0.0], a, b, 1.0, 1.0) + 1.0).abs() < 1e-5,
        "inside"
    );
    // A cone, radius 1 to 3. Its side's normal leans back by asin(2 / 10),
    // and (5, 10) is beside that side, so the distance is to its line.
    let lean = (2.0f32 / 10.0).asin();
    let normal = [-lean.sin(), lean.cos()];
    let want = 5.0 * normal[0] + 10.0 * normal[1] - 1.0;
    let d = capsule_distance([5.0, 10.0], a, b, 1.0, 3.0);
    assert!((d - want).abs() < 1e-4, "{d} vs {want}");
    // One disc swallowing the other is the bigger disc.
    assert!((capsule_distance([0.0, 6.0], a, [1.0, 0.0], 5.0, 1.0) - 1.0).abs() < 1e-5);
    // Coincident ends are a disc.
    assert!((capsule_distance([3.0, 4.0], a, a, 2.0, 2.0) - 3.0).abs() < 1e-5);
}

#[test]
fn a_line_covers_its_capsule_area() {
    let mut cover = vec![0.0; SIZE[0] * SIZE[1]];
    // Six long, radius 2, so 6 * 4 + pi * 4.
    stroke(&lines(&[&[[5.0, 8.0], [11.0, 8.0]]], 4.0), &mut cover, SIZE).expect("drawn");
    // Coverage from distance treats a curved edge as its tangent, so the
    // round ends cover a little more than their area.
    let want = 24.0 + core::f32::consts::PI * 4.0;
    assert!(
        (total(&cover) - want).abs() < 0.4,
        "{} vs {want}",
        total(&cover)
    );
    // The edge at y 10 runs along a pixel boundary.
    assert_eq!(at(&cover, 8, 9), 1.0);
    assert_eq!(at(&cover, 8, 10), 0.0);
}

#[test]
fn overlapping_lines_are_one_shape_not_a_sum() {
    let mut cover = vec![0.0; SIZE[0] * SIZE[1]];
    let l = lines(
        &[&[[2.0, 8.0], [14.0, 8.0]], &[[8.0, 2.0], [8.0, 14.0]]],
        2.0,
    );
    stroke(&l, &mut cover, SIZE).expect("drawn");
    assert!(cover.iter().all(|c| *c <= 1.0));
    // Two 12 by 2 bars with round ends, less the 2 by 2 crossing counted once.
    let want = 2.0 * (24.0 + core::f32::consts::PI) - 4.0;
    assert!(
        (total(&cover) - want).abs() < 0.2,
        "{} vs {want}",
        total(&cover)
    );
}
