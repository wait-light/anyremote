//! macOS input injector implementing `anyremote-input`'s [`KeyboardBackend`]
//! and [`ButtonBackend`] over CoreGraphics `CGEventPost`.

use crate::hid_broker::HidBrokerClient;
use anyremote_host_core::HostError;
use anyremote_input::{Button, ButtonBackend, KeyIdentity, KeyboardBackend, PhysicalKey};

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use std::ffi::c_void;

    type CGEventRef = *mut c_void;
    type CGEventSourceRef = *const c_void;
    // Prefer `kCGHIDEventTap` (0) whenever CoreGraphics PostEvent access is granted
    // so WindowServer routes synthetic clicks natively through the HID pipeline to
    // the Menu Bar, Control Center, Dock, and unfocused windows. Fall back to
    // `kCGSessionEventTap` (1) only when PostEvent TCC is not yet granted.
    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_EVENT_SOURCE_STATE_COMBINED: i32 = 0;
    const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightPostEventAccess() -> bool;
        fn CGRequestPostEventAccess() -> bool;
        fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
        fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
        fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
        fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
        fn CGEventSourceCounterForEventType(state_id: i32, event_type: u32) -> u32;
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: u16,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventCreateMouseEvent(
            source: CGEventSourceRef,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> CGEventRef;
        fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
        fn CGEventCreateScrollWheelEvent2(
            source: CGEventSourceRef,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CGEventRef;
        fn CGEventPost(tap: u32, event: CGEventRef);
    }

    fn create_event_source() -> CGEventSourceRef {
        // SAFETY: Creates a CoreGraphics event source for the HID system state
        // with zero local-event suppression so rapid mouse/keyboard sequences are never stalled.
        unsafe {
            let src = CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM);
            if !src.is_null() {
                CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0);
            }
            src
        }
    }

    pub(super) fn post_event_access() -> bool {
        // SAFETY: Read-only CoreGraphics TCC check.
        unsafe { CGPreflightPostEventAccess() }
    }

    pub(super) fn select_event_tap(has_post_event_access: bool) -> u32 {
        if has_post_event_access {
            K_CG_HID_EVENT_TAP
        } else {
            K_CG_SESSION_EVENT_TAP
        }
    }

    fn preferred_event_tap() -> u32 {
        select_event_tap(post_event_access())
    }

    // kCGMouseEventClickState = 1
    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    // kCGMouseEventNumber = 0
    const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
    // kCGEventSourceStateHIDSystemState = 1
    const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_ID: i32 = 1;
    // kCGEventLeftMouseDown, kCGEventRightMouseDown, kCGEventOtherMouseDown
    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;

    /// Allocates the number that identifies one physical mouse-button gesture.
    ///
    /// macOS 27 uses `kCGMouseEventNumber` to associate the down, dragged, and
    /// up events of a click. CGEvent-created clicks default to zero, which makes
    /// Dock activation and Carbon-backed window activation silently fail. The
    /// first synthetic number must also stay ahead of the counters maintained
    /// for real HID button-down events.
    pub(super) fn next_mouse_event_number(previous: i64) -> i64 {
        // SAFETY: Read-only CoreGraphics event-source counters.
        let system_count = unsafe {
            i64::from(CGEventSourceCounterForEventType(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_ID,
                K_CG_EVENT_LEFT_MOUSE_DOWN,
            )) + i64::from(CGEventSourceCounterForEventType(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_ID,
                K_CG_EVENT_RIGHT_MOUSE_DOWN,
            )) + i64::from(CGEventSourceCounterForEventType(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_ID,
                K_CG_EVENT_OTHER_MOUSE_DOWN,
            ))
        };
        advance_mouse_event_number(previous, system_count)
    }

    pub(super) fn advance_mouse_event_number(previous: i64, system_count: i64) -> i64 {
        previous.max(system_count).saturating_add(1)
    }

    unsafe extern "C" {
        fn anyremote_macos_activate_window(
            pid: i32,
            origin_x: i32,
            origin_y: i32,
            has_origin: bool,
        );
        fn anyremote_macos_resize_window(
            pid: i32,
            origin_x: i32,
            origin_y: i32,
            has_origin: bool,
            width: u32,
            height: u32,
            actual_width: *mut u32,
            actual_height: *mut u32,
        ) -> bool;
    }

    pub(super) fn activate_window(pid: u32, origin: Option<[i32; 2]>) {
        if let Ok(pid_i32) = i32::try_from(pid)
            && pid_i32 > 0
        {
            let (ox, oy, has) = match origin {
                Some([x, y]) => (x, y, true),
                None => (0, 0, false),
            };
            // SAFETY: Calls Accessibility + AppKit window activation helper for a live PID.
            unsafe { anyremote_macos_activate_window(pid_i32, ox, oy, has) };
        }
    }

    pub(super) fn resize_window(
        pid: u32,
        origin: Option<[i32; 2]>,
        size: [u32; 2],
    ) -> Option<[u32; 2]> {
        let pid_i32 = i32::try_from(pid).ok().filter(|&p| p > 0)?;
        let (ox, oy, has) = match origin {
            Some([x, y]) => (x, y, true),
            None => (0, 0, false),
        };
        let mut actual_w = size[0];
        let mut actual_h = size[1];
        // SAFETY: Calls Accessibility `kAXSizeAttribute` resize helper for a live PID.
        let ok = unsafe {
            anyremote_macos_resize_window(
                pid_i32,
                ox,
                oy,
                has,
                size[0],
                size[1],
                &mut actual_w,
                &mut actual_h,
            )
        };
        ok.then_some([actual_w.max(16), actual_h.max(16)])
    }

    pub(super) fn ensure_accessibility() -> Result<(), HostError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static REQUESTED_POST_EVENT: AtomicBool = AtomicBool::new(false);
        // SAFETY: Read-only Accessibility trust query.
        let ax_trusted = unsafe { AXIsProcessTrusted() };
        // SAFETY: Read-only CoreGraphics PostEvent TCC query.
        let post_trusted = unsafe { CGPreflightPostEventAccess() };
        if !post_trusted && !REQUESTED_POST_EVENT.swap(true, Ordering::AcqRel) {
            // SAFETY: Triggers one-time PostEvent TCC registration if not yet granted.
            let _ = unsafe { CGRequestPostEventAccess() };
        }
        if ax_trusted || post_trusted {
            Ok(())
        } else {
            Err(HostError::PermissionDenied {
                capability: "macos_accessibility",
                source: None,
            })
        }
    }

    pub(super) fn is_keycode_down(keycode: u16) -> bool {
        // SAFETY: Thread-safe read-only CoreGraphics key state query.
        unsafe { CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_COMBINED, keycode) }
    }

    pub(super) fn post_key(keycode: u16, down: bool) -> Result<(), HostError> {
        ensure_accessibility()?;
        let src = create_event_source();
        // SAFETY: Creates and immediately posts/releases a keyboard CGEvent.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(src, keycode, down);
            if !src.is_null() {
                CFRelease(src);
            }
            if ev.is_null() {
                return Err(HostError::Native(
                    "CGEventCreateKeyboardEvent failed".into(),
                ));
            }
            CGEventPost(preferred_event_tap(), ev);
            CFRelease(ev.cast());
        }
        Ok(())
    }

    pub(super) fn post_unicode_utf16(utf16: &[u16]) -> Result<(), HostError> {
        if utf16.is_empty() {
            return Ok(());
        }
        ensure_accessibility()?;
        let src = create_event_source();
        // Apple's `CGEventKeyboardSetUnicodeString` safely accepts up to 20 UTF-16 code units per event.
        for chunk in utf16.chunks(20) {
            // SAFETY: Creates keydown/keyup CGEvents with valid UTF-16 slice pointer and posts/releases them.
            unsafe {
                let down = CGEventCreateKeyboardEvent(src, 0, true);
                if down.is_null() {
                    if !src.is_null() {
                        CFRelease(src);
                    }
                    return Err(HostError::Native(
                        "CGEventCreateKeyboardEvent(unicode down) failed".into(),
                    ));
                }
                CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
                CGEventPost(preferred_event_tap(), down);
                CFRelease(down.cast());

                let up = CGEventCreateKeyboardEvent(src, 0, false);
                if !up.is_null() {
                    CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
                    CGEventPost(preferred_event_tap(), up);
                    CFRelease(up.cast());
                }
            }
        }
        if !src.is_null() {
            // SAFETY: Release event source created above.
            unsafe { CFRelease(src) };
        }
        Ok(())
    }

    pub(super) fn post_mouse_button(
        button: Button,
        down: bool,
        point: [f64; 2],
        click_state: i64,
        event_number: i64,
    ) -> Result<(), HostError> {
        ensure_accessibility()?;
        // CGEventType: LeftDown=1, LeftUp=2, RightDown=3, RightUp=4, OtherDown=25, OtherUp=26
        let (ev_type, cg_btn) = match (button, down) {
            (Button::Left, true) => (1u32, 0u32),
            (Button::Left, false) => (2u32, 0u32),
            (Button::Right, true) => (3u32, 1u32),
            (Button::Right, false) => (4u32, 1u32),
            (Button::Middle, true) => (25u32, 2u32),
            (Button::Middle, false) => (26u32, 2u32),
            (Button::X1, true) => (25u32, 3u32),
            (Button::X1, false) => (26u32, 3u32),
            (Button::X2, true) => (25u32, 4u32),
            (Button::X2, false) => (26u32, 4u32),
        };
        let src = create_event_source();
        // SAFETY: Creates, tags click state, and immediately posts/releases a mouse CGEvent.
        unsafe {
            let ev = CGEventCreateMouseEvent(
                src,
                ev_type,
                CGPoint {
                    x: point[0],
                    y: point[1],
                },
                cg_btn,
            );
            if !src.is_null() {
                CFRelease(src);
            }
            if ev.is_null() {
                return Err(HostError::Native("CGEventCreateMouseEvent failed".into()));
            }
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_state.max(1));
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_NUMBER, event_number);
            CGEventPost(preferred_event_tap(), ev);
            CFRelease(ev.cast());
        }
        Ok(())
    }

    pub(super) fn post_mouse_move(
        point: [f64; 2],
        drag_button: Option<Button>,
        event_number: Option<i64>,
    ) -> Result<(), HostError> {
        ensure_accessibility()?;
        // kCGEventMouseMoved = 5, LeftDragged = 6, RightDragged = 7, OtherDragged = 27
        let (ev_type, cg_btn) = match drag_button {
            None => (5u32, 0u32),
            Some(Button::Left) => (6u32, 0u32),
            Some(Button::Right) => (7u32, 1u32),
            Some(Button::Middle) => (27u32, 2u32),
            Some(Button::X1) => (27u32, 3u32),
            Some(Button::X2) => (27u32, 4u32),
        };
        let cg_pt = CGPoint {
            x: point[0],
            y: point[1],
        };
        let src = create_event_source();
        // SAFETY: Warps the WindowServer cursor when not dragging (so Menu Bar
        // and Dock hover/hit-testing track the pointer) and posts a matching motion CGEvent.
        unsafe {
            if drag_button.is_none() {
                let _ = CGWarpMouseCursorPosition(cg_pt);
                let _ = CGAssociateMouseAndMouseCursorPosition(true);
            }
            let ev = CGEventCreateMouseEvent(src, ev_type, cg_pt, cg_btn);
            if !src.is_null() {
                CFRelease(src);
            }
            if ev.is_null() {
                return Err(HostError::Native(
                    "CGEventCreateMouseEvent(move) failed".into(),
                ));
            }
            if let Some(event_number) = event_number {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_NUMBER, event_number);
            }
            CGEventPost(preferred_event_tap(), ev);
            CFRelease(ev.cast());
        }
        Ok(())
    }

    pub(super) fn wheel_delta_to_pixels(delta: i32) -> i32 {
        if delta == 0 {
            return 0;
        }
        let scaled = (f64::from(delta) * 0.3).round() as i32;
        if scaled == 0 {
            delta.signum()
        } else {
            scaled.clamp(-360, 360)
        }
    }

    pub(super) fn post_scroll(delta: i32, horizontal: bool) -> Result<(), HostError> {
        ensure_accessibility()?;
        if delta == 0 {
            return Ok(());
        }
        // kCGScrollEventUnitPixel = 0 preserves smooth trackpad scrolling instead of
        // jumping a full line per pixel; negate horizontal axis to convert Win32
        // `WM_MOUSEHWHEEL` (positive = right) to CoreGraphics (positive = left).
        let pixels = wheel_delta_to_pixels(delta);
        let (v, h) = if horizontal {
            (0, -pixels)
        } else {
            (pixels, 0)
        };
        let src = create_event_source();
        // SAFETY: Calls non-variadic `CGEventCreateScrollWheelEvent2` and posts/releases it.
        unsafe {
            let ev = CGEventCreateScrollWheelEvent2(src, 0, 2, v, h, 0);
            if !src.is_null() {
                CFRelease(src);
            }
            if ev.is_null() {
                return Err(HostError::Native(
                    "CGEventCreateScrollWheelEvent2 failed".into(),
                ));
            }
            CGEventPost(preferred_event_tap(), ev);
            CFRelease(ev.cast());
        }
        Ok(())
    }
}

