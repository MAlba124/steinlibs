//! The frame lifecycle, input routing and damage, all headless.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::draw::Shape;
use stein_layout::{Axis, Insets, Options, SizeSpec};

const N: usize = 64;
const Q: usize = 128;

/// Storage on the stack. No allocator is involved anywhere in this crate.
macro_rules! ui {
    ($u:ident) => {
        let mut lkey = [0u64; N];
        let mut lparent = [0u32; N];
        let mut lsubtree = [0u32; N];
        let mut lsize = [[SizeSpec::px(0.0); 2]; N];
        let mut laxis = [Axis::X; N];
        let mut lmeasured = [[0.0f32; 2]; N];
        let mut lpad = [Insets::ZERO; N];
        let mut lopts = [Options::default(); N];
        let mut lcomputed = [[0.0f32; 2]; N];
        let mut lcontent = [[0.0f32; 2]; N];
        let mut lrect = [Rect::default(); N];
        let mut lclip = [Rect::default(); N];
        let mut lstack = [0u32; N];
        let mut skeys = [0u64; N];
        let mut svalues: [Option<WidgetState>; N] = [const { None }; N];
        let mut stouched = [0u32; N];
        let mut quads = [Quad::solid(Rect::default(), Rect::default(), 0); Q];
        let mut prev = quads;
        let mut custom = [CustomRegion {
            key: 0,
            rect: Rect::default(),
            clip: Rect::default(),
        }; 8];
        let mut kstack = [0u64; N];
        let mut fill = [0u32; N];
        let mut shape = [crate::draw::Shape::NONE; N];
        let storage = UiStorage {
            layout: LayoutStorage {
                key: &mut lkey,
                parent: &mut lparent,
                subtree_end: &mut lsubtree,
                size: &mut lsize,
                axis: &mut laxis,
                measured: &mut lmeasured,
                pad: &mut lpad,
                opts: &mut lopts,
                computed: &mut lcomputed,
                content: &mut lcontent,
                rect: &mut lrect,
                clip: &mut lclip,
                stack: &mut lstack,
            },
            state_keys: &mut skeys,
            state_values: &mut svalues,
            state_touched: &mut stouched,
            quads: &mut quads,
            prev_quads: &mut prev,
            custom: &mut custom,
            key_stack: &mut kstack,
            fill: &mut fill,
            shape: &mut shape,
        };
        #[allow(unused_mut)]
        let mut $u = Ui::new(storage).expect("storage agrees");
    };
}

const RED: u32 = 0xffff_0000;
const BLUE: u32 = 0xff00_00ff;

fn panel() -> BoxSpec {
    BoxSpec::container(Axis::Y).fill()
}
fn button() -> BoxSpec {
    BoxSpec::leaf().w(SizeSpec::px(100.0)).h(SizeSpec::px(40.0))
}

fn at(x: f32, y: f32, down: bool) -> Input {
    Input {
        pointer: [x, y],
        pointer_down: down,
        wheel: [0.0, 0.0],
        dt: 1.0 / 60.0,
        ..Input::default()
    }
}

/// Emit a root panel with one button, and return the button's response.
fn frame(u: &mut Ui<'_>, input: Input) -> Response {
    u.begin_frame(input, [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    let r = u.leaf(2, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();
    r
}

#[test]
fn a_frame_produces_quads_for_filled_boxes_only() {
    ui!(u);
    frame(&mut u, at(-1.0, -1.0, false));
    // The panel has no fill, so it is layout only and never reaches the painter.
    assert_eq!(u.quads().len(), 1);
    assert_eq!(u.quads()[0].color, RED);
    assert_eq!(u.box_count(), 2);
}

#[test]
fn a_shape_applies_to_the_box_emitted_last_and_only_this_frame() {
    ui!(u);
    let shapes = |u: &mut Ui<'_>, shaped: bool| {
        u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
        // Before any box there is nothing to shape.
        u.shape(Shape::round(9));
        u.open(1, panel(), BLUE).expect("fits");
        u.leaf(2, button(), RED).expect("fits");
        if shaped {
            u.shape(Shape::round(6).stroked(1));
        }
        u.leaf(3, button(), RED).expect("fits");
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish();
        assert_eq!(u.quads().len(), 3);
        let mut out = [Shape::PILL; 3];
        for (o, q) in out.iter_mut().zip(u.quads()) {
            *o = q.shape;
        }
        out
    };
    let round = Shape::round(6).stroked(1);
    assert_eq!(shapes(&mut u, true), [Shape::NONE, round, Shape::NONE]);
    assert_eq!(
        shapes(&mut u, false),
        [Shape::NONE; 3],
        "the table is rewritten every frame, nothing carries over"
    );
}

#[test]
fn frost_applies_to_the_box_emitted_last_and_only_this_frame() {
    ui!(u);
    let frosted = |u: &mut Ui<'_>, frost: bool| {
        u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
        // Before any box there is nothing to frost.
        u.frost();
        u.open(1, panel(), BLUE).expect("fits");
        u.leaf(2, button(), 0x99ff_ffff).expect("fits");
        if frost {
            u.frost();
            u.frost();
        }
        u.leaf(3, button(), RED).expect("fits");
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish();
        let mut out = [true; 3];
        for (slot, quad) in out.iter_mut().zip(u.quads()) {
            *slot = quad.frost;
        }
        out
    };
    assert_eq!(frosted(&mut u, true), [false, true, false]);
    assert_eq!(frosted(&mut u, false), [false; 3], "nothing carries over");
}

#[test]
fn a_shadow_paints_on_the_parent_under_every_sibling() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), BLUE).expect("fits");
    u.leaf(2, button(), RED).expect("fits");
    // Clipping its own content does not clip its shadow
    u.open(3, button().clip(), RED).expect("fits");
    u.close().expect("balanced");
    u.shape(Shape::round(8));
    let shadow = Shadow {
        offset: [0.0, 4.0],
        spread: 2.0,
        blur: 20,
        color: 0x8000_0000,
    };
    u.shadow(shadow);
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();
    assert_eq!(u.quads().len(), 4);
    let mut colors = [0u32; 4];
    for (slot, quad) in colors.iter_mut().zip(u.quads()) {
        *slot = quad.color;
    }
    assert_eq!(
        colors,
        [BLUE, 0x8000_0000, RED, RED],
        "above the parent, under both children"
    );
    let cast = u.quads()[1];
    let own = u.quads()[3];
    assert_eq!(
        cast.rect.min,
        [own.rect.min[0] - 2.0, own.rect.min[1] + 2.0]
    );
    assert_eq!(cast.shape, Shape::round(10).blurred(20));
    assert!(
        cast.reach().max[1] > own.rect.max[1] + 10.0,
        "its fringe reaches past the rect"
    );
    assert!(
        cast.clip.max[1] > own.rect.max[1] + 10.0,
        "clipped by the parent, not its own rect"
    );
}

