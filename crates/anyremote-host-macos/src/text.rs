//! macOS `RemoteTextHost` implementation supporting committed Unicode text
//! insertion (`Operation::Insert` / `Operation::Commit`) via
//! `CGEventKeyboardSetUnicodeString` while explicitly advertising non-TSF
//! inline composition boundaries.

use crate::{input::MacInputInjector, observer::MacWindowHandle};
use anyremote_host_core::{HostError, RemoteTextHost, TextOutcome};
use anyremote_session::{CleanupResult, TextCommand};
use anyremote_text::Operation;

/// macOS text host adapter.
///
/// macOS does not expose a Windows TSF-equivalent in-process TIP for arbitrary
/// applications without accessibility/input-method bundle installation, so this
/// host advertises `supports_inline_composition() == false` and injects committed
/// Unicode text (`Operation::Insert` / `Operation::Commit`) directly through
/// CoreGraphics `CGEventKeyboardSetUnicodeString`.
#[derive(Default)]
pub struct MacRemoteTextHost {
    injector: MacInputInjector,
}

impl MacRemoteTextHost {
    pub fn new() -> Self {
        Self::default()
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
            TextCommand::Apply {
                operation: Operation::Insert { text, .. } | Operation::Commit { text, .. },
                ..
            } => {
                self.injector.inject_unicode_utf16(text)?;
                Ok(TextOutcome::Applied)
            }
            _ => Ok(TextOutcome::Rejected {
                reason: "macOS host does not support inline TSF composition".into(),
            }),
        }
    }
}
