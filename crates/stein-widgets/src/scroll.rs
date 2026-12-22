//! A clipping scroll container with a real scrollbar.
//!
//! Everything interaction needs from geometry, the viewport rect, the content
//! extent and the track span, is read at begin time from the previous frame's
//! solve, which `end_frame` records into `WidgetState` for every key that
//! opted in by asking for state. That is the same one frame lag hit testing
//! already accepts, and it is why there is no post frame phase here. A frame
//! emitted against geometry the solve then contradicted, a resize, is always
//! damaged, and a damaged present is followed by another build, which reads
//! the corrected geometry and settles.
//!
//! The bar is sized in parent fractions, so the thumb tracks the solved
//! track extent in the same frame. Only the visible fraction itself is a
//! frame behind.
//!
//! The wheel and paging move a target, and the offset eases toward it at
//! [`ScrollStyle::smooth`], asking for frames until it lands. Dragging the
//! thumb moves both at once, so the content stays under the pointer. An
//! offset written into the state from outside is seen and jumped to.
//!
//! With an [`ScrollStyle::idle_size`] the thumb slims to it once nothing
//! has touched or moved the bar for [`ScrollStyle::idle_ms`], and widens
//! again on a wheel, a drag or the pointer over the bar. The bar's lane
//! keeps the full width throughout, so the content never reflows, the thumb
//! keeps to the lane's far side so it grows and slims from the edge, and
//! the slimming waits on [`Ui::wake_at`] rather than on frames.
//!
//! The wheel is routed by stein-ui from the hit test, see
//! [`Ui::offer_wheel`]. The outer box and the viewport are hit targets, so
//! the pointer over padding, passive labels or the bar still lands inside
//! the area. A box on a higher layer over it takes the wheel away, and of
//! nested areas the innermost with room takes it first.

use stein_layout::{Axis, BoxSpec, Rect, SizeSpec};
use stein_theme::Theme;
use stein_ui::draw::Shape;
use stein_ui::key::{child, hash_str};
use stein_ui::{Ui, WHEEL_NOTCH, WheelRoom};

use crate::WidgetError;
use crate::util::{axis_index, axis_of, clampf, cross_of, fabs, fmax, fmin, load, sized, store};

/// Bar metrics and fills. Alpha lives in the top byte, zero alpha never paints.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollStyle {
    pub bar_size: f32,
    /// Thumb width while the bar is idle, 0 keeps `bar_size`.
    pub idle_size: f32,
    /// How long after the last touch or move the bar is idle.
    pub idle_ms: u32,
    /// Room on both sides of the bar across it, between the thumb and the
    /// area's edge.
    pub inset: f32,
    /// Floor on the thumb in pixels, so a huge document keeps a grabbable thumb.
    pub min_thumb: f32,
    /// Pixels per wheel notch. Positive wheel moves content toward the start.
    pub wheel_step: f32,
    /// How fast the offset eases toward where the wheel sent it, per second.
    /// Zero jumps straight there.
    pub smooth: f32,
    /// Outline of the track and the thumb.
    pub shape: Shape,
    /// Collapse the bar to nothing while the content fits.
    pub auto_hide: bool,
    pub track_fill: u32,
    pub thumb_fill: u32,
    pub thumb_hot_fill: u32,
}

impl Default for ScrollStyle {
    fn default() -> Self {
        ScrollStyle::from(&Theme::default())
    }
}

impl From<&Theme> for ScrollStyle {
    fn from(t: &Theme) -> Self {
        ScrollStyle {
            bar_size: t.size.scrollbar,
            idle_size: 0.0,
            idle_ms: 1200,
            inset: 0.0,
            min_thumb: t.size.min_thumb,
            wheel_step: 60.0,
            smooth: 22.0,
            shape: Shape::PILL,
            auto_hide: true,
            track_fill: t.pane,
            thumb_fill: t.faint,
            thumb_hot_fill: t.dim,
        }
    }
}

pub struct ScrollArea {
    key: u64,
    a: usize,
    style: ScrollStyle,
    offset: f32,
    view_len: f32,
    content_len: f32,
    view_rect: Rect,
    viewport_index: u32,
    track_index: u32,
    thumb_index: u32,
    /// Touched, hovered or moving this frame, what keeps the bar wide.
    active: bool,
}

