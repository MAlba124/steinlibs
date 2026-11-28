//! Uniform cell virtualization, [`crate::vlist`] in two dimensions.
//!
//! ```text
//! last width --> layout (columns, cell size) --> visible rows --> top spacer, rows of cells, bottom spacer
//! ```
//!
//! Columns follow the width the grid had last frame, every row has one
//! height, and only rows meeting the viewport become boxes. Spacer leaves
//! stand in for the rest, so the scroll area's content extent stays exact.
//! Cell keys are seeded by caller supplied ids, like vlist rows. Nothing here
//! knows what a cell shows. Rows are laid out by hand, since the layout has
//! no wrapping.
//!
//! # Reflow
//!
//! A cell sits where [`VirtualGrid::cell`] says, placed out of the flow of
//! its row. When the layout changes, a resize that moves cells between
//! columns or resizes them, each visible cell eases from where it was drawn
//! to where it belongs at [`GridSpec::reflow`], one exponential step a frame
//! from its own state, keyed by item index. Positions are kept in the grid's
//! own space, so scrolling moves nothing that has to ease. A jump the grid
//! asked for through [`VirtualGrid::reanchor`] is folded in the frame it
//! lands, so cells move from where they were on screen. A cell with no
//! recent position appears in place. Once every cell has landed no frame is
//! owed.

use core::ops::Range;

use stein_layout::{Axis, BoxSpec, SizeSpec};
use stein_ui::key::{child, hash_str, seeded};
use stein_ui::{Ui, WidgetState, ease_step};

use crate::WidgetError;
use crate::util::{clampf, fabs, fmax, fmin, load, store};

/// How fast cells ease to a new layout by default, per second. About 180 ms
/// to land a move of a few hundred pixels.
pub const REFLOW_RATE: f32 = 36.0;

/// How a grid sizes its cells.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridSpec {
    /// Narrowest a cell may get before a column is dropped.
    pub min_cell: f32,
    pub max_columns: u32,
    /// Space between cells, both ways.
    pub gap: f32,
    /// Height under the square part of a cell, for captions.
    pub caption: f32,
    /// How fast cells ease to a new layout, per second, as
    /// [`stein_ui::ease_step`] takes it. Zero snaps.
    pub reflow: f32,
}

impl GridSpec {
    /// A spec easing its reflow at [`REFLOW_RATE`].
    pub const fn new(min_cell: f32, max_columns: u32, gap: f32, caption: f32) -> GridSpec {
        GridSpec {
            min_cell,
            max_columns,
            gap,
            caption,
            reflow: REFLOW_RATE,
        }
    }
}

/// Where [`VirtualGrid::cell`] puts a cell: its offset from the row's
/// content origin and its size, both eased while a reflow runs.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Cell {
    pub at: [f32; 2],
    pub size: [f32; 2],
}

impl Cell {
    /// `spec` sized and placed as this cell, out of its row's flow.
    pub const fn place(self, spec: BoxSpec) -> BoxSpec {
        spec.w(SizeSpec::px(self.size[0]))
            .h(SizeSpec::px(self.size[1]))
            .absolute(self.at)
    }
}

/// Columns and cell size for one width.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct GridLayout {
    pub columns: u32,
    pub cell_w: f32,
    pub cell_h: f32,
    /// Cell height plus the gap under it.
    pub row_h: f32,
    pub gap: f32,
}

/// Rows `first_row..end_row` are emitted, holding items `first..end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct GridWindow {
    pub first_row: u32,
    pub end_row: u32,
    pub first: u32,
    pub end: u32,
}

impl GridWindow {
    pub fn len(&self) -> u32 {
        self.end.saturating_sub(self.first)
    }
    pub fn is_empty(&self) -> bool {
        self.end <= self.first
    }
}

/// Whole pixels down, for a value that is not negative. Core has no floor.
#[inline]
fn floor_pos(v: f32) -> f32 {
    fmax(v, 0.0) as u32 as f32
}

/// Whole steps up, for a value that is not negative.
#[inline]
fn ceil_pos(v: f32) -> u32 {
    let down = fmax(v, 0.0) as u32;
    if (down as f32) < v { down + 1 } else { down }
}