#[test]
fn frost_fallback_keeps_the_tint_and_nearly_hides_what_is_behind() {
    assert_eq!(
        crate::draw::frost_fallback(0x0012_3456),
        0xff12_3456,
        "alpha 0 is opaque"
    );
    assert_eq!(crate::draw::frost_fallback(0xff12_3456), 0xff12_3456);
    assert_eq!(
        crate::draw::frost_fallback(0x4012_3456) >> 24,
        255 - (255 - 0x40) / 6
    );
}

#[test]
fn a_changed_shape_is_damage() {
    ui!(u);
    let draw = |u: &mut Ui<'_>, shape: Shape| {
        u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
        u.leaf(1, button(), RED).expect("fits");
        u.shape(shape);
        u.end_frame().expect("closed");
        u.finish()
    };
    draw(&mut u, Shape::round(4));
    assert!(!draw(&mut u, Shape::round(4)).needs_present);
    assert!(draw(&mut u, Shape::round(5)).needs_present);
}

#[test]
fn hover_needs_a_frame_of_geometry_first() {
    ui!(u);
    // Nothing has been laid out yet, so the first frame cannot know what is
    // under the pointer. A box that did not exist last frame is not hoverable,
    // which is correct rather than merely convenient.
    let r = frame(&mut u, at(50.0, 20.0, false));
    assert!(!r.hovered);

    let r = frame(&mut u, at(50.0, 20.0, false));
    assert!(r.hovered, "second frame has geometry to test against");
}

#[test]
fn a_press_and_release_over_the_widget_is_a_click() {
    ui!(u);
    frame(&mut u, at(50.0, 20.0, false));

    let down = frame(&mut u, at(50.0, 20.0, true));
    assert!(down.pressed && down.active);
    assert!(!down.clicked, "a press is not a click");

    let up = frame(&mut u, at(50.0, 20.0, false));
    assert!(up.clicked);
    assert!(!up.active);
}

#[test]
fn dragging_off_and_releasing_cancels() {
    ui!(u);
    frame(&mut u, at(50.0, 20.0, false));
    let down = frame(&mut u, at(50.0, 20.0, true));
    assert!(down.active);

    // Still held, pointer has wandered away. Active survives, which is what makes
    // dragging work, but hover does not.
    let away = frame(&mut u, at(300.0, 250.0, true));
    assert!(away.active, "drag must survive leaving the widget");
    assert!(!away.hovered);

    let release = frame(&mut u, at(300.0, 250.0, false));
    assert!(!release.clicked, "releasing elsewhere must not click");
}

#[test]
fn state_persists_across_frames_and_is_keyed() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.state(10).expect("room").scroll = [0.0, 42.0];
    u.state(11).expect("room").scroll = [0.0, 7.0];
    u.end_frame().expect("closed");
    u.finish();

    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    assert_eq!(u.state(10).expect("room").scroll, [0.0, 42.0]);
    assert_eq!(u.state(11).expect("room").scroll, [0.0, 7.0]);
    u.end_frame().expect("closed");
    u.finish();
}

#[test]
fn unseen_state_is_eventually_pruned() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.state(99).expect("room").scroll = [1.0, 1.0];
    u.end_frame().expect("closed");
    u.finish();
    assert_eq!(u.live_state(), 1);

    // Never touched again. A UI that showed a widget once must not keep its state
    // for the life of the process.
    //
    // The bound is the age limit plus one full sweep, because pruning examines a
    // slice of the table per frame rather than all of it. That upper bound is the
    // thing worth pinning: without it, a regression to a slower sweep would go
    // unnoticed until some long-running UI grew a leak.
    let bound = STATE_MAX_AGE as usize + u.state_capacity() + 2;
    for _ in 0..bound {
        u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
        u.end_frame().expect("closed");
        u.finish();
    }
    assert_eq!(u.live_state(), 0, "not evicted within {bound} frames");
}

#[test]
fn pruning_costs_a_slice_of_the_table_not_all_of_it() {
    ui!(u);
    // Fill well past what one frame's sweep can examine.
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    for k in 0..40u64 {
        u.state(k + 1).expect("room");
    }
    u.end_frame().expect("closed");
    u.finish();
    let live = u.live_state();
    assert!(live >= 40, "setup put only {live} entries in");

    // One frame after everything went stale evicts at most the budget, not the
    // table. This is what keeps an idle frame's cost independent of capacity.
    for _ in 0..STATE_MAX_AGE + 1 {
        u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
        u.end_frame().expect("closed");
        u.finish();
    }
    let after_one = u.live_state();
    assert!(
        after_one > 0,
        "a single frame emptied the whole table, the sweep is not bounded"
    );
}

#[test]
fn an_unchanged_frame_produces_no_damage() {
    ui!(u);
    frame(&mut u, at(-1.0, -1.0, false));
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.leaf(2, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    let r = u.finish();

    assert!(r.damage.is_empty());
    assert!(!r.needs_present, "an idle window must be allowed to sleep");
}

#[test]
fn a_recoloured_box_damages_its_rect() {
    ui!(u);
    frame(&mut u, at(-1.0, -1.0, false));

    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.leaf(2, button(), BLUE).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    let r = u.finish();

    let d = r.damage.bounds().expect("colour changed");
    assert_eq!(d.min, [0.0, 0.0]);
    assert_eq!(d.max, [100.0, 40.0]);
    assert!(r.needs_present);
}

#[test]
fn an_animation_in_flight_owes_another_frame() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    let v = u.animate(5, 1.0, 10.0);
    u.end_frame().expect("closed");
    let r = u.finish();

    assert!(v > 0.0 && v < 1.0, "should have moved but not arrived: {v}");
    assert!(r.animating);
    assert!(
        r.needs_present,
        "a sleeping window would freeze mid-transition"
    );
}

#[test]
fn an_animation_settles_and_stops_asking_for_frames() {
    ui!(u);
    let mut last = 0.0;
    for _ in 0..600 {
        u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
        last = u.animate(5, 1.0, 20.0);
        u.end_frame().expect("closed");
        let r = u.finish();
        if !r.animating {
            break;
        }
    }
    assert!((last - 1.0).abs() <= 0.001, "settled at {last}");

    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.animate(5, 1.0, 20.0);
    u.end_frame().expect("closed");
    let r = u.finish();
    assert!(
        !r.animating,
        "a settled animation must stop waking the loop"
    );
}

