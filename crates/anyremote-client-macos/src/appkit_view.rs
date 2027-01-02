//! Custom AppKit `NSView` subclass (`AnyRemoteMetalView`) capturing native
//! keyboard, pointer, precision trackpad scroll, and `NSTextInputClient` IME
//! events and forwarding them as typed [`MacViewEvent`] values.

#![cfg(target_os = "macos")]

use crate::{keymap::macos_keycode_to_hid, window::MacSurfaceId};
use anyremote_client_core::platform::DisplayScale;
use anyremote_input::{Button, GesturePhase, PhysicalKey, ScrollDelta};
use std::{
    collections::VecDeque,
    ffi::{CStr, c_char, c_void},
    mem::transmute,
    ptr,
    sync::{Arc, Mutex, OnceLock},
};

type Id = *mut c_void;
type Sel = *const c_void;
type Class = *const c_void;
type NSUInteger = usize;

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

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct NSRange {
    location: NSUInteger,
    length: NSUInteger,
}

const NS_NOT_FOUND: NSUInteger = NSUInteger::MAX;

/// Typed native input, IME, and lifecycle events emitted by an `AnyRemoteMetalView`.
#[derive(Clone, Debug, PartialEq)]
pub enum MacViewEvent {
    Key {
        surface: MacSurfaceId,
        keycode: u16,
        physical: Option<PhysicalKey>,
        down: bool,
        repeat: bool,
    },
    PointerButton {
        surface: MacSurfaceId,
        button: Button,
        down: bool,
        surface_px: [i32; 2],
        surface_size_px: [u32; 2],
    },
    PointerMove {
        surface: MacSurfaceId,
        surface_px: [i32; 2],
        surface_size_px: [u32; 2],
    },
    Scroll {
        surface: MacSurfaceId,
        delta: ScrollDelta,
        phase: GesturePhase,
        surface_px: [i32; 2],
        surface_size_px: [u32; 2],
    },
    ImePreedit {
        surface: MacSurfaceId,
        text_utf16: Vec<u16>,
        cursor: u32,
    },
    ImeCommit {
        surface: MacSurfaceId,
        text_utf16: Vec<u16>,
    },
    ImeCancel {
        surface: MacSurfaceId,
    },
    Resize {
        surface: MacSurfaceId,
        size_px: [u32; 2],
        scale: DisplayScale,
    },
    FocusChanged {
        surface: MacSurfaceId,
        focused: bool,
    },
    CloseRequested {
        surface: MacSurfaceId,
    },
    FilesDropped {
        surface: MacSurfaceId,
        paths: Vec<std::path::PathBuf>,
    },
}

type ViewEventListener = Arc<dyn Fn(MacViewEvent) + Send + Sync>;

/// Shared bounded event queue drained by the client main loop or delivered
/// immediately through an installed event-driven listener.
#[derive(Clone, Default)]
pub struct MacEventQueue {
    inner: Arc<Mutex<VecDeque<MacViewEvent>>>,
    listener: Arc<Mutex<Option<ViewEventListener>>>,
}

impl MacEventQueue {
    const MAX_QUEUED: usize = 4096;

    /// Installs an event-driven listener invoked immediately on every [`Self::push`].
    /// Any events already queued are flushed into the listener right away.
    pub fn set_listener(&self, listener: impl Fn(MacViewEvent) + Send + Sync + 'static) {
        let cb: ViewEventListener = Arc::new(listener);
        *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb.clone());
        let pending: Vec<MacViewEvent> = {
            let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        for ev in pending {
            cb(ev);
        }
    }

    pub fn push(&self, event: MacViewEvent) {
        if let Some(cb) = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            cb(event);
            return;
        }
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= Self::MAX_QUEUED {
            q.pop_front();
        }
        q.push_back(event);
    }

    pub fn drain(&self, out: &mut Vec<MacViewEvent>) {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        out.extend(q.drain(..));
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Per-view state attached to each `AnyRemoteMetalView` instance via an ivar.
struct ViewState {
    surface: MacSurfaceId,
    queue: MacEventQueue,
    marked_utf16_len: usize,
    last_modifier_flags: NSUInteger,
}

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
}

