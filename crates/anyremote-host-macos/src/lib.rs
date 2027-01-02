//! macOS host (controlled-side) backend implementing `anyremote-host-core`.

pub mod audio;
pub mod authority;
pub mod clipboard;
pub mod hid_broker;
pub mod input;
pub mod launchers;
pub mod media;
pub mod observer;
pub mod runtime;
#[cfg(target_os = "macos")]
pub mod sck;
pub mod system_events;
pub mod text;

pub use audio::{MacAudioCaptureBackend, MacAudioPacketizer};
pub use authority::MacSessionAuthority;
pub use clipboard::{ClipboardSyncState, HostPasteboard, MacHostClipboard};
pub use hid_broker::{
    DEFAULT_HID_BROKER_SOCKET, HID_BROKER_SOCKET_ENV, HidBrokerClient, HidBrokerCommand,
    HidBrokerReply, HidMouseButton,
};
pub use input::{MacInputInjector, hid_to_macos_vk};
pub use media::MacHostMediaPipeline;
pub use observer::{MacDesktopObserver, MacDisplayHandle, MacWindowHandle};
pub use runtime::{ConnectedClientInfo, MacHostServer};
#[cfg(target_os = "macos")]
pub use sck::{RetainedPixelBuffer, SckCaptureStream, SckTarget};
pub use text::MacRemoteTextHost;

use anyremote_session::{PeerCapabilities, PeerOs};

/// Returns the baseline protocol capability set advertised by a macOS host.
pub const fn macos_host_capabilities() -> PeerCapabilities {
    PeerCapabilities {
        os: PeerOs::MacOs,
        hid_physical_keys: true,
        precise_scroll: true,
        inline_ime_composition: false,
        clipboard_virtual_files: true,
        passkey_ms_rdpewa: false,
        secure_desktop_events: false,
        per_app_audio: true,
    }
}
