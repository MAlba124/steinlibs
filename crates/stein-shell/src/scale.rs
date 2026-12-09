//! Surface scale, in the 120ths wp_fractional_scale_v1 speaks.
//!
//! A scene that opts in with [`crate::Scene::hidpi`] draws in buffer pixels:
//! its viewport, quads, damage and pointer are all surface size times scale.
//! Roles stay in surface coordinates, except popup anchors and sizes and
//! video rects, which come out of the scene's layout and are divided here.

use wayland_client::protocol::wl_surface::WlSurface;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

/// Scale 1.
pub(crate) const UNIT: u32 = 120;

/// How a surface gets a buffer bigger than itself.
pub(crate) enum Scaler {
    /// Scene not opted in, or nothing to scale with. Buffer equals surface.
    Off,
    /// wp_fractional_scale_v1 says how much, wp_viewport maps it back.
    Fractional {
        fraction: WpFractionalScaleV1,
        viewport: WpViewport,
    },
    /// wl_surface v6 preferred_buffer_scale and set_buffer_scale, whole steps only.
    Integer,
}

/// What a surface last sent the compositor about its scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sent {
    pub(crate) dest: [u32; 2],
    pub(crate) buffer_scale: u32,
}

/// One buffer side for a surface side, rounded half away from zero as the
/// protocol asks of toplevels.
pub(crate) fn buffer_len(len: u32, scale: u32) -> u32 {
    let wide = (u64::from(len) * u64::from(scale) + u64::from(UNIT / 2)) / u64::from(UNIT);
    wide.min(u64::from(u32::MAX)) as u32
}

pub(crate) fn buffer_size([w, h]: [u32; 2], scale: u32) -> [u32; 2] {
    [buffer_len(w, scale), buffer_len(h, scale)]
}

/// A surface coordinate in buffer pixels.
pub(crate) fn to_buffer(v: f64, scale: u32) -> f64 {
    v * f64::from(scale) / f64::from(UNIT)
}

