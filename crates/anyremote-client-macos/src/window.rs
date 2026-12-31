//! macOS mapped window host (`MappedWindowHost`) and CoreFoundation main
//! run-loop waker (`EventLoopWaker`).

use anyremote_client_core::platform::{
    CursorShape, DisplayScale, EventLoopWaker, MappedWindowHost, PlatformError, SurfacePatch,
    SurfaceSpec, VirtualRectPx,
};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// Opaque identifier for a macOS mapped surface (`NSWindow` / `NSPanel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MacSurfaceId(u64);

impl MacSurfaceId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg(target_os = "macos")]
mod runloop {
    use std::ffi::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopWakeUp(rl: *mut c_void);
    }

    pub(super) fn wake_main_runloop() {
        // SAFETY: `CFRunLoopGetMain` returns the process's main run loop and
        // `CFRunLoopWakeUp` is documented thread-safe for waking it from any thread.
        unsafe {
            let main_rl = CFRunLoopGetMain();
            if !main_rl.is_null() {
                CFRunLoopWakeUp(main_rl);
            }
        }
    }
}

/// Thread-safe waker signaling macOS's main `CFRunLoop` without polling timers.
#[derive(Default)]
pub struct MacEventLoopWaker {
    wakes: AtomicU64,
}

impl MacEventLoopWaker {
    pub fn wake_count(&self) -> u64 {
        self.wakes.load(Ordering::Acquire)
    }
}

impl EventLoopWaker for MacEventLoopWaker {
    fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::AcqRel);
        #[cfg(target_os = "macos")]
        runloop::wake_main_runloop();
    }
}

struct SurfaceRecord {
    spec: SurfaceSpec,
    visible: bool,
    bounds: Option<VirtualRectPx>,
    scale: DisplayScale,
    cursor: CursorShape,
    #[cfg(target_os = "macos")]
    native: Option<crate::appkit::AppKitWindow>,
}

/// macOS `MappedWindowHost` tracking native surface metadata, Retina scale,
/// cursor shape, and focus state on the AppKit main thread (`!Send`).
///
/// Construct with [`Self::with_native_appkit`] for real `NSWindow` + `CAMetalLayer`
/// surfaces, or [`Self::new`] for headless testing.
pub struct MacWindowHost {
    next_id: u64,
    default_scale: DisplayScale,
    waker: Arc<MacEventLoopWaker>,
    surfaces: HashMap<MacSurfaceId, SurfaceRecord>,
    focused: Option<MacSurfaceId>,
    #[cfg(target_os = "macos")]
    renderer: Option<crate::metal::MetalRenderer>,
    #[cfg(target_os = "macos")]
    events: crate::appkit_view::MacEventQueue,
}

impl MacWindowHost {
    pub fn new(default_scale: DisplayScale) -> Self {
        Self {
            next_id: 1,
            default_scale,
            waker: Arc::new(MacEventLoopWaker::default()),
            surfaces: HashMap::new(),
            focused: None,
            #[cfg(target_os = "macos")]
            renderer: None,
            #[cfg(target_os = "macos")]
            events: crate::appkit_view::MacEventQueue::default(),
        }
    }

    /// Creates a native AppKit-backed window host that spawns real `NSWindow`
    /// surfaces bound to `renderer`'s `CAMetalLayer` swapchains.
    #[cfg(target_os = "macos")]
    pub fn with_native_appkit(renderer: crate::metal::MetalRenderer) -> Self {
        Self {
            next_id: 1,
            default_scale: DisplayScale::new(2.0),
            waker: Arc::new(MacEventLoopWaker::default()),
            surfaces: HashMap::new(),
            focused: None,
            renderer: Some(renderer),
            events: crate::appkit_view::MacEventQueue::default(),
        }
    }

    /// Returns the shared native input/IME event queue fed by all `AnyRemoteMetalView` surfaces.
    #[cfg(target_os = "macos")]
    pub fn event_queue(&self) -> crate::appkit_view::MacEventQueue {
        self.events.clone()
    }

    /// Returns a cloned handle to the surface's `CAMetalLayer` swapchain when
    /// running in native AppKit mode, ready for `MacVideoPresenter::attach_metal_layer`.
    #[cfg(target_os = "macos")]
    pub fn surface_metal_layer(&self, id: MacSurfaceId) -> Option<crate::metal::MetalLayerSurface> {
        self.surfaces
            .get(&id)?
            .native
            .as_ref()
            .map(crate::appkit::AppKitWindow::metal_layer)
    }

    pub const fn focused_surface(&self) -> Option<MacSurfaceId> {
        self.focused
    }
}

impl Default for MacWindowHost {
    fn default() -> Self {
        Self::new(DisplayScale::new(2.0))
    }
}