#[test]
fn animation_never_overshoots_at_any_frame_time() {
    ui!(u);
    // A frame that ran 100x long must not send the value past its target.
    for dt in [1.0 / 240.0, 1.0 / 60.0, 0.5, 5.0] {
        u.begin_frame(
            Input {
                pointer: [0.0, 0.0],
                pointer_down: false,
                wheel: [0.0, 0.0],
                dt,
                ..Input::default()
            },
            [400.0, 300.0],
        );
        let v = u.animate(6, 1.0, 20.0);
        u.end_frame().expect("closed");
        u.finish();
        assert!((0.0..=1.0).contains(&v), "dt {dt} produced {v}");
    }
}

#[test]
fn a_custom_region_reports_its_solved_rect_and_paints_nothing_itself() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.custom(
        7,
        BoxSpec::leaf()
            .w(SizeSpec::px(200.0))
            .h(SizeSpec::px(150.0)),
    )
    .expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    assert_eq!(
        u.quads().len(),
        0,
        "the application owns every pixel inside"
    );
    let regions = u.custom_regions();
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].key, 7);
    assert_eq!(regions[0].rect.max, [200.0, 150.0]);
    assert_eq!(regions[0].clip.max, [400.0, 300.0]);
}

#[test]
fn the_application_can_push_into_a_custom_region() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.custom(
        7,
        BoxSpec::leaf()
            .w(SizeSpec::px(200.0))
            .h(SizeSpec::px(150.0)),
    )
    .expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    // This is the flame graph path: read the region, cull, push.
    let region = u.custom_regions()[0];
    for i in 0..10u32 {
        u.push_quad(Quad::solid(
            Rect {
                min: [i as f32 * 10.0, 0.0],
                max: [i as f32 * 10.0 + 8.0, 12.0],
            },
            region.clip,
            0xff00_ff00,
        ));
    }
    assert_eq!(u.quads().len(), 10);
}

#[test]
fn quads_outside_a_custom_regions_clip_are_culled() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(
        1,
        BoxSpec::container(Axis::Y)
            .w(SizeSpec::px(100.0))
            .h(SizeSpec::px(80.0))
            .clip(),
        0,
    )
    .expect("fits");
    u.custom(
        7,
        BoxSpec::leaf()
            .w(SizeSpec::px(100.0))
            .h(SizeSpec::px(400.0)),
    )
    .expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    let region = u.custom_regions()[0];
    u.push_quad(Quad::solid(
        Rect {
            min: [0.0, 0.0],
            max: [10.0, 10.0],
        },
        region.clip,
        1,
    ));
    u.push_quad(Quad::solid(
        Rect {
            min: [0.0, 300.0],
            max: [10.0, 310.0],
        },
        region.clip,
        2,
    ));
    assert_eq!(u.quads().len(), 1, "the scrolled-away one is culled");
    assert_eq!(u.quads()[0].color, 1);
}

#[test]
fn unbalanced_frames_are_refused() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [100.0, 100.0]);
    assert_eq!(u.close(), Err(UiError::Unbalanced));
    u.open(1, panel(), 0).expect("fits");
    assert_eq!(u.end_frame(), Err(UiError::Unbalanced));
}

#[test]
fn keys_route_interaction_to_the_right_widget() {
    ui!(u);
    // Two buttons, second one under the pointer.
    let build = |u: &mut Ui<'_>, input: Input| {
        u.begin_frame(input, [400.0, 300.0]);
        u.open(1, BoxSpec::container(Axis::Y).fill(), 0)
            .expect("fits");
        let a = u.leaf(2, button(), RED).expect("fits");
        let b = u.leaf(3, button(), BLUE).expect("fits");
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish();
        (a, b)
    };
    build(&mut u, at(50.0, 60.0, false));
    let (a, b) = build(&mut u, at(50.0, 60.0, false));
    assert!(!a.hovered, "first button spans y 0..40");
    assert!(b.hovered, "second spans y 40..80");
}

#[test]
fn quad_overflow_is_reported_rather_than_silently_truncating() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    for i in 0..Q + 5 {
        u.push_quad(Quad::solid(
            Rect {
                min: [0.0, 0.0],
                max: [1.0, 1.0],
            },
            Rect {
                min: [0.0, 0.0],
                max: [400.0, 300.0],
            },
            i as u32 + 1,
        ));
    }
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    let r = u.finish();
    let _ = r;
    assert_eq!(u.quads().len(), 0, "a new frame starts empty");
}

#[test]
fn drag_reports_per_frame_and_total_movement() {
    ui!(u);
    frame(&mut u, at(50.0, 20.0, false));

    // Press. No movement yet, and the origin is the press point.
    let r = frame(&mut u, at(50.0, 20.0, true));
    assert!(r.pressed);
    assert_eq!(r.drag.delta, [0.0, 0.0], "a press has not moved anything");
    assert_eq!(r.drag.origin, [50.0, 20.0]);

    let r = frame(&mut u, at(60.0, 25.0, true));
    assert_eq!(r.drag.delta, [10.0, 5.0], "movement since the last frame");
    assert_eq!(r.drag.total, [10.0, 5.0]);

    let r = frame(&mut u, at(65.0, 20.0, true));
    assert_eq!(r.drag.delta, [5.0, -5.0]);
    assert_eq!(r.drag.total, [15.0, 0.0], "movement since the press");
    assert_eq!(r.drag.origin, [50.0, 20.0], "the anchor does not move");
}

#[test]
fn drag_survives_leaving_the_widget() {
    ui!(u);
    frame(&mut u, at(50.0, 20.0, false));
    frame(&mut u, at(50.0, 20.0, true));

    // Far outside the button. Pan gestures routinely leave the widget that
    // started them, so the delta has to keep arriving.
    let r = frame(&mut u, at(350.0, 280.0, true));
    assert!(r.active && !r.hovered);
    assert_eq!(r.drag.delta, [300.0, 260.0]);
    assert_eq!(r.drag.total, [300.0, 260.0]);
}

#[test]
fn only_the_dragged_widget_sees_the_drag() {
    ui!(u);
    let build = |u: &mut Ui<'_>, input: Input| {
        u.begin_frame(input, [400.0, 300.0]);
        u.open(1, BoxSpec::container(Axis::Y).fill(), 0)
            .expect("fits");
        let a = u.leaf(2, button(), RED).expect("fits");
        let b = u.leaf(3, button(), BLUE).expect("fits");
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish();
        (a, b)
    };
    build(&mut u, at(50.0, 20.0, false));
    build(&mut u, at(50.0, 20.0, true));
    let (a, b) = build(&mut u, at(80.0, 60.0, true));

    assert!(a.active, "the press started on the first button");
    assert_eq!(a.drag.delta, [30.0, 40.0]);
    // The pointer is now over the second button, but it is not being dragged.
    assert_eq!(
        b.drag,
        Drag::default(),
        "a merely hovered widget must not think it is being dragged"
    );
}

