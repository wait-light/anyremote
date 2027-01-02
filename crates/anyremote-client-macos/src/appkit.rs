//! Native macOS AppKit `NSWindow` + layer-backed `NSView` host wired directly
//! to [`MetalLayerSurface`] for zero-copy Metal presentation.
//!
//! All methods in this module must be called on the macOS AppKit main thread.

#![cfg(target_os = "macos")]

use crate::{
    appkit_view::{MacEventQueue, create_metal_view, detach_view_state},
    geometry::{AppKitRectPt, appkit_screen_pt_to_virtual_px, virtual_px_to_appkit_screen_pt},
    metal::{MetalLayerSurface, MetalRenderer},
    window::MacSurfaceId,
};
use anyremote_client_core::platform::{
    DisplayScale, PlatformError, SurfaceKind, SurfacePatch, SurfaceSpec, VirtualRectPx,
};
use std::{
    ffi::{CStr, c_char, c_void},
    fmt,
    marker::PhantomData,
    mem::transmute,
    ptr::{self, NonNull},
};

type Id = *mut c_void;
type Sel = *const c_void;
type Class = *const c_void;
type NSUInteger = usize;
type NSInteger = isize;

const NS_WINDOW_STYLE_MASK_BORDERLESS: NSUInteger = 0;
const NS_WINDOW_STYLE_MASK_TITLED: NSUInteger = 1 << 0;
const NS_WINDOW_STYLE_MASK_CLOSABLE: NSUInteger = 1 << 1;
const NS_WINDOW_STYLE_MASK_MINIATURIZABLE: NSUInteger = 1 << 2;
const NS_WINDOW_STYLE_MASK_RESIZABLE: NSUInteger = 1 << 3;
const NS_WINDOW_STYLE_MASK_FULL_SCREEN: NSUInteger = 1 << 14;
const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY: NSUInteger = 1 << 7;
const NS_BACKING_STORE_BUFFERED: NSUInteger = 2;

const NS_NORMAL_WINDOW_LEVEL: NSInteger = 0;
const NS_FLOATING_WINDOW_LEVEL: NSInteger = 3;
const NS_POP_UP_MENU_WINDOW_LEVEL: NSInteger = 101;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_release(obj: Id);
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[derive(Debug)]
struct AppKitError(String);

impl fmt::Display for AppKitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AppKitError {}

fn appkit_err(msg: impl Into<String>) -> PlatformError {
    PlatformError::native(AppKitError(msg.into()))
}

struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn push() -> Self {
        // SAFETY: Paired with `objc_autoreleasePoolPop` in `Drop`.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: Matches the pool pushed in `AutoreleasePool::push`.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

unsafe fn sel(name: &CStr) -> Sel {
    // SAFETY: `name` is a valid NUL-terminated selector name.
    unsafe { sel_registerName(name.as_ptr()) }
}

unsafe fn cls(name: &CStr) -> Class {
    // SAFETY: `name` is a valid NUL-terminated Objective-C class name.
    unsafe { objc_getClass(name.as_ptr()) }
}

unsafe fn msg_0(obj: Id, selector: Sel) -> Id {
    // SAFETY: Caller matches Objective-C method signature `id (id, SEL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

unsafe fn msg_void_0(obj: Id, selector: Sel) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) = transmute(objc_msgSend as *const ());
        f(obj, selector);
    }
}

unsafe fn msg_void_1_id(obj: Id, selector: Sel, arg1: Id) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) = transmute(objc_msgSend as *const ());
        f(obj, selector, arg1);
    }
}

unsafe fn msg_void_1_bool(obj: Id, selector: Sel, arg1: bool) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL, BOOL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, u8) = transmute(objc_msgSend as *const ());
        f(obj, selector, u8::from(arg1));
    }
}

unsafe fn msg_void_1_isize(obj: Id, selector: Sel, arg1: NSInteger) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL, NSInteger)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, NSInteger) = transmute(objc_msgSend as *const ());
        f(obj, selector, arg1);
    }
}