const IVAR_STATE: &CStr = c"_anyremoteState";

unsafe fn sel(name: &CStr) -> Sel {
    // SAFETY: `name` is a valid NUL-terminated selector name.
    unsafe { sel_registerName(name.as_ptr()) }
}

unsafe fn state_slot(obj: Id) -> *mut *mut ViewState {
    // SAFETY: `obj` is an instance of `AnyRemoteMetalView` which declares `_anyremoteState`.
    unsafe {
        let cls = object_getClass(obj);
        let ivar = class_getInstanceVariable(cls, IVAR_STATE.as_ptr());
        let offset = ivar_getOffset(ivar);
        (obj as *mut u8).offset(offset) as *mut *mut ViewState
    }
}

unsafe fn view_state_mut(obj: Id) -> Option<&'static mut ViewState> {
    // SAFETY: Reads the boxed `ViewState` pointer stored in `_anyremoteState`.
    unsafe {
        let ptr = *state_slot(obj);
        ptr.as_mut()
    }
}

/// Converts an `NSEvent` phase bitmask into [`GesturePhase`].
pub fn nsevent_phase_to_gesture_phase(phase: usize, momentum_phase: usize) -> GesturePhase {
    if momentum_phase != 0 {
        return GesturePhase::Momentum;
    }
    match phase {
        1 => GesturePhase::Began,
        4 => GesturePhase::Changed,
        8 => GesturePhase::Ended,
        16 => GesturePhase::Cancelled,
        _ => GesturePhase::None,
    }
}

unsafe fn event_surface_px(view: Id, event: Id) -> ([i32; 2], [u32; 2]) {
    // SAFETY: Queries `[event locationInWindow]`, `[view convertPoint:fromView:nil]`,
    // `[view bounds]`, and `[[view window] backingScaleFactor]`.
    unsafe {
        let loc_fn: unsafe extern "C" fn(Id, Sel) -> NSPoint = transmute(objc_msgSend as *const ());
        let win_pt = loc_fn(event, sel(c"locationInWindow"));

        let conv_fn: unsafe extern "C" fn(Id, Sel, NSPoint, Id) -> NSPoint =
            transmute(objc_msgSend as *const ());
        let view_pt = conv_fn(
            view,
            sel(c"convertPoint:fromView:"),
            win_pt,
            ptr::null_mut(),
        );

        #[cfg(target_arch = "aarch64")]
        let bounds = {
            let bounds_fn: unsafe extern "C" fn(Id, Sel) -> NSRect =
                transmute(objc_msgSend as *const ());
            bounds_fn(view, sel(c"bounds"))
        };
        #[cfg(target_arch = "x86_64")]
        let bounds = {
            #[link(name = "objc", kind = "dylib")]
            unsafe extern "C" {
                fn objc_msgSend_stret();
            }
            let bounds_fn: unsafe extern "C" fn(Id, Sel) -> NSRect =
                transmute(objc_msgSend_stret as *const ());
            bounds_fn(view, sel(c"bounds"))
        };

        let win_fn: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        let win = win_fn(view, sel(c"window"));
        let scale = if win.is_null() {
            1.0
        } else {
            let scale_fn: unsafe extern "C" fn(Id, Sel) -> f64 =
                transmute(objc_msgSend as *const ());
            let s = scale_fn(win, sel(c"backingScaleFactor"));
            if s.is_finite() && s > 0.0 { s } else { 1.0 }
        };

        // Flip AppKit bottom-left Y to AnyRemote top-left physical pixels.
        let x_px = (view_pt.x * scale).round() as i32;
        let y_px = ((bounds.size.height - view_pt.y) * scale).round() as i32;
        let size_px = [
            (bounds.size.width * scale).round().max(1.0) as u32,
            (bounds.size.height * scale).round().max(1.0) as u32,
        ];
        ([x_px, y_px], size_px)
    }
}