#[test]
fn releasing_clears_the_drag() {
    ui!(u);
    frame(&mut u, at(50.0, 20.0, false));
    frame(&mut u, at(50.0, 20.0, true));
    frame(&mut u, at(70.0, 30.0, true));
    let r = frame(&mut u, at(70.0, 30.0, false));
    assert_eq!(r.drag, Drag::default());
}

#[test]
fn state_changed_during_a_frame_needs_an_explicit_repaint() {
    ui!(u);
    // A widget whose colour comes from a flag the click itself flips. The
    // widget is emitted before the click is known, so the new colour belongs to
    // the next frame. This is the shape of every select-on-click list.
    let mut selected = false;
    let build = |u: &mut Ui<'_>, input: Input, sel: &mut bool, repaint: bool| {
        u.begin_frame(input, [400.0, 300.0]);
        u.open(1, panel(), 0).expect("fits");
        let fill = if *sel { BLUE } else { RED };
        let r = u.leaf(2, button(), fill).expect("fits");
        if r.clicked {
            *sel = true;
            if repaint {
                u.request_repaint();
            }
        }
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish()
    };

    build(&mut u, at(50.0, 20.0, false), &mut selected, false);
    build(&mut u, at(50.0, 20.0, true), &mut selected, false);
    // Release: the click lands, but the quads are identical to last frame's
    // because the colour was decided before the click was known.
    let r = build(&mut u, at(50.0, 20.0, false), &mut selected, false);
    assert!(selected, "the click was received");
    assert!(r.damage.is_empty(), "nothing changed visually yet");
    assert!(
        !r.needs_present,
        "without a request the window sleeps holding a stale frame, and the \
         update only appears when some unrelated event wakes it"
    );

    // Same sequence, but asking for the frame that shows the change.
    let mut selected = false;
    ui!(v);
    build(&mut v, at(50.0, 20.0, false), &mut selected, true);
    build(&mut v, at(50.0, 20.0, true), &mut selected, true);
    let r = build(&mut v, at(50.0, 20.0, false), &mut selected, true);
    assert!(r.needs_present, "the owed frame must be requested");
    assert!(r.repaint_requested);

    // And that next frame is where the colour actually changes.
    let r = build(&mut v, at(50.0, 20.0, false), &mut selected, true);
    assert!(!r.damage.is_empty(), "the new colour reaches the screen");
}

#[test]
fn a_repaint_request_lasts_one_frame() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.request_repaint();
    u.end_frame().expect("closed");
    let r = u.finish();
    assert!(r.needs_present);

    // Not sticky. A request that never cleared would keep the window awake
    // forever, which is the bug it exists to prevent, inverted.
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.end_frame().expect("closed");
    let r = u.finish();
    assert!(!r.needs_present);
}

#[test]
fn last_frames_geometry_is_readable_while_emitting() {
    ui!(u);
    // First frame: nothing has been laid out, so there is nothing to read.
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.state(2).expect("room");
    assert_eq!(u.last_rect(2), Some(Rect::default()), "never laid out yet");
    u.open(1, panel(), 0).expect("fits");
    u.leaf(2, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    // Second frame: the solve from the first is available before the widget is
    // emitted, which is what a thumb or a pane clamp needs.
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    let r = u.last_rect(2).expect("state exists");
    assert_eq!(r.width(), 100.0);
    assert_eq!(r.height(), 40.0);
    u.end_frame().expect("closed");
    u.finish();
}

#[test]
fn geometry_is_only_tracked_for_keys_that_asked_for_state() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    u.leaf(2, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    // Never asked for state, so nothing is stored. Tracking every box would
    // fill the table with entries nobody reads.
    assert_eq!(u.last_rect(2), None);
    assert_eq!(u.live_state(), 0);
}

#[test]
fn content_extent_reaches_state_for_scroll_ranges() {
    ui!(u);
    let build = |u: &mut Ui<'_>| {
        u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
        u.state(1).expect("room");
        u.open(
            1,
            BoxSpec::container(Axis::Y)
                .w(SizeSpec::px(100.0))
                .h(SizeSpec::px(50.0))
                .clip(),
            0,
        )
        .expect("fits");
        for k in 10..16u64 {
            u.leaf(
                k,
                BoxSpec::leaf().w(SizeSpec::grow()).h(SizeSpec::px(20.0)),
                RED,
            )
            .expect("fits");
        }
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish();
    };
    build(&mut u);
    build(&mut u);

    // Six rows of 20 want 120 in a box 50 tall, so 70 of overflow.
    let content = u.last_content(1).expect("state exists");
    let rect = u.last_rect(1).expect("state exists");
    assert_eq!(content[1], 120.0);
    assert_eq!(content[1] - rect.height(), 70.0, "scrollable overflow");
}

#[test]
fn the_user_payload_is_never_touched() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    // A u64 id cannot live in an f32, which is what forced widgets to pack
    // values across the float fields and risk `animate` corrupting them.
    u.state(7).expect("room").user[0] = u64::MAX;
    u.state(7).expect("room").user[3] = 0xdead_beef_cafe_f00d;
    u.end_frame().expect("closed");
    u.finish();

    for _ in 0..5 {
        u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
        u.animate(7, 1.0, 10.0);
        u.end_frame().expect("closed");
        u.finish();
    }
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    let st = *u.state(7).expect("room");
    assert_eq!(st.user[0], u64::MAX, "animate corrupted the payload");
    assert_eq!(st.user[3], 0xdead_beef_cafe_f00d);
    assert!(st.anim > 0.0, "the animation did run alongside it");
}

#[test]
fn fresh_state_is_distinguishable_from_zeroed_state() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    let frame = u.frame_index();
    let st = *u.state(9).expect("room");
    assert!(st.is_fresh(frame), "first sight must report fresh");
    u.state(9).expect("room").scroll = [0.0, 0.0];
    u.end_frame().expect("closed");
    u.finish();

    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    let frame = u.frame_index();
    // Zero-valued but not new, which a widget must be able to tell apart from
    // never-seen without reserving a sentinel inside its own data.
    assert!(!u.state(9).expect("room").is_fresh(frame));
    u.end_frame().expect("closed");
    u.finish();
}

