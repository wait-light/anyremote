//! Platform-neutral USB HID Keyboard/Keypad Page (`0x07`) physical key identity
//! and lossless bidirectional mapping with Windows Set-1 scan codes / virtual keys.

use crate::KeyIdentity;

/// USB HID Keyboard/Keypad Page (`0x07`) physical key usage ID.
///
/// Maps 1:1 to W3C UI Events `KeyboardEvent.code` and decouples cross-OS key
/// identity from Windows virtual keys or macOS virtual keycodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalKey(pub u16);

impl PhysicalKey {
    /// Returns the raw USB HID Usage ID on Page `0x07`.
    pub const fn usage(self) -> u16 {
        self.0
    }

    /// Returns whether this usage ID lies in the standard Keyboard/Keypad range (`0x04..=0xE7`).
    pub const fn is_valid(self) -> bool {
        matches!(self.0, 0x04..=0xA4 | 0xE0..=0xE7)
    }

    /// Converts this physical HID usage to a validated Windows [`KeyIdentity`].
    pub fn to_win32_identity(self) -> Option<KeyIdentity> {
        HID_TO_WIN32
            .iter()
            .find(|entry| entry.hid == self.0)
            .map(|entry| KeyIdentity {
                virtual_key: entry.vk,
                scan_code: entry.scan,
                extended: entry.ext,
            })
    }

    /// Converts a Windows [`KeyIdentity`] to its platform-neutral [`PhysicalKey`].
    ///
    /// Prefers the physical Set-1 `(scan_code, extended)` pair so keyboard
    /// layout changes do not alter physical key identity, falling back to
    /// `virtual_key` when `scan_code == 0` (such as `VK_PAUSE`).
    pub fn from_win32_identity(key: KeyIdentity) -> Option<Self> {
        if key.scan_code != 0
            && let Some(entry) = HID_TO_WIN32
                .iter()
                .find(|entry| entry.scan == key.scan_code && entry.ext == key.extended)
        {
            return Some(Self(entry.hid));
        }
        HID_TO_WIN32
            .iter()
            .find(|entry| entry.vk == key.virtual_key)
            .map(|entry| Self(entry.hid))
    }

    // Standard modifiers (HID Usage Page 0x07: 0xE0..=0xE7)
    /// Left Control (`0xE0`).
    pub const LEFT_CONTROL: Self = Self(0xE0);
    /// Left Shift (`0xE1`).
    pub const LEFT_SHIFT: Self = Self(0xE1);
    /// Left Alt / Option (`0xE2`).
    pub const LEFT_ALT: Self = Self(0xE2);
    /// Left GUI / Windows / Command (`0xE3`).
    pub const LEFT_META: Self = Self(0xE3);
    /// Right Control (`0xE4`).
    pub const RIGHT_CONTROL: Self = Self(0xE4);
    /// Right Shift (`0xE5`).
    pub const RIGHT_SHIFT: Self = Self(0xE5);
    /// Right Alt / Option (`0xE6`).
    pub const RIGHT_ALT: Self = Self(0xE6);
    /// Right GUI / Windows / Command (`0xE7`).
    pub const RIGHT_META: Self = Self(0xE7);

    // Common control keys
    /// Enter / Return (`0x28`).
    pub const ENTER: Self = Self(0x28);
    /// Escape (`0x29`).
    pub const ESCAPE: Self = Self(0x29);
    /// Backspace (`0x2A`).
    pub const BACKSPACE: Self = Self(0x2A);
    /// Tab (`0x2B`).
    pub const TAB: Self = Self(0x2B);
    /// Space (`0x2C`).
    pub const SPACE: Self = Self(0x2C);
    /// Caps Lock (`0x39`).
    pub const CAPS_LOCK: Self = Self(0x39);
    /// Pause (`0x48`).
    pub const PAUSE: Self = Self(0x48);
}

#[derive(Clone, Copy)]
struct KeyMapEntry {
    hid: u16,
    vk: u16,
    scan: u16,
    ext: bool,
}

const fn entry(hid: u16, vk: u16, scan: u16, ext: bool) -> KeyMapEntry {
    KeyMapEntry { hid, vk, scan, ext }
}

