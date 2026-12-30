//! Object-safe cold-path backends and optional desktop shell extension traits.
//!
//! Unlike the graphics pipeline, these subsystems are decoupled from `Frame` and
//! `SurfaceId` and assembled dynamically via [`ClientServices`], allowing
//! headless clients, unit tests, and non-Windows platforms to supply only the
//! capabilities they support.

use super::PlatformError;
use anyremote_session::{
    SystemNotification,
    clipboard_sync::{ClipboardFormat, ClipboardOffer},
};
use bytes::Bytes;
use std::sync::Arc;

/// Fixed-format audio playback backend (`48 kHz / stereo / S16LE`).
pub trait AudioOutputBackend: Send + 'static {
    /// Non-blocking PCM write into a bounded ring buffer; drops stale audio rather
    /// than blocking network or decode threads.
    fn write_pcm(&mut self, interleaved_s16: &[i16]) -> Result<(), PlatformError>;
    fn set_muted(&mut self, muted: bool);
}

/// Local audio input device metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Zero-allocation capture callback sink invoked on the platform audio input thread.
pub trait PcmCaptureSink: Send + 'static {
    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16]);
    fn on_device_error(&mut self, err: PlatformError);
}

/// Demand-driven microphone capture backend (`48 kHz / stereo / S16LE`).
pub trait AudioInputBackend: Send + 'static {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, PlatformError>;
    fn start_capture(
        &mut self,
        device_id: Option<&str>,
        sink: Box<dyn PcmCaptureSink>,
    ) -> Result<(), PlatformError>;
    fn stop_capture(&mut self);
}

/// Chunked streaming reader for large clipboard virtual files (up to 16 GiB).
pub trait ClipboardChunkReader: Send {
    /// Reads the next chunk into `buf`; returns `Ok(0)` at EOF.
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, PlatformError>;
}

/// Bidirectional lazy clipboard backend corresponding to the `ARC1` wire protocol.
pub trait ClipboardBackend: Send + 'static {
    /// Announces remote clipboard formats/files via OS delayed rendering without
    /// fetching payload bytes until a local paste occurs.
    fn publish_remote_offer(&mut self, offer: ClipboardOffer) -> Result<(), PlatformError>;

    /// Reads a bounded non-file format on demand when the remote peer pastes.
    fn read_local_format(&self, format: ClipboardFormat) -> Result<Bytes, PlatformError>;

    /// Opens a streaming reader for a locally offered virtual file on demand.
    fn open_local_virtual_file(
        &self,
        rel_path: &str,
    ) -> Result<Box<dyn ClipboardChunkReader>, PlatformError>;
}

/// Dedicated virtual desktop / Space management for full-desktop mode.
pub trait VirtualDesktopExt: Send {
    fn enter_dedicated_space(&mut self, remote_id: &str) -> Result<u64, PlatformError>;
    fn leave_dedicated_space(&mut self, space_token: u64) -> Result<(), PlatformError>;
}

/// Remote media playback metadata mirrored to native shell controls (SMTC / Now Playing / MPRIS).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaPlaybackState {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

/// Optional OS taskbar / Dock grouping, badges, notifications, and media controls.
pub trait ShellIntegrationExt {
    fn set_surface_identity(
        &mut self,
        surface_id: u64,
        app_group_id: Option<&str>,
        icon_png: Option<&[u8]>,
    );
    fn request_attention(&mut self, surface_id: u64);
    fn post_notification(&mut self, notification: &SystemNotification);
    fn remove_notification(&mut self, notification_id: u32);
    fn sync_media_controls(&mut self, state: &MediaPlaybackState);
}

/// Optional global launcher hotkey service.
pub trait GlobalHotkeyExt {
    fn register_launcher_hotkey(&mut self, shortcut: &str) -> Result<(), PlatformError>;
    fn unregister_launcher_hotkey(&mut self);
}

/// Optional WebAuthn / Passkey virtual channel bridge (e.g. Windows MS-RDPEWA).
pub trait PasskeyBridgeExt: Send + Sync {
    fn handle_stream(&self, stream: anyremote_session::passkey::Stream);
}

/// Pluggable container for cold-path backends and optional desktop shell extensions.
#[derive(Default)]
pub struct ClientServices {
    pub audio_out: Option<Box<dyn AudioOutputBackend>>,
    pub audio_in: Option<Box<dyn AudioInputBackend>>,
    pub clipboard: Option<Box<dyn ClipboardBackend>>,
    pub virtual_desktop: Option<Box<dyn VirtualDesktopExt>>,
    pub shell: Option<Box<dyn ShellIntegrationExt>>,
    pub hotkey: Option<Box<dyn GlobalHotkeyExt>>,
    pub passkey: Option<Arc<dyn PasskeyBridgeExt>>,
}
