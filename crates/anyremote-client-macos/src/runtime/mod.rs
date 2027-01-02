//! Complete macOS embedded client runtime connecting `anyremote-client-core::ClientCore`,
//! `anyremote-session` QUIC mTLS channels, VideoToolbox decoding, Metal rendering, and
//! CoreAudio playback into an embeddable handle for Tauri (`apps/desktop`) or native CLI tools.

#![cfg(target_os = "macos")]

use crate::{
    appkit_view::MacViewEvent,
    audio::{MacAudioInput, MacAudioOutput, MacAudioReceiver, MacOpusEncoder},
    clipboard::MacClipboardBackend,
    graphics::MacFrame,
    keymap::ModifierPolicy,
    system_events::MacClientSystemMonitor,
};
use anyhow::{Context, Result};
use anyremote_client_core::{
    attachment_switch::SelectionTarget,
    core::{ClientCore, ViewAction},
    input_bridge::ClientInputBridge,
    platform::{AudioInputBackend, ClipboardBackend, PcmCaptureSink, SurfaceRectPx},
};
use anyremote_session::{
    AppInfo, Attachment, Command, ControlRequest, DisplayInfo, Identity, InputRequest,
    LauncherInfo, MediaPacket, RequestId, ServerEvent, WindowInfo,
    audio::{AudioPacket, AudioProfile, SESSION_AUDIO_ATTACHMENT},
    clipboard_sync::ClipboardOffer,
    connect,
    media::VideoHeader,
    read_message, write_message,
};
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// Configuration for spawning a [`MacEmbeddedClient`].
#[derive(Clone, Debug)]
pub struct MacClientConfig {
    pub address: SocketAddr,
    pub identity_path: PathBuf,
    pub device_name: Option<String>,
    pub modifier_policy: ModifierPolicy,
    pub auto_reconnect: bool,
    pub microphone_device_id: Option<String>,
}

/// Exponential backoff schedule for automatic client reconnection after
/// unexpected network drops or host restarts (capped at 30 seconds).
pub fn reconnect_backoff_delay(attempt: u32) -> Duration {
    const SCHEDULE_SECS: [u64; 6] = [1, 2, 4, 8, 15, 30];
    let idx = (attempt as usize).min(SCHEDULE_SECS.len() - 1);
    Duration::from_secs(SCHEDULE_SECS[idx])
}

/// Snapshot of the remote host directory and session state mirrored to the Tauri UI.
#[derive(Clone, Debug, Default)]
pub struct MacEmbeddedDirectory {
    pub connected: bool,
    pub remote_allowed: bool,
    pub session_id: Option<u64>,
    pub connection_id: Option<u64>,
    pub host_protocol_version: Option<u32>,
    pub host_version: Option<String>,
    pub host_build: Option<String>,
    pub apps: Vec<AppInfo>,
    pub windows: Vec<WindowInfo>,
    pub displays: Vec<DisplayInfo>,
    pub launchers: Vec<LauncherInfo>,
    pub launcher_icons: bool,
    pub app_search: bool,
    pub session_audio_supported: bool,
    pub session_audio_allowed: bool,
    pub session_mic_supported: bool,
    pub session_mic_demanded: bool,
    pub session_mic_capturing: bool,
    pub attachments: Vec<Attachment>,
    pub mapped_window: Option<u64>,
    pub mapped_display: Option<u64>,
}

impl MacEmbeddedDirectory {
    pub fn from_core(core: &ClientCore) -> Self {
        let mut attachments: Vec<Attachment> = core.retained.values().cloned().collect();
        if let Some(active) = &core.attachment
            && !attachments.iter().any(|a| a.id == active.id)
        {
            attachments.push(active.clone());
        }
        Self {
            connected: core.connected(),
            remote_allowed: core.remote_allowed(),
            session_id: core.session,
            connection_id: core.connection_id,
            host_protocol_version: core.host_protocol_version,
            host_version: core.host_version.clone(),
            host_build: core.host_build.clone(),
            apps: core.apps.clone(),
            windows: core.windows.clone(),
            displays: core.displays.clone(),
            launchers: core.launchers.clone(),
            launcher_icons: core.launcher_icons,
            app_search: core.app_search,
            session_audio_supported: false,
            session_audio_allowed: true,
            session_mic_supported: false,
            session_mic_demanded: false,
            session_mic_capturing: false,
            attachments,
            mapped_window: core.attachment.as_ref().and_then(|a| a.target.window_id()),
            mapped_display: core.attachment.as_ref().and_then(|a| match a.target {
                anyremote_session::ViewTarget::Desktop { display_id } => Some(display_id),
                _ => None,
            }),
        }
    }
}

/// Decoded video frame paired with its wire `VideoHeader` for main-thread Metal presentation.
#[derive(Debug)]
pub struct MacDecodedFrame {
    pub header: VideoHeader,
    pub frame: MacFrame,
}

/// Events emitted by [`MacEmbeddedClient`] to its host shell (e.g. Tauri desktop backend).
#[derive(Debug)]
pub enum MacEmbeddedEvent {
    Directory(Box<MacEmbeddedDirectory>),
    DecodedFrame(Box<MacDecodedFrame>),
    AttachmentClosed(u64),
    FocusAttachment(u64),
    ClipboardOffer(ClipboardOffer),
    CursorChanged(anyremote_session::CursorShape),
    DragFeedback {
        attachment: u64,
        visible: bool,
    },
    ImeContextChanged {
        attachment: u64,
        active: bool,
        caret_in_surface: Option<SurfaceRectPx>,
    },
    DisplayChanged,
    Disconnected(String),
}

enum RuntimeIntent {
    Connect,
    Disconnect,
    OpenWindow(u64),
    OpenDisplay(u64),
    CloseDisplay(u64),
    UnmapWindow(u64),
    DetachAttachment(u64),
    Launch {
        launcher_id: String,
    },
    CloseApp {
        app_id: u64,
    },
    CloseWindow {
        window_id: u64,
    },
    RequestWindowClose {
        attachment: u64,
    },
    SetWindowMode {
        attachment: u64,
        action: anyremote_session::WindowModeAction,
    },
    ReadWindowAsset {
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
        reply: tokio::sync::oneshot::Sender<Result<anyremote_session::WindowAsset>>,
    },
    ReadLauncherIcon {
        launcher_id: String,
        reply: tokio::sync::oneshot::Sender<Result<Option<anyremote_session::WindowBitmap>>>,
    },
    SearchApplications {
        query: String,
        reply: tokio::sync::oneshot::Sender<Result<(Vec<LauncherInfo>, bool)>>,
    },
    ViewEvent {
        attachment: Option<u64>,
        event: MacViewEvent,
    },
    PublishClipboard(ClipboardOffer),
    SendFiles(Vec<std::path::PathBuf>),
    SetSessionAudio(bool),
    SetMicrophone(bool),
    SetMicrophoneDevice(Option<String>),
    SetSystemKeyGrab(bool),
    Shutdown,
}

const INTENT_CHANNEL_CAPACITY: usize = 512;
const INTENT_POINTER_MOVE_HEADROOM: usize = 64;

/// Thread-safe handle to a running macOS client runtime (QUIC + ClientCore +
/// VideoToolbox decode worker + CoreAudio output).
pub struct MacEmbeddedClient {
    tx: Option<mpsc::Sender<RuntimeIntent>>,
    directory: Arc<Mutex<MacEmbeddedDirectory>>,
    alive: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MacEmbeddedClient {
    /// Spawns the macOS client runtime on dedicated background threads.
    pub fn spawn(
        config: MacClientConfig,
        on_event: impl Fn(MacEmbeddedEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel(INTENT_CHANNEL_CAPACITY);
        let directory = Arc::new(Mutex::new(MacEmbeddedDirectory::default()));
        let alive = Arc::new(AtomicBool::new(true));

        let dir_clone = directory.clone();
        let alive_clone = alive.clone();
        let on_event = Arc::new(on_event);

        let worker = thread::Builder::new()
            .name("anyremote-macos-client".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        on_event(MacEmbeddedEvent::Disconnected(format!(
                            "failed to start Tokio runtime: {err}"
                        )));
                        alive_clone.store(false, Ordering::Release);
                        return;
                    }
                };
                rt.block_on(run_client_loop(
                    config,
                    rx,
                    dir_clone,
                    alive_clone.clone(),
                    on_event,
                ));
                alive_clone.store(false, Ordering::Release);
            })
            .context("spawn macOS client runtime thread")?;

