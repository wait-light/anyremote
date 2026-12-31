//! macOS `DesktopObserver` enumerating live displays (`CGGetActiveDisplayList`)
//! and visible windows (`CGWindowListCopyWindowInfo`).

use anyremote_host_core::{
    DesktopObservationEvent, DesktopObserver, HostError, ObservedDisplay, ObservedWindow,
};
use anyremote_session::{DisplayInfo, Geometry, WindowInfo, WindowRole};

/// Strong host-local macOS window handle (`CGWindowID`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MacWindowHandle(pub u32);

/// Strong host-local macOS display handle (`CGDirectDisplayID`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MacDisplayHandle(pub u32);

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use std::{
        ffi::{CStr, c_char, c_void},
        ptr,
    };

    type CGDirectDisplayID = u32;
    type CGError = i32;
    type CFTypeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CGDisplayModeRef = *const c_void;

    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    // kCGWindowListOptionAll (0) | kCGWindowListExcludeDesktopElements (16):
    // includes windows across all macOS Spaces, fullscreen Spaces, and minimized windows.
    const WINDOW_LIST_OPTIONS: u32 = 16;
    // kCGWindowListOptionIncludingWindow (8)
    const WINDOW_LIST_INCLUDING_WINDOW: u32 = 8;

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut CGDirectDisplayID,
            display_count: *mut u32,
        ) -> CGError;
        fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
        fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
        fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
        fn CGDisplayModeRelease(mode: CGDisplayModeRef);
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
        fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CGRect) -> u8;
    }

    fn cf_str(name: &CStr) -> CFStringRef {
        // SAFETY: `name` is a valid NUL-terminated UTF-8 string.
        unsafe { CFStringCreateWithCString(ptr::null(), name.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
    }

    unsafe fn dict_i64(dict: CFDictionaryRef, key: &CStr) -> Option<i64> {
        let k = cf_str(key);
        // SAFETY: `dict` is a valid CFDictionary; `k` is released immediately after lookup.
        let val = unsafe {
            let v = CFDictionaryGetValue(dict, k);
            CFRelease(k);
            v
        };
        if val.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        // SAFETY: `val` is expected to be a CFNumber in the CGWindowList dictionary.
        let ok = unsafe {
            CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut out as *mut i64).cast())
        };
        if ok != 0 { Some(out) } else { None }
    }

    unsafe fn dict_f64(dict: CFDictionaryRef, key: &CStr) -> Option<f64> {
        let k = cf_str(key);
        // SAFETY: `dict` is a valid CFDictionary; `k` is released immediately after lookup.
        let val = unsafe {
            let v = CFDictionaryGetValue(dict, k);
            CFRelease(k);
            v
        };
        if val.is_null() {
            return None;
        }
        let mut out: f64 = 0.0;
        // SAFETY: `val` is expected to be a CFNumber in the CGWindowList dictionary.
        let ok = unsafe {
            CFNumberGetValue(val, K_CF_NUMBER_FLOAT64_TYPE, (&mut out as *mut f64).cast())
        };
        if ok != 0 { Some(out) } else { None }
    }

    pub(super) fn window_at_point(x: f64, y: f64) -> Option<(u32, [i32; 2])> {
        // SAFETY: Queries CoreGraphics for visible non-desktop windows in front-to-back z-order.
        let list = unsafe { CGWindowListCopyWindowInfo(1 | 16, 0) };
        if list.is_null() {
            return None;
        }
        let mut found = None;
        // SAFETY: Iterates front-to-back over visible windows and releases `list`.
        unsafe {
            let count = CFArrayGetCount(list);
            for i in 0..count {
                let dict = CFArrayGetValueAtIndex(list, i);
                if dict.is_null() {
                    continue;
                }
                if dict_i64(dict, c"kCGWindowLayer").unwrap_or(-1) != 0 {
                    continue;
                }
                let alpha = dict_f64(dict, c"kCGWindowAlpha").unwrap_or(1.0);
                if alpha <= 0.01 {
                    continue;
                }
                let Some(rect) = dict_rect(dict, c"kCGWindowBounds") else {
                    continue;
                };
                if x >= rect.origin.x
                    && x < rect.origin.x + rect.size.width
                    && y >= rect.origin.y
                    && y < rect.origin.y + rect.size.height
                    && let Some(pid) = dict_i64(dict, c"kCGWindowOwnerPID")
                    && pid > 0
                    && pid != std::process::id() as i64
                {
                    found = Some((
                        pid as u32,
                        [rect.origin.x.round() as i32, rect.origin.y.round() as i32],
                    ));
                    break;
                }
            }
            CFRelease(list);
        }
        found
    }

    pub(super) fn window_exists(window_id: u64) -> bool {
        let Ok(wid) = u32::try_from(window_id) else {
            return false;
        };
        // SAFETY: Queries CoreGraphics for a single window ID regardless of occlusion/Space.
        let list = unsafe { CGWindowListCopyWindowInfo(WINDOW_LIST_INCLUDING_WINDOW, wid) };
        if list.is_null() {
            return false;
        }
        // SAFETY: `list` is a valid CFArray; released immediately after checking count.
        unsafe {
            let count = CFArrayGetCount(list);
            CFRelease(list);
            count > 0
        }
    }

    unsafe fn dict_string(dict: CFDictionaryRef, key: &CStr) -> Option<String> {
        let k = cf_str(key);
        // SAFETY: `dict` is a valid CFDictionary; `k` is released immediately after lookup.
        let val = unsafe {
            let v = CFDictionaryGetValue(dict, k);
            CFRelease(k);
            v
        };
        if val.is_null() {
            return None;
        }
        let mut buf = [0u8; 512];
        // SAFETY: Copies UTF-8 bytes into `buf` with NUL termination.
        let ok = unsafe {
            CFStringGetCString(
                val,
                buf.as_mut_ptr().cast(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..nul].to_vec()).ok()
    }

    unsafe fn dict_rect(dict: CFDictionaryRef, key: &CStr) -> Option<CGRect> {
        let k = cf_str(key);
        // SAFETY: `dict` is a valid CFDictionary; `k` is released immediately after lookup.
        let val = unsafe {
            let v = CFDictionaryGetValue(dict, k);
            CFRelease(k);
            v
        };
        if val.is_null() {
            return None;
        }
        let mut rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize {
                width: 0.0,
                height: 0.0,
            },
        };
        // SAFETY: `CGRectMakeWithDictionaryRepresentation` validates the dictionary.
        let ok = unsafe { CGRectMakeWithDictionaryRepresentation(val, &mut rect) };
        if ok != 0 { Some(rect) } else { None }
    }

    pub(super) fn enumerate_displays(
        revision: u64,
    ) -> Result<Vec<ObservedDisplay<MacDisplayHandle>>, HostError> {
        let mut ids = [0u32; 16];
        let mut count: u32 = 0;
        // SAFETY: `ids` has capacity 16 and `count` is a valid out pointer.
        let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        if err != 0 {
            return Err(HostError::Native(
                format!("CGGetActiveDisplayList failed with CGError {err}").into(),
            ));
        }
        // SAFETY: Read-only CoreGraphics query.
        let main_id = unsafe { CGMainDisplayID() };
        let mut out = Vec::with_capacity(count as usize);

        for &display_id in &ids[..count as usize] {
            // SAFETY: `display_id` is an active display returned by `CGGetActiveDisplayList`.
            let (bounds, scale) = unsafe {
                let rect = CGDisplayBounds(display_id);
                let mode = CGDisplayCopyDisplayMode(display_id);
                let s = if !mode.is_null() {
                    let pw = CGDisplayModeGetPixelWidth(mode) as f64;
                    let lw = CGDisplayModeGetWidth(mode) as f64;
                    CGDisplayModeRelease(mode);
                    if lw > 0.0 && pw > 0.0 {
                        (pw / lw).clamp(1.0, 4.0)
                    } else {
                        1.0
                    }
                } else {
                    1.0
                };
                (rect, s)
            };
            let left = (bounds.origin.x * scale).round() as i32;
            let top = (bounds.origin.y * scale).round() as i32;
            let right = ((bounds.origin.x + bounds.size.width) * scale).round() as i32;
            let bottom = ((bounds.origin.y + bounds.size.height) * scale).round() as i32;
            let dpi = (96.0 * scale).round() as u32;
            let primary = display_id == main_id;

            out.push(ObservedDisplay {
                handle: MacDisplayHandle(display_id),
                info: DisplayInfo {
                    display_id: u64::from(display_id),
                    revision,
                    name: if primary {
                        format!("macOS Display {display_id} (Main)")
                    } else {
                        format!("macOS Display {display_id}")
                    },
                    bounds: [left, top, right, bottom],
                    dpi,
                    primary,
                },
            });
        }
        Ok(out)
    }

    pub(super) fn enumerate_windows(
        revision: u64,
    ) -> Result<Vec<ObservedWindow<MacWindowHandle>>, HostError> {
        // SAFETY: Returns an owned CFArray of CFDictionaries representing visible windows.
        let list = unsafe { CGWindowListCopyWindowInfo(WINDOW_LIST_OPTIONS, 0) };
        if list.is_null() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        // SAFETY: Iterates over `list` and releases it before returning.
        unsafe {
            let count = CFArrayGetCount(list);
            for i in 0..count {
                let dict = CFArrayGetValueAtIndex(list, i);
                if dict.is_null() {
                    continue;
                }
                let layer = dict_i64(dict, c"kCGWindowLayer").unwrap_or(-1);
                if layer != 0 {
                    continue;
                }
                let Some(win_num) = dict_i64(dict, c"kCGWindowNumber") else {
                    continue;
                };
                let Some(pid) = dict_i64(dict, c"kCGWindowOwnerPID") else {
                    continue;
                };
                let alpha = dict_f64(dict, c"kCGWindowAlpha").unwrap_or(1.0);
                if alpha <= 0.01 {
                    continue;
                }
                let Some(rect) = dict_rect(dict, c"kCGWindowBounds") else {
                    continue;
                };
                if rect.size.width < 80.0 || rect.size.height < 60.0 {
                    continue;
                }
                if pid <= 0 || pid == std::process::id() as i64 {
                    continue;
                }
                let owner = dict_string(dict, c"kCGWindowOwnerName").unwrap_or_default();
                if owner.is_empty()
                    || matches!(
                        owner.as_str(),
                        "Window Server"
                            | "Dock"
                            | "Control Center"
                            | "Notification Center"
                            | "Wallpaper"
                            | "Spotlight"
                            | "SystemUIServer"
                            | "TextInputMenuAgent"
                            | "CoreServicesUIAgent"
                            | "loginwindow"
                            | "AutoFill"
                            | "OSDUIHelper"
                            | "screencaptureui"
                            | "UniversalControl"
                            | "AnyRemote"
                    )
                {
                    continue;
                }
                // Keep normal user windows even when an app leaves `kCGWindowName` empty
                // (common for Electron, terminal, and some native macOS windows).
                let title = dict_string(dict, c"kCGWindowName")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| owner.clone());
                if out.len() >= 128 {
                    break;
                }

                let left = rect.origin.x.round() as i32;
                let top = rect.origin.y.round() as i32;
                let width = ((rect.size.width.round() as i32).max(16)) & !1;
                let height = ((rect.size.height.round() as i32).max(16)) & !1;
                let rect_arr = [left, top, left + width, top + height];

                out.push(ObservedWindow {
                    handle: MacWindowHandle(win_num as u32),
                    info: WindowInfo {
                        window_id: win_num as u64,
                        app_id: pid as u64,
                        role: WindowRole::Independent,
                        parent_window_id: None,
                        title,
                        app_name: (!owner.is_empty()).then_some(owner),
                        app_group_id: None,
                        process_id: pid as u32,
                        process_start_time: None,
                        dpi: 96,
                        monitor_dpi: 96,
                        geometry: Geometry {
                            position_revision: revision,
                            layout_revision: revision,
                            input_revision: revision,
                            window: rect_arr,
                            client: rect_arr,
                            capture_origin: [left, top],
                        },
                        visible: true,
                        enabled: true,
                        minimized: false,
                        foreground: false,
                        frame: None,
                        mode: None,
                        transient_popup: false,
                        floating_overlay: false,
                        no_activate: false,
                        fullscreen: false,
                    },
                });
            }
            CFRelease(list);
        }
        Ok(out)
    }
}

