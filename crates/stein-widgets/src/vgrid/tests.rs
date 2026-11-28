#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_layout::{Axis, Insets, LayoutStorage, Options, Rect};
use stein_ui::draw::{CustomRegion, Quad, Shape};
use stein_ui::{Input, UiStorage, WidgetState};

use super::*;
use crate::scroll::{ScrollArea, ScrollStyle};

const SPEC: GridSpec = GridSpec::new(160.0, 8, 20.0, 48.0);
/// The same grid snapping, no reflow.
const SNAP: GridSpec = GridSpec {
    reflow: 0.0,
    ..SPEC
};

#[test]
fn columns_follow_width() {
    // 3 cells of 160 and 2 gaps of 20 need 520.
    assert_eq!(layout(&SPEC, 519.0).columns, 2);
    assert_eq!(layout(&SPEC, 520.0).columns, 3);
    assert_eq!(layout(&SPEC, 0.0).columns, 1);
    assert_eq!(layout(&SPEC, 100_000.0).columns, 8, "capped");
    let grid = layout(&SPEC, 1000.0);
    assert_eq!(grid.columns, 5);
    assert_eq!(grid.cell_w, 184.0);
    assert_eq!(grid.cell_h, 184.0 + 48.0);
    assert_eq!(grid.row_h, grid.cell_h + 20.0);
    let used = grid.cell_w * grid.columns as f32 + SPEC.gap * (grid.columns - 1) as f32;
    assert!(used <= 1000.0, "cells fit the width");
    // Cells land on whole pixels.
    assert_eq!(layout(&SPEC, 1001.0).cell_w, 184.0);
}

#[test]
fn visible_range_covers_the_viewport() {
    let grid = layout(&SPEC, 1000.0);
    let window = visible(&grid, 0.0, 600.0, 2000, 0);
    assert_eq!(window.first_row, 0);
    assert_eq!(window.end_row, ceil_pos(600.0 / grid.row_h));
    assert_eq!(window.first, 0);
    assert_eq!(window.end, window.end_row * 5);
    assert_eq!(window.len(), window.end - window.first);
    // Halfway down a row, that row is still in.
    let window = visible(&grid, grid.row_h * 10.5, 600.0, 2000, 0);
    assert_eq!(window.first_row, 10);
    assert_eq!(window.first, 50);
    let bottom = grid.row_h * 10.5 + 600.0;
    assert!(window.end_row as f32 * grid.row_h >= bottom);
    assert!((window.end_row - 1) as f32 * grid.row_h < bottom);
    // A viewport ending exactly on a row boundary takes no extra row.
    let exact = visible(&grid, 0.0, grid.row_h * 2.0, 2000, 0);
    assert_eq!(exact.end_row, 2);
}

#[test]
fn overscan_widens_and_clamps() {
    let grid = layout(&SPEC, 1000.0);
    let plain = visible(&grid, grid.row_h * 20.0, 600.0, 2000, 0);
    let wide = visible(&grid, grid.row_h * 20.0, 600.0, 2000, 2);
    assert_eq!(wide.first_row, plain.first_row - 2);
    assert_eq!(wide.end_row, plain.end_row + 2);
    let top = visible(&grid, 0.0, 600.0, 2000, 3);
    assert_eq!(top.first_row, 0);
    let rows = row_count(&grid, 2000);
    let end = visible(&grid, content_height(&grid, 2000), 600.0, 2000, 3);
    assert_eq!(end.end_row, rows);
    assert_eq!(end.end, 2000);
}

#[test]
fn partial_last_row_ends_at_count() {
    let grid = layout(&SPEC, 1000.0);
    assert_eq!(row_count(&grid, 7), 2);
    let window = visible(&grid, 0.0, 10_000.0, 7, 0);
    assert_eq!((window.first, window.end, window.end_row), (0, 7, 2));
}

#[test]
fn empty_and_degenerate_inputs() {
    let grid = layout(&SPEC, 1000.0);
    assert_eq!(visible(&grid, 0.0, 600.0, 0, 2), GridWindow::default());
    assert!(visible(&grid, 0.0, 600.0, 0, 2).is_empty());
    assert_eq!(visible(&grid, 0.0, 0.0, 100, 2), GridWindow::default());
    assert_eq!(
        visible(&grid, -50.0, 600.0, 100, 0).first_row,
        0,
        "negative offset reads as top"
    );
}

