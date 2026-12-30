//! Strong-identity window and display observation traits for host runtimes.

use crate::HostError;
use anyremote_session::{DisplayInfo, WindowInfo};
use std::hash::Hash;

/// One observed window paired with its strong host-local handle.
#[derive(Clone, Debug)]
pub struct ObservedWindow<W> {
    pub handle: W,
    pub info: WindowInfo,
}

/// One observed display paired with its strong host-local handle.
#[derive(Clone, Debug)]
pub struct ObservedDisplay<D> {
    pub handle: D,
    pub info: DisplayInfo,
}

/// Incremental desktop observation events emitted by a [`DesktopObserver`].
#[derive(Clone, Debug)]
pub enum DesktopObservationEvent<W, D> {
    WindowUpdated(ObservedWindow<W>),
    WindowClosed(W),
    DisplaysChanged(Vec<ObservedDisplay<D>>),
}

/// Event-driven desktop observer tracking strong window and display lifetimes.
///
/// - Windows: `anyremote-windows-control` (`WindowTracker` + `DisplayTracker`)
/// - macOS: `SCShareableContent` + `AXUIElement` + `CGDisplayReconfiguration`
pub trait DesktopObserver {
    type WindowHandle: Copy + Eq + Hash;
    type DisplayHandle: Copy + Eq + Hash;

    fn poll_events(
        &mut self,
        out: &mut Vec<DesktopObservationEvent<Self::WindowHandle, Self::DisplayHandle>>,
    ) -> Result<(), HostError>;

    fn snapshot_windows(&self) -> Result<Vec<ObservedWindow<Self::WindowHandle>>, HostError>;

    fn snapshot_displays(&self) -> Result<Vec<ObservedDisplay<Self::DisplayHandle>>, HostError>;
}