unsafe fn nsstring_to_utf16(obj: Id) -> Vec<u16> {
    if obj.is_null() {
        return Vec::new();
    }
    // SAFETY: Handles both `NSString` and `NSAttributedString` (by calling `-string` if needed).
    unsafe {
        let resp_fn: unsafe extern "C" fn(Id, Sel, Sel) -> u8 =
            transmute(objc_msgSend as *const ());
        let string_obj = if resp_fn(obj, sel(c"respondsToSelector:"), sel(c"string")) != 0 {
            let get_str: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
            get_str(obj, sel(c"string"))
        } else {
            obj
        };
        if string_obj.is_null() {
            return Vec::new();
        }
        let len_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
            transmute(objc_msgSend as *const ());
        let len = len_fn(string_obj, sel(c"length"));
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; len];
        let get_chars: unsafe extern "C" fn(Id, Sel, *mut u16, NSRange) =
            transmute(objc_msgSend as *const ());
        get_chars(
            string_obj,
            sel(c"getCharacters:range:"),
            buf.as_mut_ptr(),
            NSRange {
                location: 0,
                length: len,
            },
        );
        buf
    }
}

// --- Objective-C method implementations for `AnyRemoteMetalView` ---

unsafe extern "C" fn imp_accepts_first_responder(_this: Id, _cmd: Sel) -> u8 {
    1
}

unsafe extern "C" fn imp_become_first_responder(this: Id, _cmd: Sel) -> u8 {
    // SAFETY: `this` is `AnyRemoteMetalView`.
    unsafe {
        if let Some(state) = view_state_mut(this) {
            state.queue.push(MacViewEvent::FocusChanged {
                surface: state.surface,
                focused: true,
            });
        }
    }
    1
}

unsafe extern "C" fn imp_resign_first_responder(this: Id, _cmd: Sel) -> u8 {
    // SAFETY: `this` is `AnyRemoteMetalView`.
    unsafe {
        if let Some(state) = view_state_mut(this) {
            state.queue.push(MacViewEvent::FocusChanged {
                surface: state.surface,
                focused: false,
            });
        }
    }
    1
}

unsafe extern "C" fn imp_key_down(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: `this` is `AnyRemoteMetalView` and `event` is `NSEvent`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let kc_fn: unsafe extern "C" fn(Id, Sel) -> u16 = transmute(objc_msgSend as *const ());
        let rep_fn: unsafe extern "C" fn(Id, Sel) -> u8 = transmute(objc_msgSend as *const ());
        let keycode = kc_fn(event, sel(c"keyCode"));
        let repeat = rep_fn(event, sel(c"isARepeat")) != 0;
        state.queue.push(MacViewEvent::Key {
            surface: state.surface,
            keycode,
            physical: macos_keycode_to_hid(keycode),
            down: true,
            repeat,
        });
    }
}

unsafe extern "C" fn imp_key_up(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: `this` is `AnyRemoteMetalView` and `event` is `NSEvent`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let kc_fn: unsafe extern "C" fn(Id, Sel) -> u16 = transmute(objc_msgSend as *const ());
        let keycode = kc_fn(event, sel(c"keyCode"));
        state.queue.push(MacViewEvent::Key {
            surface: state.surface,
            keycode,
            physical: macos_keycode_to_hid(keycode),
            down: false,
            repeat: false,
        });
    }
}

unsafe extern "C" fn imp_flags_changed(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: `this` is `AnyRemoteMetalView` and `event` is `NSEvent`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let kc_fn: unsafe extern "C" fn(Id, Sel) -> u16 = transmute(objc_msgSend as *const ());
        let flags_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
            transmute(objc_msgSend as *const ());
        let keycode = kc_fn(event, sel(c"keyCode"));
        let flags = flags_fn(event, sel(c"modifierFlags"));
        let down = flags > state.last_modifier_flags;
        state.last_modifier_flags = flags;
        state.queue.push(MacViewEvent::Key {
            surface: state.surface,
            keycode,
            physical: macos_keycode_to_hid(keycode),
            down,
            repeat: false,
        });
    }
}

