//! A local capture may leave the video HWND. APP-view motion is still
//! confined to the original authorized remote client and its visible pixels.
use crate::input_gate::{hit_surface, in_view};
use anyremote_input::Button;
use anyremote_session::media::{VideoHeader, ViewMapping};

/// Dropping the middle sample must preserve backwards motion and corners.
/// Allow one pixel of raster rounding along a straight diagonal.
pub fn redundant_move(start: [i32; 2], middle: [i32; 2], end: [i32; 2]) -> bool {
    if !(0..2).all(|axis| {
        (start[axis].min(end[axis])..=start[axis].max(end[axis])).contains(&middle[axis])
    }) {
        return false;
    }
    let [dx, dy] = [0, 1].map(|i| i128::from(end[i]) - i128::from(start[i]));
    let [mx, my] = [0, 1].map(|i| i128::from(middle[i]) - i128::from(start[i]));
    (dx * my - dy * mx).abs() <= dx.abs().max(dy.abs())
}

/// Image-space basis of a physical DOWN. A queued move can arrive after the
/// viewer has moved, painted a newer frame, or already dispatched button-up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PressOrigin {
    pub screen: [i32; 2],
    /// Physical pixel in the surface that painted DOWN. Keeping this pixel
    /// preserves the sampling phase when the viewer and video sizes differ.
    pub local: [i32; 2],
    pub image: [i32; 2],
    pub pixels: [u32; 2],
    pub extent: [u32; 2],
}

