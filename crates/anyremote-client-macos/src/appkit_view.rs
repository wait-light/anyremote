//! Custom AppKit `NSView` subclass (`AnyRemoteMetalView`) capturing native
//! keyboard, pointer, precision trackpad scroll, and `NSTextInputClient` IME
//! events and forwarding them as typed [`MacViewEvent`] values.

#![cfg(target_os = "macos")]

use crate::{ime::MacImeBridge, keymap::macos_keycode_to_hid, window::MacSurfaceId};
use anyremote_client_core::platform::{DisplayScale, LocalImeBridge, SurfaceRectPx};
use anyremote_input::{Button, GesturePhase, PhysicalKey, ScrollDelta};
use std::{
    collections::{HashSet, VecDeque},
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
    ime_bridge: MacImeBridge,
    ime_enabled: bool,
    last_pointer_px: Option<[i32; 2]>,
    marked_utf16: Vec<u16>,
    marked_selected_range: NSRange,
    in_interpret_key_events: bool,
    was_composing_on_keydown: bool,
    keydown_has_option: bool,
    ime_handled_key: bool,
    did_do_command: bool,
    ascii_passthrough: bool,
    ime_consumed_keycodes: HashSet<u16>,
    last_modifier_flags: NSUInteger,
}

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn objc_getProtocol(name: *const c_char) -> *const c_void;
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addProtocol(cls: Class, protocol: *const c_void) -> u8;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModifierTransition {
    Key { down: bool },
    CapsLockPulse,
}

/// Classifies an AppKit `flagsChanged:` transition using macOS per-side device
/// modifier masks (`NX_DEVICE*KEYMASK`), falling back to the device-independent
/// modifier bit when synthetic events omit device bits.
pub(crate) fn classify_modifier_flags_change(
    keycode: u16,
    flags: usize,
    prev_flags: usize,
) -> ModifierTransition {
    // Device-specific masks from `<IOKit/hidsystem/IOLLEvent.h>`:
    //   NX_DEVICELCTLKEYMASK   = 0x0001
    //   NX_DEVICELSHIFTKEYMASK = 0x0002
    //   NX_DEVICERSHIFTKEYMASK = 0x0004
    //   NX_DEVICELCMDKEYMASK   = 0x0008
    //   NX_DEVICERCMDKEYMASK   = 0x0010
    //   NX_DEVICELALTKEYMASK   = 0x0020
    //   NX_DEVICERALTKEYMASK   = 0x0040
    //   NX_DEVICERCTLKEYMASK   = 0x2000
    // Device-independent masks from `NSEventModifierFlags`:
    //   Shift = 1<<17, Control = 1<<18, Option = 1<<19, Command = 1<<20
    const DEVICE_MASK_BITS: usize = 0x207F;
    if keycode == 0x39 {
        // Caps Lock fires one `flagsChanged:` per physical toggle; synthesize a
        // complete press+release pulse so remote hosts toggle once cleanly.
        return ModifierTransition::CapsLockPulse;
    }
    let masks: Option<(usize, usize)> = match keycode {
        0x38 => Some((0x0002, 1 << 17)), // Left Shift
        0x3C => Some((0x0004, 1 << 17)), // Right Shift
        0x3B => Some((0x0001, 1 << 18)), // Left Control
        0x3E => Some((0x2000, 1 << 18)), // Right Control
        0x3A => Some((0x0020, 1 << 19)), // Left Option
        0x3D => Some((0x0040, 1 << 19)), // Right Option
        0x37 => Some((0x0008, 1 << 20)), // Left Command
        0x36 => Some((0x0010, 1 << 20)), // Right Command
        _ => None,
    };
    let down = if let Some((dev_mask, generic_mask)) = masks {
        let has_device_bits = ((flags | prev_flags) & DEVICE_MASK_BITS) != 0;
        if has_device_bits {
            (flags & dev_mask) != 0
        } else {
            (flags & generic_mask) != 0
        }
    } else {
        flags > prev_flags
    };
    ModifierTransition::Key { down }
}