/// Flag bits in `user[0]` of the main key's state. `user[1]` holds the
/// offset at the start of a thumb drag, `user[2]` the target the offset
/// eases toward and `user[3]` the offset last written, all as f32 bits.
const HELD_THUMB: u64 = 1;
const HELD_TRACK: u64 = 2;

fn k_vp(key: u64) -> u64 {
    child(key, hash_str("scroll.viewport"))
}
fn k_track(key: u64) -> u64 {
    child(key, hash_str("scroll.track"))
}
fn k_space(key: u64) -> u64 {
    child(key, hash_str("scroll.space"))
}
fn k_thumb(key: u64) -> u64 {
    child(key, hash_str("scroll.thumb"))
}

/// A bar shows unless it may hide and there is nothing to scroll.
pub(crate) fn bar_shown(style: &ScrollStyle, max_scroll: f32) -> bool {
    !style.auto_hide || max_scroll > 0.0
}

impl ScrollArea {
    /// Opens the outer box and the clipped viewport. Emit content into it,
    /// then close with [`ScrollArea::end`].
    ///
    /// The content extent comes from the solve. Spacer boxes, the ones a
    /// virtualized list emits for its offscreen rows, count toward it, so no
    /// caller has to declare a content size.
    ///
    /// The viewport lets its children overflow along `axis`, so content sized
    /// to its children scrolls even when soft, the `ChildrenSum` default. A
    /// `Grow` child still takes only the viewport's extent, it has no content
    /// size to overflow with.
    pub fn begin(
        ui: &mut Ui,
        key: u64,
        axis: Axis,
        size: [SizeSpec; 2],
        style: ScrollStyle,
    ) -> Result<ScrollArea, WidgetError> {
        if style.bar_size <= 0.0 {
            return Err(WidgetError::BarSizeNotPositive);
        }
        let mut sa = ScrollArea {
            key,
            a: axis_index(axis),
            style,
            offset: 0.0,
            view_len: 0.0,
            content_len: 0.0,
            view_rect: Rect::default(),
            viewport_index: 0,
            track_index: 0,
            thumb_index: 0,
            active: false,
        };
        sa.read_geometry(ui)?;
        sa.interact(ui)?;
        sa.emit_open(ui, size)?;
        Ok(sa)
    }

    /// Asking for the viewport key's state is what opts it into geometry
    /// recording, so this doubles as the subscription.
    fn read_geometry(&mut self, ui: &mut Ui) -> Result<(), WidgetError> {
        let vp = load(ui, k_vp(self.key))?;
        self.view_rect = vp.last_rect;
        self.view_len = fmax(self.view_rect.max[self.a] - self.view_rect.min[self.a], 0.0);
        self.content_len = fmax(vp.last_content[self.a], 0.0);
        Ok(())
    }

    fn max_scroll_of(&self) -> f32 {
        fmax(self.content_len - self.view_len, 0.0)
    }

    /// Thumb extent as a fraction of the track. The track spans the same
    /// range as the viewport by construction, which is what converts the
    /// pixel floor into a fraction.
    fn thumb_frac(&self) -> f32 {
        if self.content_len <= self.view_len || self.content_len <= 0.0 {
            return 1.0;
        }
        let mut f = self.view_len / self.content_len;
        if self.view_len > 0.0 {
            f = fmax(f, self.style.min_thumb / self.view_len);
        }
        fmin(f, 1.0)
    }