#[test]
fn scroll_clamping() {
    let grid = layout(&SPEC, 1000.0);
    let content = content_height(&grid, 2000);
    assert_eq!(content, 400.0 * grid.row_h);
    assert_eq!(clamp_offset(&grid, 2000, 600.0, -10.0), 0.0);
    assert_eq!(clamp_offset(&grid, 2000, 600.0, 1e9), content - 600.0);
    assert_eq!(
        clamp_offset(&grid, 3, 600.0, 200.0),
        0.0,
        "content shorter than the view never scrolls"
    );
}

#[test]
fn resize_keeps_the_top_item_in_view() {
    let wide = layout(&SPEC, 1000.0);
    let narrow = layout(&SPEC, 520.0);
    assert_eq!((wide.columns, narrow.columns), (5, 3));
    // Top of row 40 shows items 200..205.
    let offset = 40.0 * wide.row_h;
    let after = anchor_offset(&wide, &narrow, offset);
    let window = visible(&narrow, after, 600.0, 2000, 0);
    assert!(
        window.first <= 200 && 200 < window.end,
        "item 200 stays visible, got {window:?}"
    );
    assert_eq!(window.first_row, 200 / 3);
    // Same columns, different row height keeps the fraction.
    let taller = GridLayout {
        row_h: wide.row_h * 2.0,
        ..wide
    };
    let half = anchor_offset(&wide, &taller, 10.5 * wide.row_h);
    assert_eq!(half, 10.5 * taller.row_h);
}

// Through a real Ui.

const N: usize = 256;
const S: usize = 512;
const Q: usize = 512;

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
        let mut lstack = [0u32; 32];
        let mut skeys = [0u64; S];
        let mut svalues: [Option<WidgetState>; S] = [const { None }; S];
        let mut stouched = [0u32; S];
        let mut quads = [Quad::solid(Rect::default(), Rect::default(), 0); Q];
        let mut prev = quads;
        let mut custom = [CustomRegion {
            key: 0,
            rect: Rect::default(),
            clip: Rect::default(),
        }; 2];
        let mut kstack = [0u64; 32];
        let mut fill = [0u32; N];
        let mut shape = [Shape::NONE; N];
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
        let mut $u = Ui::new(storage).expect("storage agrees");
    };
}

/// What one grid frame did.
struct Out {
    cells: u32,
    reanchor: Option<f32>,
    layout: GridLayout,
    offset: f32,
    animating: bool,
    /// Item and solved rect of every cell, in screen space.
    rects: std::vec::Vec<(u32, Rect)>,
}

impl Out {
    fn rect_of(&self, item: u32) -> Option<Rect> {
        self.rects.iter().find(|(i, _)| *i == item).map(|(_, r)| *r)
    }
}

/// One frame of a scroll area holding a grid, the viewport `width` wide.
fn grid_frame(ui: &mut Ui, spec: &GridSpec, width: f32, count: u32) -> Out {
    ui.begin_frame(
        Input {
            dt: 1.0 / 60.0,
            ..Input::default()
        },
        [width, 600.0],
    );
    let style = ScrollStyle {
        smooth: 0.0,
        ..ScrollStyle::default()
    };
    let size = [SizeSpec::grow(), SizeSpec::grow()];
    let area = ScrollArea::begin(ui, hash_str("scroll"), Axis::Y, size, style).expect("scroll");
    let (offset, view) = (area.offset(), area.view_len());
    let grid =
        VirtualGrid::begin(ui, hash_str("grid"), spec, offset, view, count, 1).expect("grid");
    let mut placed = std::vec::Vec::new();
    let window = grid.window();
    for row in window.first_row..window.end_row {
        grid.open_row(ui, row).expect("row");
        for item in grid.row_items(row) {
            let cell = grid.cell(ui, item).expect("cell");
            ui.leaf(
                grid.cell_key(u64::from(item)),
                cell.place(BoxSpec::leaf()),
                0xff00_0000,
            )
            .expect("cell");
            placed.push((item, ui.last_index()));
        }
        grid.close_row(ui).expect("row");
    }
    let (reanchor, layout) = (grid.reanchor(), grid.layout());
    assert_eq!(grid.end(ui).expect("end"), window);
    area.end(ui).expect("end");
    ui.end_frame().expect("solve");
    let rects = placed
        .iter()
        .map(|(item, i)| (*item, ui.rect_of(*i).expect("solved")))
        .collect();
    let animating = ui.finish().animating;
    Out {
        cells: placed.len() as u32,
        reanchor,
        layout,
        offset,
        animating,
        rects,
    }
}