/// Maps an AppKit `NSEvent.buttonNumber` for `otherMouseDown:`/`otherMouseUp:`
/// to AnyRemote's canonical [`Button`].
pub(crate) fn other_mouse_button(button_number: isize) -> Option<Button> {
    match button_number {
        2 => Some(Button::Middle),
        3 => Some(Button::X1),
        4 => Some(Button::X2),
        _ => None,
    }
}

/// Returns `true` for macOS virtual keycodes that are strictly non-character
/// navigation, editing, or function keys when no IME composition is active.
pub(crate) fn is_non_character_macos_keycode(keycode: u16) -> bool {
    matches!(
        keycode,
        0x24 // Return
            | 0x30 // Tab
            | 0x33 // Delete / Backspace
            | 0x35 // Escape
            | 0x4C // Keypad Enter
            | 0x60..=0x65 // F5..F9
            | 0x67 // F11
            | 0x69 // F13
            | 0x6A // F16
            | 0x6B // F14
            | 0x6D // F10
            | 0x6F // F12
            | 0x71 // F15
            | 0x72 // Help / Insert
            | 0x73 // Home
            | 0x74 // PageUp
            | 0x75 // ForwardDelete
            | 0x76 // F4
            | 0x77 // End
            | 0x78 // F2
            | 0x79 // PageDown
            | 0x7A // F1
            | 0x7B..=0x7E // Left, Right, Down, Up
    )
}

/// Decides whether `AnyRemoteMetalView::keyDown:` should pass `event` through
/// AppKit's `interpretKeyEvents:` for native IME composition/commit handling.
pub(crate) fn should_interpret_key_event(
    ime_enabled: bool,
    has_marked_text: bool,
    keycode: u16,
    modifier_flags: usize,
) -> bool {
    if !ime_enabled && !has_marked_text {
        return false;
    }
    const CMD_OR_CTRL_MASK: usize = (1 << 18) | (1 << 20);
    if has_marked_text {
        // While an IME preedit is live, allow Cocoa TIM to handle editing,
        // selection, candidate, commit, and cancel keys unless Cmd/Ctrl
        // shortcut is held.
        return (modifier_flags & CMD_OR_CTRL_MASK) == 0;
    }
    if (modifier_flags & CMD_OR_CTRL_MASK) != 0 {
        return false;
    }
    !is_non_character_macos_keycode(keycode)
}

/// Returns `true` when an `insertText:` callback fired synchronously inside
/// `interpretKeyEvents:` without an active preedit for a plain single ASCII
/// character, which should pass through as a native physical key event so
/// games, terminals, Vim, and English typing keep exact key semantics.
pub(crate) fn should_passthrough_ascii_insert(
    in_interpret_key_events: bool,
    was_composing: bool,
    has_option: bool,
    utf16: &[u16],
) -> bool {
    in_interpret_key_events
        && !was_composing
        && !has_option
        && utf16.len() == 1
        && (0x20..=0x7E).contains(&utf16[0])
}

/// Decides whether Cocoa IME consumed a key event passed to
/// `[NSTextInputContext handleEvent:]` (or `interpretKeyEvents:`).
///
/// Crucially, candidate-window navigation keys (Up/Down/PageUp/PageDown/`=`/`-`)
/// during an active CJK preedit return `handleEvent: == YES` without invoking
/// `setMarkedText:`, `insertText:`, `unmarkText`, or `doCommandBySelector:`.
/// Treating `(ctx_handled && !did_do_command && !ascii_passthrough)` as consumed
/// prevents those keys from leaking to the remote host mid-composition.
pub(crate) fn ime_consumed_key_event(
    ime_handled_callback: bool,
    ctx_handled: bool,
    did_do_command: bool,
    ascii_passthrough: bool,
) -> bool {
    ime_handled_callback || (ctx_handled && !did_do_command && !ascii_passthrough)
}