/// Maps a USB HID Page `0x07` [`PhysicalKey`] to a macOS virtual keycode (`kVK_*`).
pub fn hid_to_macos_vk(key: PhysicalKey) -> Option<u16> {
    Some(match key.usage() {
        0x04 => 0x00, // A
        0x05 => 0x0B, // B
        0x06 => 0x08, // C
        0x07 => 0x02, // D
        0x08 => 0x0E, // E
        0x09 => 0x03, // F
        0x0A => 0x05, // G
        0x0B => 0x04, // H
        0x0C => 0x22, // I
        0x0D => 0x26, // J
        0x0E => 0x28, // K
        0x0F => 0x25, // L
        0x10 => 0x2E, // M
        0x11 => 0x2D, // N
        0x12 => 0x1F, // O
        0x13 => 0x23, // P
        0x14 => 0x0C, // Q
        0x15 => 0x0F, // R
        0x16 => 0x01, // S
        0x17 => 0x11, // T
        0x18 => 0x20, // U
        0x19 => 0x09, // V
        0x1A => 0x0D, // W
        0x1B => 0x07, // X
        0x1C => 0x10, // Y
        0x1D => 0x06, // Z
        0x1E => 0x12, // 1
        0x1F => 0x13, // 2
        0x20 => 0x14, // 3
        0x21 => 0x15, // 4
        0x22 => 0x17, // 5
        0x23 => 0x16, // 6
        0x24 => 0x1A, // 7
        0x25 => 0x1C, // 8
        0x26 => 0x19, // 9
        0x27 => 0x1D, // 0
        0x28 => 0x24, // Return
        0x29 => 0x35, // Escape
        0x2A => 0x33, // Backspace
        0x2B => 0x30, // Tab
        0x2C => 0x31, // Space
        0x2D => 0x1B, // Minus
        0x2E => 0x18, // Equal
        0x2F => 0x21, // LeftBracket
        0x30 => 0x1E, // RightBracket
        0x31 => 0x2A, // Backslash
        0x33 => 0x29, // Semicolon
        0x34 => 0x27, // Quote
        0x35 => 0x32, // Grave
        0x36 => 0x2B, // Comma
        0x37 => 0x2F, // Period
        0x38 => 0x2C, // Slash
        0x39 => 0x39, // CapsLock
        0x3A => 0x7A, // F1
        0x3B => 0x78, // F2
        0x3C => 0x63, // F3
        0x3D => 0x76, // F4
        0x3E => 0x60, // F5
        0x3F => 0x61, // F6
        0x40 => 0x62, // F7
        0x41 => 0x64, // F8
        0x42 => 0x65, // F9
        0x43 => 0x6D, // F10
        0x44 => 0x67, // F11
        0x45 => 0x6F, // F12
        0x4A => 0x73, // Home
        0x4B => 0x74, // PageUp
        0x4C => 0x75, // ForwardDelete
        0x4D => 0x77, // End
        0x4E => 0x79, // PageDown
        0x4F => 0x7C, // RightArrow
        0x50 => 0x7B, // LeftArrow
        0x51 => 0x7D, // DownArrow
        0x52 => 0x7E, // UpArrow
        0x53 => 0x47, // KeypadNumLock / Clear
        0x54 => 0x4B, // KeypadDivide
        0x55 => 0x43, // KeypadMultiply
        0x56 => 0x4E, // KeypadSubtract
        0x57 => 0x45, // KeypadAdd
        0x58 => 0x4C, // KeypadEnter
        0x59 => 0x53, // Keypad1
        0x5A => 0x54, // Keypad2
        0x5B => 0x55, // Keypad3
        0x5C => 0x56, // Keypad4
        0x5D => 0x57, // Keypad5
        0x5E => 0x58, // Keypad6
        0x5F => 0x59, // Keypad7
        0x60 => 0x5B, // Keypad8
        0x61 => 0x5C, // Keypad9
        0x62 => 0x52, // Keypad0
        0x63 => 0x41, // KeypadDecimal
        0x64 => 0x0A, // NonUSBackslash / Section
        0x67 => 0x51, // KeypadEqual
        0x68 => 0x69, // F13
        0x69 => 0x6B, // F14
        0x6A => 0x71, // F15
        0x6B => 0x6A, // F16
        0x6C => 0x40, // F17
        0x6D => 0x4F, // F18
        0x6E => 0x50, // F19
        0x6F => 0x5A, // F20
        0xE0 => 0x3B, // LeftControl
        0xE1 => 0x38, // LeftShift
        0xE2 => 0x3A, // LeftAlt
        0xE3 => 0x37, // LeftMeta
        0xE4 => 0x3E, // RightControl
        0xE5 => 0x3C, // RightShift
        0xE6 => 0x3D, // RightAlt
        0xE7 => 0x36, // RightMeta
        _ => return None,
    })
}