    fn interact(&mut self, ui: &mut Ui) -> Result<(), WidgetError> {
        let input = ui.input();
        let max_scroll = self.max_scroll_of();
        let mut st = load(ui, self.key)?;
        if st.is_fresh(ui.frame_index()) {
            // Nothing is sized or hoverable until the first solve lands, so
            // the frame that reads it is owed now.
            ui.request_repaint();
        }
        let shown = st.scroll[self.a];
        // A write from outside leaves the state disagreeing with what this
        // widget stored, and is where the target goes.
        let mut target = if st.user[3] == u64::from(shown.to_bits()) {
            f32::from_bits(st.user[2] as u32)
        } else {
            shown
        };
        self.offset = shown;
        let wheel = ui.peek_wheel(self.key)[self.a];
        target -= wheel / WHEEL_NOTCH * self.style.wheel_step;
        let movable = self.view_len * (1.0 - self.thumb_frac());
        let held = ui.peek_active(k_thumb(self.key));
        if held && st.user[0] & HELD_THUMB == 0 {
            st.user[1] = u64::from(shown.to_bits());
        }
        if held && movable > 0.0 {
            // The offset anchored at the press plus the drag total, so a long
            // drag cannot accumulate per frame rounding.
            let anchor = f32::from_bits(st.user[1] as u32);
            let total = ui.peek_drag(k_thumb(self.key)).total[self.a];
            target = anchor + total * (max_scroll / movable);
        }
        let track_held = ui.peek_active(k_track(self.key)) || ui.peek_active(k_space(self.key));
        if track_held && st.user[0] & HELD_TRACK == 0 {
            target = self.page(target, input.pointer[self.a], movable, max_scroll);
        }
        let target = clampf(target, 0.0, max_scroll);
        self.offset = clampf(
            self.ease(ui, shown, target, held, input.dt),
            0.0,
            max_scroll,
        );
        let over = [k_track(self.key), k_space(self.key), k_thumb(self.key)]
            .map(|part| ui.peek_hovered(part));
        self.active =
            wheel != 0.0 || held || track_held || self.offset != shown || over.contains(&true);
        st.user[0] = u64::from(held) * HELD_THUMB + u64::from(track_held) * HELD_TRACK;
        st.user[2] = u64::from(target.to_bits());
        st.user[3] = u64::from(self.offset.to_bits());
        st.scroll[self.a] = self.offset;
        store(ui, self.key, st)?;
        ui.offer_wheel(self.key, WheelRoom::along(self.a, target, max_scroll))?;
        Ok(())
    }

    /// One frame of the offset moving toward `target`. Lands within half a
    /// pixel, and owes another frame until then.
    fn ease(&self, ui: &mut Ui, shown: f32, target: f32, dragging: bool, dt: f32) -> f32 {
        if dragging || self.style.smooth <= 0.0 {
            return target;
        }
        // Exact exponential, so the glide takes as long at any refresh rate.
        let next = shown + (target - shown) * stein_ui::ease_step(self.style.smooth, dt);
        if fabs(target - next) <= 0.5 {
            return target;
        }
        ui.request_repaint();
        next
    }

    /// One page per press from `target`, toward the click relative to the
    /// thumb as drawn. The caller gates on the press edge, and counts the
    /// lead spacer as track since it is a hit target covering the track
    /// above the thumb.
    fn page(&self, target: f32, p: f32, movable: f32, max_scroll: f32) -> f32 {
        if max_scroll <= 0.0 {
            return target;
        }
        let thumb_len = self.view_len * self.thumb_frac();
        let thumb_start = self.view_rect.min[self.a] + movable * self.offset / max_scroll;
        if p < thumb_start {
            target - self.view_len
        } else if p > thumb_start + thumb_len {
            target + self.view_len
        } else {
            target
        }
    }

    fn emit_open(&mut self, ui: &mut Ui, size: [SizeSpec; 2]) -> Result<(), WidgetError> {
        ui.open(
            self.key,
            BoxSpec::container(cross_of(self.a)).w(size[0]).h(size[1]),
            0,
        )?;
        let mut off = [0.0, 0.0];
        off[self.a] = self.offset;
        ui.open(
            k_vp(self.key),
            BoxSpec::container(axis_of(self.a))
                .w(SizeSpec::grow())
                .h(SizeSpec::grow())
                .clip()
                .overflow(axis_of(self.a))
                .scroll(off),
            0,
        )?;
        self.viewport_index = ui.last_index();
        Ok(())
    }

    /// Closes the viewport, emits the bar, closes the outer box.
    pub fn end(mut self, ui: &mut Ui) -> Result<ScrollArea, WidgetError> {
        ui.close()?;
        self.emit_bar(ui)?;
        ui.close()?;
        Ok(self)
    }

    /// Whether the bar is drawn this frame.
    pub fn bar_shown(&self) -> bool {
        bar_shown(&self.style, self.max_scroll_of())
    }

