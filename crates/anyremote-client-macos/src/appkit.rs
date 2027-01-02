//! Native macOS AppKit `NSWindow` + layer-backed `NSView` host wired directly
//! to [`MetalLayerSurface`] for zero-copy Metal presentation.
//!
//! All methods in this module must be called on the macOS AppKit main thread.

#![cfg(target_os = "macos")]

use crate::{
    appkit_view::{MacEventQueue, create_metal_view, detach_view_state, set_view_ime_state},
    geometry::{AppKitRectPt, appkit_screen_pt_to_virtual_px, virtual_px_to_appkit_screen_pt},
    metal::{MetalLayerSurface, MetalRenderer},
    window::MacSurfaceId,
};
use anyremote_client_core::platform::{
    DisplayScale, PlatformError, SurfaceKind, SurfacePatch, SurfaceRectPx, SurfaceSpec,
    VirtualRectPx,
};
use std::{
    ffi::{CStr, c_char, c_void},
    fmt,
    marker::PhantomData,
    mem::transmute,
    ptr::{self, NonNull},
    sync::OnceLock,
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
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addIvar(
        cls: Class,
        name: *const c_char,
        size: usize,
        alignment: u8,
        types: *const c_char,
    ) -> u8;
    fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> u8;
    fn class_getInstanceVariable(cls: Class, name: *const c_char) -> *const c_void;
    fn object_getClass(obj: Id) -> Class;
    fn ivar_getOffset(ivar: *const c_void) -> isize;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_release(obj: Id);
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

struct WindowDelegateState {
    surface: MacSurfaceId,
    queue: MacEventQueue,
}

const IVAR_WIN_DELEGATE_STATE: &CStr = c"_anyremoteWinState";

unsafe fn delegate_state_slot(obj: Id) -> *mut *mut WindowDelegateState {
    // SAFETY: `obj` is an instance of `AnyRemoteWindowDelegate` declaring `_anyremoteWinState`.
    unsafe {
        let cls = object_getClass(obj);
        let ivar = class_getInstanceVariable(cls, IVAR_WIN_DELEGATE_STATE.as_ptr());
        let offset = ivar_getOffset(ivar);
        (obj as *mut u8).offset(offset) as *mut *mut WindowDelegateState
    }
}

unsafe extern "C" fn imp_window_should_close(this: Id, _cmd: Sel, _sender: Id) -> u8 {
    // SAFETY: `this` is a live `AnyRemoteWindowDelegate` while installed on `AppKitWindow`.
    unsafe {
        let ptr = *delegate_state_slot(this);
        if let Some(state) = ptr.as_mut() {
            state
                .queue
                .push(crate::appkit_view::MacViewEvent::CloseRequested {
                    surface: state.surface,
                });
        }
    }
    // Return NO so AppKit never hides a zombie `NSWindow` behind Rust's back;
    // Rust detaches the remote attachment and drops `AppKitWindow` cleanly.
    0
}

unsafe fn emit_resize_from_notification(this: Id, notification: Id) {
    // SAFETY: `this` is `AnyRemoteWindowDelegate` and `notification` is `NSNotification`
    // whose `-object` is the resized `NSWindow`.
    unsafe {
        let ptr = *delegate_state_slot(this);
        let Some(state) = ptr.as_mut() else {
            return;
        };
        if notification.is_null() {
            return;
        }
        let window = msg_0(notification, sel(c"object"));
        if window.is_null() {
            return;
        }
        let view = msg_0(window, sel(c"contentView"));
        if view.is_null() {
            return;
        }
        let scale = msg_f64_0(window, sel(c"backingScaleFactor"));
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let bounds = msg_rect_0(view, sel(c"bounds"));
        let w = (bounds.size.width * scale).round().max(1.0) as u32;
        let h = (bounds.size.height * scale).round().max(1.0) as u32;
        state.queue.push(crate::appkit_view::MacViewEvent::Resize {
            surface: state.surface,
            size_px: [w, h],
            scale: DisplayScale::new(scale as f32),
        });
    }
}

unsafe extern "C" fn imp_window_did_resize(this: Id, _cmd: Sel, notification: Id) {
    // SAFETY: Forwarded from AppKit `NSWindowDelegate::windowDidResize:`.
    unsafe { emit_resize_from_notification(this, notification) };
}

unsafe extern "C" fn imp_window_did_end_live_resize(this: Id, _cmd: Sel, notification: Id) {
    // SAFETY: Forwarded from AppKit `NSWindowDelegate::windowDidEndLiveResize:`.
    unsafe { emit_resize_from_notification(this, notification) };
}

unsafe extern "C" fn imp_window_did_change_backing_properties(
    this: Id,
    _cmd: Sel,
    notification: Id,
) {
    // SAFETY: Forwarded from AppKit `NSWindowDelegate::windowDidChangeBackingProperties:`.
    unsafe { emit_resize_from_notification(this, notification) };
}

unsafe extern "C" fn imp_window_did_become_key(this: Id, _cmd: Sel, _notification: Id) {
    // SAFETY: `this` is a live `AnyRemoteWindowDelegate` while installed on `AppKitWindow`.
    unsafe {
        let ptr = *delegate_state_slot(this);
        if let Some(state) = ptr.as_mut() {
            state
                .queue
                .push(crate::appkit_view::MacViewEvent::FocusChanged {
                    surface: state.surface,
                    focused: true,
                });
        }
    }
}

unsafe extern "C" fn imp_window_did_resign_key(this: Id, _cmd: Sel, _notification: Id) {
    // SAFETY: `this` is a live `AnyRemoteWindowDelegate` while installed on `AppKitWindow`.
    unsafe {
        let ptr = *delegate_state_slot(this);
        if let Some(state) = ptr.as_mut() {
            state
                .queue
                .push(crate::appkit_view::MacViewEvent::FocusChanged {
                    surface: state.surface,
                    focused: false,
                });
        }
    }
}

fn anyremote_window_delegate_class() -> Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let raw = *CLASS.get_or_init(|| {
        // SAFETY: Registers a single `NSObject` subclass implementing `NSWindowDelegate`.
        unsafe {
            let super_cls = objc_getClass(c"NSObject".as_ptr());
            let cls = objc_allocateClassPair(super_cls, c"AnyRemoteWindowDelegate".as_ptr(), 0);
            if cls.is_null() {
                return objc_getClass(c"AnyRemoteWindowDelegate".as_ptr()) as usize;
            }
            let ptr_size = std::mem::size_of::<*mut WindowDelegateState>();
            let ptr_align = std::mem::align_of::<*mut WindowDelegateState>().trailing_zeros() as u8;
            class_addIvar(
                cls,
                IVAR_WIN_DELEGATE_STATE.as_ptr(),
                ptr_size,
                ptr_align,
                c"^v".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowShouldClose:"),
                imp_window_should_close as *const c_void,
                c"B@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowDidResize:"),
                imp_window_did_resize as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowDidEndLiveResize:"),
                imp_window_did_end_live_resize as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowDidChangeBackingProperties:"),
                imp_window_did_change_backing_properties as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowDidBecomeKey:"),
                imp_window_did_become_key as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"windowDidResignKey:"),
                imp_window_did_resign_key as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(cls);
            cls as usize
        }
    });
    raw as Class
}