/// macOS `KeyboardBackend` & `ButtonBackend` backed by CoreGraphics `CGEventPost`,
/// automatically upgrading mouse buttons, drags, and scroll events to hardware-level
/// virtual HID injection whenever `macos-input-broker` is available.
#[derive(Default)]
pub struct MacInputInjector {
    cursor_pt: [f64; 2],
    cursor_initialized: bool,
    last_click_at: Option<std::time::Instant>,
    last_click_button: Option<Button>,
    last_click_pt: [f64; 2],
    click_state: i64,
    mouse_event_number: i64,
    button_event_numbers: [i64; Button::ALL.len()],
    hid_broker: HidBrokerClient,
}

impl MacInputInjector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `key` can be mapped to a macOS virtual keycode.
    pub fn supports_key(key: KeyIdentity) -> bool {
        key.to_physical_key().and_then(hid_to_macos_vk).is_some()
    }

    /// Returns whether CoreGraphics `CGPreflightPostEventAccess()` is granted.
    pub fn has_post_event_access() -> bool {
        #[cfg(target_os = "macos")]
        {
            native::post_event_access()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Brings the target macOS application process and matching window to the
    /// foreground via Accessibility (`kAXFrontmostAttribute` + `kAXRaiseAction`)
    /// so clicks and keyboard events route to it even when previously covered.
    pub fn activate_window(pid: u32, origin: Option<[i32; 2]>) {
        #[cfg(target_os = "macos")]
        native::activate_window(pid, origin);
        #[cfg(not(target_os = "macos"))]
        let _ = (pid, origin);
    }

    /// Resizes a macOS application's target window via Accessibility (`kAXSizeAttribute`)
    /// and returns the resulting even-aligned logical size if the app accepted the resize.
    pub fn resize_window(pid: u32, origin: Option<[i32; 2]>, size: [u32; 2]) -> Option<[u32; 2]> {
        #[cfg(target_os = "macos")]
        {
            native::resize_window(pid, origin, size)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (pid, origin, size);
            None
        }
    }

    pub fn set_cursor_point(&mut self, point_pt: [f64; 2]) {
        self.cursor_pt = point_pt;
        self.cursor_initialized = true;
    }

    fn pointer_changed(&self, point_pt: [f64; 2]) -> bool {
        !self.cursor_initialized
            || (self.cursor_pt[0] - point_pt[0]).abs() > 0.25
            || (self.cursor_pt[1] - point_pt[1]).abs() > 0.25
    }

    pub fn move_pointer(
        &mut self,
        point_pt: [f64; 2],
        drag_button: Option<Button>,
    ) -> Result<(), HostError> {
        let moved = self.pointer_changed(point_pt);
        self.cursor_pt = point_pt;
        self.cursor_initialized = true;
        if drag_button.is_none() && !moved {
            // Skip redundant `CGWarpMouseCursorPosition` + `MouseMoved` right before a
            // click when the cursor is already hovering at the target coordinates.
            return Ok(());
        }
        // Always inject absolute `CGEvent*MouseDragged` during drags instead of
        // relative HID deltas so macOS pointer acceleration never causes cursor drift.
        let drag_event_number = drag_button
            .map(|b| self.button_event_numbers[b as usize])
            .filter(|number| *number > 0);
        #[cfg(target_os = "macos")]
        {
            native::post_mouse_move(point_pt, drag_button, drag_event_number)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (drag_button, drag_event_number);
            Err(HostError::Unsupported("macos_cgevent_input"))
        }
    }

    pub fn scroll(&mut self, delta: i32, horizontal: bool) -> Result<(), HostError> {
        if delta == 0 {
            return Ok(());
        }
        let lines = if delta > 0 {
            (delta / 40).clamp(1, 32) as i8
        } else {
            (delta / 40).clamp(-32, -1) as i8
        };
        let (v, h) = if horizontal { (0, lines) } else { (lines, 0) };
        if self.hid_broker.try_scroll(v, h) {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            native::post_scroll(delta, horizontal)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (delta, horizontal);
            Err(HostError::Unsupported("macos_cgevent_input"))
        }
    }

    /// Injects committed UTF-16 Unicode text (e.g. from client IME) via
    /// `CGEventKeyboardSetUnicodeString`.
    pub fn inject_unicode_utf16(&self, utf16: &[u16]) -> Result<(), HostError> {
        #[cfg(target_os = "macos")]
        {
            native::post_unicode_utf16(utf16)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = utf16;
            Err(HostError::Unsupported("macos_cgevent_unicode"))
        }
    }
}

impl KeyboardBackend for MacInputInjector {
    type Error = HostError;

    fn ensure_target(&self, _owned: &[KeyIdentity]) -> Result<(), Self::Error> {
        #[cfg(target_os = "macos")]
        {
            native::ensure_accessibility()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(HostError::Unsupported("macos_cgevent_input"))
        }
    }

    fn ensure_release(&self) -> Result<(), Self::Error> {
        self.ensure_target(&[])
    }

    fn key_code(&self, key: KeyIdentity) -> Result<u16, Self::Error> {
        let physical = key
            .to_physical_key()
            .ok_or_else(|| HostError::Native("unmapped physical key identity".into()))?;
        let mac_vk = hid_to_macos_vk(physical)
            .ok_or_else(|| HostError::Native("unmapped macOS virtual keycode".into()))?;
        // KeyboardReceiver expects native key codes in `1..=0xfe`, so encode as `mac_vk + 1`.
        Ok(mac_vk + 1)
    }

    fn is_down(&self, key_code: u16) -> Result<bool, Self::Error> {
        let mac_vk = key_code.saturating_sub(1);
        #[cfg(target_os = "macos")]
        {
            Ok(native::is_keycode_down(mac_vk))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = mac_vk;
            Ok(false)
        }
    }

    fn insert(
        &mut self,
        key: KeyIdentity,
        down: bool,
        repeat_count: u16,
    ) -> Result<u16, Self::Error> {
        let mac_vk = self.key_code(key)?.saturating_sub(1);
        let hid_usage = key.to_physical_key().map(|p| p.0);
        let mut accepted = 0u16;
        for _ in 0..repeat_count {
            if let Some(usage) = hid_usage
                && self.hid_broker.try_set_key(0x07, usage, down)
            {
                accepted += 1;
                continue;
            }
            #[cfg(target_os = "macos")]
            native::post_key(mac_vk, down)?;
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (mac_vk, down);
                return Err(HostError::Unsupported("macos_cgevent_input"));
            }
            accepted += 1;
        }
        Ok(accepted)
    }
}