impl MappedWindowHost<MacSurfaceId> for MacWindowHost {
    fn create_surface(&mut self, spec: &SurfaceSpec) -> Result<MacSurfaceId, PlatformError> {
        let id = MacSurfaceId::new(self.next_id);
        self.next_id = self.next_id.checked_add(1).ok_or_else(|| {
            PlatformError::Native("macOS surface identifier space exhausted".into())
        })?;
        #[cfg(target_os = "macos")]
        let native = if let Some(renderer) = &self.renderer {
            let win =
                crate::appkit::AppKitWindow::new(renderer.clone(), id, spec, self.events.clone())?;
            win.set_visible(true);
            Some(win)
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let scale = native.as_ref().map_or(
            self.default_scale,
            crate::appkit::AppKitWindow::backing_scale,
        );
        #[cfg(not(target_os = "macos"))]
        let scale = self.default_scale;

        self.surfaces.insert(
            id,
            SurfaceRecord {
                spec: spec.clone(),
                visible: true,
                bounds: spec.initial_bounds,
                scale,
                cursor: CursorShape::Default,
                #[cfg(target_os = "macos")]
                native,
            },
        );
        Ok(id)
    }

    fn update_surface(
        &mut self,
        id: MacSurfaceId,
        patch: &SurfacePatch,
    ) -> Result<(), PlatformError> {
        let record = self
            .surfaces
            .get_mut(&id)
            .ok_or_else(|| PlatformError::SurfaceLost("macOS surface not found".into()))?;
        #[cfg(target_os = "macos")]
        if let Some(native) = &mut record.native {
            native.apply_patch(patch)?;
            record.scale = native.backing_scale();
        }
        if let Some(title) = &patch.title {
            record.spec.title.clone_from(title);
        }
        if let Some(visible) = patch.visible {
            record.visible = visible;
        }
        if let Some(alpha) = patch.alpha_composed {
            record.spec.alpha_composed = alpha;
        }
        if let Some(caps) = patch.frame_caps {
            record.spec.frame_caps = Some(caps);
        }
        if let Some(bounds) = patch.bounds {
            record.bounds = Some(bounds);
        }
        Ok(())
    }

    fn destroy_surface(&mut self, id: MacSurfaceId) {
        self.surfaces.remove(&id);
        if self.focused == Some(id) {
            self.focused = None;
        }
    }

    fn focus_surface(&mut self, id: MacSurfaceId) -> Result<(), PlatformError> {
        let record = self.surfaces.get(&id).ok_or_else(|| {
            PlatformError::SurfaceLost("cannot focus destroyed macOS surface".into())
        })?;
        #[cfg(target_os = "macos")]
        if let Some(native) = &record.native {
            native.focus();
        }
        let _ = record;
        self.focused = Some(id);
        Ok(())
    }

    fn set_cursor(&mut self, id: MacSurfaceId, cursor: &CursorShape) {
        if let Some(record) = self.surfaces.get_mut(&id) {
            record.cursor = cursor.clone();
        }
    }

    fn surface_scale(&self, id: MacSurfaceId) -> DisplayScale {
        let Some(record) = self.surfaces.get(&id) else {
            return self.default_scale;
        };
        #[cfg(target_os = "macos")]
        if let Some(native) = &record.native {
            return native.backing_scale();
        }
        record.scale
    }

    fn surface_client_size_px(&self, id: MacSurfaceId) -> Option<[u32; 2]> {
        let record = self.surfaces.get(&id)?;
        #[cfg(target_os = "macos")]
        if let Some(native) = &record.native {
            return native.client_size_px();
        }
        let bounds = record.bounds?;
        let w = bounds.right.saturating_sub(bounds.left).max(0) as u32;
        let h = bounds.bottom.saturating_sub(bounds.top).max(0) as u32;
        Some([w, h])
    }

    fn surface_virtual_rect(&self, id: MacSurfaceId) -> Option<VirtualRectPx> {
        let record = self.surfaces.get(&id)?;
        #[cfg(target_os = "macos")]
        if let Some(native) = &record.native {
            return Some(native.virtual_rect());
        }
        record.bounds
    }

    fn wake_handle(&self) -> Arc<dyn EventLoopWaker> {
        self.waker.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_client_core::platform::SurfaceKind;

    #[test]
    fn window_host_tracks_surface_lifecycle_bounds_and_focus() {
        let mut host = MacWindowHost::new(DisplayScale::new(2.0));
        let spec = SurfaceSpec {
            title: "Notepad".into(),
            kind: SurfaceKind::Independent,
            alpha_composed: true,
            no_activate: false,
            initial_bounds: Some(VirtualRectPx::new(100, 200, 900, 800)),
            frame_caps: None,
        };
        let id = host.create_surface(&spec).unwrap();
        assert_eq!(host.surface_scale(id), DisplayScale::new(2.0));
        assert_eq!(host.surface_client_size_px(id), Some([800, 600]));

        host.focus_surface(id).unwrap();
        assert_eq!(host.focused_surface(), Some(id));

        host.wake_handle().wake();
        assert_eq!(host.waker.wake_count(), 1);

        host.destroy_surface(id);
        assert_eq!(host.focused_surface(), None);
        assert!(host.focus_surface(id).unwrap_err().is_surface_lost());
    }
}