unsafe fn push_button(this: Id, event: Id, button: Button, down: bool) {
    // SAFETY: `this` is `AnyRemoteMetalView` and `event` is `NSEvent`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let (surface_px, surface_size_px) = event_surface_px(this, event);
        state.queue.push(MacViewEvent::PointerButton {
            surface: state.surface,
            button,
            down,
            surface_px,
            surface_size_px,
        });
    }
}

unsafe extern "C" fn imp_mouse_down(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Left mouse button down on `AnyRemoteMetalView`.
    unsafe { push_button(this, event, Button::Left, true) };
}

unsafe extern "C" fn imp_mouse_up(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Left mouse button up on `AnyRemoteMetalView`.
    unsafe { push_button(this, event, Button::Left, false) };
}

unsafe extern "C" fn imp_right_mouse_down(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Right mouse button down on `AnyRemoteMetalView`.
    unsafe { push_button(this, event, Button::Right, true) };
}

unsafe extern "C" fn imp_right_mouse_up(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Right mouse button up on `AnyRemoteMetalView`.
    unsafe { push_button(this, event, Button::Right, false) };
}

unsafe extern "C" fn imp_other_mouse_down(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Middle mouse button down on `AnyRemoteMetalView`.
    unsafe { push_button(this, event, Button::Middle, true) };
}

unsafe extern "C" fn imp_other_mouse_up(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Middle mouse button up on `AnyRemoteMetalView`.
    unsafe { push_button(this, event, Button::Middle, false) };
}

unsafe extern "C" fn imp_mouse_moved(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Pointer motion on `AnyRemoteMetalView`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let (surface_px, surface_size_px) = event_surface_px(this, event);
        state.queue.push(MacViewEvent::PointerMove {
            surface: state.surface,
            surface_px,
            surface_size_px,
        });
    }
}

unsafe extern "C" fn imp_scroll_wheel(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Scroll wheel / trackpad gesture on `AnyRemoteMetalView`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let precise_fn: unsafe extern "C" fn(Id, Sel) -> u8 = transmute(objc_msgSend as *const ());
        let f64_fn: unsafe extern "C" fn(Id, Sel) -> f64 = transmute(objc_msgSend as *const ());
        let phase_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
            transmute(objc_msgSend as *const ());

        let precise = precise_fn(event, sel(c"hasPreciseScrollingDeltas")) != 0;
        let dx = f64_fn(event, sel(c"scrollingDeltaX")) as f32;
        let dy = f64_fn(event, sel(c"scrollingDeltaY")) as f32;
        let delta = if precise {
            ScrollDelta::Pixels { x: dx, y: dy }
        } else {
            ScrollDelta::Lines { x: dx, y: dy }
        };
        let phase = nsevent_phase_to_gesture_phase(
            phase_fn(event, sel(c"phase")),
            phase_fn(event, sel(c"momentumPhase")),
        );
        let (surface_px, surface_size_px) = event_surface_px(this, event);
        state.queue.push(MacViewEvent::Scroll {
            surface: state.surface,
            delta,
            phase,
            surface_px,
            surface_size_px,
        });
    }
}

// --- `NSTextInputClient` protocol methods ---

unsafe extern "C" fn imp_insert_text(this: Id, _cmd: Sel, string: Id, _replacement: NSRange) {
    // SAFETY: `string` is `NSString` or `NSAttributedString` supplied by Cocoa IME.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let utf16 = nsstring_to_utf16(string);
        state.marked_utf16_len = 0;
        if !utf16.is_empty() {
            state.queue.push(MacViewEvent::ImeCommit {
                surface: state.surface,
                text_utf16: utf16,
            });
        }
    }
}