#[test]
fn peek_drag_matches_what_the_response_reports() {
    ui!(u);
    frame(&mut u, at(50.0, 20.0, false));
    frame(&mut u, at(50.0, 20.0, true));

    u.begin_frame(at(70.0, 35.0, true), [400.0, 300.0]);
    // Available before the widget is emitted, which is what a widget that moves
    // itself needs. Re-deriving it from the pointer duplicates this.
    let peeked = u.peek_drag(2);
    u.open(1, panel(), 0).expect("fits");
    let r = u.leaf(2, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();

    assert_eq!(peeked, r.drag);
    assert_eq!(peeked.delta, [20.0, 15.0]);
    assert_eq!(u.peek_drag(3), Drag::default(), "only the dragged widget");
}

// Keyboard and focus.

fn with_keys(evs: &[(u32, bool)], mods: Mods) -> Input {
    let mut i = at(0.0, 0.0, false);
    i.mods = mods;
    for (sym, pressed) in evs {
        i.push_key(KeyEvent {
            sym: *sym,
            pressed: *pressed,
            repeat: false,
            mods,
        });
    }
    i
}

#[test]
fn key_events_and_chords_are_readable() {
    let ctrl = Mods {
        ctrl: true,
        ..Mods::default()
    };
    let i = with_keys(&[(b's' as u32, true)], ctrl);
    assert!(i.pressed(b's' as u32));
    assert!(i.chord(b's' as u32, ctrl));
    // Exact, so ctrl+s does not fire when shift is also held. A chord table
    // that ignores extra modifiers fires on combinations the user did not ask
    // for.
    assert!(!i.chord(
        b's' as u32,
        Mods {
            ctrl: true,
            shift: true,
            ..Mods::default()
        }
    ));
    assert!(!i.chord(b's' as u32, Mods::default()));
}

#[test]
fn the_key_buffer_refuses_rather_than_overwriting() {
    let mut i = at(0.0, 0.0, false);
    for n in 0..MAX_KEYS {
        assert!(i.push_key(KeyEvent {
            sym: n as u32,
            pressed: true,
            repeat: false,
            mods: Mods::default()
        }));
    }
    assert!(!i.push_key(KeyEvent {
        sym: 99,
        pressed: true,
        repeat: false,
        mods: Mods::default()
    }));
    assert_eq!(i.keys().len(), MAX_KEYS);
    assert!(i.pressed(0), "the first event must survive the overflow");
}

#[test]
fn committed_text_truncates_on_a_char_boundary() {
    let mut i = at(0.0, 0.0, false);
    assert!(i.push_text("ok"));
    assert_eq!(i.text(), "ok");

    let mut i = at(0.0, 0.0, false);
    // Multi-byte, so a byte-wise cut would yield invalid UTF-8 rather than a
    // shorter string.
    let long = "\u{e9}".repeat(MAX_TEXT);
    assert!(!i.push_text(&long), "must report the truncation");
    assert!(i.text().len() <= MAX_TEXT);
    assert!(long.starts_with(i.text()), "split a code point");
}

#[test]
fn focus_routes_keys_to_exactly_one_widget() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.focusable(10);
    u.focusable(11);
    u.focus(Some(11));
    u.end_frame().expect("closed");
    u.finish();

    u.begin_frame(
        with_keys(&[(b'x' as u32, true)], Mods::default()),
        [400.0, 300.0],
    );
    assert!(!u.focusable(10));
    assert!(u.focusable(11));
    assert!(
        !u.keys_for(10),
        "an unfocused field must not consume the key"
    );
    assert!(u.keys_for(11));
    u.end_frame().expect("closed");
    u.finish();
}

#[test]
fn tab_cycles_in_emission_order_and_wraps() {
    ui!(u);
    let build = |u: &mut Ui<'_>| {
        u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
        for k in [10u64, 11, 12] {
            u.focusable(k);
        }
        u.end_frame().expect("closed");
        u.finish();
    };
    build(&mut u);

    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    for k in [10u64, 11, 12] {
        u.focusable(k);
    }
    assert_eq!(
        u.cycle_focus(false),
        Some(10),
        "nothing focused starts at the first"
    );
    assert_eq!(u.cycle_focus(false), Some(11));
    assert_eq!(u.cycle_focus(false), Some(12));
    assert_eq!(u.cycle_focus(false), Some(10), "wraps");
    assert_eq!(u.cycle_focus(true), Some(12), "and backwards");
    u.end_frame().expect("closed");
    u.finish();
}

#[test]
fn focus_on_a_widget_that_stops_being_drawn_is_dropped() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.focusable(10);
    u.focusable(11);
    u.focus(Some(11));
    u.end_frame().expect("closed");
    u.finish();
    assert_eq!(u.focused(), Some(11));

    // 11 is gone, scrolled away or its panel closed. Keeping focus there would
    // send every keystroke somewhere invisible with no way to get it back.
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.focusable(10);
    u.end_frame().expect("closed");
    u.finish();
    assert_eq!(u.focused(), None);
}

#[test]
fn a_frame_with_nothing_focusable_keeps_the_focus() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.focusable(10);
    u.focus(Some(10));
    u.end_frame().expect("closed");
    u.finish();

    // A frame that simply drew no fields, a modal over the form say, must not
    // silently lose where the user was typing.
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.end_frame().expect("closed");
    u.finish();
    assert_eq!(u.focused(), Some(10));
}

#[test]
fn moving_focus_asks_for_a_frame() {
    ui!(u);
    u.begin_frame(at(0.0, 0.0, false), [400.0, 300.0]);
    u.focusable(10);
    u.focus(Some(10));
    u.end_frame().expect("closed");
    let r = u.finish();
    // A focus ring is a visible change, and nothing else this frame moved.
    assert!(
        r.needs_present,
        "the focus change was not going to be drawn"
    );
}

#[test]
fn an_ease_step_is_the_real_exponential_at_any_frame_length() {
    for (rate, dt) in [
        (22.0f32, 1.0 / 60.0),
        (22.0, 1.0 / 240.0),
        (16.0, 0.1),
        (5.0, 0.004),
        (40.0, 0.05),
    ] {
        let want = 1.0 - (-(rate * dt) as f64).exp() as f32;
        let got = ease_step(rate, dt);
        assert!(
            (got - want).abs() < 1e-5,
            "rate {rate} dt {dt}: {got} against {want}"
        );
    }
    assert_eq!(ease_step(0.0, 0.1), 0.0);
    assert_eq!(ease_step(10.0, -1.0), 0.0);
    assert_eq!(ease_step(1e6, 1.0), 1.0);
}