        Ok(Self {
            tx: Some(tx),
            directory,
            alive,
            worker: Some(worker),
        })
    }

    pub fn connect(&self) -> Result<()> {
        self.send(RuntimeIntent::Connect)
    }

    pub fn disconnect(&self) -> Result<()> {
        self.send(RuntimeIntent::Disconnect)
    }

    pub fn open_window(&self, window_id: u64) -> Result<()> {
        self.send(RuntimeIntent::OpenWindow(window_id))
    }

    pub fn open_display(&self, display_id: u64) -> Result<()> {
        self.send(RuntimeIntent::OpenDisplay(display_id))
    }

    pub fn close_display(&self, display_id: u64) -> Result<()> {
        self.send(RuntimeIntent::CloseDisplay(display_id))
    }

    pub fn unmap_window(&self, window_id: u64) -> Result<()> {
        self.send(RuntimeIntent::UnmapWindow(window_id))
    }

    pub fn detach_attachment(&self, attachment: u64) -> Result<()> {
        self.send(RuntimeIntent::DetachAttachment(attachment))
    }

    pub fn launch(&self, launcher_id: String) -> Result<()> {
        self.send(RuntimeIntent::Launch { launcher_id })
    }

    pub fn close_app(&self, app_id: u64) -> Result<()> {
        self.send(RuntimeIntent::CloseApp { app_id })
    }

    pub fn close_window(&self, window_id: u64) -> Result<()> {
        self.send(RuntimeIntent::CloseWindow { window_id })
    }

    pub fn request_window_close(&self, attachment: u64) -> Result<()> {
        self.send(RuntimeIntent::RequestWindowClose { attachment })
    }

    pub fn set_window_mode(
        &self,
        attachment: u64,
        action: anyremote_session::WindowModeAction,
    ) -> Result<()> {
        self.send(RuntimeIntent::SetWindowMode { attachment, action })
    }

    pub async fn read_window_asset(
        &self,
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
    ) -> Result<anyremote_session::WindowAsset> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(RuntimeIntent::ReadWindowAsset {
            window_id,
            kind,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(8), rx)
            .await
            .map_err(|_| anyhow::anyhow!("read_window_asset timed out"))?
            .map_err(|_| anyhow::anyhow!("client runtime closed"))?
    }

    pub async fn read_launcher_icon(
        &self,
        launcher_id: String,
    ) -> Result<Option<anyremote_session::WindowBitmap>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(RuntimeIntent::ReadLauncherIcon {
            launcher_id,
            reply: tx,
        })?;
        tokio::time::timeout(Duration::from_secs(8), rx)
            .await
            .map_err(|_| anyhow::anyhow!("read_launcher_icon timed out"))?
            .map_err(|_| anyhow::anyhow!("client runtime closed"))?
    }

    pub async fn search_applications(&self, query: String) -> Result<(Vec<LauncherInfo>, bool)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(RuntimeIntent::SearchApplications { query, reply: tx })?;
        tokio::time::timeout(Duration::from_secs(8), rx)
            .await
            .map_err(|_| anyhow::anyhow!("search_applications timed out"))?
            .map_err(|_| anyhow::anyhow!("client runtime closed"))?
    }

    /// Offers local filesystem paths (e.g. from Finder drag-and-drop) to the remote
    /// host over the `ARC1` clipboard file-streaming channel.
    pub fn send_dropped_files(&self, paths: Vec<std::path::PathBuf>) -> Result<()> {
        self.send(RuntimeIntent::SendFiles(paths))
    }

    /// Forwards a native AppKit view event (keyboard, pointer, precision scroll, IME)
    /// into the client state machine and QUIC input channel.
    pub fn send_view_event(&self, event: MacViewEvent) -> Result<()> {
        if matches!(event, MacViewEvent::PointerMove { .. })
            && self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.capacity() <= INTENT_POINTER_MOVE_HEADROOM)
        {
            return Ok(());
        }
        self.send(RuntimeIntent::ViewEvent {
            attachment: None,
            event,
        })
    }

    /// Forwards a native AppKit view event explicitly scoped to its owning
    /// remote attachment ID so stale surfaces or background windows never
    /// corrupt the currently active view's input or viewport state.
    pub fn send_attachment_view_event(&self, attachment: u64, event: MacViewEvent) -> Result<()> {
        if matches!(event, MacViewEvent::PointerMove { .. })
            && self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.capacity() <= INTENT_POINTER_MOVE_HEADROOM)
        {
            return Ok(());
        }
        self.send(RuntimeIntent::ViewEvent {
            attachment: Some(attachment),
            event,
        })
    }

    /// Publishes an inbound remote clipboard offer to the macOS `NSPasteboard` backend.
    pub fn publish_clipboard_offer(&self, offer: ClipboardOffer) -> Result<()> {
        self.send(RuntimeIntent::PublishClipboard(offer))
    }

    /// Enables or disables session-wide remote audio playback.
    pub fn set_session_audio(&self, enabled: bool) -> Result<()> {
        self.send(RuntimeIntent::SetSessionAudio(enabled))
    }

    /// Enables or disables session-scoped macOS microphone uplink (`Opus10`).
    pub fn set_microphone(&self, enabled: bool) -> Result<()> {
        self.send(RuntimeIntent::SetMicrophone(enabled))
    }

    /// Selects a specific CoreAudio microphone device UID (or `None` for system default).
    pub fn set_microphone_device(&self, device_id: Option<String>) -> Result<()> {
        self.send(RuntimeIntent::SetMicrophoneDevice(device_id))
    }

    /// Enables or disables `CGEventTap` system-shortcut grabbing (for focused full-desktop views).
    pub fn set_system_key_grab(&self, enabled: bool) -> Result<()> {
        self.send(RuntimeIntent::SetSystemKeyGrab(enabled))
    }

    pub fn snapshot(&self) -> MacEmbeddedDirectory {
        self.directory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn send(&self, intent: RuntimeIntent) -> Result<()> {
        let Some(tx) = self.tx.as_ref() else {
            anyhow::bail!("macOS client runtime has stopped");
        };
        tx.try_send(intent).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => {
                anyhow::anyhow!("macOS client runtime intent queue full")
            }
            mpsc::error::TrySendError::Closed(_) => {
                anyhow::anyhow!("macOS client runtime has stopped")
            }
        })
    }
}

impl Drop for MacEmbeddedClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(RuntimeIntent::Shutdown);
            drop(tx);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn load_identity(path: &PathBuf) -> Result<Identity> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read identity file {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse identity file {}", path.display()))
}

mod decode;
mod input_translate;
mod streams;
#[cfg(test)]
mod tests;

pub use decode::play_audio_packet;
use decode::{DecodeSignal, VideoIngress, spawn_decode_worker};
use input_translate::{drain_core_effects, translate_view_event};
use streams::spawn_client_server_stream_task;

struct MicOpusSink {
    encoder: MacOpusEncoder,
    tx: mpsc::Sender<AudioPacket>,
}

impl PcmCaptureSink for MicOpusSink {
    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16]) {
        if let Ok(pkts) = self.encoder.push_pcm_48k_stereo(interleaved_s16) {
            for pkt in pkts {
                let _ = self.tx.try_send(pkt);
            }
        }
    }

    fn on_device_error(&mut self, _err: anyremote_client_core::platform::PlatformError) {}
}