unsafe fn create_window_delegate(
    surface: MacSurfaceId,
    queue: MacEventQueue,
) -> Option<NonNull<c_void>> {
    let cls = anyremote_window_delegate_class();
    // SAFETY: Standard `alloc`/`init` on our registered `AnyRemoteWindowDelegate` class.
    unsafe {
        let alloc = msg_0(cls as Id, sel(c"alloc"));
        let delegate = msg_0(alloc, sel(c"init"));
        let ptr = NonNull::new(delegate)?;
        let boxed = Box::new(WindowDelegateState { surface, queue });
        *delegate_state_slot(ptr.as_ptr()) = Box::into_raw(boxed);
        Some(ptr)
    }
}

unsafe fn detach_window_delegate_state(delegate: Id) {
    if delegate.is_null() {
        return;
    }
    // SAFETY: Atomically clears the ivar and frees the boxed `WindowDelegateState` once.
    unsafe {
        let slot = delegate_state_slot(delegate);
        let ptr = *slot;
        *slot = ptr::null_mut();
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
    }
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

/// Queries the primary macOS display's `backingScaleFactor` (e.g. `1.0` on
/// standard external monitors, `2.0` on Retina displays).
fn primary_backing_scale() -> DisplayScale {
    let _pool = AutoreleasePool::push();
    // SAFETY: Read-only `[NSScreen screens]` / `mainScreen` `backingScaleFactor` query.
    let scale = unsafe {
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
            1.0
        } else {
            let s = msg_f64_0(screen, sel(c"backingScaleFactor"));
            if s.is_finite() && s > 0.0 { s } else { 1.0 }
        }
    };
    DisplayScale::new(scale as f32)
}