unsafe extern "C" fn imp_set_marked_text(
    this: Id,
    _cmd: Sel,
    string: Id,
    selected: NSRange,
    _replacement: NSRange,
) {
    // SAFETY: `string` is `NSString` or `NSAttributedString` supplied by Cocoa IME.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let utf16 = nsstring_to_utf16(string);
        state.marked_utf16_len = utf16.len();
        let cursor = selected.location.min(utf16.len()) as u32;
        state.queue.push(MacViewEvent::ImePreedit {
            surface: state.surface,
            text_utf16: utf16,
            cursor,
        });
    }
}

unsafe extern "C" fn imp_unmark_text(this: Id, _cmd: Sel) {
    // SAFETY: Clears marked text state on `AnyRemoteMetalView`.
    unsafe {
        if let Some(state) = view_state_mut(this)
            && state.marked_utf16_len > 0
        {
            state.marked_utf16_len = 0;
            state.queue.push(MacViewEvent::ImeCancel {
                surface: state.surface,
            });
        }
    }
}

unsafe extern "C" fn imp_has_marked_text(this: Id, _cmd: Sel) -> u8 {
    // SAFETY: Reads `marked_utf16_len` from `ViewState`.
    unsafe { u8::from(view_state_mut(this).is_some_and(|s| s.marked_utf16_len > 0)) }
}

unsafe extern "C" fn imp_marked_range(this: Id, _cmd: Sel) -> NSRange {
    // SAFETY: Reads `marked_utf16_len` from `ViewState`.
    unsafe {
        match view_state_mut(this) {
            Some(s) if s.marked_utf16_len > 0 => NSRange {
                location: 0,
                length: s.marked_utf16_len,
            },
            _ => NSRange {
                location: NS_NOT_FOUND,
                length: 0,
            },
        }
    }
}

unsafe extern "C" fn imp_selected_range(_this: Id, _cmd: Sel) -> NSRange {
    NSRange {
        location: NS_NOT_FOUND,
        length: 0,
    }
}

/// Registers (once per process) and returns the `AnyRemoteMetalView` Objective-C class.
pub fn anyremote_metal_view_class() -> Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let raw = *CLASS.get_or_init(|| {
        // SAFETY: Registers a single unique `NSView` subclass with ivar and input/IME methods.
        unsafe {
            let super_cls = objc_getClass(c"NSView".as_ptr());
            let cls = objc_allocateClassPair(super_cls, c"AnyRemoteMetalView".as_ptr(), 0);
            if cls.is_null() {
                return objc_getClass(c"AnyRemoteMetalView".as_ptr()) as usize;
            }
            let ptr_size = std::mem::size_of::<*mut ViewState>();
            let ptr_align = std::mem::align_of::<*mut ViewState>().trailing_zeros() as u8;
            class_addIvar(
                cls,
                IVAR_STATE.as_ptr(),
                ptr_size,
                ptr_align,
                c"^v".as_ptr(),
            );

            class_addMethod(
                cls,
                sel(c"acceptsFirstResponder"),
                imp_accepts_first_responder as *const c_void,
                c"B@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"becomeFirstResponder"),
                imp_become_first_responder as *const c_void,
                c"B@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"resignFirstResponder"),
                imp_resign_first_responder as *const c_void,
                c"B@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"keyDown:"),
                imp_key_down as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"keyUp:"),
                imp_key_up as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"flagsChanged:"),
                imp_flags_changed as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"mouseDown:"),
                imp_mouse_down as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"mouseUp:"),
                imp_mouse_up as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"rightMouseDown:"),
                imp_right_mouse_down as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"rightMouseUp:"),
                imp_right_mouse_up as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"otherMouseDown:"),
                imp_other_mouse_down as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"otherMouseUp:"),
                imp_other_mouse_up as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"mouseMoved:"),
                imp_mouse_moved as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"mouseDragged:"),
                imp_mouse_moved as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"rightMouseDragged:"),
                imp_mouse_moved as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"otherMouseDragged:"),
                imp_mouse_moved as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"scrollWheel:"),
                imp_scroll_wheel as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"insertText:replacementRange:"),
                imp_insert_text as *const c_void,
                c"v@:@{_NSRange=QQ}".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"setMarkedText:selectedRange:replacementRange:"),
                imp_set_marked_text as *const c_void,
                c"v@:@{_NSRange=QQ}{_NSRange=QQ}".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"unmarkText"),
                imp_unmark_text as *const c_void,
                c"v@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"hasMarkedText"),
                imp_has_marked_text as *const c_void,
                c"B@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"markedRange"),
                imp_marked_range as *const c_void,
                c"{_NSRange=QQ}@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"selectedRange"),
                imp_selected_range as *const c_void,
                c"{_NSRange=QQ}@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"draggingEntered:"),
                imp_dragging_entered as *const c_void,
                c"Q@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"performDragOperation:"),
                imp_perform_drag_operation as *const c_void,
                c"B@:@".as_ptr(),
            );

            objc_registerClassPair(cls);
            cls as usize
        }
    });
    raw as Class
}