/// Real macOS `DesktopObserver` backed by CoreGraphics display and window enumeration.
pub struct MacDesktopObserver {
    revision: u64,
}

impl MacDesktopObserver {
    pub fn new() -> Self {
        Self { revision: 1 }
    }

    /// Returns `(pid, origin_pt)` for the topmost visible layer-0 macOS window
    /// containing global screen point `(x, y)`.
    pub fn window_at_point(x: f64, y: f64) -> Option<(u32, [i32; 2])> {
        #[cfg(target_os = "macos")]
        {
            native::window_at_point(x, y)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (x, y);
            None
        }
    }

    /// Returns `true` if the given macOS `CGWindowID` still exists in CoreGraphics
    /// (even when occluded, minimized, or on another Space).
    pub fn window_exists(window_id: u64) -> bool {
        #[cfg(target_os = "macos")]
        {
            native::window_exists(window_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = window_id;
            true
        }
    }
}

impl Default for MacDesktopObserver {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopObserver for MacDesktopObserver {
    type WindowHandle = MacWindowHandle;
    type DisplayHandle = MacDisplayHandle;

    fn poll_events(
        &mut self,
        out: &mut Vec<DesktopObservationEvent<Self::WindowHandle, Self::DisplayHandle>>,
    ) -> Result<(), HostError> {
        let displays = self.snapshot_displays()?;
        if !displays.is_empty() {
            out.push(DesktopObservationEvent::DisplaysChanged(displays));
        }
        Ok(())
    }

    fn snapshot_windows(&self) -> Result<Vec<ObservedWindow<Self::WindowHandle>>, HostError> {
        #[cfg(target_os = "macos")]
        {
            native::enumerate_windows(self.revision)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Vec::new())
        }
    }

    fn snapshot_displays(&self) -> Result<Vec<ObservedDisplay<Self::DisplayHandle>>, HostError> {
        #[cfg(target_os = "macos")]
        {
            native::enumerate_displays(self.revision)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_observer_enumerates_live_displays_and_windows() {
        let observer = MacDesktopObserver::new();
        let displays = observer.snapshot_displays().unwrap();
        let _windows = observer.snapshot_windows().unwrap();
        #[cfg(target_os = "macos")]
        assert!(
            !displays.is_empty(),
            "macOS should report at least one display"
        );
    }
}
