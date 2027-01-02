//! All rectangles are half-open physical pixels. The same crop is used by
//! DXGI, pointer hit testing and the native candidate-window placement.
use crate::mapping::image_point;
use anyremote_session::{WindowInfo, media::VideoHeader};

#[path = "popup_layout.rs"]
mod popup;
pub use popup::Popup;

/// Client area in local physical pixels and its containing monitor's DPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalViewport {
    pub size: [u32; 2],
    pub dpi: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub origin: [u32; 2],
    pub size: [u32; 2],
}

impl Crop {
    pub fn for_frame(header: &VideoHeader, mapped: bool) -> Self {
        let full = Self {
            origin: [0; 2],
            size: header.size,
        };
        let Some((_, geometry, _)) = header.mapping.window().filter(|_| mapped) else {
            return full;
        };
        // The native frame belongs to the local DWM. Menus and owned windows
        // can extend past it without changing the scale of its client pixels.
        Self::clipped(geometry.client, geometry.capture_origin, header.size).unwrap_or(full)
    }

    fn clipped(bounds: [i32; 4], source: [i32; 2], image: [u32; 2]) -> Option<Self> {
        let relative = |index: usize| {
            let axis = index % 2;
            (i64::from(bounds[index]) - i64::from(source[axis])).clamp(0, i64::from(image[axis]))
                as u32
        };
        let origin = [relative(0), relative(1)];
        let size = [
            relative(2).checked_sub(origin[0])?,
            relative(3).checked_sub(origin[1])?,
        ];
        (!size.contains(&0)).then_some(Self { origin, size })
    }

    pub fn point(self, local: [i32; 2], surface: [u32; 2]) -> Option<[i32; 2]> {
        let p = image_point(local, surface, self.size)?;
        Some([p[0] + self.origin[0] as i32, p[1] + self.origin[1] as i32])
    }

    pub fn signed_point(self, local: [i32; 2], surface: [u32; 2]) -> Option<[i32; 2]> {
        if surface.contains(&0) {
            return None;
        }
        let mut result = [0; 2];
        for axis in 0..2 {
            let offset = crate::mapping::image_offset(
                i64::from(local[axis]),
                surface[axis],
                self.size[axis],
            )?;
            result[axis] = i32::try_from(offset.checked_add(i64::from(self.origin[axis]))?).ok()?;
        }
        Some(result)
    }

    pub fn local_rect(self, rect: [i32; 4], surface: [u32; 2]) -> Option<[i32; 4]> {
        if self.size.contains(&0) || surface.contains(&0) || rect[0] > rect[2] || rect[1] > rect[3]
        {
            return None;
        }
        let mut result = [0; 4];
        for (index, edge) in rect.into_iter().enumerate() {
            let axis = index % 2;
            let offset = u32::try_from(edge).ok()?.checked_sub(self.origin[axis])?;
            if offset > self.size[axis] {
                return None;
            }
            let value = u64::from(offset) * u64::from(surface[axis]);
            // Keep zero-width TSF carets and round visible trailing edges outwards.
            let scaled = if index >= 2 && rect[index] != rect[axis] {
                value.div_ceil(u64::from(self.size[axis]))
            } else {
                value / u64::from(self.size[axis])
            };
            result[index] = i32::try_from(scaled).ok()?;
        }
        Some(result)
    }
}

/// Contain the image without changing its aspect ratio. The constraining
/// edge remains exact, including at fractional Windows display scales.
pub fn fit(image: [u32; 2], viewport: [u32; 2]) -> [u32; 2] {
    if image.contains(&0) || viewport.contains(&0) {
        return [0; 2];
    }
    let (w, h) = (u64::from(image[0]), u64::from(image[1]));
    let width_scaled = u64::from(viewport[0]) * h;
    let height_scaled = u64::from(viewport[1]) * w;
    // Windows rounds each axis of a DPI-scaled client independently. A
    // single scale can round to both requested axes when their half-pixel
    // rounding intervals overlap: |client_w * h - client_h * w| < (w+h)/2.
    if width_scaled.abs_diff(height_scaled) < (w + h).div_ceil(2) {
        return viewport;
    }
    if width_scaled <= height_scaled {
        [viewport[0], ((width_scaled / w) as u32).max(1)]
    } else {
        [((height_scaled / h) as u32).max(1), viewport[1]]
    }
}

/// Centered aspect-ratio-preserving destination rectangle (`[left, top, width, height]`)
/// in local physical view pixels for presenting `image` inside `viewport`.
pub fn fit_rect(image: [u32; 2], viewport: [u32; 2]) -> [u32; 4] {
    let fitted = fit(image, viewport);
    if fitted.contains(&0) {
        return [0, 0, 0, 0];
    }
    let ox = viewport[0].saturating_sub(fitted[0]) / 2;
    let oy = viewport[1].saturating_sub(fitted[1]) / 2;
    [ox, oy, fitted[0], fitted[1]]
}

pub fn scale(size: [u32; 2], to: u32, from: u32) -> [u32; 2] {
    size.map(|n| {
        ((u64::from(n) * u64::from(to) + u64::from(from) / 2) / u64::from(from.max(1)))
            .clamp(1, i32::MAX as u64) as u32
    })
}

