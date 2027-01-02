//! macOS client platform adapter implementing [`anyremote_client_core::platform`].

#[cfg(target_os = "macos")]
pub mod appkit;
#[cfg(target_os = "macos")]
pub mod appkit_view;
#[cfg(target_os = "macos")]
pub mod audio;
#[cfg(target_os = "macos")]
pub mod clipboard;
pub mod geometry;
pub mod graphics;
pub mod ime;
pub mod input;
pub mod keymap;
#[cfg(target_os = "macos")]
pub mod metal;
pub mod nal;
#[cfg(target_os = "macos")]
pub mod runtime;
#[cfg(target_os = "macos")]
pub mod system_events;
#[cfg(target_os = "macos")]
pub mod videotoolbox;
pub mod window;

#[cfg(target_os = "macos")]
pub use appkit::AppKitWindow;
#[cfg(target_os = "macos")]
pub use appkit_view::{MacEventQueue, MacViewEvent};
#[cfg(target_os = "macos")]
pub use audio::{
    AudioPlaybackSink, AudioReorder, AudioStreamDecoder, MacAudioInput, MacAudioOutput,
    MacAudioReceiver, MacAudioRoutes, MacOpusDecoder, MacOpusEncoder,
};
#[cfg(target_os = "macos")]
pub use clipboard::MacClipboardBackend;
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
pub use runtime::{
    MacClientConfig, MacDecodedFrame, MacEmbeddedClient, MacEmbeddedDirectory, MacEmbeddedEvent,
    play_audio_packet,
};
#[cfg(target_os = "macos")]
pub use videotoolbox::{CvPixelBuffer, VtH264Decoder, VtHevcDecoder};
pub use window::{
    MacEventLoopWaker, MacSurfaceId, MacVirtualDesktopExt, MacWindowHost,
    session_cursor_to_platform,
};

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

/// Assembles the default macOS cold-path [`anyremote_client_core::platform::ClientServices`]
/// (CoreAudio playback/input + `NSPasteboard` clipboard).
#[cfg(target_os = "macos")]
pub fn macos_client_services() -> anyremote_client_core::platform::ClientServices {
    anyremote_client_core::platform::ClientServices {
        audio_out: MacAudioOutput::new()
            .ok()
            .map(|b| Box::new(b) as Box<dyn anyremote_client_core::platform::AudioOutputBackend>),
        audio_in: Some(Box::new(MacAudioInput::new())),
        clipboard: Some(Box::new(MacClipboardBackend::new())),
        virtual_desktop: Some(Box::new(MacVirtualDesktopExt::new())),
        ..Default::default()
    }
}