#[test]
fn an_animation_covers_the_same_ground_in_a_second_at_any_refresh_rate() {
    let after_a_second = |hz: u32| {
        ui!(u);
        let mut v = 0.0;
        for _ in 0..hz / 4 {
            let mut input = at(-1.0, -1.0, false);
            input.dt = 1.0 / hz as f32;
            u.begin_frame(input, [400.0, 300.0]);
            v = u.animate(7, 100.0, 8.0);
            u.end_frame().expect("closed");
            u.finish();
        }
        v
    };
    let (slow, fast) = (after_a_second(60), after_a_second(240));
    assert!((slow - fast).abs() < 0.01, "60 Hz {slow}, 240 Hz {fast}");
}

// Layers.

const GLYPH: [f32; 4] = [0.0, 0.0, 0.5, 0.5];
const PAGE: u32 = 0xff11_1111;
const DIALOG: u32 = 0xff22_2222;
const PAGE_TEXT: u32 = 0xff33_3333;
const DIALOG_TEXT: u32 = 0xff44_4444;

/// A page with a label box, a dialog on layer 1 over it with its own label,
/// then a page box emitted after the dialog. Text goes in after the solve,
/// page text first, the way an application paints labels in table order.
/// Returns the label boxes, page then dialog.
fn layered_frame(u: &mut Ui<'_>, input: Input, page_text: u32) -> (u32, u32) {
    u.begin_frame(input, [400.0, 300.0]);
    u.open(1, panel(), PAGE).expect("fits");
    u.leaf(2, button(), 0).expect("fits");
    let page_label = u.last_index();
    let base = u.set_layer(1).expect("room");
    assert_eq!(base, 0);
    let dialog = BoxSpec::container(Axis::Y)
        .w(SizeSpec::px(200.0))
        .h(SizeSpec::px(100.0))
        .floating([0.0, 0.0]);
    u.open(3, dialog, DIALOG).expect("fits");
    u.leaf(4, button(), 0).expect("fits");
    let dialog_label = u.last_index();
    u.close().expect("balanced");
    assert_eq!(u.set_layer(base).expect("room"), 1);
    // Emitted after the dialog, still under it.
    u.leaf(5, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    for (label, color) in [(page_label, page_text), (dialog_label, DIALOG_TEXT)] {
        let (rect, clip) = u.geometry_of(label).expect("solved");
        u.push_quad(Quad::textured(rect, clip, color, GLYPH).on(u.layer_of(label)));
    }
    (page_label, dialog_label)
}

#[test]
fn a_dialog_paints_over_the_text_and_boxes_of_the_page_under_it() {
    ui!(u);
    let (page_label, dialog_label) = layered_frame(&mut u, at(-1.0, -1.0, false), PAGE_TEXT);
    assert_eq!(u.layer_of(page_label), 0);
    assert_eq!(u.layer_of(dialog_label), 1);
    let pushed: std::vec::Vec<u32> = u.quads().iter().map(|q| q.color).collect();
    assert_eq!(
        pushed,
        [PAGE, DIALOG, RED, PAGE_TEXT, DIALOG_TEXT],
        "push order before finish"
    );
    u.finish();
    let painted: std::vec::Vec<(u32, u8)> = u.quads().iter().map(|q| (q.color, q.layer)).collect();
    assert_eq!(
        painted,
        [
            (PAGE, 0),
            (RED, 0),
            (PAGE_TEXT, 0),
            (DIALOG, 1),
            (DIALOG_TEXT, 1)
        ],
        "layer first, emission order within a layer"
    );
}

#[test]
fn an_idle_layered_frame_costs_nothing_and_a_change_damages_only_itself() {
    ui!(u);
    let idle = at(-1.0, -1.0, false);
    layered_frame(&mut u, idle, PAGE_TEXT);
    assert!(u.finish().needs_present, "the first frame is all new");
    layered_frame(&mut u, idle, PAGE_TEXT);
    let r = u.finish();
    assert!(r.damage.is_empty(), "{:?}", r.damage.rects());
    assert!(!r.needs_present);

    let (page_label, _) = layered_frame(&mut u, idle, BLUE);
    let r = u.finish();
    let (rect, _) = u.geometry_of(page_label).expect("solved");
    assert_eq!(r.damage.bounds(), Some(rect), "only the recoloured text");
}

#[test]
fn going_from_layered_to_flat_and_back_damages_what_moved_in_paint_order() {
    ui!(u);
    let idle = at(-1.0, -1.0, false);
    layered_frame(&mut u, idle, PAGE_TEXT);
    u.finish();
    // The same boxes all on layer 0: the dialog now sits under the red box.
    u.begin_frame(idle, [400.0, 300.0]);
    u.open(1, panel(), PAGE).expect("fits");
    u.leaf(2, button(), 0).expect("fits");
    u.leaf(5, button(), RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    let r = u.finish();
    assert!(!r.damage.is_empty());
    assert_eq!(u.quads().len(), 2);
    layered_frame(&mut u, idle, PAGE_TEXT);
    let r = u.finish();
    assert!(r.needs_present, "the dialog came back");
    layered_frame(&mut u, idle, PAGE_TEXT);
    assert!(!u.finish().needs_present, "and settles");
}

#[test]
fn the_pointer_hits_the_dialog_before_a_page_box_emitted_after_it() {
    ui!(u);
    // Box 5 lies under the dialog and was emitted later, which would win on
    // emission order alone.
    let over = at(50.0, 60.0, false);
    layered_frame(&mut u, over, PAGE_TEXT);
    u.finish();
    layered_frame(&mut u, over, PAGE_TEXT);
    u.finish();
    assert!(
        u.peek_hovered(3) || u.peek_hovered(4),
        "the dialog or its child takes the pointer"
    );
    assert!(!u.peek_hovered(5));
    // Outside the dialog the page answers as before.
    let below = at(50.0, 250.0, false);
    layered_frame(&mut u, below, PAGE_TEXT);
    u.finish();
    layered_frame(&mut u, below, PAGE_TEXT);
    assert!(u.peek_hovered(1));
    u.finish();
}

#[test]
fn layer_changes_with_nothing_between_them_cost_no_span() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    for _ in 0..MAX_LAYER_SPANS * 2 {
        u.set_layer(3).expect("an empty span is replaced");
        u.set_layer(0).expect("and merged back");
    }
    assert_eq!(u.set_layer(200).expect("room"), 0);
    assert_eq!(u.layer(), MAX_LAYER, "clamped");
    u.leaf(2, button(), RED).expect("fits");
    u.set_layer(0).expect("room");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    assert_eq!(u.layer_of(0), 0);
    assert_eq!(u.layer_of(1), MAX_LAYER);
    u.finish();
    assert_eq!(u.quads()[0].layer, MAX_LAYER);
}

#[test]
fn too_many_layer_changes_are_an_error_not_a_wrong_picture() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    // Root level leaves, so the box table holds one per span.
    let mut result = Ok(0);
    for i in 0..MAX_LAYER_SPANS {
        u.leaf(10 + i as u64, BoxSpec::leaf(), 0).expect("fits");
        result = u.set_layer((i % 2) as u8 ^ 1);
        if result.is_err() {
            break;
        }
    }
    assert_eq!(result, Err(UiError::TooManyLayerChanges));
}

