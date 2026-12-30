//! macOS `LocalInputAdapter` using CoreGraphics physical key state queries
//! and Accessibility permission verification.

use crate::keymap::{ModifierPolicy, hid_to_macos_keycode};
use anyremote_client_core::platform::{LocalInputAdapter, PhysicalKey, PlatformError};

#[cfg(target_os = "macos")]
mod native {
    // kCGEventSourceStateCombinedSessionState = 0
    const COMBINED_SESSION_STATE: i32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    pub(super) fn is_keycode_down(keycode: u16) -> bool {
        // SAFETY: `CGEventSourceKeyState` is a thread-safe read-only CoreGraphics query.
        unsafe { CGEventSourceKeyState(COMBINED_SESSION_STATE, keycode) }
    }

    pub(super) fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` is a read-only Accessibility trust check.
        unsafe { AXIsProcessTrusted() }
    }
}

/// macOS local input adapter implementing release-only key reconciliation and
/// full-desktop system-shortcut grabbing.
#[derive(Debug, Default)]
pub struct MacInputAdapter {
    policy: ModifierPolicy,
    system_key_grab: bool,
}

impl MacInputAdapter {
    pub fn new(policy: ModifierPolicy) -> Self {
        Self {
            policy,
            system_key_grab: false,
        }
    }

    pub const fn policy(&self) -> ModifierPolicy {
        self.policy
    }

    pub const fn system_key_grab_enabled(&self) -> bool {
        self.system_key_grab
    }
}

impl LocalInputAdapter for MacInputAdapter {
    fn is_key_physically_down(&self, key: PhysicalKey) -> bool {
        // Reverse the modifier policy so reconciliation queries the true local
        // physical key on the macOS keyboard.
        let local_hid = self.policy.map_physical(key);
        let Some(keycode) = hid_to_macos_keycode(local_hid) else {
            return false;
        };
        #[cfg(target_os = "macos")]
        {
            native::is_keycode_down(keycode)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = keycode;
            false
        }
    }

    fn set_system_key_grab(&mut self, enabled: bool) -> Result<(), PlatformError> {
        if !enabled {
            self.system_key_grab = false;
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            if !native::is_accessibility_trusted() {
                return Err(PlatformError::PermissionDenied {
                    capability: "macos_accessibility",
                    source: None,
                });
            }
            self.system_key_grab = true;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(PlatformError::Unsupported("macos_system_key_grab"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_system_key_grab_always_succeeds() {
        let mut adapter = MacInputAdapter::new(ModifierPolicy::SwapCommandAndControl);
        adapter.set_system_key_grab(false).unwrap();
        assert!(!adapter.system_key_grab_enabled());
    }

    #[test]
    fn physical_key_query_handles_unknown_hid_without_panicking() {
        let adapter = MacInputAdapter::default();
        assert!(!adapter.is_key_physically_down(PhysicalKey(0xFFFF)));
    }
}
