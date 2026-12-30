//! GUI-thread native mapped window host, local input reconciliation, and IME bridge traits.

use super::{
    DisplayScale, EventLoopWaker, PhysicalKey, PlatformError, SurfaceRectPx, VirtualRectPx,
};
use anyremote_session::WindowFrame;
use serde::{Deserialize, Serialize};
use std::{hash::Hash, sync::Arc};

/// Normal-state screen rectangle and window mode persisted for a mapped window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedWindowPlacement {
    pub bounds: [i32; 4],
    pub maximized: bool,
    pub minimized: bool,
}

/// Local presentation status of a mapped application viewport or remote monitor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowPresentation {
    /// A fresh viewport or restoration is waiting for a confirmed picture.
    Pending,
    /// The viewer presented a frame admitted by the APP viewport or monitor geometry.
    Ready { mapping_id: u64 },
    /// The viewport or attachment could not provide that picture.
    Failed(String),
}

/// Presentation role of a native mapped surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceKind {
    Independent,
    OwnedPopup,
    TransientPopup,
    FloatingOverlay,
    FullDesktop,
}

/// Initial creation parameters for a native mapped window surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceSpec {
    pub title: String,
    pub kind: SurfaceKind,
    pub alpha_composed: bool,
    pub no_activate: bool,
    pub initial_bounds: Option<VirtualRectPx>,
    pub frame_caps: Option<WindowFrame>,
}

/// Incremental metadata or geometry update for an existing native surface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfacePatch {
    pub title: Option<String>,
    pub visible: Option<bool>,
    pub alpha_composed: Option<bool>,
    pub frame_caps: Option<WindowFrame>,
    pub bounds: Option<VirtualRectPx>,
}

/// Platform-neutral cursor shape description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CursorShape {
    Default,
    Hidden,
    Standard(u32),
    CustomBgra {
        width: u32,
        height: u32,
        hotspot: [i32; 2],
        pixels: Vec<u8>,
    },
}

/// Native mapped window lifecycle manager running exclusively on the GUI main thread (`!Send`).
pub trait MappedWindowHost<S: Copy + Eq + Hash> {
    fn create_surface(&mut self, spec: &SurfaceSpec) -> Result<S, PlatformError>;
    fn update_surface(&mut self, id: S, patch: &SurfacePatch) -> Result<(), PlatformError>;
    fn destroy_surface(&mut self, id: S);

    fn focus_surface(&mut self, id: S) -> Result<(), PlatformError>;
    fn set_cursor(&mut self, id: S, cursor: &CursorShape);
    fn surface_scale(&self, id: S) -> DisplayScale;
    fn surface_client_size_px(&self, id: S) -> Option<[u32; 2]>;
    /// Global screen rectangle when supported by the windowing system (`None` on Wayland).
    fn surface_virtual_rect(&self, id: S) -> Option<VirtualRectPx>;

    fn wake_handle(&self) -> Arc<dyn EventLoopWaker>;
}

/// Local physical key reconciliation and full-desktop system-key grab adapter (GUI thread).
pub trait LocalInputAdapter {
    /// Queries whether `key` is currently physically held on the local machine.
    ///
    /// Used exclusively for release-only reconciliation when the OS or an IME
    /// drops a key-up transition; never synthesizes key-down transitions.
    fn is_key_physically_down(&self, key: PhysicalKey) -> bool;

    /// Enables or disables system shortcut grabbing (e.g. `Win+Tab` / `Cmd+Tab`)
    /// while a full-desktop viewer is active.
    fn set_system_key_grab(&mut self, enabled: bool) -> Result<(), PlatformError>;
}

/// Native IME bridge connecting OS composition UI to `anyremote-text` UTF-16 transactions.
pub trait LocalImeBridge<S: Copy + Eq + Hash> {
    /// Synchronizes remote editable context and caret geometry so the native
    /// candidate window tracks the remote caret.
    fn sync_remote_context(
        &mut self,
        surface: S,
        active: bool,
        caret_in_surface: Option<SurfaceRectPx>,
    );

    /// Aborts any uncommitted local composition on focus loss, view switch, or remote reset.
    fn cancel_composition(&mut self, surface: S);
}