// --- Objective-C method implementations for `AnyRemoteMetalView` ---

unsafe extern "C" fn imp_accepts_first_responder(_this: Id, _cmd: Sel) -> u8 {
    1
}

unsafe extern "C" fn imp_become_first_responder(_this: Id, _cmd: Sel) -> u8 {
    // Window-level focus (`windowDidBecomeKey:` / `windowDidResignKey:` on
    // `AnyRemoteWindowDelegate`) is the single authoritative source of `FocusChanged`.
    1
}

unsafe extern "C" fn imp_resign_first_responder(_this: Id, _cmd: Sel) -> u8 {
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
        let flags_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
            transmute(objc_msgSend as *const ());
        let keycode = kc_fn(event, sel(c"keyCode"));
        let repeat = rep_fn(event, sel(c"isARepeat")) != 0;
        let flags = flags_fn(event, sel(c"modifierFlags"));

        if should_interpret_key_event(
            state.ime_enabled,
            !state.marked_utf16.is_empty(),
            keycode,
            flags,
        ) {
            const OPTION_MASK: usize = 1 << 19;
            state.in_interpret_key_events = true;
            state.was_composing_on_keydown = !state.marked_utf16.is_empty();
            state.keydown_has_option = (flags & OPTION_MASK) != 0;
            state.ime_handled_key = false;
            state.did_do_command = false;
            state.ascii_passthrough = false;

            let ctx_fn: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
            let input_ctx = ctx_fn(this, sel(c"inputContext"));
            let ctx_handled = if !input_ctx.is_null() {
                let handle_fn: unsafe extern "C" fn(Id, Sel, Id) -> u8 =
                    transmute(objc_msgSend as *const ());
                handle_fn(input_ctx, sel(c"handleEvent:"), event) != 0
            } else {
                let ns_arr_cls = objc_getClass(c"NSArray".as_ptr()) as Id;
                let arr_fn: unsafe extern "C" fn(Id, Sel, Id) -> Id =
                    transmute(objc_msgSend as *const ());
                let events = arr_fn(ns_arr_cls, sel(c"arrayWithObject:"), event);
                if !events.is_null() {
                    let interp_fn: unsafe extern "C" fn(Id, Sel, Id) =
                        transmute(objc_msgSend as *const ());
                    interp_fn(this, sel(c"interpretKeyEvents:"), events);
                }
                false
            };

            // Re-read state after re-entrant Cocoa IME callbacks complete.
            let Some(state) = view_state_mut(this) else {
                return;
            };
            state.in_interpret_key_events = false;
            if ime_consumed_key_event(
                state.ime_handled_key,
                ctx_handled,
                state.did_do_command,
                state.ascii_passthrough,
            ) {
                state.ime_consumed_keycodes.insert(keycode);
                return;
            }
        }

        state.ime_consumed_keycodes.remove(&keycode);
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
        if state.ime_consumed_keycodes.remove(&keycode) {
            return;
        }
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
        let prev = state.last_modifier_flags;
        state.last_modifier_flags = flags;
        let physical = macos_keycode_to_hid(keycode);
        match classify_modifier_flags_change(keycode, flags, prev) {
            ModifierTransition::Key { down } => {
                state.queue.push(MacViewEvent::Key {
                    surface: state.surface,
                    keycode,
                    physical,
                    down,
                    repeat: false,
                });
            }
            ModifierTransition::CapsLockPulse => {
                state.queue.push(MacViewEvent::Key {
                    surface: state.surface,
                    keycode,
                    physical,
                    down: true,
                    repeat: false,
                });
                state.queue.push(MacViewEvent::Key {
                    surface: state.surface,
                    keycode,
                    physical,
                    down: false,
                    repeat: false,
                });
            }
        }
    }
}

