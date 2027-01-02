//! macOS global launcher shortcut backed by Carbon `RegisterEventHotKey`
//! (`HIToolbox`), which delivers global hotkeys reliably without requiring
//! Accessibility or Input Monitoring TCC permissions.

#![cfg(target_os = "macos")]

use crate::settings::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN, ParsedShortcut};
use anyremote_client_macos::keymap::hid_to_macos_keycode;
use anyremote_input::KeyIdentity;
use std::{
    ffi::c_void,
    ptr,
    sync::{Mutex, OnceLock},
};
use tauri::AppHandle;

type OSStatus = i32;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventTargetRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;

// Carbon modifier flags (`Events.h`)
const CMD_KEY: u32 = 1 << 8;
const SHIFT_KEY: u32 = 1 << 9;
const OPTION_KEY: u32 = 1 << 11;
const CONTROL_KEY: u32 = 1 << 12;

// kEventClassKeyboard = 'keyb', kEventHotKeyPressed = 5
const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"ANYR");
const HOTKEY_ID: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type EventHandlerUPP = unsafe extern "C" fn(
    next_handler: EventHandlerCallRef,
    the_event: EventRef,
    user_data: *mut c_void,
) -> OSStatus;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerUPP,
        in_num_types: u32,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
}

struct HotkeySlot {
    app: Option<AppHandle>,
    handler_installed: bool,
    hotkey_ref: usize,
}

static STATE: OnceLock<Mutex<HotkeySlot>> = OnceLock::new();

fn state() -> &'static Mutex<HotkeySlot> {
    STATE.get_or_init(|| {
        Mutex::new(HotkeySlot {
            app: None,
            handler_installed: false,
            hotkey_ref: 0,
        })
    })
}

unsafe extern "C" fn hotkey_handler(
    _next_handler: EventHandlerCallRef,
    _the_event: EventRef,
    _user_data: *mut c_void,
) -> OSStatus {
    let app = state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .app
        .clone();
    if let Some(handle) = app {
        use tauri::Manager as _;
        if let Some(win) = handle.get_webview_window("main")
            && win.is_visible().unwrap_or(false)
        {
            let _ = crate::launcher::hide(&win);
        } else {
            crate::launcher::show_or_report(&handle);
        }
    }
    0
}

/// Converts a platform-neutral [`ParsedShortcut`] into Carbon `(mac_vk, carbon_modifiers)`.
pub(crate) fn shortcut_to_carbon(shortcut: ParsedShortcut) -> Option<(u32, u32)> {
    let ident = KeyIdentity {
        virtual_key: shortcut.vk,
        scan_code: 0,
        extended: false,
    };
    let hid = ident.to_physical_key()?;
    let mac_vk = hid_to_macos_keycode(hid)?;

    let mut mods = 0u32;
    if (shortcut.modifiers & MOD_CTRL) != 0 {
        mods |= CONTROL_KEY;
    }
    if (shortcut.modifiers & MOD_ALT) != 0 {
        mods |= OPTION_KEY;
    }
    if (shortcut.modifiers & MOD_SHIFT) != 0 {
        mods |= SHIFT_KEY;
    }
    if (shortcut.modifiers & MOD_WIN) != 0 {
        mods |= CMD_KEY;
    }
    if mods == 0 {
        return None;
    }
    Some((u32::from(mac_vk), mods))
}

/// Registers, updates, or unregisters the macOS global launcher hotkey on the main thread.
pub(crate) fn apply_shortcut(app: &AppHandle, shortcut: Option<ParsedShortcut>) {
    let app_clone = app.clone();
    let _ = app.run_on_main_thread(move || {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.app = Some(app_clone);

        if guard.hotkey_ref != 0 {
            // SAFETY: `hotkey_ref` was produced by `RegisterEventHotKey` on the main thread.
            unsafe {
                let _ = UnregisterEventHotKey(guard.hotkey_ref as EventHotKeyRef);
            }
            guard.hotkey_ref = 0;
        }

        let Some(parsed) = shortcut else {
            return;
        };
        let Some((mac_vk, mods)) = shortcut_to_carbon(parsed) else {
            return;
        };

        // SAFETY: Called on the macOS AppKit/Carbon main thread via `run_on_main_thread`.
        unsafe {
            let target = GetApplicationEventTarget();
            if target.is_null() {
                return;
            }
            if !guard.handler_installed {
                let spec = EventTypeSpec {
                    event_class: K_EVENT_CLASS_KEYBOARD,
                    event_kind: K_EVENT_HOT_KEY_PRESSED,
                };
                let mut handler_ref: EventHandlerRef = ptr::null_mut();
                if InstallEventHandler(
                    target,
                    hotkey_handler,
                    1,
                    &spec,
                    ptr::null_mut(),
                    &mut handler_ref,
                ) == 0
                {
                    guard.handler_installed = true;
                }
            }
            let mut hk_ref: EventHotKeyRef = ptr::null_mut();
            let id = EventHotKeyID {
                signature: HOTKEY_SIGNATURE,
                id: HOTKEY_ID,
            };
            if RegisterEventHotKey(mac_vk, mods, id, target, 0, &mut hk_ref) == 0
                && !hk_ref.is_null()
            {
                guard.hotkey_ref = hk_ref as usize;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_alt_space_and_win_r_to_valid_carbon_hotkeys() {
        let alt_space = ParsedShortcut {
            modifiers: MOD_ALT,
            vk: 0x20,
        };
        let (vk, mods) = shortcut_to_carbon(alt_space).expect("Alt+Space maps");
        assert_eq!(vk, 0x31); // kVK_Space
        assert_eq!(mods, OPTION_KEY);

        let cmd_r = ParsedShortcut {
            modifiers: MOD_WIN,
            vk: 0x52,
        };
        let (vk_r, mods_r) = shortcut_to_carbon(cmd_r).expect("Win+R maps");
        assert_eq!(vk_r, 0x0F); // kVK_ANSI_R
        assert_eq!(mods_r, CMD_KEY);
    }
}