/// Complete standard US-layout HID Usage Page `0x07` <-> Windows Set-1 / VK table.
/// Every entry satisfies [`crate::validate_key_identity`].
const HID_TO_WIN32: &[KeyMapEntry] = &[
    // Letters A..Z (0x04..=0x1D)
    entry(0x04, 0x41, 0x1E, false), // A
    entry(0x05, 0x42, 0x30, false), // B
    entry(0x06, 0x43, 0x2E, false), // C
    entry(0x07, 0x44, 0x20, false), // D
    entry(0x08, 0x45, 0x12, false), // E
    entry(0x09, 0x46, 0x21, false), // F
    entry(0x0A, 0x47, 0x22, false), // G
    entry(0x0B, 0x48, 0x23, false), // H
    entry(0x0C, 0x49, 0x17, false), // I
    entry(0x0D, 0x4A, 0x24, false), // J
    entry(0x0E, 0x4B, 0x25, false), // K
    entry(0x0F, 0x4C, 0x26, false), // L
    entry(0x10, 0x4D, 0x32, false), // M
    entry(0x11, 0x4E, 0x31, false), // N
    entry(0x12, 0x4F, 0x18, false), // O
    entry(0x13, 0x50, 0x19, false), // P
    entry(0x14, 0x51, 0x10, false), // Q
    entry(0x15, 0x52, 0x13, false), // R
    entry(0x16, 0x53, 0x1F, false), // S
    entry(0x17, 0x54, 0x14, false), // T
    entry(0x18, 0x55, 0x16, false), // U
    entry(0x19, 0x56, 0x2F, false), // V
    entry(0x1A, 0x57, 0x11, false), // W
    entry(0x1B, 0x58, 0x2D, false), // X
    entry(0x1C, 0x59, 0x15, false), // Y
    entry(0x1D, 0x5A, 0x2C, false), // Z
    // Digits 1..0 (0x1E..=0x27)
    entry(0x1E, 0x31, 0x02, false), // 1
    entry(0x1F, 0x32, 0x03, false), // 2
    entry(0x20, 0x33, 0x04, false), // 3
    entry(0x21, 0x34, 0x05, false), // 4
    entry(0x22, 0x35, 0x06, false), // 5
    entry(0x23, 0x36, 0x07, false), // 6
    entry(0x24, 0x37, 0x08, false), // 7
    entry(0x25, 0x38, 0x09, false), // 8
    entry(0x26, 0x39, 0x0A, false), // 9
    entry(0x27, 0x30, 0x0B, false), // 0
    // Editing & Punctuation (0x28..=0x39)
    entry(0x28, 0x0D, 0x1C, false), // Enter
    entry(0x29, 0x1B, 0x01, false), // Escape
    entry(0x2A, 0x08, 0x0E, false), // Backspace
    entry(0x2B, 0x09, 0x0F, false), // Tab
    entry(0x2C, 0x20, 0x39, false), // Space
    entry(0x2D, 0xBD, 0x0C, false), // Minus
    entry(0x2E, 0xBB, 0x0D, false), // Equal
    entry(0x2F, 0xDB, 0x1A, false), // BracketLeft
    entry(0x30, 0xDD, 0x1B, false), // BracketRight
    entry(0x31, 0xDC, 0x2B, false), // Backslash
    entry(0x33, 0xBA, 0x27, false), // Semicolon
    entry(0x34, 0xDE, 0x28, false), // Quote
    entry(0x35, 0xC0, 0x29, false), // Backquote
    entry(0x36, 0xBC, 0x33, false), // Comma
    entry(0x37, 0xBE, 0x34, false), // Period
    entry(0x38, 0xBF, 0x35, false), // Slash
    entry(0x39, 0x14, 0x3A, false), // CapsLock
    // Function keys F1..F12 (0x3A..=0x45)
    entry(0x3A, 0x70, 0x3B, false), // F1
    entry(0x3B, 0x71, 0x3C, false), // F2
    entry(0x3C, 0x72, 0x3D, false), // F3
    entry(0x3D, 0x73, 0x3E, false), // F4
    entry(0x3E, 0x74, 0x3F, false), // F5
    entry(0x3F, 0x75, 0x40, false), // F6
    entry(0x40, 0x76, 0x41, false), // F7
    entry(0x41, 0x77, 0x42, false), // F8
    entry(0x42, 0x78, 0x43, false), // F9
    entry(0x43, 0x79, 0x44, false), // F10
    entry(0x44, 0x7A, 0x57, false), // F11
    entry(0x45, 0x7B, 0x58, false), // F12
    // System & Navigation (0x46..=0x52)
    entry(0x46, 0x2C, 0x37, true),  // PrintScreen
    entry(0x47, 0x91, 0x46, false), // ScrollLock
    entry(0x48, 0x13, 0x00, false), // Pause (VK fallback; scan_code must be 0)
    entry(0x49, 0x2D, 0x52, true),  // Insert
    entry(0x4A, 0x24, 0x47, true),  // Home
    entry(0x4B, 0x21, 0x49, true),  // PageUp
    entry(0x4C, 0x2E, 0x53, true),  // Delete
    entry(0x4D, 0x23, 0x4F, true),  // End
    entry(0x4E, 0x22, 0x51, true),  // PageDown
    entry(0x4F, 0x27, 0x4D, true),  // ArrowRight
    entry(0x50, 0x25, 0x4B, true),  // ArrowLeft
    entry(0x51, 0x28, 0x50, true),  // ArrowDown
    entry(0x52, 0x26, 0x48, true),  // ArrowUp
    // Numpad (0x53..=0x63)
    entry(0x53, 0x90, 0x45, true),  // NumLock
    entry(0x54, 0x6F, 0x35, true),  // NumpadDivide
    entry(0x55, 0x6A, 0x37, false), // NumpadMultiply
    entry(0x56, 0x6D, 0x4A, false), // NumpadSubtract
    entry(0x57, 0x6B, 0x4E, false), // NumpadAdd
    entry(0x58, 0x0D, 0x1C, true),  // NumpadEnter
    entry(0x59, 0x61, 0x4F, false), // Numpad1
    entry(0x5A, 0x62, 0x50, false), // Numpad2
    entry(0x5B, 0x63, 0x51, false), // Numpad3
    entry(0x5C, 0x64, 0x4B, false), // Numpad4
    entry(0x5D, 0x65, 0x4C, false), // Numpad5
    entry(0x5E, 0x66, 0x4D, false), // Numpad6
    entry(0x5F, 0x67, 0x47, false), // Numpad7
    entry(0x60, 0x68, 0x48, false), // Numpad8
    entry(0x61, 0x69, 0x49, false), // Numpad9
    entry(0x62, 0x60, 0x52, false), // Numpad0
    entry(0x63, 0x6E, 0x53, false), // NumpadDecimal
    // ISO & Context Menu & F13..F24
    entry(0x64, 0xE2, 0x56, false), // IntlBackslash
    entry(0x65, 0x5D, 0x5D, true),  // ContextMenu / Application
    entry(0x68, 0x7C, 0x64, false), // F13
    entry(0x69, 0x7D, 0x65, false), // F14
    entry(0x6A, 0x7E, 0x66, false), // F15
    entry(0x6B, 0x7F, 0x67, false), // F16
    entry(0x6C, 0x80, 0x68, false), // F17
    entry(0x6D, 0x81, 0x69, false), // F18
    entry(0x6E, 0x82, 0x6A, false), // F19
    entry(0x6F, 0x83, 0x6B, false), // F20
    entry(0x70, 0x84, 0x6C, false), // F21
    entry(0x71, 0x85, 0x6D, false), // F22
    entry(0x72, 0x86, 0x6E, false), // F23
    entry(0x73, 0x87, 0x76, false), // F24
    // Modifiers (0xE0..=0xE7)
    entry(0xE0, 0xA2, 0x1D, false), // LeftControl
    entry(0xE1, 0xA0, 0x2A, false), // LeftShift
    entry(0xE2, 0xA4, 0x38, false), // LeftAlt
    entry(0xE3, 0x5B, 0x5B, true),  // LeftMeta / LWin
    entry(0xE4, 0xA3, 0x1D, true),  // RightControl
    entry(0xE5, 0xA1, 0x36, false), // RightShift (never extended in Set-1)
    entry(0xE6, 0xA5, 0x38, true),  // RightAlt
    entry(0xE7, 0x5C, 0x5C, true),  // RightMeta / RWin
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_key_identity;

    #[test]
    fn all_hid_entries_validate_and_round_trip_without_ambiguity() {
        for item in HID_TO_WIN32 {
            let physical = PhysicalKey(item.hid);
            assert!(physical.is_valid(), "invalid HID 0x{:02X}", item.hid);
            let win32 = physical
                .to_win32_identity()
                .expect("every table entry maps to Win32");
            validate_key_identity(win32)
                .unwrap_or_else(|e| panic!("HID 0x{:02X} invalid Win32 identity: {e}", item.hid));
            assert_eq!(
                PhysicalKey::from_win32_identity(win32),
                Some(physical),
                "round-trip mismatch for HID 0x{:02X}",
                item.hid
            );
        }
    }

    #[test]
    fn left_right_modifiers_and_pause_preserve_exact_identity() {
        assert_ne!(
            PhysicalKey::LEFT_SHIFT.to_win32_identity(),
            PhysicalKey::RIGHT_SHIFT.to_win32_identity()
        );
        assert_ne!(
            PhysicalKey::LEFT_CONTROL.to_win32_identity(),
            PhysicalKey::RIGHT_CONTROL.to_win32_identity()
        );
        assert_ne!(
            PhysicalKey::LEFT_META.to_win32_identity(),
            PhysicalKey::RIGHT_META.to_win32_identity()
        );
        let pause = PhysicalKey::PAUSE.to_win32_identity().unwrap();
        assert_eq!(pause.virtual_key, 0x13);
        assert_eq!(pause.scan_code, 0);
        assert_eq!(
            PhysicalKey::from_win32_identity(pause),
            Some(PhysicalKey::PAUSE)
        );
    }

    #[test]
    fn scan_code_takes_precedence_over_layout_dependent_virtual_key() {
        // Even if an AZERTY layout reports VK_Q (0x51) for Set-1 scan code 0x1E (physical A),
        // physical key identity must resolve to HID A (0x04).
        let azerty_a = KeyIdentity {
            virtual_key: 0x51,
            scan_code: 0x1E,
            extended: false,
        };
        assert_eq!(
            PhysicalKey::from_win32_identity(azerty_a),
            Some(PhysicalKey(0x04))
        );
    }
}