unsafe fn push_button(this: Id, event: Id, button: Button, down: bool) {
    // SAFETY: `this` is `AnyRemoteMetalView` and `event` is `NSEvent`.
    unsafe {
        let has_marked = view_state_mut(this).is_some_and(|s| !s.marked_utf16.is_empty());
        if down && has_marked {
            // Let Cocoa's `NSTextInputContext` finalize or cancel any active
            // marked text before forwarding a mouse click inside the view.
            let ctx_fn: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
            let input_ctx = ctx_fn(this, sel(c"inputContext"));
            if !input_ctx.is_null() {
                let handle_fn: unsafe extern "C" fn(Id, Sel, Id) -> u8 =
                    transmute(objc_msgSend as *const ());
                let _ = handle_fn(input_ctx, sel(c"handleEvent:"), event);
            }
        }
        let Some(state) = view_state_mut(this) else {
            return;
        };
        let (surface_px, surface_size_px) = event_surface_px(this, event);
        if down {
            state.last_pointer_px = Some(surface_px);
        }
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
    // SAFETY: Middle / X1 / X2 mouse button down on `AnyRemoteMetalView`.
    unsafe {
        let btn_fn: unsafe extern "C" fn(Id, Sel) -> isize = transmute(objc_msgSend as *const ());
        if let Some(button) = other_mouse_button(btn_fn(event, sel(c"buttonNumber"))) {
            push_button(this, event, button, true);
        }
    }
}

unsafe extern "C" fn imp_other_mouse_up(this: Id, _cmd: Sel, event: Id) {
    // SAFETY: Middle / X1 / X2 mouse button up on `AnyRemoteMetalView`.
    unsafe {
        let btn_fn: unsafe extern "C" fn(Id, Sel) -> isize = transmute(objc_msgSend as *const ());
        if let Some(button) = other_mouse_button(btn_fn(event, sel(c"buttonNumber"))) {
            push_button(this, event, button, false);
        }
    }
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
        // Negate AppKit's `scrollingDeltaX` (positive = scroll left) to match
        // AnyRemote's wire convention (Win32 `WM_MOUSEHWHEEL`, positive = scroll right).
        let dx = -(f64_fn(event, sel(c"scrollingDeltaX")) as f32);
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
        if should_passthrough_ascii_insert(
            state.in_interpret_key_events,
            state.was_composing_on_keydown,
            state.keydown_has_option,
            &utf16,
        ) {
            state.ascii_passthrough = true;
            state.marked_utf16.clear();
            state.marked_selected_range = NSRange {
                location: NS_NOT_FOUND,
                length: 0,
            };
            return;
        }
        state.marked_utf16.clear();
        state.marked_selected_range = NSRange {
            location: NS_NOT_FOUND,
            length: 0,
        };
        state.ime_handled_key = true;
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
        state.ime_handled_key = true;
        if utf16.is_empty() {
            let had_marked = !state.marked_utf16.is_empty();
            state.marked_utf16.clear();
            state.marked_selected_range = NSRange {
                location: NS_NOT_FOUND,
                length: 0,
            };
            if had_marked {
                state.queue.push(MacViewEvent::ImeCancel {
                    surface: state.surface,
                });
            }
            return;
        }
        let cursor = selected.location.min(utf16.len()) as u32;
        state.marked_selected_range = NSRange {
            location: selected.location.min(utf16.len()),
            length: selected.length.min(
                utf16
                    .len()
                    .saturating_sub(selected.location.min(utf16.len())),
            ),
        };
        state.marked_utf16 = utf16.clone();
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
        if let Some(state) = view_state_mut(this) {
            state.ime_handled_key = true;
            if !state.marked_utf16.is_empty() {
                state.marked_utf16.clear();
                state.marked_selected_range = NSRange {
                    location: NS_NOT_FOUND,
                    length: 0,
                };
                state.queue.push(MacViewEvent::ImeCancel {
                    surface: state.surface,
                });
            }
        }
    }
}

unsafe extern "C" fn imp_has_marked_text(this: Id, _cmd: Sel) -> u8 {
    // SAFETY: Reads `marked_utf16` from `ViewState`.
    unsafe { u8::from(view_state_mut(this).is_some_and(|s| !s.marked_utf16.is_empty())) }
}

