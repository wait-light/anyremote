//! macOS client platform adapter implementing [`anyremote_client_core::platform`].

#[cfg(target_os = "macos")]
pub mod appkit;
pub mod geometry;
pub mod graphics;
pub mod ime;
pub mod input;
pub mod keymap;
#[cfg(target_os = "macos")]
pub mod metal;
pub mod nal;
#[cfg(target_os = "macos")]
pub mod videotoolbox;
pub mod window;

#[cfg(target_os = "macos")]
pub use appkit::AppKitWindow;
pub use geometry::{
    AppKitRectPt, appkit_screen_pt_to_virtual_px, surface_px_to_appkit_view_pt,
    virtual_px_to_appkit_screen_pt,
};
pub use graphics::{
    MacFrame, MacGraphicsContext, MacGraphicsPipeline, MacVideoDecoder, MacVideoPresenter,
};
pub use ime::{MacImeBridge, MacImeContext};
pub use input::MacInputAdapter;
pub use keymap::{
    ModifierPolicy, hid_to_macos_keycode, macos_keycode_to_hid, macos_keycode_to_win32,
};
#[cfg(target_os = "macos")]
pub use metal::{MetalLayerSurface, MetalRenderer};
#[cfg(target_os = "macos")]
pub use videotoolbox::{CvPixelBuffer, VtH264Decoder};
pub use window::{MacEventLoopWaker, MacSurfaceId, MacWindowHost};

use anyremote_session::{PeerCapabilities, PeerOs};

/// Returns the baseline protocol capability set advertised by a macOS client.
pub const fn macos_client_capabilities() -> PeerCapabilities {
    PeerCapabilities {
        os: PeerOs::MacOs,
        hid_physical_keys: true,
        precise_scroll: true,
        inline_ime_composition: true,
        clipboard_virtual_files: true,
        passkey_ms_rdpewa: false,
        secure_desktop_events: true,
        per_app_audio: true,
    }
}