/// Queries the primary macOS display's visible work area (`visibleFrame`) in AppKit logical points.
fn primary_visible_frame_pt() -> NSRect {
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
            NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: NSSize {
                    width: 1440.0,
                    height: 900.0,
                },
            }
        } else {
            let visible = msg_rect_0(screen, sel(c"visibleFrame"));
            if visible.size.width > 64.0 && visible.size.height > 64.0 {
                visible
            } else {
                NSRect {
                    origin: NSPoint { x: 0.0, y: 0.0 },
                    size: NSSize {
                        width: 1440.0,
                        height: 900.0,
                    },
                }
            }
        }
    }
}

/// Proportionally clamps an initial content size so a large remote monitor or
/// window (e.g. 4K Windows desktop on a 14-inch MacBook) fits inside `visible`
/// without macOS unilaterally shrinking only one axis and distorting its ratio.
fn clamp_content_size_proportionally(
    width: f64,
    height: f64,
    max_w: f64,
    max_h: f64,
) -> (f64, f64) {
    let w = width.max(64.0);
    let h = height.max(64.0);
    let limit_w = max_w.max(64.0);
    let limit_h = max_h.max(64.0);
    let scale = (limit_w / w).min(limit_h / h).min(1.0);
    ((w * scale).round().max(64.0), (h * scale).round().max(64.0))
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
    delegate: NonNull<c_void>,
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
        let initial_scale = primary_backing_scale();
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
        let visible = primary_visible_frame_pt();
        // Reserve ~36 pt for the standard macOS titlebar on titled windows so
        // AppKit does not silently clip height and skew the initial aspect ratio.
        let chrome_h = if matches!(
            spec.kind,
            SurfaceKind::Independent | SurfaceKind::OwnedPopup
        ) {
            36.0
        } else {
            0.0
        };
        let (fit_w, fit_h) = clamp_content_size_proportionally(
            rect_pt.width,
            rect_pt.height,
            visible.size.width,
            (visible.size.height - chrome_h).max(64.0),
        );
        let ns_rect = NSRect {
            origin: NSPoint {
                x: rect_pt.x.clamp(
                    visible.origin.x,
                    (visible.origin.x + visible.size.width - fit_w).max(visible.origin.x),
                ),
                y: rect_pt.y.clamp(
                    visible.origin.y,
                    (visible.origin.y + visible.size.height - fit_h - chrome_h)
                        .max(visible.origin.y),
                ),
            },
            size: NSSize {
                width: fit_w,
                height: fit_h,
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

        // SAFETY: Create our `AnyRemoteMetalView` subclass as a layer-hosting view
        // (`setLayer:` MUST be called before `setWantsLayer:YES` per AppKit docs),
        // bind an `AnyRemoteWindowDelegate` to intercept red-close clicks cleanly,
        // and install the view as the window's `contentView`.
        let (delegate, metal_view) = unsafe {
            let delegate = create_window_delegate(surface, queue.clone())
                .ok_or_else(|| appkit_err("AnyRemoteWindowDelegate allocation failed"))?;
            let raw_view =
                create_metal_view(ns_rect.size.width, ns_rect.size.height, surface, queue);
            let Some(view) = NonNull::new(raw_view) else {
                detach_window_delegate_state(delegate.as_ptr());
                objc_release(delegate.as_ptr());
                return Err(appkit_err("AnyRemoteMetalView allocation failed"));
            };
            msg_void_1_id(window.as_ptr(), sel(c"setDelegate:"), delegate.as_ptr());
            msg_void_1_id(view.as_ptr(), sel(c"setLayer:"), layer.raw_layer_ptr());
            msg_void_1_bool(view.as_ptr(), sel(c"setWantsLayer:"), true);
            msg_void_1_id(window.as_ptr(), sel(c"setContentView:"), view.as_ptr());
            msg_void_1_bool(window.as_ptr(), sel(c"setAcceptsMouseMovedEvents:"), true);
            msg_void_1_id(window.as_ptr(), sel(c"makeFirstResponder:"), view.as_ptr());
            (delegate, view)
        };

        let this = Self {
            window,
            delegate,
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

    /// Synchronizes remote IME activation and caret anchor rect with the hosted
    /// `AnyRemoteMetalView`'s `NSTextInputClient` + `MacImeBridge`.
    pub fn sync_ime_context(&self, active: bool, caret_in_surface: Option<SurfaceRectPx>) {
        // SAFETY: `MacAppKitWindow` is `!Send` (main-thread only) and owns `metal_view`.
        unsafe {
            set_view_ime_state(self.metal_view.as_ptr(), active, caret_in_surface);
        }
    }

    /// Synchronizes the hosted `CAMetalLayer` backing scale and drawable pixel
    /// dimensions with the window's current `contentView` bounds (e.g. after a
    /// user resize, display switch, or fullscreen Space transition).
    pub fn sync_layer_drawable_size(&self) {
        let scale = f64::from(self.backing_scale().factor());
        if let Some([w, h]) = self.client_size_px()
            && w > 0
            && h > 0
        {
            self.layer.set_contents_scale(scale);
            self.layer.set_drawable_size(w, h);
        }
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
            self.layer.set_opaque(!alpha);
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
            // Skip redundant `setFrame:display:YES` when bounds are already in place
            // (e.g. open popup panels receiving 60 Hz frame updates without moving).
            // SAFETY: Read current frame and conditionally update on live `NSWindow`.
            unsafe {
                let current = msg_rect_0(self.window.as_ptr(), sel(c"frame"));
                let unchanged = (current.origin.x - ns_rect.origin.x).abs() < 0.5
                    && (current.origin.y - ns_rect.origin.y).abs() < 0.5
                    && (current.size.width - ns_rect.size.width).abs() < 0.5
                    && (current.size.height - ns_rect.size.height).abs() < 0.5;
                if !unchanged {
                    let f: unsafe extern "C" fn(Id, Sel, NSRect, u8) =
                        transmute(objc_msgSend as *const ());
                    f(self.window.as_ptr(), sel(c"setFrame:display:"), ns_rect, 1);
                }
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
        // SAFETY: Detach delegate and Rust `ViewState` before closing and releasing the window.
        unsafe {
            msg_void_1_id(self.window.as_ptr(), sel(c"setDelegate:"), ptr::null_mut());
            detach_window_delegate_state(self.delegate.as_ptr());
            detach_view_state(self.metal_view.as_ptr());
            msg_void_1_id(self.window.as_ptr(), sel(c"orderOut:"), ptr::null_mut());
            msg_void_0(self.window.as_ptr(), sel(c"close"));
            objc_release(self.delegate.as_ptr());
            objc_release(self.metal_view.as_ptr());
            objc_release(self.window.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_delegate_intercepts_close_without_hiding_window() {
        let cls1 = anyremote_window_delegate_class();
        let cls2 = anyremote_window_delegate_class();
        assert!(!cls1.is_null());
        assert_eq!(cls1, cls2);

        let queue = MacEventQueue::default();
        let surface = MacSurfaceId::new(42);
        // SAFETY: Allocate our delegate on the test thread, invoke `windowShouldClose:`,
        // `windowDidBecomeKey:`, and `windowDidResignKey:`, verify emitted events, then clean up.
        unsafe {
            let delegate =
                create_window_delegate(surface, queue.clone()).expect("delegate created");
            let should_close: unsafe extern "C" fn(Id, Sel, Id) -> u8 =
                transmute(objc_msgSend as *const ());
            let res = should_close(
                delegate.as_ptr(),
                sel(c"windowShouldClose:"),
                ptr::null_mut(),
            );
            assert_eq!(res, 0);
            msg_void_1_id(
                delegate.as_ptr(),
                sel(c"windowDidBecomeKey:"),
                ptr::null_mut(),
            );
            msg_void_1_id(
                delegate.as_ptr(),
                sel(c"windowDidResignKey:"),
                ptr::null_mut(),
            );
            detach_window_delegate_state(delegate.as_ptr());
            objc_release(delegate.as_ptr());
        }

        let mut events = Vec::new();
        queue.drain(&mut events);
        assert_eq!(
            events,
            vec![
                crate::appkit_view::MacViewEvent::CloseRequested { surface },
                crate::appkit_view::MacViewEvent::FocusChanged {
                    surface,
                    focused: true,
                },
                crate::appkit_view::MacViewEvent::FocusChanged {
                    surface,
                    focused: false,
                },
            ]
        );
    }

    #[test]
    fn initial_window_size_clamps_proportionally_to_screen_work_area() {
        // 4K 16:9 (1920x1080 pt) into 1440x864 pt work area -> 1536x864 clamped by width -> 1440x810.
        assert_eq!(
            clamp_content_size_proportionally(1920.0, 1080.0, 1440.0, 864.0),
            (1440.0, 810.0)
        );
        // Smaller window fits untouched.
        assert_eq!(
            clamp_content_size_proportionally(800.0, 600.0, 1440.0, 864.0),
            (800.0, 600.0)
        );
    }
}