unsafe extern "C" fn imp_marked_range(this: Id, _cmd: Sel) -> NSRange {
    // SAFETY: Reads `marked_utf16` from `ViewState`.
    unsafe {
        match view_state_mut(this) {
            Some(s) if !s.marked_utf16.is_empty() => NSRange {
                location: 0,
                length: s.marked_utf16.len(),
            },
            _ => NSRange {
                location: NS_NOT_FOUND,
                length: 0,
            },
        }
    }
}

unsafe extern "C" fn imp_selected_range(this: Id, _cmd: Sel) -> NSRange {
    // SAFETY: Reads `marked_selected_range` from `ViewState`.
    unsafe {
        match view_state_mut(this) {
            Some(s) if !s.marked_utf16.is_empty() => s.marked_selected_range,
            _ => NSRange {
                location: 0,
                length: 0,
            },
        }
    }
}

unsafe extern "C" fn imp_do_command_by_selector(this: Id, _cmd: Sel, _selector: Sel) {
    // Record that Cocoa declined to handle this key via IME and fell back to
    // responder command dispatch, preventing `NSBeep()` while allowing
    // `imp_key_down` to forward the physical key.
    // SAFETY: `this` is `AnyRemoteMetalView`.
    unsafe {
        if let Some(state) = view_state_mut(this) {
            state.did_do_command = true;
        }
    }
}

unsafe extern "C" fn imp_valid_attributes_for_marked_text(_this: Id, _cmd: Sel) -> Id {
    // SAFETY: Returns an empty autoreleased `NSArray`.
    unsafe {
        let cls = objc_getClass(c"NSArray".as_ptr()) as Id;
        let arr_fn: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        arr_fn(cls, sel(c"array"))
    }
}

unsafe extern "C" fn imp_attributed_substring_for_proposed_range(
    _this: Id,
    _cmd: Sel,
    _range: NSRange,
    actual_range: *mut NSRange,
) -> Id {
    if !actual_range.is_null() {
        // SAFETY: Caller passed a valid out-pointer for `actualRange`.
        unsafe {
            *actual_range = NSRange {
                location: NS_NOT_FOUND,
                length: 0,
            };
        }
    }
    ptr::null_mut()
}

unsafe extern "C" fn imp_character_index_for_point(
    _this: Id,
    _cmd: Sel,
    _point: NSPoint,
) -> NSUInteger {
    NS_NOT_FOUND
}