/// As many columns of at least `min_cell` as fit `width`, between one and
/// `max_columns`, the cells sharing the rest of the width in whole pixels.
pub fn layout(spec: &GridSpec, width: f32) -> GridLayout {
    let width = fmax(width, 0.0);
    let fit = ((width + spec.gap) / fmax(spec.min_cell + spec.gap, 1.0)) as u32;
    let columns = fit.clamp(1, spec.max_columns.max(1));
    let cell_w = floor_pos((width - spec.gap * (columns - 1) as f32) / columns as f32);
    let cell_h = cell_w + spec.caption;
    GridLayout {
        columns,
        cell_w,
        cell_h,
        row_h: cell_h + spec.gap,
        gap: spec.gap,
    }
}

pub fn row_count(layout: &GridLayout, count: u32) -> u32 {
    count.div_ceil(layout.columns.max(1))
}

/// Extent of all rows, each with its gap.
pub fn content_height(layout: &GridLayout, count: u32) -> f32 {
    row_count(layout, count) as f32 * layout.row_h
}

pub fn clamp_offset(layout: &GridLayout, count: u32, view_h: f32, offset: f32) -> f32 {
    let max = fmax(content_height(layout, count) - view_h, 0.0);
    clampf(offset, 0.0, max)
}

/// Rows meeting `offset..offset + view_h`, widened by `overscan` rows each way.
pub fn visible(
    layout: &GridLayout,
    offset: f32,
    view_h: f32,
    count: u32,
    overscan: u32,
) -> GridWindow {
    let rows = row_count(layout, count);
    if view_h <= 0.0 || rows == 0 || layout.row_h <= 0.0 {
        return GridWindow::default();
    }
    let offset = fmax(offset, 0.0);
    let top = ((offset / layout.row_h) as u32).min(rows);
    let bottom = ceil_pos((offset + view_h) / layout.row_h);
    let first_row = top.saturating_sub(overscan);
    let end_row = bottom.saturating_add(overscan).clamp(first_row, rows);
    let columns = layout.columns.max(1);
    GridWindow {
        first_row,
        end_row,
        first: first_row * columns,
        end: (end_row * columns).min(count),
    }
}

/// The offset after a resize that keeps the row holding the first visible
/// item at the top, at the same fraction of its height.
pub fn anchor_offset(old: &GridLayout, new: &GridLayout, offset: f32) -> f32 {
    if old.row_h <= 0.0 || new.row_h <= 0.0 {
        return offset;
    }
    let offset = fmax(offset, 0.0);
    let row = (offset / old.row_h) as u32;
    let within = (offset - row as f32 * old.row_h) / old.row_h;
    let item = row * old.columns.max(1);
    let new_row = item / new.columns.max(1);
    (new_row as f32 + within) * new.row_h
}

/// Column count and row height of the last layout, in the key's `user` words.
const USER_COLUMNS: usize = 0;
const USER_ROW_H: usize = 1;
/// The reanchor shift so far as f32 bits, and above them whether a
/// reanchor is waiting to land.
const USER_SHIFT: usize = 2;
const PENDING: u64 = 1 << 32;
/// The offset of the last frame, f32 bits.
const USER_OFFSET: usize = 3;

/// Frames a cell's position stays good for unseen. Enough to bridge the
/// frame a reanchor takes to land, short enough that a cell scrolled away
/// long ago does not fly in from where it was.
const RECENT: u32 = 3;
/// Longest frame a reflow step takes, so the first frame after an idle
/// spell does not land the whole motion at once.
const MAX_STEP: f32 = 1.0 / 30.0;
/// Pixels from its target a cell lands at.
const LAND: f32 = 0.5;

fn pack(a: f32, b: f32) -> u64 {
    u64::from(a.to_bits()) | u64::from(b.to_bits()) << 32
}

fn unpack(v: u64) -> [f32; 2] {
    [f32::from_bits(v as u32), f32::from_bits((v >> 32) as u32)]
}

/// One reflow step of `shown` toward `target`, x y w h. Returns whether
/// anything is still moving.
fn ease_toward(shown: &mut [f32; 4], target: [f32; 4], step: f32) -> bool {
    let mut moving = false;
    for (s, t) in shown.iter_mut().zip(target) {
        let next = *s + (t - *s) * step;
        if fabs(t - next) <= LAND {
            *s = t;
        } else {
            *s = next;
            moving = true;
        }
    }
    moving
}