pub fn local_client_extent(window: &WindowInfo, local_dpi: u32) -> [u32; 2] {
    // The host measures physical pixels after Windows has scaled a legacy
    // APP. Its process-visible DPI may still be 96 on a 144-DPI monitor.
    let rect = window.geometry.client;
    let physical = std::array::from_fn(|i| {
        (i64::from(rect[i + 2]) - i64::from(rect[i])).clamp(1, 16384) as u32
    });
    scale(physical, local_dpi, window.monitor_dpi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{geometry, header, surfaces};

    #[test]
    fn a_dpi_rounded_client_has_no_unmapped_edge_pixels() {
        for (source, local) in [
            ([528, 325], [660, 406]),
            ([325, 528], [406, 660]),
            ([427, 893], [534, 1116]),
        ] {
            assert_eq!(scale(source, 120, 96), local);
            let surface = fit(source, local);
            assert_eq!(surface, local);
            let crop = Crop {
                origin: [0, 0],
                size: source,
            };
            let corner = local.map(|n| n as i32 - 1);
            assert_eq!(
                crop.point(corner, surface),
                Some(source.map(|n| n as i32 - 1))
            );
        }
        // A genuinely wider viewport still has room beside the video.
        assert!(fit([528, 325], [700, 406])[0] < 700);
        assert_eq!(fit([100, 100], [101, 100]), [100, 100]);
    }

    #[test]
    fn true_client_and_owned_popups_survive_clipped_negative_monitor_geometry() {
        let mut frame = header(1, 1);
        frame.size = [420, 290];
        let root = geometry(&mut frame);
        root.capture_origin = [-1900, -100];
        root.window = [-1910, -110, -1490, 180];
        root.client = [-1896, -66, -1500, 172];
        assert_eq!(
            Crop::for_frame(&frame, true),
            Crop {
                origin: [4, 34],
                size: [396, 238]
            }
        );
        let mut dialog = surfaces(&mut frame)[0].clone();
        dialog.window_id = 2;
        dialog.geometry.window = [-1910, -130, -1780, -20];
        surfaces(&mut frame).push(dialog);
        assert_eq!(
            Crop::for_frame(&frame, true),
            Crop {
                origin: [4, 34],
                size: [396, 238]
            }
        );
        assert_eq!(Crop::for_frame(&frame, false).size, frame.size);
        let crop = Crop::for_frame(&frame, true);
        let popup = Popup::for_frame(&frame, crop).unwrap();
        assert_eq!(popup.bounds(crop, [594, 357]), [-6, -51, 174, 69]);
        // At 150% the top and left fragments meet at a rounded shared edge.
        assert_eq!(
            popup.region(crop, [594, 357]).collect::<Vec<_>>(),
            [[0, 0, 180, 51], [0, 51, 6, 120]]
        );
        assert_eq!(popup.point([-5, -50], crop, [594, 357]), Some([1, 1]));
        assert_eq!(popup.point([1, 1], crop, [594, 357]), None);
        assert_eq!(popup.caret([-1, 70, -1, 79], crop, [594, 357]), None);
    }

    #[test]
    fn contained_or_uncaptured_menus_need_no_extra_surface() {
        let mut frame = header(1, 1);
        let root = Crop::for_frame(&frame, true);
        let mut menu = surfaces(&mut frame)[0].clone();
        menu.window_id = 2;
        menu.geometry.window = [20, 20, 48, 52];
        surfaces(&mut frame).push(menu);
        assert!(Popup::for_frame(&frame, root).is_none());
        surfaces(&mut frame)[1].geometry.window = [101, 0, 110, 110];
        assert!(Popup::for_frame(&frame, root).is_none());
    }

    #[test]
    fn custom_drawn_title_pixels_remain_in_the_client() {
        let mut frame = header(1, 1);
        geometry(&mut frame).client = [0, 0, 100, 100];
        assert_eq!(
            Crop::for_frame(&frame, true),
            Crop {
                origin: [0, 0],
                size: [100, 100]
            }
        );
    }

    #[test]
    fn dpi_unaware_source_on_a_150_percent_monitor_is_not_scaled_twice() {
        let mut w = crate::test_support::window(true, 1);
        w.dpi = 96;
        w.monitor_dpi = 144;
        w.geometry.client = [-1920, 40, -1020, 640];
        assert_eq!(local_client_extent(&w, 144), [900, 600]);
        assert_eq!(local_client_extent(&w, 96), [600, 400]);
        assert_eq!(scale([600, 400], w.monitor_dpi, 96), [900, 600]);
    }

    #[test]
    fn fractional_dpi_aspect_fit_and_caret_use_the_same_cropped_pixels() {
        let crop = Crop {
            origin: [2, 58],
            size: [800, 600],
        };
        let surface = fit(crop.size, [1000, 801]);
        assert_eq!(surface, [1000, 750]);
        assert_eq!(crop.point([0, 0], surface), Some([2, 58]));
        assert_eq!(crop.point([999, 749], surface), Some([801, 657]));
        assert_eq!(crop.point([1000, 749], surface), None);
        assert_eq!(crop.signed_point([-24, 820], surface), Some([-17, 714]));
        assert_eq!(
            crop.local_rect([402, 358, 402, 366], surface),
            Some([500, 375, 500, 385])
        );
        assert_eq!(crop.local_rect([1, 60, 20, 80], surface), None);
        assert_eq!(fit([600, 900], [601, 1000]), [601, 901]);
        assert_eq!(fit([800, 600], [0, 100]), [0, 0]);
        assert_eq!(scale([800, 600], 144, 192), [600, 450]);
        assert_eq!(scale([600, 450], 192, 144), [800, 600]);
    }
}