impl PressOrigin {
    pub fn point(self, screen: [i32; 2]) -> Option<[i32; 2]> {
        let axis = |i: usize| {
            let delta = i64::from(screen[i]) - i64::from(self.screen[i]);
            let local = i64::from(self.local[i]);
            let project = |p| crate::mapping::image_offset(p, self.extent[i], self.pixels[i]);
            let offset = project(local + delta)?.checked_sub(project(local)?)?;
            i32::try_from(i64::from(self.image[i]).checked_add(offset)?).ok()
        };
        Some([axis(0)?, axis(1)?])
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Target {
    attachment: u64,
    window: Option<u64>,
    /// Half-open client rectangle in the presented canvas.
    bounds: [i32; 4],
    layout: u64,
}

impl Target {
    fn from_frame(frame: &VideoHeader, window: Option<u64>) -> Option<Self> {
        let (bounds, layout) = match (&frame.mapping, window) {
            (ViewMapping::Window { surfaces, .. }, Some(id)) => {
                let surface = surfaces.iter().find(|s| s.window_id == id && s.enabled)?;
                let geometry = &surface.geometry;
                let bounds = std::array::from_fn(|i| {
                    let axis = i % 2;
                    (i64::from(geometry.client[i]) - i64::from(geometry.capture_origin[axis]))
                        .clamp(0, i64::from(frame.size[axis])) as i32
                });
                (bounds, geometry.layout_revision)
            }
            (ViewMapping::Desktop { revision, .. }, None) => (
                [0, 0, frame.size[0] as i32, frame.size[1] as i32],
                *revision,
            ),
            _ => return None,
        };
        (bounds[0] < bounds[2] && bounds[1] < bounds[3]).then_some(Self {
            attachment: frame.attachment,
            window,
            bounds,
            layout,
        })
    }

    fn nearest(&self, frame: &VideoHeader, point: [i32; 2]) -> Option<[i32; 2]> {
        if Self::from_frame(frame, self.window).as_ref() != Some(self) {
            return None;
        }
        let p = [
            point[0].clamp(self.bounds[0], self.bounds[2] - 1),
            point[1].clamp(self.bounds[1], self.bounds[3] - 1),
        ];
        let surface = hit_surface(p, frame.size, frame.mapping.surfaces()).map(|s| s.window_id);
        (surface == self.window && in_view(p, frame.size, &frame.mapping)).then_some(p)
    }
}

#[derive(Default)]
pub struct Drag {
    target: Option<Target>,
    last: [i32; 2],
    buttons: Vec<Button>,
}

impl Drag {
    pub fn down(&mut self, frame: &VideoHeader, point: [i32; 2], button: Button) -> bool {
        if !in_view(point, frame.size, &frame.mapping) {
            return false;
        }
        let window = hit_surface(point, frame.size, frame.mapping.surfaces()).map(|s| s.window_id);
        let Some(target) = Target::from_frame(frame, window) else {
            return false;
        };
        if self.target.as_ref().is_some_and(|old| old != &target) {
            return false;
        }
        self.target = Some(target);
        self.last = point;
        if !self.buttons.contains(&button) {
            self.buttons.push(button);
        }
        true
    }

    /// Signed outside motion saturates at the original target's client edge.
    /// A popup covering that edge freezes motion until a legal pixel returns.
    pub fn motion(&mut self, frame: &VideoHeader, point: [i32; 2]) -> Option<[i32; 2]> {
        let p = self.target.as_ref()?.nearest(frame, point)?;
        if p == self.last {
            return None;
        }
        self.last = p;
        Some(p)
    }
    pub fn owns(&self, button: Button) -> bool {
        self.buttons.contains(&button)
    }
    pub fn held(&self) -> bool {
        self.target.is_some()
    }
    /// Preserve the final motion and the button transition as two ordered inputs.
    /// On a desktop, a missing or replaced video has no drop coordinate.
    pub fn finish(
        &mut self,
        frame: &VideoHeader,
        button: Button,
        visible: Option<[i32; 2]>,
        signed: Option<[i32; 2]>,
    ) -> (Option<[i32; 2]>, Option<[i32; 2]>) {
        let desktop = matches!(frame.mapping, ViewMapping::Desktop { .. });
        if desktop
            && (visible.is_none()
                || !self.owns(button)
                || self.target.as_ref() != Target::from_frame(frame, None).as_ref())
        {
            self.up(button);
            return (None, None);
        }
        let motion = if self.owns(button) {
            signed.and_then(|point| self.motion(frame, point))
        } else {
            None
        };
        (motion, self.up(button).or(visible))
    }
    /// The host releases the button in place. Keep the actual last legal
    /// coordinate on the wire and never invent a move on a stale route.
    fn up(&mut self, button: Button) -> Option<[i32; 2]> {
        if !self.buttons.contains(&button) {
            return None;
        }
        self.buttons.retain(|b| *b != button);
        if self.buttons.is_empty() {
            self.target = None;
        }
        Some(self.last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header, surfaces};

    #[test]
    fn desktop_release_uses_the_physical_endpoint_even_without_a_final_move() {
        let mut frame = header(1, 1);
        frame.mapping = ViewMapping::Desktop {
            display_id: 7,
            revision: 1,
            bounds: [-100, 0, 0, 100],
            dpi: 96,
        };
        let mut drag = Drag::default();
        let button = Button::Left;
        let endpoint = Some([80, 35]);
        assert!(drag.down(&frame, [10, 10], button));
        assert_eq!(drag.motion(&frame, [45, 20]), Some([45, 20]));
        assert_eq!(
            drag.finish(&frame, button, endpoint, endpoint),
            (endpoint, endpoint)
        );
        assert!(!drag.held());

        // A missing landing must not release at the previous accepted pixel.
        assert!(drag.down(&frame, [10, 10], button));
        assert_eq!(drag.finish(&frame, button, None, None), (None, None));
        assert!(!drag.held());

        assert!(drag.down(&frame, [10, 10], button));
        frame.attachment += 1;
        assert_eq!(
            drag.finish(&frame, button, endpoint, endpoint),
            (None, None)
        );
        assert!(!drag.held());
    }

    #[test]
    fn press_coordinates_stay_signed_at_fractional_scale_and_reject_unrepresentable_motion() {
        let origin = PressOrigin {
            screen: [-1600, -200],
            local: [12, 7],
            image: [8, 5],
            pixels: [200, 120],
            extent: [300, 180],
        };
        assert_eq!(origin.point(origin.screen), Some(origin.image));
        assert_eq!(origin.point([-1630, -245]), Some([-12, -25]));
        assert_eq!(origin.point([-1585, -182]), Some([18, 17]));
        let degenerate = PressOrigin {
            extent: [0, 180],
            ..origin
        };
        assert_eq!(degenerate.point(origin.screen), None);
        let extreme = PressOrigin {
            screen: [i32::MIN, 0],
            pixels: [u32::MAX, 1],
            extent: [1, 1],
            ..origin
        };
        assert_eq!(extreme.point([i32::MAX, 0]), None);
    }

    #[test]
    fn captured_pixel_agrees_with_the_painted_crop_on_both_sides_of_every_edge() {
        use crate::viewport::Crop;
        for (pixels, extent) in [([8, 8], [16, 16]), ([9, 13], [6, 9]), ([11, 7], [8, 12])] {
            let crop = Crop {
                origin: [13, 17],
                size: pixels,
            };
            for y in 0..extent[1] as i32 {
                for x in 0..extent[0] as i32 {
                    let local = [x, y];
                    let screen = [-1930 + x, 1080 + y];
                    let origin = PressOrigin {
                        screen,
                        local,
                        image: crop.point(local, extent).unwrap(),
                        pixels,
                        extent,
                    };
                    for end in [
                        [-1, y],
                        [0, y],
                        [extent[0] as i32, y],
                        [x, -1],
                        [x, extent[1] as i32],
                        [1, 1],
                    ] {
                        assert_eq!(
                            origin.point([-1930 + end[0], 1080 + end[1]]),
                            crop.signed_point(end, extent)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn held_motion_reaches_the_last_legal_pixel_and_up_releases_there() {
        let frame = header(1, 1);
        let mut drag = Drag::default();
        assert!(drag.down(&frame, [20, 30], Button::Left));
        assert_eq!(drag.motion(&frame, [600, -200]), Some([99, 0]));
        assert_eq!(drag.motion(&frame, [800, -300]), None);
        assert_eq!(drag.up(Button::Left), Some([99, 0]));
        assert!(!drag.held());
        assert_eq!(drag.motion(&frame, [800, 90]), None);
        assert_eq!(drag.up(Button::Left), None);
    }
    #[test]
    fn occlusion_or_replacement_cannot_redirect_captured_motion() {
        let mut frame = header(1, 1);
        let mut drag = Drag::default();
        assert!(drag.down(&frame, [20, 20], Button::Left));
        assert!(drag.down(&frame, [20, 20], Button::Right));
        let mut cover = surfaces(&mut frame)[0].clone();
        cover.window_id += 1;
        cover.geometry.window = [70, 0, 100, 100];
        surfaces(&mut frame).insert(0, cover);
        assert_eq!(drag.motion(&frame, [180, 50]), None);
        assert_eq!(drag.motion(&frame, [66, 50]), Some([66, 50]));
        assert_eq!(drag.up(Button::Right), Some([66, 50]));
        assert!(drag.owns(Button::Left));
        frame.attachment += 1;
        assert_eq!(drag.motion(&frame, [-2, 59]), None);
        assert_eq!(drag.up(Button::Left), Some([66, 50]));
    }
}
