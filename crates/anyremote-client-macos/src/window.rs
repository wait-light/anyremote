//! macOS mapped window host (`MappedWindowHost`) and CoreFoundation main
//! run-loop waker (`EventLoopWaker`).

use anyremote_client_core::platform::{
    CursorShape, DisplayScale, EventLoopWaker, MappedWindowHost, PlatformError, SurfacePatch,
    SurfaceRectPx, SurfaceSpec, VirtualRectPx,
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

    /// Synchronizes `id`'s hosted `CAMetalLayer` drawable size and Retina scale
    /// with its current AppKit window bounds (no-op when unchanged).
    #[cfg(target_os = "macos")]
    pub fn sync_surface_layer_size(&self, id: MacSurfaceId) {
        if let Some(native) = self.surfaces.get(&id).and_then(|r| r.native.as_ref()) {
            native.sync_layer_drawable_size();
        }
    }

    /// Synchronizes remote IME activation and surface-space caret anchor rect
    /// with `id`'s hosted `AnyRemoteMetalView` (`NSTextInputClient` + `MacImeBridge`).
    #[cfg(target_os = "macos")]
    pub fn sync_surface_ime_context(
        &self,
        id: MacSurfaceId,
        active: bool,
        caret_in_surface: Option<SurfaceRectPx>,
    ) {
        if let Some(native) = self.surfaces.get(&id).and_then(|r| r.native.as_ref()) {
            native.sync_ime_context(active, caret_in_surface);
        }
    }

    /// Enters or exits a dedicated native macOS Fullscreen Space for `id`.
    #[cfg(target_os = "macos")]
    pub fn set_surface_full_screen(
        &mut self,
        id: MacSurfaceId,
        enabled: bool,
    ) -> Result<(), PlatformError> {
        let record = self.surfaces.get(&id).ok_or_else(|| {
            PlatformError::SurfaceLost("cannot toggle fullscreen on destroyed macOS surface".into())
        })?;
        if let Some(native) = &record.native {
            native.set_full_screen(enabled);
        }
        Ok(())
    }

    /// Returns whether `id` is currently in a native macOS Fullscreen Space.
    #[cfg(target_os = "macos")]
    pub fn is_surface_full_screen(&self, id: MacSurfaceId) -> bool {
        self.surfaces
            .get(&id)
            .and_then(|r| r.native.as_ref())
            .is_some_and(crate::appkit::AppKitWindow::is_full_screen)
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
            #[cfg(target_os = "macos")]
            if record.native.is_some() {
                apply_native_cursor(cursor);
            }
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

/// Converts a protocol [`anyremote_session::CursorShape`] into the platform-neutral
/// [`CursorShape`] consumed by [`MacWindowHost::set_cursor`].
pub fn session_cursor_to_platform(shape: &anyremote_session::CursorShape) -> CursorShape {
    use anyremote_session::{CursorShape as Wire, StandardCursor as Std};
    match shape {
        Wire::Hidden => CursorShape::Hidden,
        Wire::Standard(std) => {
            let code = match std {
                Std::Arrow
                | Std::UpArrow
                | Std::Wait
                | Std::AppStarting
                | Std::Help
                | Std::Pin
                | Std::Person => 0,
                Std::IBeam => 1,
                Std::Cross => 2,
                Std::SizeWe => 3,
                Std::SizeNs => 4,
                Std::SizeNwSe | Std::SizeNeSw | Std::SizeAll => 5,
                Std::Hand => 6,
                Std::No => 7,
            };
            if code == 0 {
                CursorShape::Default
            } else {
                CursorShape::Standard(code)
            }
        }
        Wire::Custom {
            size,
            hotspot,
            color,
            ..
        } => {
            if color.is_empty() {
                CursorShape::Default
            } else {
                CursorShape::CustomBgra {
                    width: size[0],
                    height: size[1],
                    hotspot: [hotspot[0] as i32, hotspot[1] as i32],
                    pixels: color.clone(),
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_native_cursor(cursor: &CursorShape) {
    use std::cell::Cell;
    use std::ffi::{CStr, c_char, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};

    static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
    thread_local! {
        static HELD_CUSTOM_CURSOR: Cell<*mut c_void> = const { Cell::new(std::ptr::null_mut()) };
    }

    type Id = *mut c_void;
    type Class = *const c_void;
    type Sel = *const c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_release(obj: Id);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(cs: *mut c_void);
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const c_void,
            size: usize,
            release_data: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
        ) -> *mut c_void;
        fn CGDataProviderRelease(provider: *mut c_void);
        fn CGImageCreate(
            width: usize,
            height: usize,
            bits_per_component: usize,
            bits_per_pixel: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
            provider: *mut c_void,
            decode: *const f64,
            should_interpolate: bool,
            intent: u32,
        ) -> *mut c_void;
        fn CGImageRelease(image: *mut c_void);
    }

    unsafe extern "C" fn release_boxed_vec(info: *mut c_void, _data: *const c_void, _size: usize) {
        if !info.is_null() {
            // SAFETY: `info` was created via `Box::into_raw(Box::new(pixels))` below.
            unsafe {
                let _ = Box::from_raw(info as *mut Vec<u8>);
            }
        }
    }

    unsafe fn msg_0(obj: Id, selector: &CStr) -> Id {
        // SAFETY: `selector` is a valid NUL-terminated Objective-C selector name.
        let sel = unsafe { sel_registerName(selector.as_ptr()) };
        // SAFETY: `objc_msgSend` is ABI-compatible with `(Id, Sel) -> Id` on arm64/x86_64 macOS.
        let f: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        // SAFETY: Caller guarantees `obj` responds to `selector` on the GUI main thread.
        unsafe { f(obj, sel) }
    }

    unsafe fn msg_0_void(obj: Id, selector: &CStr) {
        // SAFETY: `selector` is a valid NUL-terminated Objective-C selector name.
        let sel = unsafe { sel_registerName(selector.as_ptr()) };
        // SAFETY: `objc_msgSend` is ABI-compatible with `(Id, Sel) -> ()` on arm64/x86_64 macOS.
        let f: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        // SAFETY: Caller guarantees `obj` responds to `selector` on the GUI main thread.
        unsafe { f(obj, sel) }
    }

    // SAFETY: Invoked on the GUI main thread with valid AppKit `NSCursor` / `NSImage` selectors.
    unsafe {
        let cls = objc_getClass(c"NSCursor".as_ptr()) as Id;
        if cls.is_null() {
            return;
        }
        if matches!(cursor, CursorShape::Hidden) {
            if !CURSOR_HIDDEN.swap(true, Ordering::AcqRel) {
                msg_0_void(cls, c"hide");
            }
            return;
        }
        if CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
            msg_0_void(cls, c"unhide");
        }

        if let CursorShape::CustomBgra {
            width,
            height,
            hotspot,
            pixels,
        } = cursor
            && *width > 0
            && *height > 0
            && pixels.len() == (*width as usize) * (*height as usize) * 4
        {
            let boxed = Box::new(pixels.clone());
            let ptr = boxed.as_ptr();
            let len = boxed.len();
            let info = Box::into_raw(boxed) as *mut c_void;
            let provider =
                CGDataProviderCreateWithData(info, ptr.cast(), len, Some(release_boxed_vec));
            if provider.is_null() {
                release_boxed_vec(info, ptr.cast(), len);
            } else {
                let cs = CGColorSpaceCreateDeviceRGB();
                // kCGBitmapByteOrder32Little (2 << 12) | kCGImageAlphaFirst (4) = BGRA
                const BITMAP_INFO_BGRA: u32 = (2 << 12) | 4;
                let cg_img = CGImageCreate(
                    *width as usize,
                    *height as usize,
                    8,
                    32,
                    (*width as usize) * 4,
                    cs,
                    BITMAP_INFO_BGRA,
                    provider,
                    std::ptr::null(),
                    true,
                    0,
                );
                CGColorSpaceRelease(cs);
                CGDataProviderRelease(provider);
                if !cg_img.is_null() {
                    let ns_img_cls = objc_getClass(c"NSImage".as_ptr()) as Id;
                    let ns_img_alloc = msg_0(ns_img_cls, c"alloc");
                    let init_img_sel = sel_registerName(c"initWithCGImage:size:".as_ptr());
                    let init_img: unsafe extern "C" fn(Id, Sel, *mut c_void, NSSize) -> Id =
                        std::mem::transmute(objc_msgSend as *const c_void);
                    let ns_img = init_img(
                        ns_img_alloc,
                        init_img_sel,
                        cg_img,
                        NSSize {
                            width: f64::from(*width),
                            height: f64::from(*height),
                        },
                    );
                    CGImageRelease(cg_img);
                    if !ns_img.is_null() {
                        let cur_alloc = msg_0(cls, c"alloc");
                        let init_cur_sel = sel_registerName(c"initWithImage:hotSpot:".as_ptr());
                        let init_cur: unsafe extern "C" fn(Id, Sel, Id, NSPoint) -> Id =
                            std::mem::transmute(objc_msgSend as *const c_void);
                        let ns_cur = init_cur(
                            cur_alloc,
                            init_cur_sel,
                            ns_img,
                            NSPoint {
                                x: f64::from(hotspot[0].max(0)),
                                y: f64::from(hotspot[1].max(0)),
                            },
                        );
                        objc_release(ns_img);
                        if !ns_cur.is_null() {
                            msg_0_void(ns_cur, c"set");
                            HELD_CUSTOM_CURSOR.with(|cell| {
                                let prev = cell.replace(ns_cur);
                                if !prev.is_null() {
                                    objc_release(prev);
                                }
                            });
                            return;
                        }
                    }
                }
            }
        }

        let sel = match cursor {
            CursorShape::Standard(1) => c"IBeamCursor",
            CursorShape::Standard(2) => c"crosshairCursor",
            CursorShape::Standard(3) => c"resizeLeftRightCursor",
            CursorShape::Standard(4) => c"resizeUpDownCursor",
            CursorShape::Standard(5) => c"openHandCursor",
            CursorShape::Standard(6) => c"pointingHandCursor",
            CursorShape::Standard(7) => c"operationNotAllowedCursor",
            _ => c"arrowCursor",
        };
        let ns_cursor = msg_0(cls, sel);
        if !ns_cursor.is_null() {
            msg_0_void(ns_cursor, c"set");
        }
    }
}

/// macOS dedicated fullscreen Space manager implementing [`VirtualDesktopExt`].
#[derive(Debug, Default)]
pub struct MacVirtualDesktopExt {
    next_token: u64,
    active_spaces: HashMap<u64, String>,
}

impl MacVirtualDesktopExt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_space_count(&self) -> usize {
        self.active_spaces.len()
    }
}

impl anyremote_client_core::platform::VirtualDesktopExt for MacVirtualDesktopExt {
    fn enter_dedicated_space(&mut self, remote_id: &str) -> Result<u64, PlatformError> {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.active_spaces.insert(token, remote_id.to_owned());
        Ok(token)
    }

    fn leave_dedicated_space(&mut self, space_token: u64) -> Result<(), PlatformError> {
        self.active_spaces.remove(&space_token);
        Ok(())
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
