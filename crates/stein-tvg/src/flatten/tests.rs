use super::*;
use crate::build::*;

/// The single contour of a one segment path at 1 pixel per unit.
fn flat(start: Point, nodes: &[PathNode], width: f32) -> (Vec<Point>, Vec<f32>) {
    let mut b = Build::new(64, 64).unwrap();
    b.stroke(BLACK, width, &[(start, nodes)]).unwrap();
    let doc = &b.doc;
    let mut lines = Lines::reserve(1 << 16).expect("reserve");
    lines
        .path(doc, &doc.segments, width, Xform::new([1.0, 1.0]))
        .expect("flattens");
    assert_eq!(lines.ends.len(), 1);
    (lines.pts.to_vec(), lines.radius.to_vec())
}

#[test]
fn straight_nodes_land_exactly() {
    let nodes = [line(10.0, 0.0), ver(5.0), hor(2.0), close()];
    let (pts, _) = flat([0.0, 0.0], &nodes, 1.0);
    assert_eq!(
        pts,
        vec![[0.0, 0.0], [10.0, 0.0], [10.0, 5.0], [2.0, 5.0], [0.0, 0.0]]
    );
}

#[test]
fn a_node_width_tapers_along_its_segment_and_stays() {
    let nodes = [
        cubic([4.0, 8.0], [8.0, 8.0], [12.0, 0.0]).w(5.0),
        line(20.0, 0.0),
    ];
    let (pts, radius) = flat([0.0, 0.0], &nodes, 1.0);
    assert_eq!(radius[0], 0.5, "the command width at the start");
    let last_curve = pts
        .iter()
        .position(|p| *p == [12.0, 0.0])
        .expect("curve end");
    for pair in radius[..=last_curve].windows(2) {
        assert!(pair[1] >= pair[0], "grows along the curve {radius:?}");
    }
    assert_eq!(radius[last_curve], 2.5);
    assert_eq!(radius[last_curve + 1], 2.5, "the new width carries on");
}

#[test]
fn curves_stay_within_a_fiftieth_of_a_pixel() {
    let (c0, c1, end) = ([0.0, 40.0], [40.0, 40.0], [40.0, 0.0]);
    let (pts, _) = flat([0.0, 0.0], &[cubic(c0, c1, end)], 1.0);
    assert!(pts.len() > 8, "split into {} points", pts.len());
    // Dense samples of the true curve lie near some chord.
    for i in 0..=200 {
        let t = i as f32 / 200.0;
        let u = 1.0 - t;
        let at = |k: usize| 3.0 * u * u * t * c0[k] + 3.0 * u * t * t * c1[k] + t * t * t * end[k];
        let p = [at(0), at(1)];
        let d = pts
            .windows(2)
            .map(|s| seg_distance(p, s[0], s[1]))
            .fold(f32::MAX, f32::min);
        assert!(d <= 0.02 + 1e-3, "t {t} is {d} off");
    }
}

