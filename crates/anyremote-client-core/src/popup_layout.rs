//! The host has already composited the window family in z order. Present its
//! outlying pixels as one shaped, owned window anchored to the root image.
use super::Crop;
use anyremote_session::media::VideoHeader;

type Rect = [i32; 4];

#[derive(Clone, PartialEq, Eq)]
pub struct Popup {
    pub crop: Crop,
    /// Disjoint from the root client. Members can overlap each other.
    parts: Vec<Rect>,
}

fn edges(crop: Crop) -> Rect {
    [
        crop.origin[0] as i32,
        crop.origin[1] as i32,
        (crop.origin[0] + crop.size[0]) as i32,
        (crop.origin[1] + crop.size[1]) as i32,
    ]
}

fn nonempty(r: &Rect) -> bool {
    r[0] < r[2] && r[1] < r[3]
}

fn contained(r: Rect, outer: Rect) -> bool {
    r[0] >= outer[0] && r[1] >= outer[1] && r[2] <= outer[2] && r[3] <= outer[3]
}

/// Use the same pixel-center convention as pointer dispatch. A shared edge
/// rounds to the same pixel even when it lies to the left/above the root.
fn project(rect: Rect, root: Crop, extent: [u32; 2]) -> Rect {
    std::array::from_fn(|index| {
        let axis = index % 2;
        let width = i64::from(root.size[axis]);
        let relative = i64::from(rect[index]) - i64::from(root.origin[axis]);
        let scaled = (2 * relative * i64::from(extent[axis]) + width - 1).div_euclid(2 * width);
        scaled.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    })
}

impl Popup {
    pub fn for_frame(header: &VideoHeader, root: Crop) -> Option<Self> {
        let (id, geometry, surfaces) = header.mapping.window()?;
        let [left, top, right, bottom] = edges(root);
        let mut parts = Vec::new();
        for surface in surfaces.iter().filter(|s| s.window_id != id) {
            let Some(crop) = Crop::clipped(
                surface.geometry.window,
                geometry.capture_origin,
                header.size,
            ) else {
                continue;
            };
            let [l, t, r, b] = edges(crop);
            // Top / bottom strips, and the remaining sides within root height.
            parts.extend(
                [
                    [l, t, r, b.min(top)],
                    [l, t.max(bottom), r, b],
                    [l, t.max(top), r.min(left), b.min(bottom)],
                    [l.max(right), t.max(top), r, b.min(bottom)],
                ]
                .into_iter()
                .filter(nonempty),
            );
        }
        let b = parts.iter().copied().reduce(|a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        })?;
        Some(Self {
            crop: Crop {
                origin: [b[0] as u32, b[1] as u32],
                size: [(b[2] - b[0]) as u32, (b[3] - b[1]) as u32],
            },
            parts,
        })
    }

    pub fn bounds(&self, root: Crop, extent: [u32; 2]) -> Rect {
        project(edges(self.crop), root, extent)
    }

    pub fn region(&self, root: Crop, extent: [u32; 2]) -> impl Iterator<Item = Rect> + '_ {
        let [left, top, ..] = self.bounds(root, extent);
        self.parts
            .iter()
            .map(move |&part| {
                let [l, t, r, b] = project(part, root, extent);
                [l - left, t - top, r - left, b - top]
            })
            .filter(nonempty)
    }

    /// Convert a root-relative input point through the actual overflow
    /// swapchain, whose rounded local bounds can differ by one physical pixel.
    pub fn point(&self, local: [i32; 2], root: Crop, extent: [u32; 2]) -> Option<[i32; 2]> {
        let [l, t, r, b] = self.bounds(root, extent);
        let local = [local[0].checked_sub(l)?, local[1].checked_sub(t)?];
        let point = self.crop.point(local, [(r - l) as u32, (b - t) as u32])?;
        self.parts
            .iter()
            .any(|part| contained([point[0], point[1], point[0] + 1, point[1] + 1], *part))
            .then_some(point)
    }

    pub fn caret(&self, rect: Rect, root: Crop, extent: [u32; 2]) -> Option<Rect> {
        // The IME has already validated the caret's surface and frame. A
        // candidate may straddle the root boundary inside an owned dialog.
        let [l, t, r, b] = self.bounds(root, extent);
        if r <= l || b <= t || rect[0] > rect[2] || rect[1] >= rect[3] {
            return None;
        }
        if self.parts.iter().any(|&part| contained(rect, part)) {
            let [x, y, x2, y2] = self
                .crop
                .local_rect(rect, [(r - l) as u32, (b - t) as u32])?;
            return Some([l + x, t + y, l + x2, t + y2]);
        }
        // A caret crossing the root edge must still be inside the displayed
        // canvas, with both its ends on the mapped family.
        let on_family = |point| {
            contained(point, edges(root)) || self.parts.iter().any(|&part| contained(point, part))
        };
        (on_family([rect[0], rect[1], rect[0], rect[1]])
            && on_family([rect[2], rect[3], rect[2], rect[3]]))
        .then(|| project(rect, root, extent))
    }
}
