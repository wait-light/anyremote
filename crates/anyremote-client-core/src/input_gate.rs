use anyremote_session::media::{SurfaceMapping, ViewMapping};

pub fn input_ready(mapping: &ViewMapping) -> bool {
    match mapping {
        ViewMapping::Desktop { .. } => true,
        ViewMapping::Window { surfaces, .. } => surfaces
            .iter()
            .any(|surface| surface.enabled && surface.foreground),
    }
}

/// Desktop views include the taskbar and nonclient pixels; APP views only admit
/// the topmost authorized surface's enabled client area.
pub fn in_view(point: [i32; 2], size: [u32; 2], mapping: &ViewMapping) -> bool {
    match mapping {
        ViewMapping::Desktop { .. } => {
            (0..2).all(|axis| point[axis] >= 0 && (point[axis] as u32) < size[axis])
        }
        ViewMapping::Window { surfaces, .. } => in_client(point, size, surfaces),
    }
}

/// Resolve the frontmost window, including disabled windows and nonclient areas.
/// Those areas block surfaces below them rather than allowing click-through.
pub fn hit_surface(
    point: [i32; 2],
    size: [u32; 2],
    surfaces: &[SurfaceMapping],
) -> Option<&SurfaceMapping> {
    if (0..2).any(|axis| point[axis] < 0 || point[axis] as u32 >= size[axis]) {
        return None;
    }
    surfaces.iter().find(|surface| {
        contains(
            point,
            surface.geometry.capture_origin,
            surface.geometry.window,
        )
    })
}

fn contains(point: [i32; 2], origin: [i32; 2], rect: [i32; 4]) -> bool {
    (0..2).all(|axis| {
        let screen = i64::from(origin[axis]) + i64::from(point[axis]);
        screen >= i64::from(rect[axis]) && screen < i64::from(rect[axis + 2])
    })
}

/// Whether an image pixel belongs to the topmost surface's enabled client area.
/// This gate is for positioning/presses; an owned button UP must not be dropped
/// merely because its pointer moved outside this rectangle.
pub fn in_client(point: [i32; 2], size: [u32; 2], surfaces: &[SurfaceMapping]) -> bool {
    hit_surface(point, size, surfaces).is_some_and(|surface| {
        surface.enabled
            && contains(
                point,
                surface.geometry.capture_origin,
                surface.geometry.client,
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::Geometry;

    fn geometry(origin: [i32; 2], client: [i32; 4]) -> [SurfaceMapping; 1] {
        [SurfaceMapping {
            window_id: 1,
            enabled: true,
            foreground: true,
            capture_timestamp_100ns: 1,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [i32::MIN, i32::MIN, i32::MAX, i32::MAX],
                client,
                capture_origin: origin,
            },
        }]
    }

    #[test]
    fn live_capture_title_and_borders_are_not_client_input() {
        let geometry = geometry([51, 80], [53, 138, 367, 347]);
        let size = [318, 269];
        assert!(in_client([2, 58], size, &geometry));
        assert!(in_client([315, 266], size, &geometry));
        assert!(!in_client([100, 20], size, &geometry));
        assert!(!in_client([1, 100], size, &geometry));
        assert!(!in_client([316, 100], size, &geometry));
        assert!(!in_client([100, 267], size, &geometry));
    }

    #[test]
    fn negative_monitor_coordinates_and_clipped_capture_stay_physical() {
        let geometry = geometry([-1920, -200], [-1912, -170, -1500, 300]);
        assert!(in_client([8, 30], [300, 300], &geometry));
        assert!(in_client([299, 299], [300, 300], &geometry));
        assert!(!in_client([300, 299], [300, 300], &geometry));
        assert!(!in_client([-1, 30], [300, 300], &geometry));
        assert!(!in_client([8, 29], [300, 300], &geometry));
    }

    #[test]
    fn invalid_or_overflowing_geometry_never_wraps_into_the_client() {
        let overflowing = geometry([i32::MAX, i32::MIN], [0, 0, 100, 100]);
        assert!(!in_client([100, 100], [200, 200], &overflowing));
        let empty = geometry([0, 0], [20, 20, 20, 30]);
        assert!(!in_client([20, 25], [100, 100], &empty));
        let normal = geometry([0, 0], [0, 0, 100, 100]);
        assert!(!in_client([0, 0], [0, 100], &normal));
    }

    #[test]
    fn topmost_disabled_or_nonclient_surface_blocks_underlying_root() {
        let mut root = geometry([0, 0], [0, 0, 100, 100])[0].clone();
        root.geometry.window = [0, 0, 100, 100];
        let mut popup = root.clone();
        popup.window_id = 2;
        popup.geometry.window = [20, 20, 70, 70];
        popup.geometry.client = [22, 30, 68, 68];
        let mut surfaces = vec![popup, root];
        assert!(!in_client([40, 25], [100, 100], &surfaces));
        assert!(in_client([40, 40], [100, 100], &surfaces));
        surfaces[0].enabled = false;
        assert!(!in_client([40, 40], [100, 100], &surfaces));
        assert!(in_client([10, 10], [100, 100], &surfaces));
        surfaces.reverse();
        assert!(in_client([40, 40], [100, 100], &surfaces));
    }

    #[test]
    fn popup_outside_root_and_empty_canvas_have_distinct_routing() {
        let mut root = geometry([-20, -20], [0, 0, 60, 60])[0].clone();
        root.geometry.window = [0, 0, 60, 60];
        let mut popup = root.clone();
        popup.window_id = 2;
        popup.geometry.window = [-20, -20, 20, 20];
        popup.geometry.client = popup.geometry.window;
        let surfaces = vec![popup, root];
        assert!(in_client([5, 5], [100, 100], &surfaces));
        assert!(!in_client([90, 90], [100, 100], &surfaces));
        assert!(!in_client([5, 5], [100, 100], &[]));
    }
}