fn seg_distance(p: Point, a: Point, b: Point) -> f32 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let t = (((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / (ab[0] * ab[0] + ab[1] * ab[1]))
        .clamp(0.0, 1.0);
    (p[0] - a[0] - ab[0] * t).hypot(p[1] - a[1] - ab[1] * t)
}

/// The furthest y any point reaches from the chord along y = 20.
fn bulge(pts: &[Point]) -> f32 {
    pts.iter()
        .map(|p| p[1] - 20.0)
        .fold(0.0, |m, d| if d.abs() > m.abs() { d } else { m })
}

#[test]
fn arc_flags_pick_the_centre_and_the_side_as_the_reference_does() {
    // From (10, 20) to (30, 20), radius 10, so every flag pair is a half circle.
    let (down, _) = flat(
        [10.0, 20.0],
        &[circle(10.0, false, true, [30.0, 20.0])],
        1.0,
    );
    let (up, _) = flat(
        [10.0, 20.0],
        &[circle(10.0, false, false, [30.0, 20.0])],
        1.0,
    );
    assert!(
        (bulge(&down) - 10.0).abs() < 0.05,
        "sweep bends down, y grows {}",
        bulge(&down)
    );
    assert!(
        (bulge(&up) + 10.0).abs() < 0.05,
        "no sweep bends up {}",
        bulge(&up)
    );
    for p in down.iter().chain(&up) {
        assert!(
            ((p[0] - 20.0).hypot(p[1] - 20.0) - 10.0).abs() < 1e-3,
            "on the circle {p:?}"
        );
    }
}

#[test]
fn the_large_flag_takes_the_long_way_round() {
    // Radius 20 over a chord of 20: the short arc bulges about 2.7, the long one 37.3.
    let (small, _) = flat(
        [10.0, 20.0],
        &[circle(20.0, false, true, [30.0, 20.0])],
        1.0,
    );
    let (large, _) = flat([10.0, 20.0], &[circle(20.0, true, true, [30.0, 20.0])], 1.0);
    let sagitta = 20.0 - (20.0f32 * 20.0 - 10.0 * 10.0).sqrt();
    assert!(
        (bulge(&small).abs() - sagitta).abs() < 0.05,
        "{}",
        bulge(&small)
    );
    assert!(
        (bulge(&large).abs() - (40.0 - sagitta)).abs() < 0.05,
        "{}",
        bulge(&large)
    );
    // The same sweep turns the same way, so both bulge to one side.
    assert_eq!(bulge(&small).signum(), bulge(&large).signum());
}

#[test]
fn a_radius_too_small_for_the_chord_grows_to_half_of_it() {
    let (pts, _) = flat([10.0, 20.0], &[circle(1.0, false, true, [30.0, 20.0])], 1.0);
    assert!((bulge(&pts).abs() - 10.0).abs() < 0.05, "{}", bulge(&pts));
}

#[test]
fn ellipse_arcs_stay_on_their_rotated_ellipse() {
    // A half ellipse, radii 12 and 6, rotated 30 degrees, from one end of its
    // major axis to the other around the centre (32, 32).
    let (s, c) = 30f32.to_radians().sin_cos();
    let along = [c * 12.0, s * 12.0];
    let from = [32.0 - along[0], 32.0 - along[1]];
    let to = [32.0 + along[0], 32.0 + along[1]];
    let (pts, _) = flat(from, &[ellipse([12.0, 6.0], 30.0, false, true, to)], 1.0);
    assert!(pts.len() > 10);
    let mut furthest = 0.0f32;
    for p in &pts {
        let d = [p[0] - 32.0, p[1] - 32.0];
        let (u, v) = (d[0] * c + d[1] * s, -d[0] * s + d[1] * c);
        let r = (u / 12.0).powi(2) + (v / 6.0).powi(2);
        assert!((r - 1.0).abs() < 0.01, "{p:?} is off the ellipse by {r}");
        furthest = furthest.max(v.abs());
    }
    assert!(
        (furthest - 6.0).abs() < 0.05,
        "reaches the minor axis {furthest}"
    );
}

#[test]
fn a_flat_ellipse_or_a_zero_length_arc_is_a_straight_line() {
    let (pts, _) = flat(
        [0.0, 0.0],
        &[ellipse([4.0, 0.0], 0.0, false, false, [10.0, 0.0])],
        1.0,
    );
    assert_eq!(pts, vec![[0.0, 0.0], [10.0, 0.0]]);
    let (pts, _) = flat([5.0, 5.0], &[circle(3.0, false, false, [5.0, 5.0])], 1.0);
    assert_eq!(pts, vec![[5.0, 5.0], [5.0, 5.0]]);
}

#[test]
fn lines_thinner_than_a_pixel_draw_a_pixel_wide() {
    let mut lines = Lines::reserve(64).expect("reserve");
    lines
        .polygon(
            &[[0.0, 0.0], [4.0, 0.0]],
            false,
            0.1,
            Xform::new([2.0, 2.0]),
        )
        .expect("ok");
    assert_eq!(&lines.radius[..], &[0.5, 0.5]);
    assert_eq!(&lines.pts[..], &[[0.0, 0.0], [8.0, 0.0]]);
}