    /// Bar parts are fractions of the track, so they follow the solved track
    /// in the same frame. Only the visible fraction lags by one. A hidden bar
    /// keeps its boxes at zero thickness, so its keys and indices stay valid.
    fn emit_bar(&mut self, ui: &mut Ui) -> Result<(), WidgetError> {
        let frac = self.thumb_frac();
        let max_scroll = self.max_scroll_of();
        let lead = if max_scroll > 0.0 {
            (1.0 - frac) * self.offset / max_scroll
        } else {
            0.0
        };
        let shown = self.bar_shown();
        let lane = if shown {
            self.style.bar_size + 2.0 * self.style.inset
        } else {
            0.0
        };
        let thickness = if shown { self.thumb_width(ui)? } else { 0.0 };
        let ts = sized(self.a, SizeSpec::grow(), SizeSpec::px(lane));
        // Against the far side less the inset, so a thumb slimming or widening keeps its edge
        let mut track = BoxSpec::container(axis_of(self.a))
            .w(ts[0])
            .h(ts[1])
            .align(stein_layout::Align::End);
        track.pad.max[1 - self.a] = if shown { self.style.inset } else { 0.0 };
        ui.open(
            k_track(self.key),
            track,
            if shown { self.style.track_fill } else { 0 },
        )?;
        ui.shape(self.style.shape);
        self.track_index = ui.last_index();
        let sp = sized(self.a, SizeSpec::fraction(lead), SizeSpec::grow());
        ui.leaf(k_space(self.key), BoxSpec::leaf().w(sp[0]).h(sp[1]), 0)?;
        let hot = ui.peek_hovered(k_thumb(self.key)) || ui.peek_active(k_thumb(self.key));
        let fill = match (shown, hot) {
            (false, _) => 0,
            (true, true) => self.style.thumb_hot_fill,
            (true, false) => self.style.thumb_fill,
        };
        let th = sized(self.a, SizeSpec::fraction(frac), SizeSpec::px(thickness));
        ui.leaf(k_thumb(self.key), BoxSpec::leaf().w(th[0]).h(th[1]), fill)?;
        ui.shape(self.style.shape);
        self.thumb_index = ui.last_index();
        ui.close()?;
        Ok(())
    }

    /// The thumb's width this frame, easing between `bar_size` and
    /// `idle_size`. The track's state keeps when the bar goes idle in
    /// `user[0]` and the width drawn in `user[1]`.
    fn thumb_width(&self, ui: &mut Ui) -> Result<f32, WidgetError> {
        let full = self.style.bar_size;
        let idle = self.style.idle_size;
        if idle <= 0.0 || idle >= full {
            return Ok(full);
        }
        let mut st = load(ui, k_track(self.key))?;
        let input = ui.input();
        let mut until = st.user[0];
        if self.active {
            until = input.time_ms + u64::from(self.style.idle_ms);
        }
        let awake = input.time_ms < until;
        let want = if awake { full } else { idle };
        let drawn = match st.user[1] {
            0 => want,
            bits => f32::from_bits(bits as u32),
        };
        let mut next = drawn + (want - drawn) * stein_ui::ease_step(18.0, input.dt);
        if fabs(want - next) <= 0.25 {
            next = want;
        } else {
            ui.request_repaint();
        }
        if awake {
            ui.wake_at(until);
        }
        st.user[0] = until;
        st.user[1] = u64::from(next.to_bits());
        store(ui, k_track(self.key), st)?;
        Ok(next)
    }

    /// Clamped offset applied to this frame's viewport.
    pub fn offset(&self) -> f32 {
        self.offset
    }
    /// Viewport extent along the scroll axis, from the previous frame's solve.
    pub fn view_len(&self) -> f32 {
        self.view_len
    }
    /// Content extent along the scroll axis, from the previous frame's solve.
    pub fn content_len(&self) -> f32 {
        self.content_len
    }
    pub fn max_scroll(&self) -> f32 {
        self.max_scroll_of()
    }
    pub fn key(&self) -> u64 {
        self.key
    }
    pub fn viewport_index(&self) -> u32 {
        self.viewport_index
    }
    /// Valid after [`ScrollArea::end`].
    pub fn track_index(&self) -> u32 {
        self.track_index
    }
    /// Valid after [`ScrollArea::end`].
    pub fn thumb_index(&self) -> u32 {
        self.thumb_index
    }
}
