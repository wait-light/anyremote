//! Host-side remote text / IME injection traits.

use crate::HostError;
use anyremote_session::{CleanupResult, TextCommand};
use std::hash::Hash;

/// Outcome of applying a remote text or composition command on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextOutcome {
    Applied,
    Cleaned(CleanupResult),
    Rejected { reason: String },
}

/// Host text injection adapter bridging `anyremote-text` UTF-16 transactions to
/// native OS editors (Windows TSF TIP, macOS AXUIElement/input bridge, Linux IBus/Wayland).
pub trait RemoteTextHost {
    type WindowHandle: Copy + Eq + Hash;

    /// Returns whether the host supports true inline UTF-16 preedit composition.
    fn supports_inline_composition(&self) -> bool;

    fn apply_text_command(
        &mut self,
        target: Self::WindowHandle,
        cmd: &TextCommand,
    ) -> Result<TextOutcome, HostError>;
}