/// A buffer coordinate in surface coordinates, rounded half away from zero.
pub(crate) fn to_surface(v: i32, scale: u32) -> i32 {
    let scale = i64::from(scale.max(1));
    let num = i64::from(v) * i64::from(UNIT);
    let half = scale / 2;
    let out = if num >= 0 {
        (num + half) / scale
    } else {
        (num - half) / scale
    };
    out.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// A buffer rect `[x, y, w, h]` in surface coordinates. Edges are converted
/// rather than the size, so two rects that touch still touch.
pub(crate) fn rect_to_surface([x, y, w, h]: [i32; 4], scale: u32) -> [i32; 4] {
    let x0 = to_surface(x, scale);
    let y0 = to_surface(y, scale);
    let x1 = to_surface(x.saturating_add(w), scale);
    let y1 = to_surface(y.saturating_add(h), scale);
    [x0, y0, x1 - x0, y1 - y0]
}

/// What a new surface draws its first frame at, before the compositor says.
/// A popup opens on its parent's output, so its parent's scale, else 1.
pub(crate) fn initial(scales: bool, parent: Option<u32>) -> u32 {
    match (scales, parent) {
        (true, Some(at)) if at > 0 => at,
        _ => UNIT,
    }
}

/// The scale as a factor, what a scene multiplies its sizes by.
pub(crate) fn factor(scale: u32) -> f32 {
    scale as f32 / UNIT as f32
}

/// Tell the compositor how the next buffer maps onto `size`. Only what
/// changed is sent. Called before every commit of a buffer.
pub(crate) fn apply(scaler: &Scaler, wl: &WlSurface, sent: &mut Sent, size: [u32; 2], scale: u32) {
    match scaler {
        Scaler::Off => {}
        Scaler::Fractional { viewport, .. } => {
            if sent.dest != size && size[0] > 0 && size[1] > 0 {
                viewport.set_destination(size[0] as i32, size[1] as i32);
                sent.dest = size;
            }
        }
        Scaler::Integer => {
            let whole = (scale / UNIT).max(1);
            if sent.buffer_scale != whole {
                wl.set_buffer_scale(whole as i32);
                sent.buffer_scale = whole;
            }
        }
    }
}

/// Destroy the scaler's objects, before the surface they belong to.
pub(crate) fn destroy(scaler: Scaler) {
    if let Scaler::Fractional { fraction, viewport } = scaler {
        fraction.destroy();
        viewport.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_scale_is_identity() {
        for len in [0, 1, 7, 799, 3840] {
            assert_eq!(buffer_len(len, UNIT), len);
            assert_eq!(to_surface(len as i32, UNIT), len as i32);
        }
        assert_eq!(rect_to_surface([3, 4, 50, 60], UNIT), [3, 4, 50, 60]);
    }

    #[test]
    fn buffer_rounds_half_away_from_zero() {
        // The protocol's own example, 3x3 at 1.5 is 4.5.
        assert_eq!(buffer_len(3, 180), 5);
        assert_eq!(buffer_size([100, 50], 180), [150, 75]);
        assert_eq!(buffer_len(1, 192), 2, "1.6 rounds up");
        assert_eq!(buffer_len(1, 150), 1, "1.25 rounds down");
        assert_eq!(buffer_size([2400, 1350], 192), [3840, 2160]);
    }

    #[test]
    fn buffer_does_not_overflow() {
        assert_eq!(buffer_len(u32::MAX, 240), u32::MAX);
    }

    #[test]
    fn surface_coordinates_round_both_signs() {
        assert_eq!(to_surface(3, 240), 2, "1.5 rounds away from zero");
        assert_eq!(to_surface(-3, 240), -2);
        assert_eq!(to_surface(1, 240), 1, "0.5 rounds away from zero");
        assert_eq!(to_surface(-1, 240), -1);
        assert_eq!(to_surface(160, 192), 100);
    }

    #[test]
    fn a_zero_scale_does_not_divide_by_zero() {
        assert_eq!(to_surface(10, 0), 1200);
    }

    #[test]
    fn buffer_and_surface_round_trip_at_whole_scales() {
        for scale in [120, 240, 360] {
            for len in [0u32, 1, 17, 640, 2194] {
                let there = buffer_len(len, scale) as i32;
                assert_eq!(
                    to_surface(there, scale),
                    len as i32,
                    "len {len} scale {scale}"
                );
            }
        }
    }

    #[test]
    fn fractional_round_trip_stays_within_one() {
        let mut seed = 11u32;
        for _ in 0..2000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let len = (seed >> 12) % 5000;
            let scale = 120 + (seed >> 4) % 241;
            let back = to_surface(buffer_len(len, scale) as i32, scale);
            assert!(
                (back - len as i32).abs() <= 1,
                "len {len} scale {scale} back {back}"
            );
        }
    }

    #[test]
    fn touching_rects_still_touch() {
        let scale = 192;
        let left = rect_to_surface([0, 0, 101, 10], scale);
        let right = rect_to_surface([101, 0, 99, 10], scale);
        assert_eq!(left[0] + left[2], right[0]);
    }

    /// A popup's first frame is at its parent's scale, so it is not drawn
    /// at 1 and then again once the compositor says.
    #[test]
    fn a_popup_starts_at_its_parents_scale() {
        assert_eq!(initial(true, Some(210)), 210);
        assert_eq!(
            initial(true, None),
            UNIT,
            "a window or layer waits to be told"
        );
        assert_eq!(
            initial(false, Some(210)),
            UNIT,
            "a scene not opted in stays at 1"
        );
        assert_eq!(initial(true, Some(0)), UNIT);
    }

    #[test]
    fn to_buffer_scales_pointer() {
        assert_eq!(to_buffer(10.0, 192), 16.0);
        assert_eq!(to_buffer(10.0, UNIT), 10.0);
    }
}
