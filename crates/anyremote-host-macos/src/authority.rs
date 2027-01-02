//! macOS `SessionAuthority` implementing real Screen Recording & Accessibility
//! permission checks, lock-screen session inspection, and application launching.

use anyremote_host_core::{
    HostError, HostPermissionReport, LaunchRequest, LaunchedApp, SessionAuthority,
};
use anyremote_session::InputDesktopState;
use std::process::Command;

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    pub(super) fn has_screen_capture() -> bool {
        // SAFETY: Read-only CoreGraphics preflight permission check.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    pub(super) fn has_accessibility() -> bool {
        // SAFETY: Read-only Accessibility trust check.
        unsafe { AXIsProcessTrusted() }
    }

    pub(super) fn has_post_event_access() -> bool {
        // SAFETY: Read-only CoreGraphics PostEvent TCC check.
        unsafe { CGPreflightPostEventAccess() }
    }

    pub(super) fn has_active_gui_session() -> bool {
        // SAFETY: Returns an owned CFDictionary or null when no GUI session is active.
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                false
            } else {
                CFRelease(dict);
                true
            }
        }
    }
}

/// macOS host session authority.
#[derive(Default)]
pub struct MacSessionAuthority {
    next_app_id: u64,
}

impl MacSessionAuthority {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionAuthority for MacSessionAuthority {
    fn input_desktop_state(&self) -> InputDesktopState {
        #[cfg(target_os = "macos")]
        {
            if native::has_active_gui_session() {
                InputDesktopState::DefaultActive
            } else {
                InputDesktopState::AuthorityUnavailable
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            InputDesktopState::Unknown
        }
    }

    fn check_permissions(&self) -> HostPermissionReport {
        #[cfg(target_os = "macos")]
        {
            let screen = native::has_screen_capture();
            let ax = native::has_accessibility();
            let post_event = native::has_post_event_access();
            let input = ax || post_event;
            let detail = if !screen || !input {
                Some(format!(
                    "screen_recording={screen}, accessibility={ax}, post_event={post_event}"
                ))
            } else {
                None
            };
            HostPermissionReport {
                screen_capture_granted: screen,
                input_injection_granted: input,
                audio_capture_granted: screen,
                detail,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            HostPermissionReport::default()
        }
    }

    fn launch_application(&mut self, req: &LaunchRequest) -> Result<LaunchedApp, HostError> {
        let is_bundle = req
            .executable
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        let mut cmd = if is_bundle {
            let mut c = Command::new("/usr/bin/open");
            c.arg("-a").arg(&req.executable);
            if !req.args.is_empty() {
                c.arg("--args").args(&req.args);
            }
            c
        } else {
            let mut c = Command::new(&req.executable);
            c.args(&req.args);
            c
        };
        let mut child = cmd.spawn().map_err(HostError::native)?;
        let pid = child.id();
        if is_bundle {
            let status = child.wait().map_err(HostError::native)?;
            if !status.success() {
                return Err(HostError::native(std::io::Error::other(format!(
                    "/usr/bin/open exited with status {status}"
                ))));
            }
        }
        self.next_app_id = self.next_app_id.saturating_add(1);
        Ok(LaunchedApp {
            app_id: self.next_app_id,
            process_id: pid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_authority_reports_permissions_without_panicking() {
        let authority = MacSessionAuthority::new();
        let _report = authority.check_permissions();
        let _state = authority.input_desktop_state();
    }
}
