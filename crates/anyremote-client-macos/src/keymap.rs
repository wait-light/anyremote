//! Bidirectional macOS virtual keycode (`kVK_*`) <-> USB HID [`PhysicalKey`] mapping
//! and configurable modifier remapping policy for controlling non-macOS hosts.

use anyremote_input::{KeyIdentity, PhysicalKey};

/// Strategy for mapping macOS modifier keys when controlling a Windows/Linux host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ModifierPolicy {
    /// Keep physical modifier positions unchanged (`Command` -> `Win/Meta`, `Control` -> `Ctrl`).
    PreservePhysical,
    /// Swap `Command` and `Control` so macOS shortcuts (`Cmd+C/V/W`) act as `Ctrl+C/V/W` on Windows.
    #[default]
    SwapCommandAndControl,
}

impl ModifierPolicy {
    /// Applies this policy to a physical HID key before entering `anyremote-input::Keyboard`.
    pub const fn map_physical(self, key: PhysicalKey) -> PhysicalKey {
        match self {
            Self::PreservePhysical => key,
            Self::SwapCommandAndControl => match key {
                PhysicalKey::LEFT_META => PhysicalKey::LEFT_CONTROL,
                PhysicalKey::RIGHT_META => PhysicalKey::RIGHT_CONTROL,
                PhysicalKey::LEFT_CONTROL => PhysicalKey::LEFT_META,
                PhysicalKey::RIGHT_CONTROL => PhysicalKey::RIGHT_META,
                other => other,
            },
        }
    }
}

/// Converts a macOS virtual keycode (`NSEvent.keyCode` / `kVK_*`) to its USB HID [`PhysicalKey`].
pub fn macos_keycode_to_hid(keycode: u16) -> Option<PhysicalKey> {
    MAC_TO_HID
        .iter()
        .find(|&&(mac, _)| mac == keycode)
        .map(|&(_, hid)| PhysicalKey(hid))
}

/// Converts a USB HID [`PhysicalKey`] back to its macOS virtual keycode (`kVK_*`).
pub fn hid_to_macos_keycode(key: PhysicalKey) -> Option<u16> {
    MAC_TO_HID
        .iter()
        .find(|&&(_, hid)| hid == key.usage())
        .map(|&(mac, _)| mac)
}

/// End-to-end helper converting a macOS virtual keycode into a validated Windows
/// [`KeyIdentity`] after applying [`ModifierPolicy`].
pub fn macos_keycode_to_win32(keycode: u16, policy: ModifierPolicy) -> Option<KeyIdentity> {
    let hid = policy.map_physical(macos_keycode_to_hid(keycode)?);
    KeyIdentity::from_physical_key(hid)
}