unsafe fn msg_f64_0(obj: Id, selector: Sel) -> f64 {
    // SAFETY: Caller matches Objective-C method signature `CGFloat (id, SEL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> f64 = transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

unsafe fn msg_rect_0(obj: Id, selector: Sel) -> NSRect {
    // SAFETY: Caller matches Objective-C method signature `NSRect (id, SEL)`.
    // On ARM64 macOS all structs use `objc_msgSend`; on x86_64 `NSRect` uses stret,
    // which is handled by `objc_msgSend_stret` when compiled for x86_64.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> NSRect = transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        #[link(name = "objc", kind = "dylib")]
        unsafe extern "C" {
            fn objc_msgSend_stret();
        }
        let f: unsafe extern "C" fn(Id, Sel) -> NSRect = transmute(objc_msgSend_stret as *const ());
        f(obj, selector)
    }
}

fn nsstring_owned(text: &str) -> Result<NonNull<c_void>, PlatformError> {
    let bytes = text.as_bytes();
    // SAFETY: `NSString alloc` + `initWithBytes:length:encoding:` (NSUTF8StringEncoding = 4).
    let raw = unsafe {
        let alloc = msg_0(cls(c"NSString") as Id, sel(c"alloc"));
        let init: unsafe extern "C" fn(Id, Sel, *const c_void, NSUInteger, NSUInteger) -> Id =
            transmute(objc_msgSend as *const ());
        init(
            alloc,
            sel(c"initWithBytes:length:encoding:"),
            bytes.as_ptr().cast(),
            bytes.len(),
            4,
        )
    };
    NonNull::new(raw).ok_or_else(|| appkit_err("failed to allocate NSString"))
}

/// Ensures `NSApplication` is initialized on the main thread (idempotent).
pub fn ensure_ns_application() {
    let _pool = AutoreleasePool::push();
    // SAFETY: `NSApplication sharedApplication` is safe to invoke on the main thread.
    unsafe {
        let app = msg_0(cls(c"NSApplication") as Id, sel(c"sharedApplication"));
        if !app.is_null() {
            // NSApplicationActivationPolicyRegular = 0
            msg_void_1_isize(app, sel(c"setActivationPolicy:"), 0);
        }
    }
}

/// Queries the primary macOS display height in AppKit logical points.
pub fn primary_display_height_pt() -> f64 {
    let _pool = AutoreleasePool::push();
    // SAFETY: `[NSScreen screens]` / `[NSScreen mainScreen]` read-only AppKit query.
    unsafe {
        let screens = msg_0(cls(c"NSScreen") as Id, sel(c"screens"));
        let primary = if !screens.is_null() {
            let count_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
                transmute(objc_msgSend as *const ());
            if count_fn(screens, sel(c"count")) > 0 {
                let first: unsafe extern "C" fn(Id, Sel, NSUInteger) -> Id =
                    transmute(objc_msgSend as *const ());
                first(screens, sel(c"objectAtIndex:"), 0)
            } else {
                ptr::null_mut()
            }
        } else {
            ptr::null_mut()
        };
        let screen = if primary.is_null() {
            msg_0(cls(c"NSScreen") as Id, sel(c"mainScreen"))
        } else {
            primary
        };
        if screen.is_null() {
            1080.0
        } else {
            let frame = msg_rect_0(screen, sel(c"frame"));
            if frame.size.height > 0.0 {
                frame.size.height
            } else {
                1080.0
            }
        }
    }
}

fn style_mask_for(spec: &SurfaceSpec) -> NSUInteger {
    match spec.kind {
        SurfaceKind::TransientPopup | SurfaceKind::FloatingOverlay | SurfaceKind::FullDesktop => {
            NS_WINDOW_STYLE_MASK_BORDERLESS
        }
        SurfaceKind::Independent | SurfaceKind::OwnedPopup => {
            if let Some(caps) = spec.frame_caps {
                if !caps.system_caption {
                    return NS_WINDOW_STYLE_MASK_BORDERLESS;
                }
                let mut mask = NS_WINDOW_STYLE_MASK_TITLED | NS_WINDOW_STYLE_MASK_CLOSABLE;
                if caps.can_minimize {
                    mask |= NS_WINDOW_STYLE_MASK_MINIATURIZABLE;
                }
                if caps.can_resize {
                    mask |= NS_WINDOW_STYLE_MASK_RESIZABLE;
                }
                mask
            } else {
                NS_WINDOW_STYLE_MASK_TITLED
                    | NS_WINDOW_STYLE_MASK_CLOSABLE
                    | NS_WINDOW_STYLE_MASK_MINIATURIZABLE
                    | NS_WINDOW_STYLE_MASK_RESIZABLE
            }
        }
    }
}

