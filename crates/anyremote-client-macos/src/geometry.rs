//! Coordinate conversions between macOS AppKit (bottom-left logical points)
//! and AnyRemote's top-left physical pixel coordinate spaces.

use anyremote_client_core::platform::{DisplayScale, SurfaceRectPx, VirtualRectPx};

/// Logical point rectangle in AppKit coordinates (origin at bottom-left of the
/// primary screen or view).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppKitRectPt {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Converts a top-left physical pixel rectangle inside a surface into an AppKit
/// bottom-left logical point rectangle within a view of height `view_height_px`.
pub fn surface_px_to_appkit_view_pt(
    rect: SurfaceRectPx,
    view_height_px: i32,
    scale: DisplayScale,
) -> AppKitRectPt {
    let s = f64::from(scale.factor());
    let width = f64::from(rect.width().max(0)) / s;
    let height = f64::from(rect.height().max(0)) / s;
    let x = f64::from(rect.left) / s;
    let y = f64::from(view_height_px.saturating_sub(rect.bottom)) / s;
    AppKitRectPt {
        x,
        y,
        width,
        height,
    }
}

/// Converts a top-left global virtual screen pixel rectangle into AppKit global
/// screen point coordinates given the primary display height in logical points.
pub fn virtual_px_to_appkit_screen_pt(
    rect: VirtualRectPx,
    primary_display_height_pt: f64,
    scale: DisplayScale,
) -> AppKitRectPt {
    let s = f64::from(scale.factor());
    let x = f64::from(rect.left) / s;
    let width = f64::from(rect.right.saturating_sub(rect.left).max(0)) / s;
    let height = f64::from(rect.bottom.saturating_sub(rect.top).max(0)) / s;
    let top_pt = f64::from(rect.top) / s;
    let y = primary_display_height_pt - (top_pt + height);
    AppKitRectPt {
        x,
        y,
        width,
        height,
    }
}

/// Converts an AppKit global screen point rectangle back into top-left global
/// virtual screen physical pixels.
pub fn appkit_screen_pt_to_virtual_px(
    rect: AppKitRectPt,
    primary_display_height_pt: f64,
    scale: DisplayScale,
) -> VirtualRectPx {
    let s = f64::from(scale.factor());
    let top_pt = primary_display_height_pt - (rect.y + rect.height);
    let left = (rect.x * s).round() as i32;
    let top = (top_pt * s).round() as i32;
    let right = ((rect.x + rect.width) * s).round() as i32;
    let bottom = ((top_pt + rect.height) * s).round() as i32;
    VirtualRectPx::new(left, top, right, bottom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retina_2x_surface_and_screen_coordinates_round_trip_cleanly() {
        let scale = DisplayScale::new(2.0);
        let caret = SurfaceRectPx::new(20, 40, 24, 72);
        let view_pt = surface_px_to_appkit_view_pt(caret, 200, scale);
        assert_eq!(
            view_pt,
            AppKitRectPt {
                x: 10.0,
                y: 64.0,
                width: 2.0,
                height: 16.0,
            }
        );

        let screen = VirtualRectPx::new(200, 100, 1000, 700);
        let appkit = virtual_px_to_appkit_screen_pt(screen, 900.0, scale);
        assert_eq!(
            appkit,
            AppKitRectPt {
                x: 100.0,
                y: 550.0,
                width: 400.0,
                height: 300.0,
            }
        );
        assert_eq!(appkit_screen_pt_to_virtual_px(appkit, 900.0, scale), screen);
    }

    #[test]
    fn multi_monitor_negative_coordinates_preserve_sign() {
        let scale = DisplayScale::new(1.0);
        let left_monitor_window = VirtualRectPx::new(-1280, 50, -280, 650);
        let appkit = virtual_px_to_appkit_screen_pt(left_monitor_window, 1080.0, scale);
        assert_eq!(
            appkit_screen_pt_to_virtual_px(appkit, 1080.0, scale),
            left_monitor_window
        );
    }
}
