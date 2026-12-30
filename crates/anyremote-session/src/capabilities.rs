//! Cross-platform peer OS identity and capability negotiation.
//!
//! Capabilities allow Windows, macOS, Linux, and future peers to negotiate
//! platform-specific features (HID physical keys, precise scroll, inline IME,
//! virtual clipboard files, MS-RDPEWA Passkey, secure desktop events) without
//! breaking wire compatibility with existing v4 Windows peers.

use crate::protocol::ServerEvent;
use serde::{Deserialize, Serialize};

fn is_false(value: &bool) -> bool {
    !value
}

/// Operating system family reported by a session peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerOs {
    Windows,
    MacOs,
    Linux,
    Android,
    #[default]
    Unknown,
}

impl PeerOs {
    /// Returns the compile-time operating system family of the local binary.
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "android")]
        {
            Self::Android
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "android"
        )))]
        {
            Self::Unknown
        }
    }
}

/// Explicit feature capability flags negotiated between client and host peers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCapabilities {
    #[serde(default)]
    pub os: PeerOs,
    /// Supports platform-neutral USB HID Page `0x07` physical key identities.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hid_physical_keys: bool,
    /// Supports pixel-precise trackpad scrolling with gesture phases.
    #[serde(default, skip_serializing_if = "is_false")]
    pub precise_scroll: bool,
    /// Supports UTF-16 inline preedit composition (`anyremote-text`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub inline_ime_composition: bool,
    /// Supports lazy virtual-file clipboard streaming (`ARC1`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub clipboard_virtual_files: bool,
    /// Supports raw Windows `WebAuthN_Channel` (MS-RDPEWA) passkey tunneling (`ARPK`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub passkey_ms_rdpewa: bool,
    /// Reports OS secure-desktop transitions (e.g. Windows UAC / Winlogon).
    #[serde(default, skip_serializing_if = "is_false")]
    pub secure_desktop_events: bool,
    /// Supports per-application / per-process isolated audio streams.
    #[serde(default, skip_serializing_if = "is_false")]
    pub per_app_audio: bool,
}

impl PeerCapabilities {
    /// Computes the mutually supported capability intersection between two peers,
    /// retaining `remote.os` as the peer's OS identity.
    pub const fn intersect(self, remote: Self) -> Self {
        Self {
            os: remote.os,
            hid_physical_keys: self.hid_physical_keys && remote.hid_physical_keys,
            precise_scroll: self.precise_scroll && remote.precise_scroll,
            inline_ime_composition: self.inline_ime_composition && remote.inline_ime_composition,
            clipboard_virtual_files: self.clipboard_virtual_files && remote.clipboard_virtual_files,
            passkey_ms_rdpewa: self.passkey_ms_rdpewa && remote.passkey_ms_rdpewa,
            secure_desktop_events: self.secure_desktop_events && remote.secure_desktop_events,
            per_app_audio: self.per_app_audio && remote.per_app_audio,
        }
    }

    /// Derives baseline host capabilities from a v4 [`ServerEvent::Welcome`] handshake.
    pub fn from_welcome(event: &ServerEvent) -> Option<Self> {
        let ServerEvent::Welcome {
            app_audio,
            clipboard_sync,
            desktop_text,
            ..
        } = event
        else {
            return None;
        };
        Some(Self {
            os: PeerOs::Windows,
            hid_physical_keys: false,
            precise_scroll: false,
            inline_ime_composition: *desktop_text,
            clipboard_virtual_files: *clipboard_sync,
            passkey_ms_rdpewa: true,
            secure_desktop_events: true,
            per_app_audio: *app_audio,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_json_deserializes_with_safe_defaults() {
        let caps: PeerCapabilities = serde_json::from_str("{}").unwrap();
        assert_eq!(caps.os, PeerOs::Unknown);
        assert!(!caps.hid_physical_keys);
        assert!(!caps.passkey_ms_rdpewa);
    }

    #[test]
    fn capability_intersection_disables_one_sided_windows_features_for_macos_clients() {
        let mac_client = PeerCapabilities {
            os: PeerOs::MacOs,
            hid_physical_keys: true,
            precise_scroll: true,
            inline_ime_composition: true,
            clipboard_virtual_files: true,
            passkey_ms_rdpewa: false,
            secure_desktop_events: true,
            per_app_audio: true,
        };
        let win_host = PeerCapabilities {
            os: PeerOs::Windows,
            hid_physical_keys: true,
            precise_scroll: false,
            inline_ime_composition: true,
            clipboard_virtual_files: true,
            passkey_ms_rdpewa: true,
            secure_desktop_events: true,
            per_app_audio: true,
        };
        let active = mac_client.intersect(win_host);
        assert_eq!(active.os, PeerOs::Windows);
        assert!(active.hid_physical_keys);
        assert!(!active.precise_scroll);
        assert!(active.inline_ime_composition);
        assert!(active.clipboard_virtual_files);
        assert!(!active.passkey_ms_rdpewa);
        assert!(active.per_app_audio);
    }
}