fn window_level_for(spec: &SurfaceSpec) -> NSInteger {
    match spec.kind {
        SurfaceKind::TransientPopup => NS_POP_UP_MENU_WINDOW_LEVEL,
        SurfaceKind::FloatingOverlay => NS_FLOATING_WINDOW_LEVEL,
        SurfaceKind::Independent | SurfaceKind::OwnedPopup | SurfaceKind::FullDesktop => {
            NS_NORMAL_WINDOW_LEVEL
        }
    }
}

/// Owned AppKit `NSWindow` whose `contentView` is backed directly by a
/// [`MetalLayerSurface`] (`CAMetalLayer`). Explicitly `!Send` because AppKit
/// windows are strictly main-thread affine.
pub struct AppKitWindow {
    window: NonNull<c_void>,
    metal_view: NonNull<c_void>,
    layer: MetalLayerSurface,
    alpha_composed: bool,
    no_activate: bool,
    _not_send: PhantomData<*mut ()>,
}

impl AppKitWindow {
    /// Creates a real AppKit `NSWindow` backed by an `AnyRemoteMetalView` and
    /// `CAMetalLayer` bound to `renderer`, pushing input/IME events into `queue`.
    pub fn new(
        renderer: MetalRenderer,
        surface: MacSurfaceId,
        spec: &SurfaceSpec,
        queue: MacEventQueue,
    ) -> Result<Self, PlatformError> {
        ensure_ns_application();
        let _pool = AutoreleasePool::push();

        let primary_h = primary_display_height_pt();
        let initial_scale = DisplayScale::new(2.0);
        let rect_pt = if let Some(bounds) = spec.initial_bounds {
            virtual_px_to_appkit_screen_pt(bounds, primary_h, initial_scale)
        } else {
            AppKitRectPt {
                x: 120.0,
                y: 120.0,
                width: 800.0,
                height: 600.0,
            }
        };
        let ns_rect = NSRect {
            origin: NSPoint {
                x: rect_pt.x,
                y: rect_pt.y,
            },
            size: NSSize {
                width: rect_pt.width.max(64.0),
                height: rect_pt.height.max(64.0),
            },
        };
        let style_mask = style_mask_for(spec);

        // SAFETY: Standard `NSWindow alloc` + `initWithContentRect:styleMask:backing:defer:`.
        let raw_window = unsafe {
            let alloc = msg_0(cls(c"NSWindow") as Id, sel(c"alloc"));
            let init: unsafe extern "C" fn(Id, Sel, NSRect, NSUInteger, NSUInteger, u8) -> Id =
                transmute(objc_msgSend as *const ());
            init(
                alloc,
                sel(c"initWithContentRect:styleMask:backing:defer:"),
                ns_rect,
                style_mask,
                NS_BACKING_STORE_BUFFERED,
                0,
            )
        };
        let window =
            NonNull::new(raw_window).ok_or_else(|| appkit_err("NSWindow allocation failed"))?;

        // SAFETY: Manage lifetime explicitly via `Drop` (`setReleasedWhenClosed:NO`).
        unsafe {
            msg_void_1_bool(window.as_ptr(), sel(c"setReleasedWhenClosed:"), false);
            msg_void_1_isize(window.as_ptr(), sel(c"setLevel:"), window_level_for(spec));
            if matches!(
                spec.kind,
                SurfaceKind::Independent | SurfaceKind::FullDesktop
            ) {
                let set_cb: unsafe extern "C" fn(Id, Sel, NSUInteger) =
                    transmute(objc_msgSend as *const ());
                set_cb(
                    window.as_ptr(),
                    sel(c"setCollectionBehavior:"),
                    NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY,
                );
            }
            if spec.alpha_composed {
                msg_void_1_bool(window.as_ptr(), sel(c"setOpaque:"), false);
                let clear = msg_0(cls(c"NSColor") as Id, sel(c"clearColor"));
                msg_void_1_id(window.as_ptr(), sel(c"setBackgroundColor:"), clear);
            }
        }

        // Query actual screen `backingScaleFactor` and bind our `CAMetalLayer` to `contentView`.
        // SAFETY: `backingScaleFactor` and `contentView` are valid on the live `NSWindow`.
        let scale = unsafe {
            let s = msg_f64_0(window.as_ptr(), sel(c"backingScaleFactor"));
            if s.is_finite() && s > 0.0 { s } else { 1.0 }
        };
        let draw_w = (ns_rect.size.width * scale).round().max(1.0) as u32;
        let draw_h = (ns_rect.size.height * scale).round().max(1.0) as u32;
        let layer = MetalLayerSurface::new(renderer, draw_w, draw_h, !spec.alpha_composed)?;
        layer.set_contents_scale(scale);

        // SAFETY: Create our `AnyRemoteMetalView` subclass, attach `CAMetalLayer`, and set as `contentView`.
        let metal_view = unsafe {
            let raw_view =
                create_metal_view(ns_rect.size.width, ns_rect.size.height, surface, queue);
            let view = NonNull::new(raw_view)
                .ok_or_else(|| appkit_err("AnyRemoteMetalView allocation failed"))?;
            msg_void_1_bool(view.as_ptr(), sel(c"setWantsLayer:"), true);
            msg_void_1_id(view.as_ptr(), sel(c"setLayer:"), layer.raw_layer_ptr());
            msg_void_1_id(window.as_ptr(), sel(c"setContentView:"), view.as_ptr());
            msg_void_1_bool(window.as_ptr(), sel(c"setAcceptsMouseMovedEvents:"), true);
            msg_void_1_id(window.as_ptr(), sel(c"makeFirstResponder:"), view.as_ptr());
            view
        };

        let this = Self {
            window,
            metal_view,
            layer,
            alpha_composed: spec.alpha_composed,
            no_activate: spec.no_activate,
            _not_send: PhantomData,
        };
        this.set_title(&spec.title)?;
        Ok(this)
    }