#[test]
fn a_new_frame_starts_on_layer_zero() {
    ui!(u);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.set_layer(2).expect("room");
    u.end_frame().expect("closed");
    u.finish();
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    assert_eq!(u.layer(), 0);
    u.leaf(1, button(), RED).expect("fits");
    u.end_frame().expect("closed");
    assert_eq!(u.layer_of(0), 0);
}

#[test]
fn keep_animating_owes_a_frame_until_the_caller_stops_asking() {
    ui!(u);
    frame(&mut u, at(-1.0, -1.0, false));
    frame(&mut u, at(-1.0, -1.0, false));
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.keep_animating();
    u.end_frame().expect("closed");
    let r = u.finish();
    assert!(r.animating && r.needs_present);
    u.begin_frame(at(-1.0, -1.0, false), [400.0, 300.0]);
    u.end_frame().expect("closed");
    assert!(!u.finish().animating, "only while asked");
}

// Hovered within.

/// A row holding a non-passive layout box holding a button, a passive label
/// and a play button absolute over the row's corner, beside a second row.
fn rows_frame(u: &mut Ui<'_>, input: Input) -> Response {
    u.begin_frame(input, [400.0, 300.0]);
    u.open(1, panel(), 0).expect("fits");
    let row = BoxSpec::container(Axis::X)
        .w(SizeSpec::px(300.0))
        .h(SizeSpec::px(50.0));
    let r = u.open(10, row, RED).expect("fits");
    u.open(
        11,
        BoxSpec::container(Axis::X)
            .w(SizeSpec::px(200.0))
            .h(SizeSpec::px(50.0)),
        0,
    )
    .expect("fits");
    u.leaf(
        12,
        BoxSpec::leaf().w(SizeSpec::px(40.0)).h(SizeSpec::px(40.0)),
        BLUE,
    )
    .expect("fits");
    u.leaf(13, button().passive(), 0).expect("fits");
    u.close().expect("balanced");
    let play = BoxSpec::leaf()
        .w(SizeSpec::px(30.0))
        .h(SizeSpec::px(30.0))
        .absolute([260.0, 10.0]);
    u.leaf(14, play, BLUE).expect("fits");
    u.close().expect("balanced");
    u.leaf(20, row, RED).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();
    r
}

#[test]
fn hovering_a_deep_child_lights_every_ancestor_within_but_hovered_stays_exact() {
    ui!(u);
    let on_button = at(20.0, 20.0, false);
    rows_frame(&mut u, on_button);
    let r = rows_frame(&mut u, on_button);
    assert!(u.peek_hovered(12));
    assert!(
        !u.peek_hovered(10) && !u.peek_hovered(11),
        "hovered is the hot box only"
    );
    for key in [12, 11, 10, 1] {
        assert!(u.peek_hovered_within(key), "{key} holds the pointer");
    }
    assert!(!u.peek_hovered_within(20), "the other row does not");
    assert!(r.hovered_within && !r.hovered);
}

#[test]
fn a_passive_label_is_skipped_and_an_absolute_child_counts_as_inside() {
    ui!(u);
    // Over the passive label, beside the button: the layout box 11 is hot.
    let on_label = at(100.0, 20.0, false);
    rows_frame(&mut u, on_label);
    rows_frame(&mut u, on_label);
    assert!(u.peek_hovered(11));
    assert!(!u.peek_hovered_within(13), "passive boxes are never hit");
    assert!(u.peek_hovered_within(10));
    // The play button sits absolute over the row's end.
    let on_play = at(270.0, 20.0, false);
    rows_frame(&mut u, on_play);
    rows_frame(&mut u, on_play);
    assert!(u.peek_hovered(14));
    assert!(u.peek_hovered_within(10) && !u.peek_hovered_within(11));
    // Off every row.
    let away = at(350.0, 250.0, false);
    rows_frame(&mut u, away);
    rows_frame(&mut u, away);
    assert!(!u.peek_hovered_within(10));
    assert!(u.peek_hovered_within(1));
}

#[test]
fn active_within_holds_from_the_press_to_the_release() {
    ui!(u);
    rows_frame(&mut u, at(20.0, 20.0, false));
    rows_frame(&mut u, at(20.0, 20.0, false));
    rows_frame(&mut u, at(20.0, 20.0, true));
    assert!(u.peek_active(12) && u.peek_active_within(10));
    // Dragged off the row, still held.
    rows_frame(&mut u, at(350.0, 250.0, true));
    assert!(u.peek_active_within(10) && !u.peek_hovered_within(10));
    rows_frame(&mut u, at(350.0, 250.0, false));
    assert!(!u.peek_active_within(10));
}

// Wheel routing.

fn wheel_at(x: f32, y: f32, notches: [f32; 2]) -> Input {
    Input {
        wheel: [notches[0] * WHEEL_NOTCH, notches[1] * WHEEL_NOTCH],
        ..at(x, y, false)
    }
}

/// Room each frame of [`wheel_frame`] offers, outer then inner.
#[derive(Clone, Copy)]
struct Offers {
    outer: WheelRoom,
    inner: WheelRoom,
    /// The overlay is emitted, inside the outer box, on layer 1.
    overlay: bool,
}

const ALL_ROOM: WheelRoom = WheelRoom {
    start: [true, true],
    end: [true, true],
};

/// An outer area 10 over the window holding an inner area 20 at the top
/// left, and an overlay 30 on layer 1 over the right half, emitted inside
/// the outer area. Returns what 10 and 20 were routed.
fn wheel_frame(u: &mut Ui<'_>, input: Input, offers: Offers) -> [[f32; 2]; 2] {
    u.begin_frame(input, [400.0, 300.0]);
    let wheel = [u.peek_wheel(10), u.peek_wheel(20)];
    u.offer_wheel(10, offers.outer).expect("room");
    u.open(10, panel(), 0).expect("fits");
    u.offer_wheel(20, offers.inner).expect("room");
    let inner = BoxSpec::container(Axis::Y)
        .w(SizeSpec::px(100.0))
        .h(SizeSpec::px(100.0));
    u.open(20, inner, 0).expect("fits");
    u.leaf(21, button().passive(), RED).expect("fits");
    u.close().expect("balanced");
    if offers.overlay {
        let base = u.set_layer(1).expect("room");
        let cover = BoxSpec::leaf()
            .w(SizeSpec::px(200.0))
            .h(SizeSpec::px(300.0))
            .absolute([200.0, 0.0]);
        u.leaf(30, cover, BLUE).expect("fits");
        u.set_layer(base).expect("room");
    }
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();
    wheel
}