unsafe extern "C" fn imp_first_rect_for_character_range(
    this: Id,
    _cmd: Sel,
    range: NSRange,
    actual_range: *mut NSRange,
) -> NSRect {
    if !actual_range.is_null() {
        // SAFETY: Caller passed a valid out-pointer for `actualRange`.
        unsafe {
            *actual_range = range;
        }
    }
    let zero = NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: 1.0,
            height: 16.0,
        },
    };
    // SAFETY: Queries `[this bounds]`, `[this window]`, `backingScaleFactor`,
    // `[this convertRect:toView:nil]`, and `[window convertRectToScreen:]`.
    unsafe {
        let Some(state) = view_state_mut(this) else {
            return zero;
        };
        #[cfg(target_arch = "aarch64")]
        let bounds = {
            let bounds_fn: unsafe extern "C" fn(Id, Sel) -> NSRect =
                transmute(objc_msgSend as *const ());
            bounds_fn(this, sel(c"bounds"))
        };
        #[cfg(target_arch = "x86_64")]
        let bounds = {
            #[link(name = "objc", kind = "dylib")]
            unsafe extern "C" {
                fn objc_msgSend_stret();
            }
            let bounds_fn: unsafe extern "C" fn(Id, Sel) -> NSRect =
                transmute(objc_msgSend_stret as *const ());
            bounds_fn(this, sel(c"bounds"))
        };

        let win_fn: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        let win = win_fn(this, sel(c"window"));
        if win.is_null() {
            return zero;
        }
        let scale_fn: unsafe extern "C" fn(Id, Sel) -> f64 = transmute(objc_msgSend as *const ());
        let s = scale_fn(win, sel(c"backingScaleFactor"));
        let scale_f = if s.is_finite() && s > 0.0 { s } else { 1.0 };
        let view_h_px = (bounds.size.height * scale_f).round().max(1.0) as i32;
        let display_scale = DisplayScale::new(scale_f as f32);

        let view_rect = if let Some(caret_pt) =
            state
                .ime_bridge
                .caret_in_appkit_view_pt(state.surface, view_h_px, display_scale)
        {
            NSRect {
                origin: NSPoint {
                    x: caret_pt.x,
                    y: caret_pt.y,
                },
                size: NSSize {
                    width: caret_pt.width.max(1.0),
                    height: caret_pt.height.max(14.0),
                },
            }
        } else if let Some([px, py]) = state.last_pointer_px {
            let line_h_px = (20.0 * scale_f).round() as i32;
            let caret_pt = crate::geometry::surface_px_to_appkit_view_pt(
                SurfaceRectPx::new(px, py, px.saturating_add(2), py.saturating_add(line_h_px)),
                view_h_px,
                display_scale,
            );
            NSRect {
                origin: NSPoint {
                    x: caret_pt.x,
                    y: caret_pt.y,
                },
                size: NSSize {
                    width: caret_pt.width.max(1.0),
                    height: caret_pt.height.max(14.0),
                },
            }
        } else {
            NSRect {
                origin: NSPoint {
                    x: 16.0,
                    y: (bounds.size.height - 40.0).max(0.0),
                },
                size: NSSize {
                    width: 2.0,
                    height: 18.0,
                },
            }
        };

        #[cfg(target_arch = "aarch64")]
        let win_rect = {
            let conv_fn: unsafe extern "C" fn(Id, Sel, NSRect, Id) -> NSRect =
                transmute(objc_msgSend as *const ());
            conv_fn(
                this,
                sel(c"convertRect:toView:"),
                view_rect,
                ptr::null_mut(),
            )
        };
        #[cfg(target_arch = "x86_64")]
        let win_rect = {
            #[link(name = "objc", kind = "dylib")]
            unsafe extern "C" {
                fn objc_msgSend_stret();
            }
            let conv_fn: unsafe extern "C" fn(Id, Sel, NSRect, Id) -> NSRect =
                transmute(objc_msgSend_stret as *const ());
            conv_fn(
                this,
                sel(c"convertRect:toView:"),
                view_rect,
                ptr::null_mut(),
            )
        };

        #[cfg(target_arch = "aarch64")]
        let screen_rect = {
            let to_screen: unsafe extern "C" fn(Id, Sel, NSRect) -> NSRect =
                transmute(objc_msgSend as *const ());
            to_screen(win, sel(c"convertRectToScreen:"), win_rect)
        };
        #[cfg(target_arch = "x86_64")]
        let screen_rect = {
            #[link(name = "objc", kind = "dylib")]
            unsafe extern "C" {
                fn objc_msgSend_stret();
            }
            let to_screen: unsafe extern "C" fn(Id, Sel, NSRect) -> NSRect =
                transmute(objc_msgSend_stret as *const ());
            to_screen(win, sel(c"convertRectToScreen:"), win_rect)
        };
        screen_rect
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
                sel(c"doCommandBySelector:"),
                imp_do_command_by_selector as *const c_void,
                c"v@::".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"validAttributesForMarkedText"),
                imp_valid_attributes_for_marked_text as *const c_void,
                c"@@:".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"attributedSubstringForProposedRange:actualRange:"),
                imp_attributed_substring_for_proposed_range as *const c_void,
                c"@@:{_NSRange=QQ}^{_NSRange=QQ}".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"firstRectForCharacterRange:actualRange:"),
                imp_first_rect_for_character_range as *const c_void,
                c"{CGRect={CGPoint=dd}{CGSize=dd}}@:{_NSRange=QQ}^{_NSRange=QQ}".as_ptr(),
            );
            class_addMethod(
                cls,
                sel(c"characterIndexForPoint:"),
                imp_character_index_for_point as *const c_void,
                c"Q@:{CGPoint=dd}".as_ptr(),
            );
            let ime_proto = objc_getProtocol(c"NSTextInputClient".as_ptr());
            if !ime_proto.is_null() {
                class_addProtocol(cls, ime_proto);
            }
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
                ime_bridge: MacImeBridge::default(),
                ime_enabled: false,
                last_pointer_px: None,
                marked_utf16: Vec::new(),
                marked_selected_range: NSRange {
                    location: NS_NOT_FOUND,
                    length: 0,
                },
                in_interpret_key_events: false,
                was_composing_on_keydown: false,
                keydown_has_option: false,
                ime_handled_key: false,
                did_do_command: false,
                ascii_passthrough: false,
                ime_consumed_keycodes: HashSet::new(),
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