/// Standard ANSI/ISO macOS Carbon/AppKit virtual keycodes (`kVK_*`) paired with
/// USB HID Keyboard/Keypad Page `0x07` usage IDs.
const MAC_TO_HID: &[(u16, u16)] = &[
    // Letters (ANSI layout physical positions)
    (0x00, 0x04), // A
    (0x0B, 0x05), // B
    (0x08, 0x06), // C
    (0x02, 0x07), // D
    (0x0E, 0x08), // E
    (0x03, 0x09), // F
    (0x05, 0x0A), // G
    (0x04, 0x0B), // H
    (0x22, 0x0C), // I
    (0x26, 0x0D), // J
    (0x28, 0x0E), // K
    (0x25, 0x0F), // L
    (0x2E, 0x10), // M
    (0x2D, 0x11), // N
    (0x1F, 0x12), // O
    (0x23, 0x13), // P
    (0x0C, 0x14), // Q
    (0x0F, 0x15), // R
    (0x01, 0x16), // S
    (0x11, 0x17), // T
    (0x20, 0x18), // U
    (0x09, 0x19), // V
    (0x0D, 0x1A), // W
    (0x07, 0x1B), // X
    (0x10, 0x1C), // Y
    (0x06, 0x1D), // Z
    // Digits 1..0
    (0x12, 0x1E), // 1
    (0x13, 0x1F), // 2
    (0x14, 0x20), // 3
    (0x15, 0x21), // 4
    (0x17, 0x22), // 5
    (0x16, 0x23), // 6
    (0x1A, 0x24), // 7
    (0x1C, 0x25), // 8
    (0x19, 0x26), // 9
    (0x1D, 0x27), // 0
    // Editing & Punctuation
    (0x24, 0x28), // Return / Enter
    (0x35, 0x29), // Escape
    (0x33, 0x2A), // Delete (Backspace)
    (0x30, 0x2B), // Tab
    (0x31, 0x2C), // Space
    (0x1B, 0x2D), // Minus
    (0x18, 0x2E), // Equal
    (0x21, 0x2F), // BracketLeft
    (0x1E, 0x30), // BracketRight
    (0x2A, 0x31), // Backslash
    (0x29, 0x33), // Semicolon
    (0x27, 0x34), // Quote
    (0x32, 0x35), // Grave / Backquote
    (0x2B, 0x36), // Comma
    (0x2F, 0x37), // Period
    (0x2C, 0x38), // Slash
    (0x39, 0x39), // CapsLock
    // Function keys F1..F20
    (0x7A, 0x3A), // F1
    (0x78, 0x3B), // F2
    (0x63, 0x3C), // F3
    (0x76, 0x3D), // F4
    (0x60, 0x3E), // F5
    (0x61, 0x3F), // F6
    (0x62, 0x40), // F7
    (0x64, 0x41), // F8
    (0x65, 0x42), // F9
    (0x6D, 0x43), // F10
    (0x67, 0x44), // F11
    (0x6F, 0x45), // F12
    (0x69, 0x68), // F13
    (0x6B, 0x69), // F14
    (0x71, 0x6A), // F15
    (0x6A, 0x6B), // F16
    (0x40, 0x6C), // F17
    (0x4F, 0x6D), // F18
    (0x50, 0x6E), // F19
    (0x5A, 0x6F), // F20
    // Navigation
    (0x72, 0x49), // Help / Insert
    (0x73, 0x4A), // Home
    (0x74, 0x4B), // PageUp
    (0x75, 0x4C), // ForwardDelete
    (0x77, 0x4D), // End
    (0x79, 0x4E), // PageDown
    (0x7C, 0x4F), // ArrowRight
    (0x7B, 0x50), // ArrowLeft
    (0x7D, 0x51), // ArrowDown
    (0x7E, 0x52), // ArrowUp
    // Numpad
    (0x47, 0x53), // KeypadClear / NumLock
    (0x4B, 0x54), // KeypadDivide
    (0x43, 0x55), // KeypadMultiply
    (0x4E, 0x56), // KeypadMinus
    (0x45, 0x57), // KeypadPlus
    (0x4C, 0x58), // KeypadEnter
    (0x53, 0x59), // Keypad1
    (0x54, 0x5A), // Keypad2
    (0x55, 0x5B), // Keypad3
    (0x56, 0x5C), // Keypad4
    (0x57, 0x5D), // Keypad5
    (0x58, 0x5E), // Keypad6
    (0x59, 0x5F), // Keypad7
    (0x5B, 0x60), // Keypad8
    (0x5C, 0x61), // Keypad9
    (0x52, 0x62), // Keypad0
    (0x41, 0x63), // KeypadDecimal
    // ISO section key & ContextMenu
    (0x0A, 0x64), // ISO Section / IntlBackslash
    (0x6E, 0x65), // ContextMenu
    // Modifiers
    (0x3B, 0xE0), // LeftControl
    (0x38, 0xE1), // LeftShift
    (0x3A, 0xE2), // LeftOption / Alt
    (0x37, 0xE3), // LeftCommand / Meta
    (0x3E, 0xE4), // RightControl
    (0x3C, 0xE5), // RightShift
    (0x3D, 0xE6), // RightOption / Alt
    (0x36, 0xE7), // RightCommand / Meta
];

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_input::validate_key_identity;

    #[test]
    fn all_macos_keycodes_round_trip_with_hid_and_map_to_valid_win32_identities() {
        for &(mac, hid) in MAC_TO_HID {
            let physical = macos_keycode_to_hid(mac).expect("mapped mac keycode");
            assert_eq!(physical, PhysicalKey(hid));
            assert_eq!(hid_to_macos_keycode(physical), Some(mac));
            let win32 = macos_keycode_to_win32(mac, ModifierPolicy::PreservePhysical)
                .expect("every mac keycode maps to Win32");
            validate_key_identity(win32).unwrap();
        }
    }

    #[test]
    fn swap_command_and_control_maps_cmd_to_windows_ctrl_and_ctrl_to_win() {
        let cmd_as_ctrl =
            macos_keycode_to_win32(0x37, ModifierPolicy::SwapCommandAndControl).unwrap();
        assert_eq!(cmd_as_ctrl.virtual_key, 0xA2); // VK_LCONTROL

        let ctrl_as_win =
            macos_keycode_to_win32(0x3B, ModifierPolicy::SwapCommandAndControl).unwrap();
        assert_eq!(ctrl_as_win.virtual_key, 0x5B); // VK_LWIN
    }
}