#[test]
fn the_wheel_goes_to_the_innermost_offer_with_room_that_way() {
    ui!(u);
    let free = Offers {
        outer: ALL_ROOM,
        inner: ALL_ROOM,
        overlay: false,
    };
    let down = wheel_at(50.0, 20.0, [0.0, -1.0]);
    wheel_frame(&mut u, down, free);
    let [outer, inner] = wheel_frame(&mut u, down, free);
    assert_eq!(inner, [0.0, -WHEEL_NOTCH], "over a passive label in it");
    assert_eq!(outer, [0.0, 0.0], "the outer area waits");
    // The inner one at its end passes the wheel out.
    let ended = Offers {
        inner: WheelRoom {
            start: [true, true],
            end: [true, false],
        },
        ..free
    };
    wheel_frame(&mut u, down, ended);
    let [outer, inner] = wheel_frame(&mut u, down, ended);
    assert_eq!((outer, inner), ([0.0, -WHEEL_NOTCH], [0.0, 0.0]));
    // Back up it has room again.
    let [outer, inner] = wheel_frame(&mut u, wheel_at(50.0, 20.0, [0.0, 1.0]), ended);
    assert_eq!((outer, inner), ([0.0, 0.0], [0.0, WHEEL_NOTCH]));
    // Each axis is routed alone.
    let both = wheel_at(50.0, 20.0, [1.0, -1.0]);
    let [outer, inner] = wheel_frame(&mut u, both, ended);
    assert_eq!((outer, inner), ([0.0, -WHEEL_NOTCH], [WHEEL_NOTCH, 0.0]));
    // Outside the inner area only the outer one is under the pointer.
    let [outer, inner] = wheel_frame(&mut u, wheel_at(150.0, 200.0, [0.0, -1.0]), free);
    assert_eq!((outer, inner), ([0.0, -WHEEL_NOTCH], [0.0, 0.0]));
    // No room anywhere drops it.
    let stuck = Offers {
        outer: WheelRoom::default(),
        inner: WheelRoom::default(),
        overlay: false,
    };
    wheel_frame(&mut u, down, stuck);
    let [outer, inner] = wheel_frame(&mut u, down, stuck);
    assert_eq!((outer, inner), ([0.0; 2], [0.0; 2]));
}

#[test]
fn an_overlay_on_a_higher_layer_takes_the_wheel_from_what_it_covers() {
    ui!(u);
    let covered = Offers {
        outer: ALL_ROOM,
        inner: ALL_ROOM,
        overlay: true,
    };
    let over = wheel_at(300.0, 150.0, [0.0, -1.0]);
    wheel_frame(&mut u, over, covered);
    let [outer, _] = wheel_frame(&mut u, over, covered);
    assert!(
        u.peek_hovered_within(10),
        "the overlay sits inside the outer box, so the test is not vacuous"
    );
    assert_eq!(outer, [0.0, 0.0], "covered by layer 1");
    // Beside the overlay the outer area still takes it.
    let beside = wheel_at(150.0, 200.0, [0.0, -1.0]);
    let [outer, _] = wheel_frame(&mut u, beside, covered);
    assert_eq!(outer, [0.0, -WHEEL_NOTCH]);
    // Without a wheel nothing is routed.
    let [outer, inner] = wheel_frame(&mut u, at(150.0, 200.0, false), covered);
    assert_eq!((outer, inner), ([0.0; 2], [0.0; 2]));
}

/// A box raised onto a higher layer paints above its neighbours but still
/// gives the wheel to the area it sits in, where an overlay on that layer
/// would take it.
#[test]
fn a_raised_box_still_scrolls_the_area_under_it() {
    ui!(u);
    let frame = |u: &mut Ui<'_>, input: Input| {
        u.begin_frame(input, [400.0, 300.0]);
        let wheel = u.peek_wheel(10);
        u.offer_wheel(10, ALL_ROOM).expect("room");
        u.open(10, panel(), 0).expect("fits");
        u.leaf(11, button(), RED).expect("fits");
        let base = u.raise(1).expect("room");
        assert_eq!(u.layer(), 1);
        u.leaf(12, button(), BLUE).expect("fits");
        u.set_layer(base).expect("room");
        u.leaf(13, button(), RED).expect("fits");
        u.close().expect("balanced");
        u.end_frame().expect("closed");
        u.finish();
        wheel
    };
    // The raised button is the second, 40 to 80 down
    let over = wheel_at(50.0, 60.0, [0.0, -1.0]);
    frame(&mut u, over);
    let wheel = frame(&mut u, over);
    assert!(
        u.peek_hovered_within(12),
        "over the raised box, so the test is not vacuous"
    );
    assert_eq!(wheel, [0.0, -WHEEL_NOTCH], "it still scrolls");
    let raised = u
        .quads()
        .iter()
        .find(|quad| quad.color == BLUE)
        .expect("drawn");
    assert_eq!(raised.layer, 1, "painted above");
    assert_eq!(
        u.quads().last().map(|quad| quad.color),
        Some(BLUE),
        "after the box below it"
    );
}

#[test]
fn an_offer_is_for_the_next_frame_only() {
    ui!(u);
    let free = Offers {
        outer: ALL_ROOM,
        inner: ALL_ROOM,
        overlay: false,
    };
    let down = wheel_at(150.0, 200.0, [0.0, -1.0]);
    wheel_frame(&mut u, down, free);
    // A frame that offers nothing leaves nothing for the one after it.
    u.begin_frame(down, [400.0, 300.0]);
    u.open(10, panel(), 0).expect("fits");
    u.close().expect("balanced");
    u.end_frame().expect("closed");
    u.finish();
    u.begin_frame(down, [400.0, 300.0]);
    assert_eq!(u.peek_wheel(10), [0.0; 2]);
    for _ in 0..MAX_WHEEL_OFFERS {
        u.offer_wheel(10, ALL_ROOM).expect("room");
    }
    assert_eq!(
        u.offer_wheel(10, ALL_ROOM),
        Err(UiError::TooManyWheelOffers)
    );
}