impl ButtonBackend for MacInputInjector {
    type Error = HostError;

    fn insert(&mut self, button: Button, down: bool) -> Result<(), Self::Error> {
        if down {
            let now = std::time::Instant::now();
            let same_button = self.last_click_button == Some(button);
            let same_spot = (self.cursor_pt[0] - self.last_click_pt[0]).abs() <= 4.0
                && (self.cursor_pt[1] - self.last_click_pt[1]).abs() <= 4.0;
            if same_button
                && same_spot
                && self
                    .last_click_at
                    .is_some_and(|t| now.duration_since(t) <= std::time::Duration::from_millis(500))
            {
                self.click_state = (self.click_state + 1).clamp(1, 3);
            } else {
                self.click_state = 1;
            }
            self.last_click_at = Some(now);
            self.last_click_button = Some(button);
            self.last_click_pt = self.cursor_pt;
        }
        let click_state = self.click_state.max(1);
        let index = button as usize;
        if self.hid_broker.try_set_button(button, down) {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            let event_number = if down {
                native::next_mouse_event_number(self.mouse_event_number)
            } else {
                self.button_event_numbers[index]
            }
            .max(1);
            let result =
                native::post_mouse_button(button, down, self.cursor_pt, click_state, event_number);
            if result.is_ok() {
                if down {
                    self.mouse_event_number = event_number;
                    self.button_event_numbers[index] = event_number;
                } else {
                    self.button_event_numbers[index] = 0;
                }
            }
            result
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (button, down, click_state);
            Err(HostError::Unsupported("macos_cgevent_input"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_win32_key_identities_to_valid_receiver_key_codes() {
        let injector = MacInputInjector::new();
        let a = KeyIdentity::from_physical_key(PhysicalKey(0x04)).unwrap();
        let code = injector.key_code(a).unwrap();
        assert!((1..=0xfe).contains(&code));
        assert_eq!(code, 1); // kVK_ANSI_A (0x00) + 1
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn synthetic_mouse_event_numbers_stay_ahead_of_system_counters() {
        assert_eq!(native::advance_mouse_event_number(0, 41), 42);
        assert_eq!(native::advance_mouse_event_number(42, 41), 43);
        assert_eq!(native::advance_mouse_event_number(43, 50), 51);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn prefers_hid_event_tap_when_post_event_access_is_granted() {
        assert_eq!(native::select_event_tap(true), 0);
        assert_eq!(native::select_event_tap(false), 1);
    }

    #[test]
    fn pointer_changed_detects_initial_origin_and_skips_redundant_same_point() {
        let mut injector = MacInputInjector::new();
        assert!(injector.pointer_changed([0.0, 0.0]));
        injector.set_cursor_point([0.0, 0.0]);
        assert!(!injector.pointer_changed([0.0, 0.0]));
        assert!(!injector.pointer_changed([0.2, 0.2]));
        assert!(injector.pointer_changed([1.0, 0.0]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wheel_delta_to_pixels_preserves_small_trackpad_steps_and_clamps() {
        assert_eq!(native::wheel_delta_to_pixels(0), 0);
        assert_eq!(native::wheel_delta_to_pixels(1), 1);
        assert_eq!(native::wheel_delta_to_pixels(-1), -1);
        assert_eq!(native::wheel_delta_to_pixels(8), 2);
        assert_eq!(native::wheel_delta_to_pixels(120), 36);
        assert_eq!(native::wheel_delta_to_pixels(-120), -36);
        assert_eq!(native::wheel_delta_to_pixels(5000), 360);
    }
}