unsafe extern "C" fn imp_dragging_entered(_this: Id, _cmd: Sel, _sender: Id) -> NSUInteger {
    // NSDragOperationCopy = 1
    1
}

unsafe extern "C" fn imp_perform_drag_operation(this: Id, _cmd: Sel, sender: Id) -> u8 {
    // SAFETY: Standard AppKit `NSDraggingInfo` pasteboard file list extraction.
    unsafe {
        let Some(st) = view_state_mut(this) else {
            return 0;
        };
        if sender.is_null() {
            return 0;
        }
        let msg_0: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        let msg_1_id: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            transmute(objc_msgSend as *const ());
        let pb = msg_0(sender, sel(c"draggingPasteboard"));
        if pb.is_null() {
            return 0;
        }
        let ns_str_cls = objc_getClass(c"NSString".as_ptr()) as Id;
        let str_from_utf8: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
            transmute(objc_msgSend as *const ());
        let ns_type = str_from_utf8(
            ns_str_cls,
            sel(c"stringWithUTF8String:"),
            c"NSFilenamesPboardType".as_ptr(),
        );
        let plist = msg_1_id(pb, sel(c"propertyListForType:"), ns_type);
        if plist.is_null() {
            return 0;
        }
        let count_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
            transmute(objc_msgSend as *const ());
        let item_fn: unsafe extern "C" fn(Id, Sel, NSUInteger) -> Id =
            transmute(objc_msgSend as *const ());
        let utf8_fn: unsafe extern "C" fn(Id, Sel) -> *const c_char =
            transmute(objc_msgSend as *const ());
        let count = count_fn(plist, sel(c"count"));
        let mut paths = Vec::with_capacity(count.min(256));
        for i in 0..count.min(256) {
            let item = item_fn(plist, sel(c"objectAtIndex:"), i);
            if item.is_null() {
                continue;
            }
            let cstr = utf8_fn(item, sel(c"UTF8String"));
            if !cstr.is_null()
                && let Ok(s) = CStr::from_ptr(cstr).to_str()
                && !s.is_empty()
            {
                paths.push(std::path::PathBuf::from(s));
            }
        }
        if paths.is_empty() {
            return 0;
        }
        st.queue.push(MacViewEvent::FilesDropped {
            surface: st.surface,
            paths,
        });
        1
    }
}