/// Where `item` belongs on screen once settled.
fn home(out: &Out, item: u32) -> [f32; 2] {
    let l = out.layout;
    let (row, column) = (item / l.columns, item % l.columns);
    [
        column as f32 * (l.cell_w + l.gap),
        row as f32 * l.row_h - out.offset,
    ]
}

/// Frames until nothing is animating, at least three so a new width has
/// been read, at most `limit`.
fn settle(u: &mut Ui, spec: &GridSpec, width: f32, count: u32, limit: u32) -> (Out, u32) {
    let mut out = grid_frame(u, spec, width, count);
    let mut n = 1;
    while (out.animating || n < 3) && n < limit {
        out = grid_frame(u, spec, width, count);
        n += 1;
    }
    (out, n)
}

/// Only the visible rows become boxes, the spacers keep the content extent
/// exact, a resize at the top stays put, and a resize deep in the list
/// keeps the top item in view.
#[test]
fn emits_only_visible_rows_and_anchors_on_resize() {
    for spec in [SNAP, SPEC] {
        ui!(u);
        let count = 2000;
        let (out, _) = settle(&mut u, &spec, 1000.0, count, 60);
        let wide = out.layout;
        assert_eq!(wide.columns, 5);
        assert!(
            out.cells > 0 && out.cells < 60,
            "{} cells emitted for 2000 items",
            out.cells
        );
        let content = u.last_content(child(hash_str("scroll"), hash_str("scroll.viewport")));
        assert_eq!(content.map(|c| c[1]), Some(content_height(&wide, count)));
        for _ in 0..2 {
            let out = grid_frame(&mut u, &spec, 520.0, count);
            assert_eq!(out.reanchor, None, "at the top a resize needs no anchoring");
        }
        settle(&mut u, &spec, 1000.0, count, 60);
        let offset = 40.0 * wide.row_h;
        if let Some(state) = u.state(hash_str("scroll")) {
            state.scroll[1] = offset;
        }
        settle(&mut u, &spec, 1000.0, count, 60);
        let top_item = 40 * wide.columns;
        let mut anchored = None;
        for _ in 0..3 {
            let out = grid_frame(&mut u, &spec, 520.0, count);
            if let Some(value) = out.reanchor {
                anchored = Some((value, out.layout));
                if let Some(state) = u.state(hash_str("scroll")) {
                    state.scroll[1] = value;
                }
            }
        }
        let (value, narrow) = anchored.expect("a resize deep in the list anchors");
        assert!(narrow.columns < wide.columns);
        let window = visible(&narrow, value, 600.0, count, 0);
        assert!(
            window.first <= top_item && top_item < window.end,
            "item {top_item} stays in {window:?}"
        );
        let (out, _) = settle(&mut u, &spec, 520.0, count, 60);
        assert!(!out.animating, "settles after the anchor");
        let at = out.rect_of(top_item).expect("the top item is drawn");
        assert_eq!([at.min[0], at.min[1]], home(&out, top_item));
    }
}

/// A column change eases every visible cell from its old place to its new
/// one, owing frames until the last one lands, then none.
#[test]
fn a_resize_eases_cells_to_the_new_layout_and_then_settles() {
    ui!(u);
    let count = 200;
    grid_frame(&mut u, &SPEC, 1000.0, count);
    let first = grid_frame(&mut u, &SPEC, 1000.0, count);
    assert!(
        !first.animating,
        "the first real layout does not ease from the guess"
    );
    let (wide, _) = settle(&mut u, &SPEC, 1000.0, count, 60);
    assert!(!wide.animating, "an untouched grid owes nothing");
    // The last column of the first row, which moves down and left.
    let item = 4;
    let before = wide.rect_of(item).expect("drawn");
    assert_eq!([before.min[0], before.min[1]], home(&wide, item));

    // The width the grid reads lags a frame, so the change lands on the second.
    grid_frame(&mut u, &SPEC, 520.0, count);
    let first = grid_frame(&mut u, &SPEC, 520.0, count);
    assert!(first.animating, "a layout change owes frames");
    assert!(first.layout.columns < wide.layout.columns);
    let target = home(&first, item);
    let now = first.rect_of(item).expect("drawn");
    let between = |a: f32, b: f32, x: f32| (a.min(b)..=a.max(b)).contains(&x);
    assert!(between(before.min[0], target[0], now.min[0]), "{now:?}");
    assert!(between(before.min[1], target[1], now.min[1]), "{now:?}");
    assert!(
        now.min != before.min && [now.min[0], now.min[1]] != target,
        "under way, {now:?}"
    );
    assert!(
        between(before.width(), first.layout.cell_w, now.width()),
        "size eases too"
    );

    let (out, frames) = settle(&mut u, &SPEC, 520.0, count, 120);
    assert!(!out.animating, "settled");
    assert!(frames > 3 && frames < 30, "landed in {frames} frames");
    for (item, rect) in &out.rects {
        assert_eq!([rect.min[0], rect.min[1]], home(&out, *item), "item {item}");
        assert_eq!(rect.width(), out.layout.cell_w);
    }
    assert!(
        !grid_frame(&mut u, &SPEC, 520.0, count).animating,
        "and stays settled"
    );
}

