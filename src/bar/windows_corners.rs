//! Some Windows OpenGL surfaces display transparent pixels as black. Limit
//! the native bar to the same rounded rectangle as its egui panel.

use std::num::NonZeroIsize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    left: i32,
    top: i32,
    right_exclusive: i32,
    bottom_exclusive: i32,
    diameter: i32,
}

impl Shape {
    fn from_physical_rect(
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        scale: f32,
        radius: u8,
    ) -> Option<Self> {
        if !scale.is_finite() || scale <= 0.0 || left < 0 || top < 0 || width <= 0 || height <= 0 {
            return None;
        }
        let raw_diameter = (2.0 * f32::from(radius) * scale).round();
        if !raw_diameter.is_finite() {
            return None;
        }
        let diameter = (raw_diameter as i32).min(width).min(height);
        // Only CreateRoundRectRgn needs an extra pixel on the right and bottom.
        let extra = i32::from(diameter > 0);
        Some(Self {
            left,
            top,
            right_exclusive: left.checked_add(width)?.checked_add(extra)?,
            bottom_exclusive: top.checked_add(height)?.checked_add(extra)?,
            diameter,
        })
    }
}

#[derive(Default)]
pub(super) struct BarRegion {
    applied: Option<(NonZeroIsize, Shape)>,
}

impl BarRegion {
    pub(super) fn is_applied(&self) -> bool {
        self.applied.is_some()
    }

    /// Update the cached region for `hwnd` when the window handle or rounded
    /// client bounds change. Returns `true` when `is_applied()` transitions
    /// from `false` to `true` so callers can trigger a repaint for `clear_color`.
    fn sync_with(
        &mut self,
        hwnd: NonZeroIsize,
        shape: Option<Shape>,
        apply: impl FnOnce(NonZeroIsize, Shape) -> bool,
    ) -> bool {
        // Never report a previous HWND's region as active on a different HWND.
        if self
            .applied
            .is_some_and(|(applied_hwnd, _)| applied_hwnd != hwnd)
        {
            self.applied = None;
        }
        let Some(shape) = shape else {
            return false;
        };
        let key = (hwnd, shape);
        if self.applied == Some(key) {
            return false;
        }
        let was_applied = self.applied.is_some();
        if apply(hwnd, shape) {
            self.applied = Some(key);
            !was_applied
        } else {
            false
        }
    }

    /// Install the initial region while the window is still hidden so the very
    /// first frame clears against `palette.border` and never flashes black corners.
    #[cfg(windows)]
    pub(super) fn sync_initial(
        &mut self,
        window: &impl raw_window_handle::HasWindowHandle,
        scale: f32,
        radius: u8,
    ) {
        self.sync_handle(window, scale, radius, false);
    }

    #[cfg(windows)]
    pub(super) fn sync(&mut self, frame: &eframe::Frame, ctx: &eframe::egui::Context, radius: u8) {
        if self.sync_handle(frame, ctx.pixels_per_point(), radius, true) {
            // `eframe` calls `clear_color()` before `ui()`, so request one more
            // frame whenever the region first activates to avoid a black fringe.
            ctx.request_repaint();
        }
    }

    #[cfg(windows)]
    fn sync_handle(
        &mut self,
        handle: &impl raw_window_handle::HasWindowHandle,
        scale: f32,
        radius: u8,
        redraw: bool,
    ) -> bool {
        use raw_window_handle::RawWindowHandle;

        let Ok(handle) = handle.window_handle() else {
            return false;
        };
        let RawWindowHandle::Win32(window) = handle.as_raw() else {
            return false;
        };
        // Read the current physical Win32 client bounds rather than the next
        // size queued by `fit_size`, skipping minimized windows.
        let shape = client_bounds_in_window(window.hwnd).and_then(|(left, top, width, height)| {
            Shape::from_physical_rect(left, top, width, height, scale, radius)
        });
        self.sync_with(window.hwnd, shape, |hwnd, shape| {
            apply_region(hwnd, shape, redraw)
        })
    }
}

#[cfg(windows)]
fn client_bounds_in_window(hwnd: NonZeroIsize) -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, IsIconic},
    };

    let hwnd = hwnd.get() as HWND;
    // SAFETY: `hwnd` is owned by the eframe UI thread and out-pointers are stack locals.
    unsafe {
        if IsIconic(hwnd) != 0 {
            return None;
        }
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut window = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut origin = POINT { x: 0, y: 0 };
        if GetClientRect(hwnd, &mut client) == 0
            || GetWindowRect(hwnd, &mut window) == 0
            || ClientToScreen(hwnd, &mut origin) == 0
        {
            return None;
        }
        let left = origin.x.checked_sub(window.left)?;
        let top = origin.y.checked_sub(window.top)?;
        let width = client.right.checked_sub(client.left)?;
        let height = client.bottom.checked_sub(client.top)?;
        Some((left, top, width, height))
    }
}