    pub fn metal_layer(&self) -> MetalLayerSurface {
        self.layer.clone()
    }

    pub fn set_title(&self, title: &str) -> Result<(), PlatformError> {
        let _pool = AutoreleasePool::push();
        let ns = nsstring_owned(title)?;
        // SAFETY: `self.window` and `ns` are valid Objective-C objects.
        unsafe {
            msg_void_1_id(self.window.as_ptr(), sel(c"setTitle:"), ns.as_ptr());
            objc_release(ns.as_ptr());
        }
        Ok(())
    }

    pub fn set_visible(&self, visible: bool) {
        let _pool = AutoreleasePool::push();
        // SAFETY: `self.window` is a live `NSWindow`.
        unsafe {
            if visible {
                if self.no_activate {
                    msg_void_0(self.window.as_ptr(), sel(c"orderFrontRegardless"));
                } else {
                    msg_void_1_id(
                        self.window.as_ptr(),
                        sel(c"makeKeyAndOrderFront:"),
                        ptr::null_mut(),
                    );
                }
            } else {
                msg_void_1_id(self.window.as_ptr(), sel(c"orderOut:"), ptr::null_mut());
            }
        }
    }

    pub fn focus(&self) {
        let _pool = AutoreleasePool::push();
        // SAFETY: `self.window` is a live `NSWindow`.
        unsafe {
            let app = msg_0(cls(c"NSApplication") as Id, sel(c"sharedApplication"));
            if !app.is_null() {
                msg_void_1_bool(app, sel(c"activateIgnoringOtherApps:"), true);
            }
            msg_void_1_id(
                self.window.as_ptr(),
                sel(c"makeKeyAndOrderFront:"),
                ptr::null_mut(),
            );
        }
    }

    /// Returns `true` if this `NSWindow` currently occupies a native macOS Fullscreen Space.
    pub fn is_full_screen(&self) -> bool {
        let _pool = AutoreleasePool::push();
        // SAFETY: Read-only `styleMask` query on live `NSWindow`.
        unsafe {
            let style_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
                transmute(objc_msgSend as *const ());
            (style_fn(self.window.as_ptr(), sel(c"styleMask")) & NS_WINDOW_STYLE_MASK_FULL_SCREEN)
                != 0
        }
    }