/// Scrolling moves cells with the content at once, nothing eases.
#[test]
fn scrolling_alone_does_not_animate() {
    ui!(u);
    let count = 2000;
    let (out, _) = settle(&mut u, &SPEC, 1000.0, count, 60);
    for offset in [300.0, 2000.0, 1990.0, 0.0] {
        if let Some(state) = u.state(hash_str("scroll")) {
            state.scroll[1] = offset;
        }
        let out = grid_frame(&mut u, &SPEC, 1000.0, count);
        assert!(!out.animating, "scrolled to {offset}");
        assert_eq!(out.offset, offset);
        for (item, rect) in &out.rects {
            assert_eq!(
                [rect.min[0], rect.min[1]],
                home(&out, *item),
                "item {item} at {offset}"
            );
        }
    }
    assert_eq!(out.layout.columns, 5);
}

/// With reflow off a resize snaps, and no cell takes a state slot.
#[test]
fn zero_reflow_snaps() {
    ui!(u);
    let (_, _) = settle(&mut u, &SNAP, 1000.0, 200, 60);
    let live = u.live_state();
    grid_frame(&mut u, &SNAP, 520.0, 200);
    let out = grid_frame(&mut u, &SNAP, 520.0, 200);
    assert!(!out.animating);
    for (item, rect) in &out.rects {
        assert_eq!([rect.min[0], rect.min[1]], home(&out, *item));
    }
    assert_eq!(u.live_state(), live, "no state per cell");
}

#[test]
fn a_bad_spec_is_refused() {
    ui!(u);
    u.begin_frame(Input::default(), [800.0, 600.0]);
    let zero = GridSpec {
        min_cell: 0.0,
        ..SPEC
    };
    let r = VirtualGrid::begin(&mut u, 1, &zero, 0.0, 600.0, 10, 0);
    assert_eq!(r.err(), Some(WidgetError::CellNotPositive));
    let negative = GridSpec { gap: -1.0, ..SPEC };
    let r = VirtualGrid::begin(&mut u, 1, &negative, 0.0, 600.0, 10, 0);
    assert_eq!(r.err(), Some(WidgetError::GridInsetNegative));
}

/// Deep in the list a resize reanchors the scroll. In the frame the jump
/// lands, a cell of the top row starts from where it was on screen, not
/// from where its old place in the grid now scrolls to. The top item
/// itself is the anchor and does not move.
#[test]
fn a_reanchor_eases_from_where_the_cell_was_on_screen() {
    ui!(u);
    let count = 2000;
    let (out, _) = settle(&mut u, &SPEC, 1000.0, count, 60);
    let offset = 40.0 * out.layout.row_h;
    if let Some(state) = u.state(hash_str("scroll")) {
        state.scroll[1] = offset;
    }
    let (out, _) = settle(&mut u, &SPEC, 1000.0, count, 60);
    let top_item = 40 * out.layout.columns;
    let item = top_item + 3;
    let anchor = out.rect_of(top_item).expect("drawn").min;
    let was = out.rect_of(item).expect("drawn").min;
    let mut landed = None;
    for _ in 0..4 {
        let out = grid_frame(&mut u, &SPEC, 520.0, count);
        if let Some(value) = out.reanchor
            && let Some(state) = u.state(hash_str("scroll"))
        {
            state.scroll[1] = value;
        }
        if out.offset != offset && landed.is_none() {
            landed = Some(out);
        }
    }
    let out = landed.expect("the reanchor landed");
    assert_eq!(out.rect_of(top_item).expect("drawn").min, anchor);
    let now = out.rect_of(item).expect("drawn").min;
    let target = home(&out, item);
    let dist = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).abs() + (a[1] - b[1]).abs();
    assert!(
        dist(now, was) < dist(now, target),
        "at {now:?}, was {was:?}, going to {target:?}"
    );
    assert!(out.animating);
}