async fn run_client_loop(
    config: MacClientConfig,
    mut intents: mpsc::Receiver<RuntimeIntent>,
    directory: Arc<Mutex<MacEmbeddedDirectory>>,
    alive: Arc<AtomicBool>,
    on_event: Arc<dyn Fn(MacEmbeddedEvent) + Send + Sync>,
) {
    let mut core = ClientCore::new(None);
    core.local_hevc_decoder = true;
    if let Some(name) = config.device_name.clone() {
        core.set_client_device_name(Some(name));
    }

    let (video_tx, video_rx) = mpsc::channel::<VideoIngress>(6);
    let (decode_signal_tx, mut decode_signal_rx) = mpsc::channel::<DecodeSignal>(32);
    let _decode_worker = spawn_decode_worker(video_rx, decode_signal_tx.clone(), on_event.clone());
    let mut input_bridge = ClientInputBridge::new();
    let mut active_mic_tx: Option<mpsc::Sender<AudioPacket>> = None;
    let mut mic_input = MacAudioInput::new();
    let mut mic_device_id = config.microphone_device_id.clone();
    let mut active_mic_profile = AudioProfile::Opus10;
    let audio_receiver = Arc::new(MacAudioReceiver::new(MacAudioOutput::new().ok()));
    let clipboard = Arc::new(Mutex::new(MacClipboardBackend::new()));
    let clipboard_enabled = Arc::new(AtomicBool::new(false));
    let mut server_clipboard_sync = false;
    let mut local_input = crate::input::MacInputAdapter::new(config.modifier_policy);
    let (grab_key_tx, mut grab_key_rx) = mpsc::channel::<(u16, bool)>(64);
    local_input.set_grab_key_listener(move |keycode, down| {
        let _ = grab_key_tx.try_send((keycode, down));
    });
    let sys_monitor = MacClientSystemMonitor::start();
    let mut want_connected = false;
    let mut reconnect_attempt = 0u32;
    let mut reconnect_at: Option<tokio::time::Instant> = None;
    let mut last_ime_ctx: Option<(u64, bool, Option<SurfaceRectPx>)> = None;

    let (server_ev_tx, mut server_ev_rx) = mpsc::channel::<ServerEvent>(128);
    let (connected_tx, mut connected_rx) = mpsc::channel::<()>(4);
    let (disconnect_tx, mut disconnect_rx) = mpsc::channel::<String>(4);

    let mut active_ctrl_tx: Option<mpsc::Sender<ControlRequest>> = None;
    let mut active_input_tx: Option<mpsc::Sender<InputRequest>> = None;
    let mut active_conn_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut pending_assets: std::collections::HashMap<
        u64,
        tokio::sync::oneshot::Sender<Result<anyremote_session::WindowAsset>>,
    > = std::collections::HashMap::new();
    let mut pending_launcher_icons: std::collections::HashMap<
        u64,
        tokio::sync::oneshot::Sender<Result<Option<anyremote_session::WindowBitmap>>>,
    > = std::collections::HashMap::new();
    type PendingSearchReply = tokio::sync::oneshot::Sender<Result<(Vec<LauncherInfo>, bool)>>;
    let mut pending_searches: std::collections::HashMap<u64, PendingSearchReply> =
        std::collections::HashMap::new();
    let mut window_mode_gen = 1u64;
    let mut session_audio_supported = false;
    let mut session_audio_opus10 = false;
    let mut session_audio_allowed = true;
    let mut session_audio_generation: Option<u64> = None;
    let mut session_audio_start_req: Option<u64> = None;
    let mut session_audio_retry_on_ready = false;
    let mut session_audio_retry_attempts = 0u8;
    let mut session_mic_supported = false;
    let mut session_mic_allowed = false;
    let mut session_mic_demanded = false;
    let mut session_mic_capturing = false;
    let mut session_mic_generation: Option<u64> = None;
    let mut session_mic_start_req: Option<u64> = None;
    // Deferred view switch target when an intermediate detach (e.g. closing
    // multiple APP windows before entering Desktop mode) is still in flight.
    #[derive(Clone, Copy, Debug)]
    enum PendingTarget {
        Window(u64),
        Display(u64),
    }
    let mut pending_target: Option<PendingTarget> = None;
    // Trailing-edge debounce for live Window `SetWindowViewport` resizes so
    // dragging a macOS window corner repaints Metal locally at 60fps without
    // flooding the Windows host with dozens of intermediate resize requests.
    const WINDOW_RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);
    let mut deferred_window_resize: Option<(Option<u64>, MacViewEvent, tokio::time::Instant)> =
        None;
    let mut pending_focus_attachment: Option<u64> = None;
    // Keep out-of-band request IDs disjoint from `ClientCore`'s internal low
    // request IDs (1, 2, 3...) used for `ListWindows`, `ListDisplays`, `ListApps`, etc.
    let mut next_req_id = 1_000_000u64;

    let active_attachment_ids = |core: &ClientCore| -> std::collections::BTreeSet<u64> {
        let mut ids: std::collections::BTreeSet<u64> = core.retained.keys().copied().collect();
        if let Some(active) = &core.attachment {
            ids.insert(active.id);
        }
        ids
    };

    let has_desktop_attachment = |core: &ClientCore| -> bool {
        core.is_desktop()
            || core
                .retained
                .values()
                .any(|a| matches!(a.target, anyremote_session::ViewTarget::Desktop { .. }))
    };

    let apply_open_window = |core: &mut ClientCore,
                             next_req_id: &mut u64,
                             pending_target: &mut Option<PendingTarget>,
                             window_id: u64,
                             now: Instant| {
        if let Some(existing) = core
            .retained
            .values()
            .find(|a| a.target.window_id() == Some(window_id))
            .or_else(|| {
                core.attachment
                    .as_ref()
                    .filter(|a| a.target.window_id() == Some(window_id))
            })
            .map(|a| a.id)
        {
            if core.attachment.as_ref().map(|a| a.id) != Some(existing)
                && !core.view_transition()
                && !core.switching.busy()
            {
                let _ = core.request_native_view(ViewAction::Select(existing), now);
            }
            on_event(MacEmbeddedEvent::FocusAttachment(existing));
            *pending_target = None;
            return;
        }
        if core.view_transition() || core.switching.busy() {
            *pending_target = Some(PendingTarget::Window(window_id));
            return;
        }
        if has_desktop_attachment(core) {
            // Leaving Desktop mode requires single-view `select_target`, which
            // automatically detaches the active desktop before attaching the window.
            let id = *next_req_id;
            *next_req_id += 1;
            if let Err(err) = core.select_target(id, Some(SelectionTarget::Window(window_id)), now)
            {
                eprintln!(
                    "[anyremote-client-macos] switch desktop -> window({window_id}) failed: {err:#}"
                );
            }
        } else if let Err(err) = core.request_native_view(ViewAction::OpenWindow(window_id), now) {
            eprintln!("[anyremote-client-macos] open window({window_id}) failed: {err:#}");
        }
        *pending_target = None;
    };

    let apply_open_display = |core: &mut ClientCore,
                              next_req_id: &mut u64,
                              pending_target: &mut Option<PendingTarget>,
                              display_id: u64,
                              now: Instant| {
        if let Some(existing) = core
            .attachment
            .as_ref()
            .filter(|a| {
                matches!(
                    a.target,
                    anyremote_session::ViewTarget::Desktop { display_id: d } if d == display_id
                )
            })
            .map(|a| a.id)
        {
            on_event(MacEmbeddedEvent::FocusAttachment(existing));
            if core.connected() && !core.switching.busy() {
                let _ = core.control(
                    0,
                    Command::RequestKeyframe {
                        attachment: existing,
                    },
                    now,
                );
            }
            *pending_target = None;
            return;
        }
        if core.view_transition() || core.switching.busy() {
            *pending_target = Some(PendingTarget::Display(display_id));
            return;
        }
        if core.retained.len() > 1 {
            // `select_target` requires <= 1 retained view; close extra APP views
            // first and continue into Desktop mode as `Detached` replies arrive.
            *pending_target = Some(PendingTarget::Display(display_id));
            if let Some(&extra_att) = core.retained.keys().next()
                && let Err(err) = core.request_native_view(ViewAction::Close(extra_att), now)
            {
                eprintln!(
                    "[anyremote-client-macos] detach window({extra_att}) before desktop failed: {err:#}"
                );
                *pending_target = None;
            }
            return;
        }
        let id = *next_req_id;
        *next_req_id += 1;
        if let Err(err) = core.select_target(id, Some(SelectionTarget::Desktop(display_id)), now) {
            eprintln!("[anyremote-client-macos] open display({display_id}) failed: {err:#}");
        }
        *pending_target = None;
    };

    let detach_by_id = |core: &mut ClientCore,
                        next_req_id: &mut u64,
                        attachment: u64,
                        now: Instant| {
        if core.view_transition() || core.switching.busy() {
            return;
        }
        let is_single_active = core.retained.len() <= 1
            && core.attachment.as_ref().is_some_and(|a| a.id == attachment);
        if is_single_active {
            let id = *next_req_id;
            *next_req_id += 1;
            if let Err(err) = core.select_target(id, None, now) {
                eprintln!(
                    "[anyremote-client-macos] detach active attachment({attachment}) failed: {err:#}"
                );
            }
        } else if core.retained.contains_key(&attachment)
            && let Err(err) = core.request_native_view(ViewAction::Close(attachment), now)
        {
            eprintln!(
                "[anyremote-client-macos] detach retained attachment({attachment}) failed: {err:#}"
            );
        }
    };

    let publish_with_media = |core: &ClientCore,
                              audio_supported: bool,
                              audio_allowed: bool,
                              mic_supported: bool,
                              mic_demanded: bool,
                              mic_capturing: bool| {
        let mut snap = MacEmbeddedDirectory::from_core(core);
        snap.session_audio_supported = audio_supported;
        snap.session_audio_allowed = audio_allowed;
        snap.session_mic_supported = mic_supported;
        snap.session_mic_demanded = mic_demanded;
        snap.session_mic_capturing = mic_capturing;
        *directory.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
        on_event(MacEmbeddedEvent::Directory(Box::new(snap)));
    };
    macro_rules! publish {
        ($core:expr) => {
            publish_with_media(
                $core,
                session_audio_supported,
                session_audio_allowed,
                session_mic_supported,
                session_mic_demanded,
                session_mic_capturing,
            )
        };
    }
    macro_rules! drain_effects {
        ($core:expr, $reason:expr) => {
            if drain_core_effects($core, active_ctrl_tx.as_ref(), active_input_tx.as_ref()).await {
                let _ = disconnect_tx.try_send($reason.into());
            }
        };
    }
    macro_rules! publish_ime_ctx {
        ($core:expr) => {{
            let current = input_bridge
                .ime_active_context($core)
                .map(|(att, active, caret)| {
                    (
                        att,
                        active,
                        caret.map(|[l, t, r, b]| SurfaceRectPx::new(l, t, r, b)),
                    )
                });
            if current != last_ime_ctx {
                if let Some((prev_att, true, _)) = last_ime_ctx
                    && current.is_none_or(|(att, active, _)| att != prev_att || !active)
                {
                    on_event(MacEmbeddedEvent::ImeContextChanged {
                        attachment: prev_att,
                        active: false,
                        caret_in_surface: None,
                    });
                }
                if let Some((att, active, caret_in_surface)) = current {
                    on_event(MacEmbeddedEvent::ImeContextChanged {
                        attachment: att,
                        active,
                        caret_in_surface,
                    });
                }
                last_ime_ctx = current;
            }
        }};
    }
    macro_rules! start_connection {
        () => {{
            if active_conn_task.is_none() {
                match load_identity(&config.identity_path) {
                    Ok(identity) => {
                        let addr = config.address;
                        let ev_tx = server_ev_tx.clone();
                        let conn_ok_tx = connected_tx.clone();
                        let disc_tx = disconnect_tx.clone();
                        let v_tx = video_tx.clone();
                        let sig_tx = decode_signal_tx.clone();
                        let audio_rx_sink = audio_receiver.clone();
                        let clip_shared = clipboard.clone();
                        let clip_gate = clipboard_enabled.clone();
                        let on_ev_clip = on_event.clone();
                        let on_ev_drag = on_event.clone();
                        let (c_tx, mut c_rx) = mpsc::channel::<ControlRequest>(256);
                        let (i_tx, mut i_rx) = mpsc::channel::<InputRequest>(512);
                        let (m_tx, mut m_rx) = mpsc::channel::<AudioPacket>(16);
                        active_ctrl_tx = Some(c_tx);
                        active_input_tx = Some(i_tx);
                        active_mic_tx = Some(m_tx);
                        let conn_req_id = next_req_id;
                        next_req_id += 1;
                        let _ = core.connect(conn_req_id);
                        let _ = core.take_effects();
                        publish!(&core);
                        active_conn_task = Some(tokio::spawn(async move {
                            let link = match connect(addr, &identity).await {
                                Ok(link) => link,
                                Err(err) => {
                                    let _ = disc_tx.send(format!("{err:#}")).await;
                                    return;
                                }
                            };
                            let _ = conn_ok_tx.send(()).await;
                            let mut media_recv = link.media_receiver();
                            let mut mic_sender = link.audio_sender();
                            let mut ctrl_send = link.control.send;
                            let mut ctrl_recv = link.control.recv;
                            let mut input_send = link.input.send;
                            let mut input_recv = link.input.recv;

                            let ev_tx_ctrl = ev_tx.clone();
                            let ctrl_reader = tokio::spawn(async move {
                                while let Ok(event) =
                                    read_message::<_, ServerEvent>(&mut ctrl_recv).await
                                {
                                    if ev_tx_ctrl.send(event).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            let ev_tx_input = ev_tx.clone();
                            let input_reader = tokio::spawn(async move {
                                while let Ok(event) =
                                    read_message::<_, ServerEvent>(&mut input_recv).await
                                {
                                    if ev_tx_input.send(event).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            let ctrl_writer = tokio::spawn(async move {
                                while let Some(req) = c_rx.recv().await {
                                    if write_message(&mut ctrl_send, &req).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            let input_writer = tokio::spawn(async move {
                                while let Some(req) = i_rx.recv().await {
                                    if write_message(&mut input_send, &req).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            let server_streams_task = spawn_client_server_stream_task(
                                link.connection.clone(),
                                v_tx.clone(),
                                clip_shared,
                                clip_gate,
                                on_ev_clip,
                            );
                            let mic_writer = tokio::spawn(async move {
                                while let Some(pkt) = m_rx.recv().await {
                                    if matches!(mic_sender.try_send_datagram(&pkt), Ok(true)) {
                                        continue;
                                    }
                                    let deadline = Instant::now() + Duration::from_millis(200);
                                    let _ = mic_sender.start_app(&pkt, deadline).await;
                                }
                            });
                            let media_task = tokio::spawn(async move {
                                while let Ok(packet) = media_recv.recv_packet().await {
                                    match packet {
                                        MediaPacket::Video(frame) => {
                                            let attachment = frame.header.attachment;
                                            if matches!(
                                                v_tx.try_send(VideoIngress::Frame {
                                                    frame: Box::new(frame),
                                                    ack: None,
                                                }),
                                                Err(mpsc::error::TrySendError::Full(_))
                                            ) {
                                                let _ = sig_tx.try_send(
                                                    DecodeSignal::RequestKeyframe {
                                                        attachment,
                                                        downgrade_hevc: false,
                                                    },
                                                );
                                            }
                                        }
                                        MediaPacket::Audio(audio_pkt) => {
                                            audio_rx_sink.push_packet(audio_pkt);
                                        }
                                        MediaPacket::DragFeedback(packet) => {
                                            on_ev_drag(MacEmbeddedEvent::DragFeedback {
                                                attachment: packet.header.attachment,
                                                visible: packet.header.cursor.is_some()
                                                    || !packet.compressed.is_empty(),
                                            });
                                        }
                                    }
                                }
                            });

                            let reason = tokio::select! {
                                _ = ctrl_reader => "control channel closed",
                                _ = input_reader => "input channel closed",
                                _ = ctrl_writer => "control writer closed",
                                _ = input_writer => "input writer closed",
                                _ = media_task => "media channel closed",
                            };
                            server_streams_task.abort();
                            mic_writer.abort();
                            let _ = disc_tx.send(reason.into()).await;
                        }));
                    }
                    Err(err) => {
                        let _ = disconnect_tx.try_send(format!("{err:#}"));
                    }
                }
            }
        }};
    }

    while alive.load(Ordering::Acquire) {
        let resize_deadline = deferred_window_resize.as_ref().map(|(_, _, at)| *at);
        let core_deadline = [
            core.deadline(),
            core.input.deadline(),
            input_bridge.ime_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(tokio::time::Instant::from_std);
        tokio::select! {
            _ = sys_monitor.woke_or_unlocked().notified() => {
                let now = Instant::now();
                if core.connected() {
                    let _ = core.release(now);
                    for att_id in active_attachment_ids(&core) {
                        if !core.switching.busy() {
                            let _ = core.control(
                                0,
                                Command::RequestKeyframe { attachment: att_id },
                                now,
                            );
                        }
                    }
                    drain_effects!(&mut core, "session disconnected");
                    publish_ime_ctx!(&core);
                } else if config.auto_reconnect && want_connected && active_conn_task.is_none() {
                    reconnect_attempt = 0;
                    reconnect_at = None;
                    start_connection!();
                }
            }
            _ = sys_monitor.display_changed().notified() => {
                on_event(MacEmbeddedEvent::DisplayChanged);
                if core.connected() && !core.switching.busy() {
                    let now = Instant::now();
                    for att_id in active_attachment_ids(&core) {
                        let _ = core.control(
                            0,
                            Command::RequestKeyframe { attachment: att_id },
                            now,
                        );
                    }
                    drain_effects!(&mut core, "session disconnected");
                }
            }
            () = async {
                match reconnect_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                reconnect_at = None;
                if config.auto_reconnect && want_connected && active_conn_task.is_none() {
                    start_connection!();
                }
            }
            () = async {
                match core_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                let now = Instant::now();
                let _ = core.timeout(now);
                let _ = input_bridge.poll_pointer_effects(&mut core, now);
                let _ = input_bridge.sync_ime(&mut core, now);
                drain_effects!(&mut core, "request timeout");
                publish_ime_ctx!(&core);
                publish!(&core);
            }
            () = async {
                match resize_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some((att, ev, _)) = deferred_window_resize.take() {
                    let active_att = core.attachment.as_ref().map(|a| a.id);
                    if !core.is_desktop()
                        && att.is_none_or(|id| active_att == Some(id))
                        && let Some(normalized) = translate_view_event(config.modifier_policy, ev)
                    {
                        let _ = input_bridge.on_event(&mut core, normalized, Instant::now());
                        drain_effects!(&mut core, "session disconnected");
                    }
                }
            }
            Some((keycode, down)) = grab_key_rx.recv() => {
                if !core.is_desktop() {
                    continue;
                }
                let ev = MacViewEvent::Key {
                    surface: crate::window::MacSurfaceId::new(0),
                    keycode,
                    physical: crate::keymap::macos_keycode_to_hid(keycode),
                    down,
                    repeat: false,
                };
                if let Some(normalized) = translate_view_event(config.modifier_policy, ev) {
                    let _ = input_bridge.on_event(&mut core, normalized, Instant::now());
                    drain_effects!(&mut core, "session disconnected");
                }
            }
            Some(signal) = decode_signal_rx.recv() => {
                let now = Instant::now();
                match signal {
                    DecodeSignal::Frame(header) => {
                        if let Err(err) = input_bridge.on_frame(&mut core, header, now) {
                            eprintln!("[anyremote-client-macos] input_bridge on_frame error: {err:#}");
                        }
                    }
                    DecodeSignal::RequestKeyframe {
                        attachment,
                        downgrade_hevc,
                    } => {
                        if downgrade_hevc {
                            let _ = core.downgrade_video_to_h264(now);
                        }
                        if core.connected() && !core.switching.busy() {
                            let _ = core.control(0, Command::RequestKeyframe { attachment }, now);
                        }
                    }
                }
                drain_effects!(&mut core, "session disconnected");
                publish_ime_ctx!(&core);
            }
            maybe_intent = intents.recv() => {
                let Some(intent) = maybe_intent else { break };
                match intent {
                    RuntimeIntent::Shutdown => break,
                    RuntimeIntent::Connect => {
                        want_connected = true;
                        reconnect_attempt = 0;
                        reconnect_at = None;
                        start_connection!();
                    }
                    RuntimeIntent::Disconnect => {
                        want_connected = false;
                        reconnect_attempt = 0;
                        reconnect_at = None;
                        use anyremote_client_core::platform::LocalInputAdapter as _;
                        let _ = local_input.set_system_key_grab(false);
                        mic_input.stop_capture();
                        audio_receiver.clear_streams();
                        let _ = video_tx.try_send(VideoIngress::ResetAll);
                        clipboard_enabled.store(false, Ordering::Release);
                        server_clipboard_sync = false;
                        session_audio_generation = None;
                        session_audio_start_req = None;
                        session_audio_retry_on_ready = false;
                        session_audio_retry_attempts = 0;
                        session_mic_capturing = false;
                        session_mic_demanded = false;
                        session_mic_generation = None;
                        session_mic_start_req = None;
                        if let Some(task) = active_conn_task.take() {
                            task.abort();
                        }
                        pending_target = None;
                        deferred_window_resize = None;
                        pending_focus_attachment = None;
                        for (_, tx) in pending_assets.drain() {
                            let _ = tx.send(Err(anyhow::anyhow!("disconnected")));
                        }
                        for (_, tx) in pending_launcher_icons.drain() {
                            let _ = tx.send(Err(anyhow::anyhow!("disconnected")));
                        }
                        for (_, tx) in pending_searches.drain() {
                            let _ = tx.send(Err(anyhow::anyhow!("disconnected")));
                        }
                        active_ctrl_tx = None;
                        active_input_tx = None;
                        active_mic_tx = None;
                        input_bridge.reset();
                        publish_ime_ctx!(&core);
                        let _ = core.on_disconnected("user disconnected");
                        publish!(&core);
                    }
                    RuntimeIntent::OpenWindow(window_id) => {
                        if has_desktop_attachment(&core) {
                            use anyremote_client_core::platform::LocalInputAdapter as _;
                            let _ = local_input.set_system_key_grab(false);
                            deferred_window_resize = None;
                        }
                        apply_open_window(
                            &mut core,
                            &mut next_req_id,
                            &mut pending_target,
                            window_id,
                            Instant::now(),
                        );
                        input_bridge.sync_attachment(&core);
                        drain_effects!(&mut core, "session disconnected");
                        publish!(&core);
                    }
                    RuntimeIntent::OpenDisplay(display_id) => {
                        deferred_window_resize = None;
                        apply_open_display(
                            &mut core,
                            &mut next_req_id,
                            &mut pending_target,
                            display_id,
                            Instant::now(),
                        );
                        input_bridge.sync_attachment(&core);
                        drain_effects!(&mut core, "session disconnected");
                        publish!(&core);
                    }
                    RuntimeIntent::CloseDisplay(display_id) => {
                        pending_target = None;
                        let target_att = core
                            .attachment
                            .as_ref()
                            .filter(|a| {
                                matches!(
                                    a.target,
                                    anyremote_session::ViewTarget::Desktop { display_id: d } if d == display_id
                                )
                            })
                            .or_else(|| {
                                core.retained.values().find(|a| {
                                    matches!(
                                        a.target,
                                        anyremote_session::ViewTarget::Desktop { display_id: d } if d == display_id
                                    )
                                })
                            })
                            .map(|a| a.id);
                        if let Some(att_id) = target_att {
                            use anyremote_client_core::platform::LocalInputAdapter as _;
                            let _ = local_input.set_system_key_grab(false);
                            detach_by_id(&mut core, &mut next_req_id, att_id, Instant::now());
                            drain_effects!(&mut core, "session disconnected");
                            publish!(&core);
                        }
                    }
                    RuntimeIntent::UnmapWindow(window_id) => {
                        pending_target = None;
                        let target_att = core
                            .retained
                            .values()
                            .find(|a| a.target.window_id() == Some(window_id))
                            .or_else(|| {
                                core.attachment
                                    .as_ref()
                                    .filter(|a| a.target.window_id() == Some(window_id))
                            })
                            .map(|a| a.id);
                        if let Some(att_id) = target_att {
                            detach_by_id(&mut core, &mut next_req_id, att_id, Instant::now());
                            drain_effects!(&mut core, "session disconnected");
                            publish!(&core);
                        }
                    }
                    RuntimeIntent::DetachAttachment(attachment) => {
                        pending_target = None;
                        if core.attachment.as_ref().is_some_and(|a| {
                            a.id == attachment
                                && matches!(a.target, anyremote_session::ViewTarget::Desktop { .. })
                        }) {
                            use anyremote_client_core::platform::LocalInputAdapter as _;
                            let _ = local_input.set_system_key_grab(false);
                        }
                        detach_by_id(&mut core, &mut next_req_id, attachment, Instant::now());
                        drain_effects!(&mut core, "session disconnected");
                        publish!(&core);
                    }
                    RuntimeIntent::Launch { launcher_id } => {
                        let id = next_req_id;
                        next_req_id += 1;
                        let _ = core.control(
                            id,
                            Command::LaunchApp {
                                launcher_id,
                                workspace: None,
                            },
                            Instant::now(),
                        );
                        drain_effects!(&mut core, "session disconnected");
                        publish!(&core);
                    }
                    RuntimeIntent::CloseApp { app_id } => {
                        let id = next_req_id;
                        next_req_id += 1;
                        let _ = core.control(id, Command::CloseApp { app_id }, Instant::now());
                        drain_effects!(&mut core, "session disconnected");
                        publish!(&core);
                    }
                    RuntimeIntent::CloseWindow { window_id } => {
                        if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::CloseWindow { window_id },
                                });
                            }
                        }
                    }
                    RuntimeIntent::RequestWindowClose { attachment } => {
                        if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::RequestWindowClose { attachment },
                                });
                            }
                        }
                    }
                    RuntimeIntent::SetWindowMode { attachment, action } => {
                        if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                            let id = next_req_id;
                            next_req_id += 1;
                            let generation = window_mode_gen;
                            window_mode_gen = window_mode_gen.wrapping_add(1).max(1);
                            if let Some(req_id) = RequestId::new(id) {
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::SetWindowMode {
                                        attachment,
                                        generation,
                                        action,
                                    },
                                });
                            }
                        }
                    }
                    RuntimeIntent::ReadWindowAsset {
                        window_id,
                        kind,
                        reply,
                    } => {
                        if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                pending_assets.insert(id, reply);
                                if ctrl_tx
                                    .try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::ReadWindowAsset { window_id, kind },
                                    })
                                    .is_err()
                                    && let Some(tx) = pending_assets.remove(&id)
                                {
                                    let _ = tx.send(Err(anyhow::anyhow!("control queue full")));
                                }
                            } else {
                                let _ = reply.send(Err(anyhow::anyhow!("invalid request id")));
                            }
                        } else {
                            let _ = reply.send(Err(anyhow::anyhow!("not connected")));
                        }
                    }
                    RuntimeIntent::ReadLauncherIcon { launcher_id, reply } => {
                        if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                pending_launcher_icons.insert(id, reply);
                                if ctrl_tx
                                    .try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::ReadLauncherIcon { launcher_id },
                                    })
                                    .is_err()
                                    && let Some(tx) = pending_launcher_icons.remove(&id)
                                {
                                    let _ = tx.send(Err(anyhow::anyhow!("control queue full")));
                                }
                            } else {
                                let _ = reply.send(Err(anyhow::anyhow!("invalid request id")));
                            }
                        } else {
                            let _ = reply.send(Err(anyhow::anyhow!("not connected")));
                        }
                    }
                    RuntimeIntent::SearchApplications { query, reply } => {
                        if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                pending_searches.insert(id, reply);
                                if ctrl_tx
                                    .try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::SearchApplications { query },
                                    })
                                    .is_err()
                                    && let Some(tx) = pending_searches.remove(&id)
                                {
                                    let _ = tx.send(Err(anyhow::anyhow!("control queue full")));
                                }
                            } else {
                                let _ = reply.send(Err(anyhow::anyhow!("invalid request id")));
                            }
                        } else {
                            let _ = reply.send(Err(anyhow::anyhow!("not connected")));
                        }
                    }
                    RuntimeIntent::SendFiles(paths) => {
                        if !paths.is_empty() && clipboard_enabled.load(Ordering::Acquire) {
                            // Publish dropped local file URLs to the shared pasteboard
                            // without suppressing `changeCount` so the active `ARC1`
                            // offer stream immediately shares them with the remote host.
                            let _ = clipboard
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .publish_local_file_paths(&paths);
                        }
                    }
                    RuntimeIntent::ViewEvent {
                        attachment,
                        event: view_event,
                    } => {
                        let now = Instant::now();
                        input_bridge.sync_attachment(&core);
                        if let Some(att) = attachment {
                            let active_ids = active_attachment_ids(&core);
                            if !active_ids.contains(&att) {
                                // Ignore stale events from a closing Desktop or retired Window surface.
                                continue;
                            }
                            let current_att = core.attachment.as_ref().map(|a| a.id);
                            if current_att != Some(att) {
                                if matches!(
                                    view_event,
                                    MacViewEvent::FocusChanged { focused: true, .. }
                                        | MacViewEvent::PointerButton { down: true, .. }
                                        | MacViewEvent::Key { down: true, .. }
                                ) && core.retained.contains_key(&att)
                                    && !core.view_transition()
                                    && !core.switching.busy()
                                {
                                    let _ =
                                        core.request_native_view(ViewAction::Select(att), now);
                                    pending_focus_attachment = Some(att);
                                    drain_effects!(&mut core, "session disconnected");
                                    publish!(&core);
                                }
                                continue;
                            }
                        }
                        if let MacViewEvent::FocusChanged { focused, .. } = view_event {
                            use anyremote_client_core::platform::LocalInputAdapter as _;
                            let _ = local_input.set_system_key_grab(focused && core.is_desktop());
                        }
                        if matches!(view_event, MacViewEvent::Resize { .. }) && !core.is_desktop() {
                            deferred_window_resize = Some((
                                attachment.or_else(|| core.attachment.as_ref().map(|a| a.id)),
                                view_event,
                                tokio::time::Instant::now() + WINDOW_RESIZE_DEBOUNCE,
                            ));
                            continue;
                        }
                        if matches!(view_event, MacViewEvent::CloseRequested { .. })
                            && let Some(att) = core.attachment.as_ref()
                            && att.target.window_id().is_some()
                            && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                        {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::RequestWindowClose { attachment: att.id },
                                });
                            }
                        }
                        if let Some(normalized) =
                            translate_view_event(config.modifier_policy, view_event)
                            && let Err(err) =
                                input_bridge.on_event(&mut core, normalized, now)
                        {
                            eprintln!(
                                "[anyremote-client-macos] input_bridge on_event error: {err:#}"
                            );
                        }
                        drain_effects!(&mut core, "session disconnected");
                        publish_ime_ctx!(&core);
                    }
                    RuntimeIntent::PublishClipboard(offer) => {
                        let _ = clipboard
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .publish_remote_offer(offer.clone());
                        on_event(MacEmbeddedEvent::ClipboardOffer(offer));
                    }
                    RuntimeIntent::SetSessionAudio(enabled) => {
                        session_audio_allowed = enabled;
                        audio_receiver.set_muted(!enabled);
                        if !enabled {
                            audio_receiver.clear_streams();
                            session_audio_start_req = None;
                            session_audio_retry_on_ready = false;
                            session_audio_retry_attempts = 0;
                            if session_audio_supported
                                && let Some(gen_id) = session_audio_generation.take()
                                && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                            {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StopAppAudio {
                                            attachment: SESSION_AUDIO_ATTACHMENT,
                                            generation: gen_id,
                                        },
                                    });
                                }
                            }
                        } else if session_audio_supported
                            && session_audio_generation.is_none()
                            && session_audio_start_req.is_none()
                            && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                        {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                session_audio_start_req = Some(id);
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::StartAppAudio {
                                        attachment: SESSION_AUDIO_ATTACHMENT,
                                        profile: if session_audio_opus10 {
                                            AudioProfile::Opus10
                                        } else {
                                            AudioProfile::Pcm
                                        },
                                    },
                                });
                            }
                        }
                        publish!(&core);
                    }
                    RuntimeIntent::SetMicrophone(enabled) => {
                        session_mic_allowed = enabled;
                        if enabled {
                            if session_mic_supported
                                && session_mic_demanded
                                && session_mic_generation.is_none()
                                && session_mic_start_req.is_none()
                                && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                            {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    session_mic_start_req = Some(id);
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StartSessionMicrophone {
                                            profile: if session_audio_opus10 {
                                                AudioProfile::Opus10
                                            } else {
                                                AudioProfile::Pcm
                                            },
                                        },
                                    });
                                }
                            }
                        } else {
                            mic_input.stop_capture();
                            session_mic_capturing = false;
                            session_mic_start_req = None;
                            if let Some(gen_id) = session_mic_generation.take()
                                && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                            {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StopSessionMicrophone {
                                            generation: gen_id,
                                        },
                                    });
                                }
                            }
                        }
                        publish!(&core);
                    }
                    RuntimeIntent::SetMicrophoneDevice(device_id) => {
                        mic_device_id = device_id;
                        if session_mic_capturing
                            && let Some(gen_id) = session_mic_generation
                            && let Some(tx) = active_mic_tx.clone()
                        {
                            if let Ok(encoder) =
                                MacOpusEncoder::with_profile(gen_id, active_mic_profile)
                                && mic_input
                                    .start_capture(
                                        mic_device_id.as_deref(),
                                        Box::new(MicOpusSink { encoder, tx }),
                                    )
                                    .is_ok()
                            {
                                session_mic_capturing = true;
                            } else {
                                mic_input.stop_capture();
                                session_mic_capturing = false;
                            }
                            publish!(&core);
                        }
                    }
                    RuntimeIntent::SetSystemKeyGrab(enabled) => {
                        use anyremote_client_core::platform::LocalInputAdapter as _;
                        if let Err(err) = local_input.set_system_key_grab(enabled) {
                            eprintln!(
                                "[anyremote-client-macos] set_system_key_grab({enabled}) failed: {err:?}"
                            );
                        }
                    }
                }
            }
            Some(()) = connected_rx.recv() => {
                reconnect_attempt = 0;
                reconnect_at = None;
                core.on_connected();
                drain_effects!(&mut core, "session disconnected");
                publish!(&core);
            }
            Some(event) = server_ev_rx.recv() => {
                if !core.connected() {
                    core.on_connected();
                }
                // Auto-start session-wide Opus10 audio and cursor shape sync on Welcome.
                if let ServerEvent::Welcome {
                    session_audio,
                    app_audio_opus10,
                    microphone_session,
                    cursor_shape,
                    clipboard_sync,
                    ..
                } = event
                {
                    session_audio_supported = session_audio;
                    session_audio_opus10 = app_audio_opus10;
                    session_mic_supported = microphone_session;
                    server_clipboard_sync = clipboard_sync;
                    if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                        if session_audio && session_audio_allowed && session_audio_generation.is_none() && session_audio_start_req.is_none() {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                session_audio_start_req = Some(id);
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::StartAppAudio {
                                        attachment: SESSION_AUDIO_ATTACHMENT,
                                        profile: if app_audio_opus10 {
                                            AudioProfile::Opus10
                                        } else {
                                            AudioProfile::Pcm
                                        },
                                    },
                                });
                            }
                        }
                        if cursor_shape {
                            let id = next_req_id;
                            next_req_id += 1;
                            if let Some(req_id) = RequestId::new(id) {
                                let _ = ctrl_tx.try_send(ControlRequest {
                                    id: req_id,
                                    command: Command::SetCursorWatch { enabled: true },
                                });
                            }
                        }
                    }
                }
                if let ServerEvent::CursorChanged { ref shape, .. } = event {
                    on_event(MacEmbeddedEvent::CursorChanged(shape.clone()));
                }
                match &event {
                    ServerEvent::WindowAsset {
                        request_id, asset, ..
                    } => {
                        if let Some(tx) = pending_assets.remove(&request_id.get()) {
                            let _ = tx.send(Ok(asset.clone()));
                            continue;
                        }
                    }
                    ServerEvent::LauncherIcon {
                        request_id, image, ..
                    } => {
                        if let Some(tx) = pending_launcher_icons.remove(&request_id.get()) {
                            let _ = tx.send(Ok(image.clone()));
                            continue;
                        }
                    }
                    ServerEvent::ApplicationSearchResults {
                        request_id,
                        applications,
                        truncated,
                    } => {
                        if let Some(tx) = pending_searches.remove(&request_id.get()) {
                            let _ = tx.send(Ok((applications.clone(), *truncated)));
                            continue;
                        }
                    }
                    ServerEvent::AppAudioStarted {
                        request_id,
                        attachment,
                        generation,
                        profile,
                    } => {
                        if session_audio_start_req == Some(request_id.get()) {
                            session_audio_start_req = None;
                            session_audio_retry_on_ready = false;
                            session_audio_retry_attempts = 0;
                        }
                        if *attachment == SESSION_AUDIO_ATTACHMENT {
                            session_audio_generation = Some(*generation);
                        }
                        if let Err(err) =
                            audio_receiver.start_stream(*attachment, *generation, *profile)
                        {
                            eprintln!(
                                "[anyremote-client-macos] audio start_stream failed (att={attachment} gen={generation}): {err:?}"
                            );
                        }
                        continue;
                    }
                    ServerEvent::AppAudioStopped {
                        request_id,
                        attachment,
                        generation,
                        ..
                    } => {
                        audio_receiver.stop_stream(*attachment, *generation);
                        if *attachment == SESSION_AUDIO_ATTACHMENT
                            && session_audio_generation == Some(*generation)
                        {
                            session_audio_generation = None;
                            if request_id.is_none() && session_audio_allowed {
                                session_audio_retry_on_ready = true;
                            }
                        }
                        continue;
                    }
                    ServerEvent::SessionMicrophoneStarted {
                        request_id,
                        generation,
                        profile,
                    } => {
                        if session_mic_start_req == Some(request_id.get()) {
                            session_mic_start_req = None;
                        }
                        if !session_mic_allowed || !session_mic_demanded {
                            if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StopSessionMicrophone {
                                            generation: *generation,
                                        },
                                    });
                                }
                            }
                            continue;
                        }
                        session_mic_generation = Some(*generation);
                        active_mic_profile = *profile;
                        if let Some(tx) = active_mic_tx.clone()
                            && let Ok(encoder) = MacOpusEncoder::with_profile(*generation, *profile)
                            && mic_input
                                .start_capture(
                                    mic_device_id.as_deref(),
                                    Box::new(MicOpusSink { encoder, tx }),
                                )
                                .is_ok()
                        {
                            session_mic_capturing = true;
                        } else {
                            mic_input.stop_capture();
                            session_mic_capturing = false;
                        }
                        publish!(&core);
                        continue;
                    }
                    ServerEvent::SessionMicrophoneStopped { generation, .. } => {
                        if session_mic_generation == Some(*generation) {
                            session_mic_generation = None;
                            mic_input.stop_capture();
                            session_mic_capturing = false;
                            publish!(&core);
                        }
                        continue;
                    }
                    ServerEvent::MicrophoneDemand { active } => {
                        session_mic_demanded = *active;
                        if *active {
                            if session_mic_supported
                                && session_mic_allowed
                                && session_mic_generation.is_none()
                                && session_mic_start_req.is_none()
                                && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                            {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    session_mic_start_req = Some(id);
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StartSessionMicrophone {
                                            profile: if session_audio_opus10 {
                                                AudioProfile::Opus10
                                            } else {
                                                AudioProfile::Pcm
                                            },
                                        },
                                    });
                                }
                            }
                        } else {
                            mic_input.stop_capture();
                            session_mic_capturing = false;
                            session_mic_start_req = None;
                            if let Some(gen_id) = session_mic_generation.take()
                                && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                            {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StopSessionMicrophone {
                                            generation: gen_id,
                                        },
                                    });
                                }
                            }
                        }
                        publish!(&core);
                        continue;
                    }
                    ServerEvent::Error {
                        request_id, error, ..
                    } => {
                        let id = request_id.get();
                        if session_mic_start_req == Some(id) {
                            session_mic_start_req = None;
                            session_mic_capturing = false;
                            publish!(&core);
                            continue;
                        }
                        if session_audio_start_req == Some(id) {
                            session_audio_start_req = None;
                            let retryable = matches!(
                                error.code,
                                anyremote_session::ErrorCode::SessionUnavailable
                                    | anyremote_session::ErrorCode::Busy
                                    | anyremote_session::ErrorCode::StaleGeometry
                                    | anyremote_session::ErrorCode::CleanupPending
                            );
                            if session_audio_allowed
                                && retryable
                                && session_audio_retry_attempts < 5
                            {
                                session_audio_retry_attempts += 1;
                                session_audio_retry_on_ready = true;
                            }
                            continue;
                        }
                        if let Some(tx) = pending_assets.remove(&id) {
                            let _ = tx.send(Err(anyhow::anyhow!("{}", error.message)));
                            continue;
                        }
                        if let Some(tx) = pending_launcher_icons.remove(&id) {
                            let _ = tx.send(Err(anyhow::anyhow!("{}", error.message)));
                            continue;
                        }
                        if let Some(tx) = pending_searches.remove(&id) {
                            let _ = tx.send(Err(anyhow::anyhow!("{}", error.message)));
                            continue;
                        }
                    }
                    _ => {}
                }
                let ev_diag = event.diagnostic();
                let before_attachments = active_attachment_ids(&core);
                let now = Instant::now();
                input_bridge.on_server_event(&event, now);
                if let Err(err) = core.server(event, now) {
                    eprintln!("[anyremote-client-macos] ClientCore rejected {ev_diag}: {err:#}");
                }
                let after_attachments = active_attachment_ids(&core);
                for retired in before_attachments.difference(&after_attachments) {
                    let _ = video_tx.try_send(VideoIngress::RetireAttachment(*retired));
                    on_event(MacEmbeddedEvent::AttachmentClosed(*retired));
                }
                clipboard_enabled.store(
                    server_clipboard_sync && core.remote_allowed(),
                    Ordering::Release,
                );
                if let Some((Some(resize_att), _, _)) = &deferred_window_resize
                    && core.attachment.as_ref().map(|a| a.id) != Some(*resize_att)
                {
                    deferred_window_resize = None;
                }
                input_bridge.sync_attachment(&core);
                if let Some(focus_att) = pending_focus_attachment
                    && core.attachment.as_ref().map(|a| a.id) == Some(focus_att)
                {
                    pending_focus_attachment = None;
                    let _ = input_bridge.on_event(
                        &mut core,
                        anyremote_client_core::input_bridge::ViewInputEvent::FocusChanged {
                            focused: true,
                        },
                        now,
                    );
                }
                if !has_desktop_attachment(&core) {
                    use anyremote_client_core::platform::LocalInputAdapter as _;
                    let _ = local_input.set_system_key_grab(false);
                }
                if let Some(target) = pending_target
                    && !core.view_transition()
                    && !core.switching.busy()
                {
                    match target {
                        PendingTarget::Window(window_id) => {
                            apply_open_window(
                                &mut core,
                                &mut next_req_id,
                                &mut pending_target,
                                window_id,
                                now,
                            );
                        }
                        PendingTarget::Display(display_id) => {
                            apply_open_display(
                                &mut core,
                                &mut next_req_id,
                                &mut pending_target,
                                display_id,
                                now,
                            );
                        }
                    }
                }
                if session_audio_retry_on_ready
                    && session_audio_supported
                    && session_audio_allowed
                    && session_audio_generation.is_none()
                    && session_audio_start_req.is_none()
                    && core.remote_allowed()
                    && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                {
                    session_audio_retry_on_ready = false;
                    let id = next_req_id;
                    next_req_id += 1;
                    if let Some(req_id) = RequestId::new(id) {
                        session_audio_start_req = Some(id);
                        let _ = ctrl_tx.try_send(ControlRequest {
                            id: req_id,
                            command: Command::StartAppAudio {
                                attachment: SESSION_AUDIO_ATTACHMENT,
                                profile: if session_audio_opus10 {
                                    AudioProfile::Opus10
                                } else {
                                    AudioProfile::Pcm
                                },
                            },
                        });
                    }
                }
                if let Err(err) = input_bridge.poll_pointer_effects(&mut core, now) {
                    eprintln!("[anyremote-client-macos] input_bridge poll error: {err:#}");
                }
                let _ = input_bridge.sync_ime(&mut core, now);
                drain_effects!(&mut core, "session disconnected");
                publish_ime_ctx!(&core);
                publish!(&core);
            }
            Some(reason) = disconnect_rx.recv() => {
                use anyremote_client_core::platform::LocalInputAdapter as _;
                let _ = local_input.set_system_key_grab(false);
                mic_input.stop_capture();
                audio_receiver.clear_streams();
                let _ = video_tx.try_send(VideoIngress::ResetAll);
                clipboard_enabled.store(false, Ordering::Release);
                server_clipboard_sync = false;
                session_audio_generation = None;
                session_audio_start_req = None;
                session_audio_retry_on_ready = false;
                session_audio_retry_attempts = 0;
                session_mic_capturing = false;
                session_mic_demanded = false;
                session_mic_generation = None;
                session_mic_start_req = None;
                if let Some(task) = active_conn_task.take() {
                    task.abort();
                }
                pending_target = None;
                deferred_window_resize = None;
                pending_focus_attachment = None;
                for (_, tx) in pending_assets.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("disconnected: {reason}")));
                }
                for (_, tx) in pending_launcher_icons.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("disconnected: {reason}")));
                }
                for (_, tx) in pending_searches.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("disconnected: {reason}")));
                }
                active_ctrl_tx = None;
                active_input_tx = None;
                active_mic_tx = None;
                input_bridge.reset();
                publish_ime_ctx!(&core);
                let _ = core.on_disconnected(&reason);
                if config.auto_reconnect && want_connected {
                    let delay = reconnect_backoff_delay(reconnect_attempt);
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    reconnect_at = Some(tokio::time::Instant::now() + delay);
                }
                publish!(&core);
                on_event(MacEmbeddedEvent::Disconnected(reason));
            }
        }
    }

    mic_input.stop_capture();
    if let Some(task) = active_conn_task.take() {
        task.abort();
    }
    audio_receiver.set_muted(true);
    audio_receiver.clear_streams();
}
