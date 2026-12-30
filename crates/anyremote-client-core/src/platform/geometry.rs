//! Strongly typed coordinate spaces and display scaling primitives.

/// Surface-local physical pixel rectangle with top-left origin.
///
/// Universally supported on every platform (Windows, macOS, Wayland, X11) and
/// used for render cropping, pointer hit mapping, and IME caret anchors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl SurfaceRectPx {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }
}

/// Global virtual-desktop physical pixel rectangle with top-left origin.
///
/// Negative coordinates are valid on multi-monitor layouts. Platforms that do
/// not expose global window positions (such as Wayland) return `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VirtualRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl VirtualRectPx {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_array(bounds: [i32; 4]) -> Self {
        Self {
            left: bounds[0],
            top: bounds[1],
            right: bounds[2],
            bottom: bounds[3],
        }
    }

    pub const fn to_array(self) -> [i32; 4] {
        [self.left, self.top, self.right, self.bottom]
    }
}

/// Scale factor converting logical points to physical pixels.
///
/// Windows 150% DPI corresponds to `1.5`; macOS Retina 2x corresponds to `2.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayScale(f32);

impl DisplayScale {
    pub fn new(factor: f32) -> Self {
        if factor.is_finite() && factor > 0.0 {
            Self(factor)
        } else {
            Self(1.0)
        }
    }

    pub const fn factor(self) -> f32 {
        self.0
    }

    pub fn from_windows_dpi(dpi: u32) -> Self {
        Self::new((dpi.max(96) as f32) / 96.0)
    }

    pub fn to_windows_dpi(self) -> u32 {
        (self.0 * 96.0).round().max(96.0) as u32
    }
}

impl Default for DisplayScale {
    fn default() -> Self {
        Self(1.0)
    }
}
