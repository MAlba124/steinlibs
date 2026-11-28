#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use stein_layout::{Axis, Insets, LayoutStorage, Options, Rect};
use stein_ui::draw::{CustomRegion, Quad, Shape};
use stein_ui::{Input, UiStorage, WidgetState};

use super::*;
use crate::scroll::{ScrollArea, ScrollStyle};

const SPEC: GridSpec = GridSpec {
    min_cell: 160.0,
    max_columns: 8,
    gap: 20.0,
    caption: 48.0,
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
const S: usize = 64;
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

/// One frame of a scroll area holding a grid. Returns the cells emitted,
/// the reanchor the grid asked for, and the grid's layout.
fn grid_frame(ui: &mut Ui, width: f32, count: u32) -> (u32, Option<f32>, GridLayout) {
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
    let grid = VirtualGrid::begin(
        ui,
        hash_str("grid"),
        &SPEC,
        area.offset(),
        area.view_len(),
        count,
        1,
    )
    .expect("grid");
    let mut cells = 0;
    let window = grid.window();
    let cell = BoxSpec::leaf()
        .w(SizeSpec::px(grid.layout().cell_w))
        .h(SizeSpec::px(grid.layout().cell_h));
    for row in window.first_row..window.end_row {
        grid.open_row(ui, row).expect("row");
        for item in grid.row_items(row) {
            ui.leaf(grid.cell_key(u64::from(item)), cell, 0xff00_0000)
                .expect("cell");
            cells += 1;
        }
        grid.close_row(ui).expect("row");
    }
    let (reanchor, layout) = (grid.reanchor(), grid.layout());
    assert_eq!(grid.end(ui).expect("end"), window);
    area.end(ui).expect("end");
    ui.end_frame().expect("solve");
    ui.finish();
    (cells, reanchor, layout)
}

/// Only the visible rows become boxes, the spacers keep the content extent
/// exact, a resize at the top stays put, and a resize deep in the list
/// keeps the top item in view.
#[test]
fn emits_only_visible_rows_and_anchors_on_resize() {
    ui!(u);
    let count = 2000;
    let mut last = (0, None, GridLayout::default());
    for _ in 0..3 {
        last = grid_frame(&mut u, 1000.0, count);
    }
    let (cells, _, wide) = last;
    assert_eq!(wide.columns, 5);
    assert!(
        cells > 0 && cells < 60,
        "{cells} cells emitted for 2000 items"
    );
    let content = u.last_content(child(hash_str("scroll"), hash_str("scroll.viewport")));
    assert_eq!(content.map(|c| c[1]), Some(content_height(&wide, count)));
    for _ in 0..2 {
        let (_, reanchor, _) = grid_frame(&mut u, 520.0, count);
        assert_eq!(reanchor, None, "at the top a resize needs no anchoring");
    }
    for _ in 0..2 {
        grid_frame(&mut u, 1000.0, count);
    }
    let offset = 40.0 * wide.row_h;
    if let Some(state) = u.state(hash_str("scroll")) {
        state.scroll[1] = offset;
    }
    for _ in 0..2 {
        grid_frame(&mut u, 1000.0, count);
    }
    let top_item = 40 * wide.columns;
    let mut anchored = None;
    for _ in 0..3 {
        let (_, reanchor, layout) = grid_frame(&mut u, 520.0, count);
        if let Some(value) = reanchor {
            anchored = Some((value, layout));
        }
    }
    let (value, narrow) = anchored.expect("a resize deep in the list anchors");
    assert!(narrow.columns < wide.columns);
    let window = visible(&narrow, value, 600.0, count, 0);
    assert!(
        window.first <= top_item && top_item < window.end,
        "item {top_item} stays in {window:?}"
    );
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