#[cfg(windows)]
fn apply_region(hwnd: NonZeroIsize, shape: Shape, redraw: bool) -> bool {
    use windows_sys::Win32::{
        Foundation::HWND,
        Graphics::Gdi::{CreateRectRgn, CreateRoundRectRgn, DeleteObject, SetWindowRgn},
    };

    // SAFETY: `hwnd` is this undecorated window on the UI thread. All bounds
    // were overflow-checked in `Shape::from_physical_rect`, and Windows takes
    // ownership of `region` only when `SetWindowRgn` returns non-zero.
    unsafe {
        let region = if shape.diameter == 0 {
            CreateRectRgn(
                shape.left,
                shape.top,
                shape.right_exclusive,
                shape.bottom_exclusive,
            )
        } else {
            CreateRoundRectRgn(
                shape.left,
                shape.top,
                shape.right_exclusive,
                shape.bottom_exclusive,
                shape.diameter,
                shape.diameter,
            )
        };
        if region.is_null() {
            return false;
        }
        if SetWindowRgn(hwnd.get() as HWND, region, i32::from(redraw)) == 0 {
            DeleteObject(region);
            false
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_BAR_CORNER_RADIUS as BAR_RADIUS;

    #[test]
    fn collapsed_pill_has_half_circle_ends_and_the_panel_keeps_them() {
        let pill = Shape::from_physical_rect(0, 0, 540, 75, 1.5, BAR_RADIUS).unwrap();
        assert_eq!(
            (
                pill.left,
                pill.top,
                pill.right_exclusive,
                pill.bottom_exclusive,
                pill.diameter
            ),
            (0, 0, 541, 76, 75)
        );
        let panel = Shape::from_physical_rect(0, 0, 1128, 263, 1.5, BAR_RADIUS).unwrap();
        assert_eq!(panel.diameter, pill.diameter);
    }

    #[test]
    fn physical_bounds_handle_scales_offsets_clamping_and_invalid_inputs() {
        let shape = Shape::from_physical_rect(0, 0, 1128, 263, 1.5, BAR_RADIUS).unwrap();
        assert_eq!((shape.right_exclusive, shape.bottom_exclusive), (1129, 264));
        for (scale, diameter) in [(1.0, 50), (1.25, 63), (1.75, 88), (2.0, 100)] {
            assert_eq!(
                Shape::from_physical_rect(0, 0, 1128, 263, scale, BAR_RADIUS)
                    .unwrap()
                    .diameter,
                diameter
            );
        }

        // Non-zero client origin in window coordinates shifts both ends cleanly.
        let shifted = Shape::from_physical_rect(1, 2, 540, 75, 1.5, BAR_RADIUS).unwrap();
        assert_eq!(
            (
                shifted.left,
                shifted.top,
                shifted.right_exclusive,
                shifted.bottom_exclusive,
                shifted.diameter
            ),
            (1, 2, 542, 78, 75)
        );

        // Short windows clamp the ellipse diameter to the smaller side.
        let short = Shape::from_physical_rect(0, 0, 540, 60, 1.5, BAR_RADIUS).unwrap();
        assert_eq!(short.diameter, 60);

        // Zero, negative, non-finite, and overflowing inputs are rejected.
        assert_eq!(
            Shape::from_physical_rect(0, 0, 0, 75, 1.5, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, 0, 540, 0, 1.5, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(-1, 0, 540, 75, 1.5, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, -1, 540, 75, 1.5, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, 0, 540, 75, 0.0, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, 0, 540, 75, -1.5, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, 0, 540, 75, f32::NAN, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, 0, 540, 75, f32::INFINITY, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(0, 0, i32::MAX, 75, 1.5, BAR_RADIUS),
            None
        );
        assert_eq!(
            Shape::from_physical_rect(10, 0, i32::MAX - 10, 75, 1.5, BAR_RADIUS),
            None
        );
    }

    #[test]
    fn reloading_square_corners_replaces_the_rounded_region_on_the_same_window() {
        let hwnd = NonZeroIsize::new(1).unwrap();
        let mut region = BarRegion::default();
        for (radius, diameter, right, bottom) in
            [(12, 36, 542, 78), (0, 0, 541, 77), (25, 75, 542, 78)]
        {
            let shape = Shape::from_physical_rect(1, 2, 540, 75, 1.5, radius);
            let mut applied = None;
            region.sync_with(hwnd, shape, |_, shape| {
                applied = Some((
                    shape.diameter,
                    shape.right_exclusive,
                    shape.bottom_exclusive,
                ));
                true
            });
            assert_eq!(applied, Some((diameter, right, bottom)));
        }
    }

    #[test]
    fn region_cache_tracks_application_retries_and_hwnd_changes() {
        let hwnd_a = NonZeroIsize::new(0x1000).unwrap();
        let hwnd_b = NonZeroIsize::new(0x2000).unwrap();
        let pill = Shape::from_physical_rect(0, 0, 540, 75, 1.5, BAR_RADIUS).unwrap();
        let panel = Shape::from_physical_rect(0, 0, 720, 400, 1.5, BAR_RADIUS).unwrap();

        let mut region = BarRegion::default();
        assert!(!region.is_applied());

        // Failed initial apply does not mark applied or request a repaint.
        let mut calls = 0;
        assert!(!region.sync_with(hwnd_a, Some(pill), |_, _| {
            calls += 1;
            false
        }));
        assert_eq!(calls, 1);
        assert!(!region.is_applied());

        // First successful apply transitions false -> true and requests a repaint.
        assert!(region.sync_with(hwnd_a, Some(pill), |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 2);
        assert!(region.is_applied());

        // Identical key is a cache hit with zero Win32 calls.
        assert!(!region.sync_with(hwnd_a, Some(pill), |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 2);

        // Minimized / missing bounds on the same HWND keep existing applied state.
        assert!(!region.sync_with(hwnd_a, None, |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 2);
        assert!(region.is_applied());

        // Failed resize preserves is_applied() for the old region and retries next frame.
        assert!(!region.sync_with(hwnd_a, Some(panel), |_, _| {
            calls += 1;
            false
        }));
        assert_eq!(calls, 3);
        assert!(region.is_applied());
        assert!(!region.sync_with(hwnd_a, Some(panel), |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 4);
        assert!(region.is_applied());

        // Switching to a new HWND clears stale applied state even if unavailable/failing.
        assert!(!region.sync_with(hwnd_b, None, |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 4);
        assert!(!region.is_applied());

        // First successful apply on the new HWND requests a repaint again.
        assert!(region.sync_with(hwnd_b, Some(pill), |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 5);
        assert!(region.is_applied());
    }
}