/// One frame of a grid of uniform cells. Emit inside an open scroll viewport.
pub struct VirtualGrid {
    key: u64,
    layout: GridLayout,
    window: GridWindow,
    count: u32,
    reanchor: Option<f32>,
    /// Reanchor jumps folded in so far, what turns a cell's stored position
    /// into grid space.
    shift: f32,
    reflow: f32,
}

impl VirtualGrid {
    /// Opens the grid's column and emits its top spacer. `offset` and
    /// `view_h` are the scroll area's, less whatever sits above the grid in
    /// it. The caller then emits [`VirtualGrid::open_row`], one box per item
    /// of [`VirtualGrid::row_items`] under [`VirtualGrid::cell_key`] placed
    /// by [`VirtualGrid::cell`], and [`VirtualGrid::close_row`], for each row
    /// of the window. With [`GridSpec::reflow`] on, each visible cell takes a
    /// state slot.
    pub fn begin(
        ui: &mut Ui,
        key: u64,
        spec: &GridSpec,
        offset: f32,
        view_h: f32,
        count: u32,
        overscan: u32,
    ) -> Result<VirtualGrid, WidgetError> {
        if spec.min_cell <= 0.0 {
            return Err(WidgetError::CellNotPositive);
        }
        if spec.gap < 0.0 || spec.caption < 0.0 {
            return Err(WidgetError::GridInsetNegative);
        }
        let mut st = load(ui, key)?;
        let shift = Self::fold_reanchor(&mut st, offset, ui.frame_index());
        let width = st.last_rect.width();
        let old = GridLayout {
            columns: st.user[USER_COLUMNS] as u32,
            row_h: f32::from_bits(st.user[USER_ROW_H] as u32),
            ..GridLayout::default()
        };
        if width <= 0.0 {
            // Columns come from the solve, which this first frame has not had.
            ui.request_repaint();
        }
        let layout = layout(spec, width);
        // Only a layout from a real width anchors, and only once scrolled into the grid.
        let reanchor = (old.columns != 0 && old.columns != layout.columns && offset > 0.0)
            .then(|| clamp_offset(&layout, count, view_h, anchor_offset(&old, &layout, offset)));
        if width > 0.0 {
            st.user[USER_COLUMNS] = u64::from(layout.columns);
            st.user[USER_ROW_H] = u64::from(layout.row_h.to_bits());
        }
        st.user[USER_SHIFT] =
            u64::from(shift.to_bits()) | if reanchor.is_some() { PENDING } else { 0 };
        st.user[USER_OFFSET] = u64::from(offset.to_bits());
        store(ui, key, st)?;
        let window = visible(&layout, offset, view_h, count, overscan);
        // Strict, so the grid overflows whatever holds it instead of being squeezed.
        let column = BoxSpec::container(Axis::Y)
            .w(SizeSpec::grow())
            .h(SizeSpec::children_sum().strict());
        ui.open(key, column, 0)?;
        let top = window.first_row as f32 * layout.row_h;
        ui.leaf(
            child(key, hash_str("vgrid.top")),
            BoxSpec::leaf().w(SizeSpec::grow()).h(SizeSpec::px(top)),
            0,
        )?;
        Ok(VirtualGrid {
            key,
            layout,
            window,
            count,
            reanchor,
            shift,
            // A layout guessed before the first solve is nothing to ease from.
            reflow: if width > 0.0 { spec.reflow } else { 0.0 },
        })
    }

    /// The reanchor shift with last frame's reanchor folded in when the
    /// offset moved since, which is the caller applying it.
    fn fold_reanchor(st: &mut WidgetState, offset: f32, frame: u32) -> f32 {
        if st.is_fresh(frame) {
            return 0.0;
        }
        let shift = f32::from_bits(st.user[USER_SHIFT] as u32);
        let last = f32::from_bits(st.user[USER_OFFSET] as u32);
        if st.user[USER_SHIFT] & PENDING != 0 && offset != last {
            shift + (offset - last)
        } else {
            shift
        }
    }

