//! Host-side session authority, OS permission reporting, and authorized app launch traits.

use crate::HostError;
use anyremote_session::InputDesktopState;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Structured OS permission state reported by a host platform.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPermissionReport {
    pub screen_capture_granted: bool,
    pub input_injection_granted: bool,
    pub audio_capture_granted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl HostPermissionReport {
    pub const fn fully_ready(&self) -> bool {
        self.screen_capture_granted && self.input_injection_granted
    }
}

/// Authorized application launch request resolved by host policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRequest {
    pub launcher_id: Option<String>,
    pub executable: PathBuf,
    pub args: Vec<String>,
}

/// Identity of a launched managed application instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchedApp {
    pub app_id: u64,
    pub process_id: u32,
}

/// Session-level host authority for secure-desktop state, OS permissions, and
/// authorized application launching.
pub trait SessionAuthority: Send {
    fn input_desktop_state(&self) -> InputDesktopState;
    fn check_permissions(&self) -> HostPermissionReport;
    fn launch_application(&mut self, req: &LaunchRequest) -> Result<LaunchedApp, HostError>;
}
