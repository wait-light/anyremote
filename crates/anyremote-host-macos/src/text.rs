//! macOS `RemoteTextHost` implementation honoring macOS's non-TSF text injection boundary.

use crate::observer::MacWindowHandle;
use anyremote_host_core::{HostError, RemoteTextHost, TextOutcome};
use anyremote_session::{CleanupResult, TextCommand};

/// macOS text host adapter.
///
/// macOS does not expose a Windows TSF-equivalent in-process TIP for arbitrary
/// applications without accessibility/input-method bundle installation, so this
/// host explicitly advertises `supports_inline_composition() == false` and
/// handles cleanups/commits gracefully.
#[derive(Default)]
pub struct MacRemoteTextHost;

impl MacRemoteTextHost {
    pub fn new() -> Self {
        Self
    }
}

impl RemoteTextHost for MacRemoteTextHost {
    type WindowHandle = MacWindowHandle;

    fn supports_inline_composition(&self) -> bool {
        false
    }

    fn apply_text_command(
        &mut self,
        _target: Self::WindowHandle,
        cmd: &TextCommand,
    ) -> Result<TextOutcome, HostError> {
        match cmd {
            TextCommand::Close { .. } => Ok(TextOutcome::Cleaned(CleanupResult::Complete)),
            _ => Ok(TextOutcome::Rejected {
                reason: "macOS host does not support inline TSF composition".into(),
            }),
        }
    }
}