    /// Where item `item` goes, inside its row, which must be open. Eases
    /// toward its place in the layout while a reflow runs.
    pub fn cell(&self, ui: &mut Ui, item: u32) -> Result<Cell, WidgetError> {
        let l = self.layout;
        let columns = l.columns.max(1);
        let (row, column) = (item / columns, item % columns);
        let row_y = row as f32 * l.row_h;
        let target = [
            column as f32 * (l.cell_w + l.gap),
            row_y,
            l.cell_w,
            l.cell_h,
        ];
        let shown = if self.reflow > 0.0 {
            self.ease(ui, item, target)?
        } else {
            target
        };
        Ok(Cell {
            at: [shown[0], shown[1] - row_y],
            size: [shown[2], shown[3]],
        })
    }

    /// One frame of item `item` moving toward `target`, x y w h in grid
    /// space, from where it was drawn last. Stored less the shift, so a
    /// reanchor landing keeps the cell where it was on screen.
    fn ease(&self, ui: &mut Ui, item: u32, target: [f32; 4]) -> Result<[f32; 4], WidgetError> {
        let k = seeded(self.key, hash_str("vgrid.anim"), u64::from(item));
        let mut st = load(ui, k)?;
        let now = ui.frame_index();
        let recent = !st.is_fresh(now) && now.wrapping_sub(st.user[2] as u32) <= RECENT;
        let target = [target[0], target[1] - self.shift, target[2], target[3]];
        let mut shown = if recent {
            let (at, size) = (unpack(st.user[0]), unpack(st.user[1]));
            [at[0], at[1], size[0], size[1]]
        } else {
            target
        };
        let step = ease_step(self.reflow, fmin(ui.input().dt, MAX_STEP));
        if ease_toward(&mut shown, target, step) {
            ui.keep_animating();
        }
        st.user[0] = pack(shown[0], shown[1]);
        st.user[1] = pack(shown[2], shown[3]);
        st.user[2] = u64::from(now);
        store(ui, k, st)?;
        Ok([shown[0], shown[1] + self.shift, shown[2], shown[3]])
    }

    pub fn layout(&self) -> GridLayout {
        self.layout
    }

    pub fn window(&self) -> GridWindow {
        self.window
    }

    /// Set when the column count changed, the offset that keeps the view
    /// anchored, for the caller to write into its scroll state.
    pub fn reanchor(&self) -> Option<f32> {
        self.reanchor
    }

    /// Items of row `row`.
    pub fn row_items(&self, row: u32) -> Range<u32> {
        let first = row.saturating_mul(self.layout.columns);
        first.min(self.count)..first.saturating_add(self.layout.columns).min(self.count)
    }

    /// Key for a cell, seeded by the caller's stable id rather than its
    /// position, so state stays with the item through a re-sort or a resize.
    pub fn cell_key(&self, id: u64) -> u64 {
        seeded(self.key, hash_str("vgrid.cell"), id)
    }

    /// Opens row `row`, a strip one row high. Place its cells with
    /// [`VirtualGrid::cell`].
    pub fn open_row(&self, ui: &mut Ui, row: u32) -> Result<(), WidgetError> {
        let spec = BoxSpec::container(Axis::X)
            .w(SizeSpec::grow())
            .h(SizeSpec::px(self.layout.row_h));
        ui.open(
            seeded(self.key, hash_str("vgrid.row"), u64::from(row)),
            spec,
            0,
        )?;
        Ok(())
    }

    pub fn close_row(&self, ui: &mut Ui) -> Result<(), WidgetError> {
        ui.close()?;
        Ok(())
    }

    /// Emits the bottom spacer, closes the grid and returns the window that
    /// was emitted.
    pub fn end(self, ui: &mut Ui) -> Result<GridWindow, WidgetError> {
        let rows_below = row_count(&self.layout, self.count).saturating_sub(self.window.end_row);
        ui.leaf(
            child(self.key, hash_str("vgrid.bottom")),
            BoxSpec::leaf()
                .w(SizeSpec::grow())
                .h(SizeSpec::px(rows_below as f32 * self.layout.row_h)),
            0,
        )?;
        ui.close()?;
        Ok(self.window)
    }
}

#[cfg(test)]
mod tests;
