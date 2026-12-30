//! Pointer ownership records successful injection, including failed cleanup.

/// A physical mouse button, independent of any transport encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    /// Primary physical button.
    Left,
    /// Secondary physical button.
    Right,
    /// Wheel button.
    Middle,
    /// First extended button.
    X1,
    /// Second extended button.
    X2,
}

/// Cross-platform scroll delta distinguishing discrete wheel detents from
/// pixel-precise trackpad scrolling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollDelta {
    /// Traditional mouse wheel detents / lines (e.g. Windows `WM_MOUSEWHEEL` 120-unit steps).
    Lines {
        /// Horizontal scroll delta in lines (positive scrolls right).
        x: f32,
        /// Vertical scroll delta in lines (positive scrolls up).
        y: f32,
    },
    /// Pixel-precise smooth trackpad scrolling (macOS `hasPreciseScrollingDeltas` / Windows Precision Touchpad).
    Pixels {
        /// Horizontal scroll delta in logical pixels.
        x: f32,
        /// Vertical scroll delta in logical pixels.
        y: f32,
    },
}

/// Lifecycle phase for continuous trackpad or touch scroll gestures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GesturePhase {
    /// Discrete event with no continuous gesture lifecycle.
    #[default]
    None,
    /// Continuous gesture started.
    Began,
    /// Continuous gesture updated.
    Changed,
    /// Continuous gesture ended normally.
    Ended,
    /// Continuous gesture was cancelled by the OS.
    Cancelled,
    /// Post-release OS inertial momentum scroll phase.
    Momentum,
}
impl Button {
    /// All buttons in stable physical order.
    pub const ALL: [Self; 5] = [Self::Left, Self::Right, Self::Middle, Self::X1, Self::X2];
    fn bit(self) -> u8 {
        1 << self as u8
    }
    /// Windows virtual key code for querying physical state.
    pub const fn virtual_key(self) -> u16 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
            Self::X1 => 5,
            Self::X2 => 6,
        }
    }
    /// Windows MOUSEINPUT flags and mouseData for this transition.
    pub const fn win32_flags(self, down: bool) -> (u32, u32) {
        let (d, u, data) = match self {
            Self::Left => (2, 4, 0),
            Self::Right => (8, 16, 0),
            Self::Middle => (32, 64, 0),
            Self::X1 => (128, 256, 1),
            Self::X2 => (128, 256, 2),
        };
        (if down { d } else { u }, data)
    }
}
/// Injection adapter. Implementations must enforce desktop and privilege policy.
pub trait ButtonBackend {
    /// Backend's concrete failure type.
    type Error;
    /// Insert one transition, returning success only when the OS accepted it.
    /// On DOWN, reject a button already held outside this owner's control.
    fn insert(&mut self, button: Button, down: bool) -> Result<(), Self::Error>;
}
/// Buttons successfully pressed by one controller. It never releases foreign keys.
#[derive(Debug, Default)]
pub struct Buttons(u8);
impl Buttons {
    /// Whether this controller owns the given button.
    pub fn contains(&self, button: Button) -> bool {
        self.0 & button.bit() != 0
    }
    /// Whether any cleanup is still required.
    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }
    /// Apply a transition. Duplicates are idempotent. Failed UP retains ownership
    /// so the caller can retry cleanup after restoring access to the desktop.
    pub fn set<B: ButtonBackend>(
        &mut self,
        button: Button,
        down: bool,
        backend: &mut B,
    ) -> Result<(), B::Error> {
        if self.contains(button) == down {
            return Ok(());
        }
        backend.insert(button, down)?;
        if down {
            self.0 |= button.bit();
        } else {
            self.0 &= !button.bit();
        }
        Ok(())
    }
    /// Attempt every owned release even when one fails. Returns the first error;
    /// unsuccessful buttons remain owned. Drop alone cannot perform injection.
    pub fn release_all<B: ButtonBackend>(&mut self, backend: &mut B) -> Result<(), B::Error> {
        let mut first = None;
        for button in Button::ALL {
            if let Err(e) = self.set(button, false, backend) {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }
}