/// Updates the remote IME activation flag and surface-space caret rectangle on
/// an `AnyRemoteMetalView` (and cancels any local Cocoa preedit when deactivated).
///
/// # Safety
/// Must be called on the macOS AppKit main thread with a valid `AnyRemoteMetalView`.
pub unsafe fn set_view_ime_state(view: Id, active: bool, caret_in_surface: Option<SurfaceRectPx>) {
    if view.is_null() {
        return;
    }
    // SAFETY: Runs on the main thread with a valid `AnyRemoteMetalView`.
    unsafe {
        let Some(state) = view_state_mut(view) else {
            return;
        };
        let was_active = state.ime_enabled;
        state.ime_enabled = active;
        if active {
            state
                .ime_bridge
                .sync_remote_context(state.surface, true, caret_in_surface);
        } else {
            state.ime_bridge.cancel_composition(state.surface);
            if was_active || !state.marked_utf16.is_empty() {
                state.marked_utf16.clear();
                state.marked_selected_range = NSRange {
                    location: NS_NOT_FOUND,
                    length: 0,
                };
                state.ime_consumed_keycodes.clear();
                let ctx_fn: unsafe extern "C" fn(Id, Sel) -> Id =
                    transmute(objc_msgSend as *const ());
                let input_ctx = ctx_fn(view, sel(c"inputContext"));
                if !input_ctx.is_null() {
                    let discard_fn: unsafe extern "C" fn(Id, Sel) =
                        transmute(objc_msgSend as *const ());
                    discard_fn(input_ctx, sel(c"discardMarkedText"));
                }
            }
        }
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

    #[test]
    fn modifier_flags_distinguish_left_right_simultaneous_keys_and_capslock_pulse() {
        const LSHIFT: usize = 0x0002 | (1 << 17);
        const BOTH_SHIFT: usize = 0x0002 | 0x0004 | (1 << 17);
        const RSHIFT: usize = 0x0004 | (1 << 17);
        // Press Left Shift, then Right Shift while Left Shift held, then release Left Shift.
        assert_eq!(
            classify_modifier_flags_change(0x38, LSHIFT, 0),
            ModifierTransition::Key { down: true }
        );
        assert_eq!(
            classify_modifier_flags_change(0x3C, BOTH_SHIFT, LSHIFT),
            ModifierTransition::Key { down: true }
        );
        assert_eq!(
            classify_modifier_flags_change(0x38, RSHIFT, BOTH_SHIFT),
            ModifierTransition::Key { down: false }
        );
        assert_eq!(
            classify_modifier_flags_change(0x3C, 0, RSHIFT),
            ModifierTransition::Key { down: false }
        );
        // Synthetic flags without device bits fall back to generic mask.
        assert_eq!(
            classify_modifier_flags_change(0x37, 1 << 20, 0),
            ModifierTransition::Key { down: true }
        );
        assert_eq!(
            classify_modifier_flags_change(0x37, 0, 1 << 20),
            ModifierTransition::Key { down: false }
        );
        // Caps Lock always synthesizes a clean toggle pulse.
        assert_eq!(
            classify_modifier_flags_change(0x39, 1 << 16, 0),
            ModifierTransition::CapsLockPulse
        );
        assert_eq!(
            classify_modifier_flags_change(0x39, 0, 1 << 16),
            ModifierTransition::CapsLockPulse
        );
    }

    #[test]
    fn other_mouse_buttons_map_middle_x1_x2() {
        assert_eq!(other_mouse_button(2), Some(Button::Middle));
        assert_eq!(other_mouse_button(3), Some(Button::X1));
        assert_eq!(other_mouse_button(4), Some(Button::X2));
        assert_eq!(other_mouse_button(5), None);
    }

    #[test]
    fn ime_key_routing_preserves_shortcuts_navigation_and_ascii_passthrough() {
        const CMD: usize = 1 << 20;
        const CTRL: usize = 1 << 18;

        // Disabled IME bypasses interpretKeyEvents completely.
        assert!(!should_interpret_key_event(false, false, 0x00, 0));
        // Enabled IME routes printable letter 'a' (0x00) through interpretKeyEvents.
        assert!(should_interpret_key_event(true, false, 0x00, 0));
        // Cmd+C / Ctrl+A always bypass interpretKeyEvents so shortcuts remain exact.
        assert!(!should_interpret_key_event(true, false, 0x08, CMD));
        assert!(!should_interpret_key_event(true, false, 0x00, CTRL));
        // Non-character editing/nav keys bypass when not composing, but route into IME while composing.
        assert!(!should_interpret_key_event(true, false, 0x33, 0)); // Backspace
        assert!(!should_interpret_key_event(true, false, 0x24, 0)); // Return
        assert!(!should_interpret_key_event(true, false, 0x7B, 0)); // Left arrow
        assert!(should_interpret_key_event(true, true, 0x33, 0));
        assert!(should_interpret_key_event(true, true, 0x24, 0));
        assert!(should_interpret_key_event(true, true, 0x35, 0)); // Escape cancels preedit

        // Single ASCII insert outside composition passes through as physical key.
        assert!(should_passthrough_ascii_insert(
            true,
            false,
            false,
            &[b'a' as u16]
        ));
        // Composed commit (even ASCII like Enter committing pinyin) MUST emit ImeCommit.
        assert!(!should_passthrough_ascii_insert(
            true,
            true,
            false,
            &[b'a' as u16]
        ));
        // Non-ASCII punctuation (e.g. Chinese comma '，') MUST emit ImeCommit.
        assert!(!should_passthrough_ascii_insert(
            true,
            false,
            false,
            &[0xFF0C]
        ));
        // Option-modified character (e.g. Option+e dead/accented char) MUST emit ImeCommit.
        assert!(!should_passthrough_ascii_insert(
            true,
            false,
            true,
            &[b'e' as u16]
        ));
        // Async emoji/dictation insert outside interpretKeyEvents MUST emit ImeCommit.
        assert!(!should_passthrough_ascii_insert(
            false,
            false,
            false,
            &[b'a' as u16]
        ));

        // Candidate navigation during CJK preedit (`handleEvent: == YES`, no callbacks)
        // MUST be consumed by IME instead of leaking raw arrow/`=`/`-` keys.
        assert!(ime_consumed_key_event(false, true, false, false));
        // Plain ASCII passthrough (`insertText:"a"` sets `ascii_passthrough`) falls through.
        assert!(!ime_consumed_key_event(false, true, false, true));
        // Unhandled command fallback (`doCommandBySelector:`) falls through as raw key.
        assert!(!ime_consumed_key_event(false, true, true, false));
        // Explicit `setMarkedText:` / `insertText:` / `unmarkText` always consumes.
        assert!(ime_consumed_key_event(true, false, false, false));
    }
}