    /// Enters or exits a dedicated native macOS Fullscreen Space (`toggleFullScreen:`).
    pub fn set_full_screen(&self, enabled: bool) {
        if self.is_full_screen() == enabled {
            return;
        }
        let _pool = AutoreleasePool::push();
        // SAFETY: Standard AppKit `toggleFullScreen:` invocation on the main thread.
        unsafe {
            msg_void_1_id(
                self.window.as_ptr(),
                sel(c"toggleFullScreen:"),
                ptr::null_mut(),
            );
        }
    }

    pub fn backing_scale(&self) -> DisplayScale {
        let _pool = AutoreleasePool::push();
        // SAFETY: `self.window` is a live `NSWindow`.
        let scale = unsafe { msg_f64_0(self.window.as_ptr(), sel(c"backingScaleFactor")) };
        DisplayScale::new(scale as f32)
    }

    pub fn client_size_px(&self) -> Option<[u32; 2]> {
        let _pool = AutoreleasePool::push();
        let scale = f64::from(self.backing_scale().factor());
        // SAFETY: Read `contentView.bounds` from live `NSWindow`.
        let rect = unsafe {
            let view = msg_0(self.window.as_ptr(), sel(c"contentView"));
            if view.is_null() {
                return None;
            }
            msg_rect_0(view, sel(c"bounds"))
        };
        let w = (rect.size.width * scale).round().max(0.0) as u32;
        let h = (rect.size.height * scale).round().max(0.0) as u32;
        Some([w, h])
    }

    pub fn virtual_rect(&self) -> VirtualRectPx {
        let _pool = AutoreleasePool::push();
        let scale = self.backing_scale();
        let primary_h = primary_display_height_pt();
        // SAFETY: Read `frame` from live `NSWindow`.
        let frame = unsafe { msg_rect_0(self.window.as_ptr(), sel(c"frame")) };
        appkit_screen_pt_to_virtual_px(
            AppKitRectPt {
                x: frame.origin.x,
                y: frame.origin.y,
                width: frame.size.width,
                height: frame.size.height,
            },
            primary_h,
            scale,
        )
    }

    pub fn apply_patch(&mut self, patch: &SurfacePatch) -> Result<(), PlatformError> {
        if let Some(title) = &patch.title {
            self.set_title(title)?;
        }
        if let Some(alpha) = patch.alpha_composed {
            self.alpha_composed = alpha;
            let _pool = AutoreleasePool::push();
            // SAFETY: Update `NSWindow` opacity on main thread.
            unsafe {
                msg_void_1_bool(self.window.as_ptr(), sel(c"setOpaque:"), !alpha);
            }
        }
        if let Some(bounds) = patch.bounds {
            let _pool = AutoreleasePool::push();
            let scale = self.backing_scale();
            let primary_h = primary_display_height_pt();
            let pt = virtual_px_to_appkit_screen_pt(bounds, primary_h, scale);
            let ns_rect = NSRect {
                origin: NSPoint { x: pt.x, y: pt.y },
                size: NSSize {
                    width: pt.width.max(1.0),
                    height: pt.height.max(1.0),
                },
            };
            // SAFETY: `setFrame:display:` on live `NSWindow`.
            unsafe {
                let f: unsafe extern "C" fn(Id, Sel, NSRect, u8) =
                    transmute(objc_msgSend as *const ());
                f(self.window.as_ptr(), sel(c"setFrame:display:"), ns_rect, 1);
            }
            let s = f64::from(scale.factor());
            self.layer.set_contents_scale(s);
            self.layer.set_drawable_size(
                (pt.width * s).round().max(1.0) as u32,
                (pt.height * s).round().max(1.0) as u32,
            );
        }
        if let Some(visible) = patch.visible {
            self.set_visible(visible);
        }
        Ok(())
    }
}

impl Drop for AppKitWindow {
    fn drop(&mut self) {
        let _pool = AutoreleasePool::push();
        // SAFETY: Detach Rust `ViewState` before releasing the view and closing the window.
        unsafe {
            detach_view_state(self.metal_view.as_ptr());
            msg_void_1_id(self.window.as_ptr(), sel(c"orderOut:"), ptr::null_mut());
            msg_void_0(self.window.as_ptr(), sel(c"close"));
            objc_release(self.metal_view.as_ptr());
            objc_release(self.window.as_ptr());
        }
    }
}