/// Allocates and initializes an `AnyRemoteMetalView` attached to `queue`.
///
/// # Safety
/// Must be called on the macOS AppKit main thread. Caller owns the returned
/// Objective-C view and must call [`detach_view_state`] before releasing it.
pub unsafe fn create_metal_view(
    width_pt: f64,
    height_pt: f64,
    surface: MacSurfaceId,
    queue: MacEventQueue,
) -> Id {
    let cls = anyremote_metal_view_class();
    let frame = NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: width_pt.max(1.0),
            height: height_pt.max(1.0),
        },
    };
    // SAFETY: Allocates and initializes our registered `AnyRemoteMetalView` subclass.
    unsafe {
        let alloc_fn: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        let raw = alloc_fn(cls as Id, sel(c"alloc"));
        let init_fn: unsafe extern "C" fn(Id, Sel, NSRect) -> Id =
            transmute(objc_msgSend as *const ());
        let view = init_fn(raw, sel(c"initWithFrame:"), frame);
        if !view.is_null() {
            let boxed = Box::new(ViewState {
                surface,
                queue,
                marked_utf16_len: 0,
                last_modifier_flags: 0,
            });
            *state_slot(view) = Box::into_raw(boxed);
            // Register for Finder file drag-and-drop (`NSFilenamesPboardType`).
            let ns_str_cls = objc_getClass(c"NSString".as_ptr()) as Id;
            let ns_arr_cls = objc_getClass(c"NSArray".as_ptr()) as Id;
            let str_fn: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
                transmute(objc_msgSend as *const ());
            let arr_fn: unsafe extern "C" fn(Id, Sel, Id) -> Id =
                transmute(objc_msgSend as *const ());
            let reg_fn: unsafe extern "C" fn(Id, Sel, Id) = transmute(objc_msgSend as *const ());
            let ns_type = str_fn(
                ns_str_cls,
                sel(c"stringWithUTF8String:"),
                c"NSFilenamesPboardType".as_ptr(),
            );
            let types = arr_fn(ns_arr_cls, sel(c"arrayWithObject:"), ns_type);
            if !types.is_null() {
                reg_fn(view, sel(c"registerForDraggedTypes:"), types);
            }
        }
        view
    }
}

/// Frees the Rust `ViewState` attached to `view` before the `NSWindow` closes.
///
/// # Safety
/// `view` must be a valid `AnyRemoteMetalView` created by [`create_metal_view`].
pub unsafe fn detach_view_state(view: Id) {
    if view.is_null() {
        return;
    }
    // SAFETY: Atomically swaps `_anyremoteState` to null and drops the boxed `ViewState` once.
    unsafe {
        let slot = state_slot(view);
        let ptr = *slot;
        *slot = ptr::null_mut();
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_nsevent_scroll_phases_accurately() {
        assert_eq!(nsevent_phase_to_gesture_phase(1, 0), GesturePhase::Began);
        assert_eq!(nsevent_phase_to_gesture_phase(4, 0), GesturePhase::Changed);
        assert_eq!(nsevent_phase_to_gesture_phase(8, 0), GesturePhase::Ended);
        assert_eq!(
            nsevent_phase_to_gesture_phase(16, 0),
            GesturePhase::Cancelled
        );
        assert_eq!(nsevent_phase_to_gesture_phase(0, 4), GesturePhase::Momentum);
        assert_eq!(nsevent_phase_to_gesture_phase(0, 0), GesturePhase::None);
    }

    #[test]
    fn registers_anyremote_metal_view_class_idempotently() {
        let c1 = anyremote_metal_view_class();
        let c2 = anyremote_metal_view_class();
        assert!(!c1.is_null());
        assert_eq!(c1, c2);
    }

    #[test]
    fn event_queue_listener_flushes_pending_and_delivers_immediately() {
        let queue = MacEventQueue::default();
        queue.push(MacViewEvent::FocusChanged {
            surface: MacSurfaceId::new(7),
            focused: true,
        });
        assert_eq!(queue.len(), 1);

        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = received.clone();
        queue.set_listener(move |ev| {
            received_clone.lock().unwrap().push(ev);
        });
        assert!(queue.is_empty());

        queue.push(MacViewEvent::PointerMove {
            surface: MacSurfaceId::new(7),
            surface_px: [10, 20],
            surface_size_px: [800, 600],
        });

        let events = received.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            MacViewEvent::FocusChanged { focused: true, .. }
        ));
        assert!(matches!(
            events[1],
            MacViewEvent::PointerMove {
                surface_px: [10, 20],
                surface_size_px: [800, 600],
                ..
            }
        ));
    }
}
