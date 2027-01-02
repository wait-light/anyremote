//! Authenticated QUIC mTLS macOS host server (`MacHostServer`) wiring
//! `MacDesktopObserver`, `MacSessionAuthority`, `MacHostMediaPipeline`, and
//! `MacInputInjector` onto `anyremote_session::Server` with live video
//! streaming and full input ownership cleanup.

use crate::{
    audio::{MacAudioCaptureBackend, MacAudioPacketizer},
    authority::MacSessionAuthority,
    clipboard::{ClipboardSyncState, MacHostClipboard},
    input::MacInputInjector,
    media::{MacHostMediaPipeline, WindowOutputOverride},
    observer::{MacDesktopObserver, MacWindowHandle},
    text::MacRemoteTextHost,
};
use anyhow::Result;
use anyremote_host_core::{
    AudioCaptureBackend, CaptureTargetDescriptor, DesktopObserver, HostError, HostMediaPipeline,
    HostPcmSink, RemoteTextHost, TextOutcome, VideoTier,
};
use anyremote_input::{Button, Buttons, KeyboardReceiver};
use anyremote_session::{
    ActivationOutcome, AppInfo, AppState, Attachment, AudioSender, CleanupResult, Command,
    ControlRequest, ErrorCode, Failure, InputCommand, InputDesktopState, InputOutcome,
    InputRequest, InputSnapshot, PROTOCOL_VERSION, Server, ServerEvent, ServerTrust,
    VideoStreamSender, ViewInfo, ViewTarget, WindowHit, WindowInfo, WindowViewportMode,
    WindowsSessionInfo, WindowsSessionState,
    audio::{AudioPacket, AudioProfile, SESSION_AUDIO_ATTACHMENT},
    clipboard_sync::{self, ClientStream, ClipboardFormat, FetchReply, OfferMessage, StreamOpen},
    media::{VideoCodec, VideoFrame},
    read_message, write_message,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Live metadata for an authenticated client currently connected to [`MacHostServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedClientInfo {
    pub connection_id: u64,
    pub fingerprint: String,
    pub remote_address: SocketAddr,
}

type ClientsChangedCallback = Arc<dyn Fn() + Send + Sync>;

/// Authenticated QUIC server hosting a macOS desktop/application session.
pub struct MacHostServer {
    server: Server,
    authority: MacSessionAuthority,
    observer: Arc<MacDesktopObserver>,
    active_clients: Arc<Mutex<Vec<ConnectedClientInfo>>>,
    disconnect_clients: Arc<tokio::sync::Notify>,
    on_clients_changed: Option<ClientsChangedCallback>,
}

const MAX_CONCURRENT_CLIENTS: usize = 16;

struct ActiveClientGuard {
    connection_id: u64,
    active_clients: Arc<Mutex<Vec<ConnectedClientInfo>>>,
    on_clients_changed: Option<ClientsChangedCallback>,
}

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        {
            let mut guard = self
                .active_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|c| c.connection_id != self.connection_id);
        }
        if let Some(cb) = &self.on_clients_changed {
            cb();
        }
    }
}

struct ActiveStream {
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    force_frame: Arc<AtomicBool>,
    force_reconfigure: Arc<AtomicBool>,
    output_override: Arc<Mutex<Option<WindowOutputOverride>>>,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveStream {
    fn shutdown(self) {
        self.stop.store(true, Ordering::Release);
        self.task.abort();
    }
}

struct ActiveAudioStream {
    attachment: u64,
    generation: u64,
    backend: MacAudioCaptureBackend,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveAudioStream {
    fn shutdown(mut self) {
        self.backend.stop();
        self.task.abort();
    }
}

struct QuicAudioPcmSink {
    packetizer: MacAudioPacketizer,
    tx: tokio::sync::mpsc::Sender<AudioPacket>,
}

impl HostPcmSink for QuicAudioPcmSink {
    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16], qpc_100ns: u64, silent: bool) {
        if let Ok(packets) = self
            .packetizer
            .push_pcm_48k_stereo(interleaved_s16, qpc_100ns, silent)
        {
            for pkt in packets {
                // Non-blocking bounded handoff: drop newest if transport is congested.
                let _ = self.tx.try_send(pkt);
            }
        }
    }

    fn on_capture_error(&mut self, _err: HostError) {}
}

impl MacHostServer {
    pub fn bind(address: SocketAddr, trust: Arc<ServerTrust>) -> Result<Self> {
        let server = Server::bind_with_trust(address, trust)?;
        Ok(Self {
            server,
            authority: MacSessionAuthority::new(),
            observer: Arc::new(MacDesktopObserver::new()),
            active_clients: Arc::new(Mutex::new(Vec::new())),
            disconnect_clients: Arc::new(tokio::sync::Notify::new()),
            on_clients_changed: None,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.server.local_addr()
    }

    pub fn trust(&self) -> &Arc<ServerTrust> {
        self.server.trust()
    }

    pub fn authority(&self) -> &MacSessionAuthority {
        &self.authority
    }

    pub fn observer(&self) -> &MacDesktopObserver {
        &self.observer
    }

    /// Returns a shared handle to the currently connected authenticated clients.
    pub fn active_clients_handle(&self) -> Arc<Mutex<Vec<ConnectedClientInfo>>> {
        self.active_clients.clone()
    }

    /// Returns a shared notifier that disconnects all currently connected
    /// clients immediately without stopping or restarting the QUIC listener.
    pub fn disconnect_clients_handle(&self) -> Arc<tokio::sync::Notify> {
        self.disconnect_clients.clone()
    }

    /// Registers an event-driven callback invoked whenever a client connects or disconnects.
    pub fn set_on_clients_changed(&mut self, cb: impl Fn() + Send + Sync + 'static) {
        self.on_clients_changed = Some(Arc::new(cb));
    }

    /// Event-driven accept & serve loop that runs until `stop` / `shutdown` is triggered
    /// or the QUIC endpoint closes.
    ///
    /// Keeps `self.server.accept()` continuously polled while serving active clients so
    /// incoming online pairing (`anyremote-pair-1`) and additional client connections are
    /// never blocked behind an already-connected session.
    pub async fn serve_until_shutdown(
        &mut self,
        stop: Arc<AtomicBool>,
        shutdown: Arc<tokio::sync::Notify>,
        next_conn_id: Arc<AtomicU64>,
    ) {
        let mut clients = tokio::task::JoinSet::new();
        let live_connections: Arc<Mutex<HashMap<u64, quinn::Connection>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let disconnect_clients = self.disconnect_clients.clone();
        let mut accepting = Box::pin(self.server.accept());
        while !stop.load(Ordering::Acquire) {
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = disconnect_clients.notified() => {
                    let open_connections: Vec<quinn::Connection> = live_connections
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drain()
                        .map(|(_, conn)| conn)
                        .collect();
                    for conn in open_connections {
                        conn.close(0u32.into(), b"disconnected by host");
                    }
                    clients.abort_all();
                }
                accepted = &mut accepting => {
                    match accepted {
                        Ok(link) => {
                            if clients.len() >= MAX_CONCURRENT_CLIENTS {
                                link.connection.close(1u32.into(), b"host connection limit");
                            } else {
                                let cid = next_conn_id.fetch_add(1, Ordering::Relaxed);
                                live_connections
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(cid, link.connection.clone());
                                let observer = self.observer.clone();
                                let server_fingerprint =
                                    self.server.trust().server_fingerprint().to_owned();
                                let active_clients = self.active_clients.clone();
                                let on_clients_changed = self.on_clients_changed.clone();
                                let live_conns = live_connections.clone();
                                clients.spawn(async move {
                                    let _ = serve_link_session(
                                        cid,
                                        link,
                                        observer,
                                        server_fingerprint,
                                        active_clients,
                                        on_clients_changed,
                                    )
                                    .await;
                                    live_conns
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&cid);
                                });
                            }
                        }
                        Err(_) => {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                    accepting = Box::pin(self.server.accept());
                }
                _ = clients.join_next(), if !clients.is_empty() => {}
            }
        }
        let open_connections: Vec<quinn::Connection> = live_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for conn in open_connections {
            conn.close(0u32.into(), b"server stopped");
        }
        clients.abort_all();
        while clients.join_next().await.is_some() {}
        self.close();
    }

    /// Accepts one authenticated QUIC client link and serves control handshake,
    /// live display/window discovery, real-time VideoToolbox H.264 streaming,
    /// and `anyremote-input`-backed keyboard/mouse injection with release cleanup.
    pub async fn serve_next_client(&mut self, connection_id: u64) -> Result<()> {
        let link = self.server.accept().await?;
        serve_link_session(
            connection_id,
            link,
            self.observer.clone(),
            self.server.trust().server_fingerprint().to_owned(),
            self.active_clients.clone(),
            self.on_clients_changed.clone(),
        )
        .await
    }

    /// Closes the QUIC endpoint.
    pub fn close(&self) {
        self.server.close();
    }
}

async fn serve_link_session(
    connection_id: u64,
    link: anyremote_session::Link,
    observer: Arc<MacDesktopObserver>,
    server_fingerprint: String,
    active_clients: Arc<Mutex<Vec<ConnectedClientInfo>>>,
    on_clients_changed: Option<ClientsChangedCallback>,
) -> Result<()> {
    let client_info = ConnectedClientInfo {
        connection_id,
        fingerprint: link.peer_id.clone(),
        remote_address: link.connection.remote_address(),
    };
    {
        let mut guard = active_clients.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(client_info);
    }
    if let Some(cb) = &on_clients_changed {
        cb();
    }
    let _client_guard = ActiveClientGuard {
        connection_id,
        active_clients: active_clients.clone(),
        on_clients_changed: on_clients_changed.clone(),
    };

    let media_sender = link.media_sender();
    let audio_sender = link.audio_sender();
    let mut media_receiver = link.media_receiver();
    let has_virtual_mic = crate::audio::detect_virtual_mic_device().is_some();
    let mut ctrl_send = link.control.send;
    let mut ctrl_recv = link.control.recv;
    let mut input_send = link.input.send;
    let mut input_recv = link.input.recv;

    let welcome = ServerEvent::Welcome {
        version: PROTOCOL_VERSION,
        session_id: 1,
        connection_id,
        clipboard_exchange: false,
        app_audio: true,
        app_audio_opus10: true,
        session_audio: true,
        microphone: false,
        microphone_session: has_virtual_mic,
        window_mode_control: true,
        window_close: true,
        desktop_text: false,
        mapped_pointer_gestures: false,
        mapped_window_layout: false,
        workspace_displays: false,
        workspace_launch: false,
        exclusive_session: false,
        tray_icons: false,
        hover_pointer: true,
        cursor_shape: true,
        clipboard_sync: true,
        notifications: false,
        media_controls: false,
        window_occlusion: false,
        video_config: true,
        tray_audio: false,
        pointer_input: false,
        client_telemetry: false,
        client_identity: false,
        video_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
        host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        host_build: Some("macos-host".to_owned()),
    };
    write_message(&mut ctrl_send, &welcome).await?;

    let session_status = WindowsSessionInfo {
        windows_session_id: 1,
        session_identity: server_fingerprint,
        generation: 1,
        revision: 1,
        state: WindowsSessionState::RemoteAllowed,
        reason: None,
        cleanup: CleanupResult::Complete,
    };

    // Publish session authority & input-desktop readiness so `ClientCore`
    // transitions to `remote_allowed() == true` for both macOS and Windows clients.
    write_message(
        &mut ctrl_send,
        &ServerEvent::WindowsSessionChanged {
            status: session_status.clone(),
        },
    )
    .await?;
    write_message(
        &mut ctrl_send,
        &ServerEvent::InputDesktopChanged {
            revision: 1,
            state: InputDesktopState::DefaultActive,
        },
    )
    .await?;
    write_message(
        &mut ctrl_send,
        &ServerEvent::InputDesktopReady { revision: 1 },
    )
    .await?;

    let mut last_displays: Vec<_> = observer
        .snapshot_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.info)
        .collect();
    if !last_displays.is_empty() {
        let _ = write_message(
            &mut ctrl_send,
            &ServerEvent::DisplaysChanged {
                displays: last_displays.clone(),
            },
        )
        .await;
    }
    let mut last_windows: Vec<_> = observer
        .snapshot_windows()
        .unwrap_or_default()
        .into_iter()
        .map(|w| w.info)
        .collect();

    // Spawn bidirectional lazy clipboard sync (`ARC1`) acceptor for this link.
    let clipboard_task = spawn_clipboard_sync_task(link.connection.clone());

    type AttachmentOriginMap = Arc<Mutex<HashMap<u64, ([i32; 2], f64, Option<u32>)>>>;
    type AttachmentKeyframeMap = Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>;
    // Shared map of active attachment ID -> `(origin_pt, input_scale, window_pid)` so the
    // input task translates image-local pixels into macOS global 1x CoreGraphics
    // screen points and raises the target window before injecting clicks.
    let attachment_origins: AttachmentOriginMap = Arc::new(Mutex::new(HashMap::new()));
    let input_origins = attachment_origins.clone();
    // Shared map of active attachment ID -> stream `force_keyframe` flag so
    // `KeyboardReset` / `BeginClick` immediately emits a fresh frame (`mapping_id + 1`)
    // to satisfy `ClientCore::input`'s `Handshake::Mapping` barrier even on a static screen.
    let attachment_keyframes: AttachmentKeyframeMap = Arc::new(Mutex::new(HashMap::new()));
    let input_keyframes = attachment_keyframes.clone();

    // Spawn dedicated input channel handler preserving key/button ownership.
    let cursor_probe_notify = Arc::new(tokio::sync::Notify::new());
    let cursor_probe_notify_input = cursor_probe_notify.clone();
    let input_task = tokio::spawn(async move {
        let mut kb_receiver = KeyboardReceiver::new(MacInputInjector::new());
        let mut pointer_injector = MacInputInjector::new();
        let mut text_host = MacRemoteTextHost::new();
        let mut buttons = Buttons::default();
        let mut text_generation = 0u64;
        let mut text_window_id = 1u64;

        while let Ok(req) = read_message::<_, InputRequest>(&mut input_recv).await {
            let (origin, input_scale, target_pid) = input_origins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&req.attachment)
                .copied()
                .unwrap_or(([0, 0], 1.0, None));
            if let InputCommand::Text { command, .. } = &req.command {
                // Expose a `can_insert: true, supported: false` virtual text context so
                // Windows activates its native IME candidate window locally and delivers
                // committed UTF-16 strings via `Operation::Insert`, which macOS injects
                // directly via `CGEventKeyboardSetUnicodeString`.
                let make_ctx = |epoch: u64, hwnd: u64| anyremote_text::Context {
                    epoch: epoch.max(1),
                    revision: 1,
                    hwnd: hwnd.max(1),
                    supported: false,
                    can_insert: true,
                    ..Default::default()
                };
                let (gen_out, outcome, cleanup) = match command {
                    anyremote_session::TextCommand::Open { window_id }
                    | anyremote_session::TextCommand::OpenDesktop { window_id, .. } => {
                        text_generation = text_generation.saturating_add(1).max(1);
                        text_window_id = (*window_id).max(1);
                        (
                            Some(text_generation),
                            Ok(anyremote_text::Reply::accepted(make_ctx(
                                text_generation,
                                text_window_id,
                            ))),
                            None,
                        )
                    }
                    anyremote_session::TextCommand::Snapshot { generation } => (
                        Some(*generation),
                        Ok(anyremote_text::Reply::accepted(make_ctx(
                            *generation,
                            text_window_id,
                        ))),
                        None,
                    ),
                    anyremote_session::TextCommand::Close { generation } => (
                        Some(*generation),
                        Ok(anyremote_text::Reply::accepted(make_ctx(
                            *generation,
                            text_window_id,
                        ))),
                        Some(CleanupResult::Complete),
                    ),
                    anyremote_session::TextCommand::Apply {
                        generation,
                        operation,
                    } => {
                        let res = match operation {
                            anyremote_text::Operation::Insert { .. }
                            | anyremote_text::Operation::Commit { .. } => {
                                match text_host.apply_text_command(MacWindowHandle(0), command) {
                                    Ok(_) => Ok(anyremote_text::Reply::accepted(make_ctx(
                                        *generation,
                                        text_window_id,
                                    ))),
                                    Err(err) => Err(anyremote_text::Failure::new(
                                        anyremote_text::FailureKind::Unavailable,
                                        err.to_string(),
                                    )),
                                }
                            }
                            _ => Ok(anyremote_text::Reply::accepted(make_ctx(
                                *generation,
                                text_window_id,
                            ))),
                        };
                        (Some(*generation), res, None)
                    }
                };
                let reply = ServerEvent::TextResult {
                    request_id: req.id,
                    attachment: req.attachment.max(1),
                    generation: gen_out,
                    outcome,
                    cleanup,
                };
                if write_message(&mut input_send, &reply).await.is_err() {
                    break;
                }
                continue;
            }
            let triggers_handshake_frame = matches!(&req.command, InputCommand::BeginClick { .. })
                || matches!(
                    &req.command,
                    InputCommand::Keyboard { events, .. }
                        if events
                            .iter()
                            .any(|e| matches!(e, anyremote_session::KeyboardEvent::KeyboardReset { .. }))
                );
            if triggers_handshake_frame
                && let Some(kf) = input_keyframes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&req.attachment)
                    .cloned()
            {
                kf.store(true, Ordering::Release);
            }
            let (sequence, outcome) = apply_input_command(
                &mut kb_receiver,
                &mut pointer_injector,
                &mut text_host,
                &mut buttons,
                (origin, input_scale, target_pid),
                &req.command,
            );
            let snapshot = InputSnapshot {
                keyboard: kb_receiver.state().into(),
                buttons: Button::ALL
                    .iter()
                    .copied()
                    .filter(|b| buttons.contains(*b))
                    .map(Into::into)
                    .collect(),
            };
            let reply = ServerEvent::InputResult {
                request_id: req.id,
                attachment: req.attachment,
                sequence,
                outcome,
                state: (req.attachment != 0).then_some(snapshot),
                cleanup: None,
            };
            if write_message(&mut input_send, &reply).await.is_err() {
                break;
            }
            if matches!(
                &req.command,
                InputCommand::PointerMove { .. }
                    | InputCommand::Hover { .. }
                    | InputCommand::BeginClick { .. }
                    | InputCommand::Button { .. }
            ) {
                cursor_probe_notify_input.notify_one();
            }
        }

        // Always attempt explicit release of remotely owned keys/buttons on disconnect.
        let _ = kb_receiver.release_all();
        let _ = buttons.release_all(&mut pointer_injector);
    });

    let mut next_attachment_id = 1u64;
    let mut next_audio_generation = 1u64;
    let mut next_mic_generation = 1u64;
    let mut active_codec = VideoCodec::H264;
    let mut persistent_video = false;
    let mut active_streams: HashMap<u64, ActiveStream> = HashMap::new();
    let mut active_audio: Option<ActiveAudioStream> = None;
    let active_virtual_mic: Arc<Mutex<Option<(u64, crate::audio::MacVirtualMicSink)>>> =
        Arc::new(Mutex::new(None));
    let mic_rx_sink = active_virtual_mic.clone();
    let mic_rx_task = tokio::spawn(async move {
        while let Ok(packet) = media_receiver.recv_packet().await {
            if let anyremote_session::MediaPacket::Audio(audio_pkt) = packet {
                let is_session_mic = match &audio_pkt {
                    AudioPacket::Pcm(f) => {
                        f.header.attachment
                            == anyremote_session::audio::SESSION_MICROPHONE_ATTACHMENT
                    }
                    AudioPacket::Opus { header, .. } => {
                        header.attachment == anyremote_session::audio::SESSION_MICROPHONE_ATTACHMENT
                    }
                };
                if is_session_mic
                    && let Ok(mut guard) = mic_rx_sink.lock()
                    && let Some((_, sink)) = guard.as_mut()
                {
                    let _ = sink.push_packet(&audio_pkt);
                }
            }
        }
    });
    let mut attachment_pids: HashMap<u64, u32> = HashMap::new();
    let mut attachment_windows: HashMap<u64, WindowInfo> = HashMap::new();
    let mut attachment_viewports: HashMap<u64, (WindowOutputOverride, u32)> = HashMap::new();
    let mut cursor_watch = false;
    let mut last_cursor_hash: Option<u64> = None;
    let sys_monitor = crate::system_events::MacSystemMonitor::start();
    let mut directory_tick = tokio::time::interval(Duration::from_secs(2));
    directory_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let req = tokio::select! {
            _ = sys_monitor.display_changed().notified() => {
                // Display hotplug / resolution / scale change: push updated display topology
                // immediately and force all active SCStream capture/encoder pipelines to rebuild.
                for stream in active_streams.values() {
                    stream.force_reconfigure.store(true, Ordering::Release);
                    stream.force_keyframe.store(true, Ordering::Release);
                }
                let cur_displays: Vec<_> = observer
                    .snapshot_displays()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| d.info)
                    .collect();
                if cur_displays != last_displays {
                    last_displays = cur_displays.clone();
                    if write_message(
                        &mut ctrl_send,
                        &ServerEvent::DisplaysChanged { displays: cur_displays },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                continue;
            }
            _ = sys_monitor.woke_or_unlocked().notified() => {
                // System wake or screen unlock: rebuild active SCStream capture sessions
                // and emit a fresh IDR keyframe so clients recover without reconnecting.
                for stream in active_streams.values() {
                    stream.force_reconfigure.store(true, Ordering::Release);
                    stream.force_keyframe.store(true, Ordering::Release);
                }
                continue;
            }
            _ = cursor_probe_notify.notified(), if cursor_watch => {
                if let Some((hash, shape)) = crate::launchers::read_current_cursor()
                    && last_cursor_hash != Some(hash)
                {
                    last_cursor_hash = Some(hash);
                    if write_message(
                        &mut ctrl_send,
                        &ServerEvent::CursorChanged {
                            request_id: None,
                            shape,
                        },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                continue;
            }
            _ = directory_tick.tick() => {
                let cur_displays: Vec<_> = observer
                    .snapshot_displays()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| d.info)
                    .collect();
                if cur_displays != last_displays {
                    last_displays = cur_displays.clone();
                    if write_message(
                        &mut ctrl_send,
                        &ServerEvent::DisplaysChanged { displays: cur_displays },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                let cur_windows: Vec<_> = observer
                    .snapshot_windows()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|w| w.info)
                    .collect();
                // Only emit `WindowClosed` when CoreGraphics confirms the window ID
                // truly no longer exists (not merely occluded, minimized, or on another Space).
                // Preserve surviving windows in `last_windows` so temporary occlusion
                // never causes `WindowClosed` / `WindowChanged` churn or closes mapped views.
                let mut next_windows: Vec<WindowInfo> = Vec::with_capacity(
                    last_windows.len().max(cur_windows.len()),
                );
                let mut send_err = false;
                for old in &last_windows {
                    if let Some(updated_ref) =
                        cur_windows.iter().find(|w| w.window_id == old.window_id)
                    {
                        let mut updated = updated_ref.clone();
                        let attached_entry = attachment_windows
                            .iter()
                            .find(|(_, w)| w.window_id == updated.window_id)
                            .map(|(&att_id, _)| att_id);
                        if let Some(att_id) = attached_entry {
                            // Preserve `foreground = true` for active mapped windows so
                            // title/geometry updates never flip `ClientCore::foreground()`
                            // to `false` and silently stall keyboard/mouse input.
                            updated.foreground = true;
                            if let Some(&(ov, eff_dpi)) = attachment_viewports.get(&att_id) {
                                let ox = updated.geometry.capture_origin[0];
                                let oy = updated.geometry.capture_origin[1];
                                let projected = [
                                    ox,
                                    oy,
                                    ox + ov.output_size[0] as i32,
                                    oy + ov.output_size[1] as i32,
                                ];
                                updated.dpi = eff_dpi;
                                updated.monitor_dpi = eff_dpi;
                                updated.geometry.position_revision = ov.layout_revision;
                                updated.geometry.layout_revision = ov.layout_revision;
                                updated.geometry.input_revision = ov.layout_revision;
                                updated.geometry.window = projected;
                                updated.geometry.client = projected;
                            }
                        }
                        if updated.geometry.window != old.geometry.window {
                            let mut origins = attachment_origins
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            for (att_id, win_info) in attachment_windows.iter_mut() {
                                if win_info.window_id == updated.window_id {
                                    *win_info = updated.clone();
                                    let pid = u32::try_from(updated.app_id)
                                        .ok()
                                        .filter(|&p| p != 0);
                                    let existing_scale = origins
                                        .get(att_id)
                                        .map(|(_, s, _)| *s)
                                        .unwrap_or(1.0);
                                    origins.insert(
                                        *att_id,
                                        (updated.geometry.capture_origin, existing_scale, pid),
                                    );
                                }
                            }
                        }
                        if (updated.title != old.title
                            || updated.geometry.window != old.geometry.window)
                            && write_message(
                                &mut ctrl_send,
                                &ServerEvent::WindowChanged {
                                    window: updated.clone(),
                                    root_translation: None,
                                },
                            )
                            .await
                            .is_err()
                        {
                            send_err = true;
                            break;
                        }
                        next_windows.push(updated);
                    } else if MacDesktopObserver::window_exists(old.window_id) {
                        next_windows.push(old.clone());
                    } else {
                        if write_message(
                            &mut ctrl_send,
                            &ServerEvent::WindowClosed {
                                window_id: old.window_id,
                            },
                        )
                        .await
                        .is_err()
                        {
                            send_err = true;
                            break;
                        }
                    }
                }
                if !send_err {
                    for win in &cur_windows {
                        if !next_windows.iter().any(|w| w.window_id == win.window_id) {
                            if write_message(
                                &mut ctrl_send,
                                &ServerEvent::WindowChanged {
                                    window: win.clone(),
                                    root_translation: None,
                                },
                            )
                            .await
                            .is_err()
                            {
                                send_err = true;
                                break;
                            }
                            next_windows.push(win.clone());
                        }
                    }
                }
                if send_err {
                    break;
                }
                last_windows = next_windows;
                continue;
            }
            next_req = read_message::<_, ControlRequest>(&mut ctrl_recv) => match next_req {
                Ok(r) => r,
                Err(_) => break,
            }
        };
        match req.command {
            Command::ConfigureVideo {
                codec,
                persistent_stream,
            } => {
                active_codec = codec;
                persistent_video = persistent_stream;
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::VideoConfigured {
                        request_id: req.id,
                        codec,
                        persistent_stream,
                    },
                )
                .await;
            }
            Command::WindowsSessionStatus => {
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::WindowsSessionStatus {
                        request_id: req.id,
                        status: session_status.clone(),
                    },
                )
                .await;
            }
            Command::ListApps => {
                let mut seen = std::collections::HashSet::new();
                let apps: Vec<AppInfo> = observer
                    .snapshot_windows()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|w| {
                        if seen.insert(w.info.app_id) {
                            Some(AppInfo {
                                app_id: w.info.app_id,
                                launcher_id: Some(format!("macos-pid-{}", w.info.process_id)),
                                label: w
                                    .info
                                    .app_name
                                    .clone()
                                    .unwrap_or_else(|| w.info.title.clone()),
                                process_id: Some(w.info.process_id),
                                state: AppState::Running,
                            })
                        } else {
                            None
                        }
                    })
                    .take(64)
                    .collect();
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Apps {
                        request_id: req.id,
                        apps,
                    },
                )
                .await;
            }
            Command::ListLaunchers => {
                let catalog = crate::launchers::MacLauncherCatalog::discover_default();
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Launchers {
                        request_id: req.id,
                        launchers: catalog.list_infos(),
                        launcher_icons: true,
                        app_search: true,
                        launch_by_path: false,
                    },
                )
                .await;
            }
            Command::SearchApplications { query } => {
                let catalog = crate::launchers::MacLauncherCatalog::discover_default();
                let (applications, truncated) = catalog.search(&query);
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::ApplicationSearchResults {
                        request_id: req.id,
                        applications,
                        truncated,
                    },
                )
                .await;
            }
            Command::ReadLauncherIcon { launcher_id } => {
                let catalog = crate::launchers::MacLauncherCatalog::discover_default();
                let image = catalog.render_icon(&launcher_id);
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::LauncherIcon {
                        request_id: req.id,
                        launcher_id,
                        image,
                    },
                )
                .await;
            }
            Command::LaunchApp { launcher_id, .. } => {
                let catalog = crate::launchers::MacLauncherCatalog::discover_default();
                match catalog.launch(&launcher_id) {
                    Ok(entry) => {
                        let app_id = next_attachment_id;
                        next_attachment_id += 1;
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::AppLaunched {
                                request_id: req.id,
                                app: AppInfo {
                                    app_id,
                                    launcher_id: Some(entry.id),
                                    label: entry.label,
                                    process_id: None,
                                    state: AppState::Running,
                                },
                                workspace_origin: [0, 0],
                            },
                        )
                        .await;
                    }
                    Err(err) => {
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::Error {
                                request_id: req.id,
                                attachment: None,
                                error: Failure {
                                    code: ErrorCode::InvalidRequest,
                                    message: err.to_string(),
                                },
                            },
                        )
                        .await;
                    }
                }
            }
            Command::RequestWindowClose { attachment } => {
                let target = attachment_windows.get(&attachment).cloned();
                if let Some(win) = target {
                    let _ = crate::launchers::ax_close_window(win.process_id, win.geometry.window);
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::WindowCloseRequested {
                            request_id: req.id,
                            attachment,
                        },
                    )
                    .await;
                } else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: Some(attachment),
                            error: Failure {
                                code: ErrorCode::SourceClosed,
                                message: format!("unknown attachment {attachment}"),
                            },
                        },
                    )
                    .await;
                }
            }
            Command::CloseWindow { window_id } => {
                let win = observer
                    .snapshot_windows()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|w| w.info.window_id == window_id);
                if let Some(w) = win {
                    let _ = crate::launchers::ax_close_window(
                        w.info.process_id,
                        w.info.geometry.window,
                    );
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::CatalogWindowCloseRequested {
                            request_id: req.id,
                            window_id,
                        },
                    )
                    .await;
                } else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: None,
                            error: Failure {
                                code: ErrorCode::SourceClosed,
                                message: format!("unknown window {window_id}"),
                            },
                        },
                    )
                    .await;
                }
            }
            Command::CloseApp { app_id } => {
                let app_win = observer
                    .snapshot_windows()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|w| w.info.app_id == app_id);
                if let Some(w) = app_win {
                    let _ = crate::launchers::terminate_app_pid(w.info.process_id);
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::AppCloseRequested {
                            request_id: req.id,
                            app: AppInfo {
                                app_id,
                                launcher_id: Some(format!("macos-pid-{}", w.info.process_id)),
                                label: w
                                    .info
                                    .app_name
                                    .clone()
                                    .unwrap_or_else(|| w.info.title.clone()),
                                process_id: Some(w.info.process_id),
                                state: AppState::Running,
                            },
                        },
                    )
                    .await;
                } else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: None,
                            error: Failure {
                                code: ErrorCode::SourceClosed,
                                message: format!("unknown app {app_id}"),
                            },
                        },
                    )
                    .await;
                }
            }
            Command::SetWindowMode {
                attachment,
                generation,
                action,
            } => {
                let target = attachment_windows.get(&attachment).cloned();
                if let Some(win) = target {
                    let (ax_mode, resulting_mode) = match action {
                        anyremote_session::WindowModeAction::Minimize => {
                            (1, anyremote_session::WindowMode::Minimized)
                        }
                        anyremote_session::WindowModeAction::Maximize => {
                            (2, anyremote_session::WindowMode::Maximized)
                        }
                        anyremote_session::WindowModeAction::Restore
                        | anyremote_session::WindowModeAction::ShowNormal => {
                            (0, anyremote_session::WindowMode::Normal)
                        }
                    };
                    let _ = crate::launchers::ax_set_window_mode(
                        win.process_id,
                        win.geometry.window,
                        ax_mode,
                    );
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::WindowModeResult {
                            request_id: req.id,
                            attachment,
                            generation,
                            mode: resulting_mode,
                        },
                    )
                    .await;
                } else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: Some(attachment),
                            error: Failure {
                                code: ErrorCode::SourceClosed,
                                message: format!("unknown attachment {attachment}"),
                            },
                        },
                    )
                    .await;
                }
            }
            Command::SelectView { attachment } => {
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::ViewSelected {
                        request_id: req.id,
                        attachment,
                    },
                )
                .await;
            }
            Command::ListDisplays => {
                let displays: Vec<_> = observer
                    .snapshot_displays()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| d.info)
                    .collect();
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Displays {
                        request_id: req.id,
                        displays,
                    },
                )
                .await;
            }
            Command::ListWindows => {
                let windows: Vec<_> = observer
                    .snapshot_windows()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|w| w.info)
                    .collect();
                last_windows = windows.clone();
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Windows {
                        request_id: req.id,
                        windows,
                    },
                )
                .await;
            }
            Command::AttachDesktop { display_id } => {
                let displays = observer.snapshot_displays().unwrap_or_default();
                let Some(disp) = displays
                    .into_iter()
                    .map(|d| d.info)
                    .find(|d| d.display_id == display_id)
                else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: None,
                            error: Failure {
                                code: ErrorCode::SourceClosed,
                                message: format!("display {display_id} not found"),
                            },
                        },
                    )
                    .await;
                    continue;
                };

                let att_id = next_attachment_id;
                next_attachment_id += 1;
                let display_scale = (f64::from(disp.dpi) / 96.0).clamp(1.0, 4.0);
                let display_origin_pt = [
                    (f64::from(disp.bounds[0]) / display_scale).round() as i32,
                    (f64::from(disp.bounds[1]) / display_scale).round() as i32,
                ];
                attachment_origins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(att_id, (display_origin_pt, display_scale, None));
                let attachment = Attachment {
                    id: att_id,
                    connection_id,
                    target: ViewTarget::Desktop { display_id },
                };
                let target = CaptureTargetDescriptor::Display {
                    attachment: att_id,
                    display_id,
                    topology_revision: disp.revision,
                    bounds: disp.bounds,
                    dpi: disp.dpi,
                    codec: active_codec,
                    tier: VideoTier::Active,
                };
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Attached {
                        request_id: req.id,
                        attachment,
                        view: ViewInfo::Desktop(disp),
                        selected: true,
                    },
                )
                .await;
                let stream = spawn_stream_task(
                    att_id,
                    target,
                    media_sender.clone(),
                    link.connection.clone(),
                    persistent_video,
                );
                attachment_keyframes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(att_id, stream.force_frame.clone());
                active_streams.insert(att_id, stream);
            }
            Command::Attach { window_id } => {
                let windows = observer.snapshot_windows().unwrap_or_default();
                let Some(win) = windows
                    .into_iter()
                    .map(|w| w.info)
                    .find(|w| w.window_id == window_id)
                    .or_else(|| {
                        last_windows
                            .iter()
                            .find(|w| w.window_id == window_id)
                            .cloned()
                    })
                else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: None,
                            error: Failure {
                                code: ErrorCode::SourceClosed,
                                message: format!("window {window_id} not found"),
                            },
                        },
                    )
                    .await;
                    continue;
                };

                let att_id = next_attachment_id;
                next_attachment_id += 1;
                let win_pid = u32::try_from(win.app_id).ok().filter(|&p| p != 0);
                if let Some(pid) = win_pid {
                    attachment_pids.insert(att_id, pid);
                    MacInputInjector::activate_window(pid, Some(win.geometry.capture_origin));
                }
                attachment_windows.insert(att_id, win.clone());
                attachment_origins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(att_id, (win.geometry.capture_origin, 1.0, win_pid));
                let attachment = Attachment {
                    id: att_id,
                    connection_id,
                    target: ViewTarget::Window {
                        app_id: win.app_id,
                        window_id,
                    },
                };
                let target = CaptureTargetDescriptor::WindowFamily {
                    attachment: att_id,
                    root_window_id: window_id,
                    member_window_ids: vec![window_id],
                    codec: active_codec,
                    tier: VideoTier::Active,
                };
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Attached {
                        request_id: req.id,
                        attachment,
                        view: ViewInfo::Window(win),
                        selected: true,
                    },
                )
                .await;
                let stream = spawn_stream_task(
                    att_id,
                    target,
                    media_sender.clone(),
                    link.connection.clone(),
                    persistent_video,
                );
                attachment_keyframes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(att_id, stream.force_frame.clone());
                active_streams.insert(att_id, stream);
            }
            Command::ReadWindowAsset { window_id, kind } => {
                let asset = if kind == anyremote_session::WindowAssetKind::Icon {
                    let pid = attachment_windows
                        .values()
                        .find(|w| w.window_id == window_id)
                        .map(|w| w.process_id)
                        .or_else(|| {
                            observer
                                .snapshot_windows()
                                .ok()?
                                .into_iter()
                                .find(|w| w.info.window_id == window_id)
                                .map(|w| w.info.process_id)
                        });
                    pid.and_then(crate::launchers::render_pid_icon_bitmap)
                        .map(anyremote_session::WindowAsset::Icon)
                        .unwrap_or(anyremote_session::WindowAsset::Unavailable(kind))
                } else {
                    anyremote_session::WindowAsset::Unavailable(kind)
                };
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::WindowAsset {
                        request_id: req.id,
                        window_id,
                        asset,
                    },
                )
                .await;
            }
            Command::SetWindowViewport {
                attachment,
                size,
                dpi,
                ..
            } => {
                let effective_dpi = dpi.clamp(72, 384);
                let dpi_scale = f64::from(effective_dpi) / 96.0;
                let target_logical = [
                    (((f64::from(size[0]) / dpi_scale).round() as u32).max(16) & !1).max(16),
                    (((f64::from(size[1]) / dpi_scale).round() as u32).max(16) & !1).max(16),
                ];
                let mut output_size = [
                    ((size[0].max(16)) & !1).max(16),
                    ((size[1].max(16)) & !1).max(16),
                ];
                let mut mode = WindowViewportMode::Adapted;
                if let Some(win) = attachment_windows.get_mut(&attachment) {
                    let b = win.geometry.window;
                    let cur_logical = attachment_viewports
                        .get(&attachment)
                        .map(|(ov, _)| ov.logical_size)
                        .unwrap_or_else(|| {
                            [
                                (((b[2].saturating_sub(b[0]).max(16)) as u32) & !1).max(16),
                                (((b[3].saturating_sub(b[1]).max(16)) as u32) & !1).max(16),
                            ]
                        });
                    let mut actual_logical = cur_logical;
                    if target_logical != cur_logical
                        && let Some(&pid) = attachment_pids.get(&attachment)
                        && let Some(resized) = MacInputInjector::resize_window(
                            pid,
                            Some(win.geometry.capture_origin),
                            target_logical,
                        )
                    {
                        actual_logical = resized;
                    }
                    // Render the video stream at exact 1:1 physical pixels for the client's DPI
                    // so Windows `accept_native_size` matches `picture.crop.size` with zero black bars.
                    output_size = if actual_logical == target_logical {
                        [
                            ((size[0].max(16)) & !1).max(16),
                            ((size[1].max(16)) & !1).max(16),
                        ]
                    } else {
                        [
                            (((f64::from(actual_logical[0]) * dpi_scale).round() as u32).max(16)
                                & !1)
                                .max(16),
                            (((f64::from(actual_logical[1]) * dpi_scale).round() as u32).max(16)
                                & !1)
                                .max(16),
                        ]
                    };
                    let next_rev = win.geometry.layout_revision.saturating_add(1).max(2);
                    let output_rect = [
                        win.geometry.capture_origin[0],
                        win.geometry.capture_origin[1],
                        win.geometry.capture_origin[0] + output_size[0] as i32,
                        win.geometry.capture_origin[1] + output_size[1] as i32,
                    ];
                    win.dpi = effective_dpi;
                    win.monitor_dpi = effective_dpi;
                    win.foreground = true;
                    win.geometry.position_revision = next_rev;
                    win.geometry.layout_revision = next_rev;
                    win.geometry.input_revision = next_rev;
                    win.geometry.window = output_rect;
                    win.geometry.client = output_rect;
                    let ov = WindowOutputOverride {
                        output_size,
                        logical_size: actual_logical,
                        layout_revision: next_rev,
                    };
                    attachment_viewports.insert(attachment, (ov, effective_dpi));
                    let input_scale =
                        f64::from(output_size[0]) / f64::from(actual_logical[0].max(1));
                    let pid = attachment_pids.get(&attachment).copied();
                    attachment_origins
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(attachment, (win.geometry.capture_origin, input_scale, pid));
                    if let Some(stream) = active_streams.get(&attachment) {
                        *stream
                            .output_override
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(ov);
                        stream.force_reconfigure.store(true, Ordering::Release);
                    }
                    let changed_win = win.clone();
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::WindowChanged {
                            window: changed_win,
                            root_translation: None,
                        },
                    )
                    .await;
                } else {
                    mode = WindowViewportMode::Preserved;
                }
                if let Some(stream) = active_streams.get(&attachment) {
                    stream.force_keyframe.store(true, Ordering::Release);
                }
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::WindowViewport {
                        request_id: req.id,
                        attachment,
                        size: output_size,
                        window_dpi: effective_dpi,
                        monitor_dpi: effective_dpi,
                        mode,
                        min_mapping_id: 1,
                        workspace_origin: [0, 0],
                    },
                )
                .await;
            }
            Command::Activate { attachment } => {
                if let Some(mut win) = attachment_windows.get(&attachment).cloned() {
                    if let Some(&pid) = attachment_pids.get(&attachment) {
                        MacInputInjector::activate_window(pid, Some(win.geometry.capture_origin));
                    }
                    // Trigger a lightweight P-frame (`mapping_id + 1`) so `ClientCore::input`
                    // immediately completes `Handshake::Mapping -> Ready` without IDR flicker.
                    if let Some(stream) = active_streams.get(&attachment) {
                        stream.force_frame.store(true, Ordering::Release);
                    }
                    // `ServerEvent::validate()` requires `window.foreground` to match
                    // `ActivationOutcome::Foreground`.
                    win.foreground = true;
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Activation {
                            request_id: req.id,
                            attachment,
                            outcome: ActivationOutcome::Foreground,
                            window: win,
                        },
                    )
                    .await;
                } else {
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::Error {
                            request_id: req.id,
                            attachment: Some(attachment),
                            error: Failure {
                                code: ErrorCode::StaleAttachment,
                                message: "unknown window attachment".into(),
                            },
                        },
                    )
                    .await;
                }
            }
            Command::Resize { attachment, size } => {
                let target_size = [
                    ((size[0].max(16)) & !1).max(16),
                    ((size[1].max(16)) & !1).max(16),
                ];
                let mut actual_size = target_size;
                if let Some(win) = attachment_windows.get_mut(&attachment)
                    && let Some(&pid) = attachment_pids.get(&attachment)
                    && let Some(resized) = MacInputInjector::resize_window(
                        pid,
                        Some(win.geometry.capture_origin),
                        target_size,
                    )
                {
                    actual_size = resized;
                    let b = win.geometry.window;
                    let new_rect = [
                        b[0],
                        b[1],
                        b[0] + resized[0] as i32,
                        b[1] + resized[1] as i32,
                    ];
                    win.geometry.window = new_rect;
                    win.geometry.client = new_rect;
                    if let Some(stream) = active_streams.get(&attachment) {
                        stream.force_reconfigure.store(true, Ordering::Release);
                        stream.force_keyframe.store(true, Ordering::Release);
                    }
                }
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Resized {
                        request_id: req.id,
                        attachment,
                        size: actual_size,
                    },
                )
                .await;
            }
            Command::WindowHitTest {
                attachment,
                mapping_id,
                point,
                ..
            } => {
                let win = attachment_windows.get(&attachment);
                let window_id = win.map(|w| w.window_id).unwrap_or(attachment);
                let scale = win
                    .map(|w| (f64::from(w.dpi.max(96)) / 96.0).clamp(1.0, 4.0))
                    .unwrap_or(2.0);
                // Standard macOS title bar height is 28pt; exclude the left traffic-light
                // button strip (~76pt) so clicks on close/min/zoom remain normal client clicks.
                let titlebar_px = (28.0 * scale).round() as i32;
                let traffic_lights_px = (76.0 * scale).round() as i32;
                let is_caption =
                    point[1] >= 0 && point[1] < titlebar_px && point[0] >= traffic_lights_px;
                let hit = if is_caption {
                    WindowHit::Caption
                } else {
                    WindowHit::Client
                };
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::WindowHitTest {
                        request_id: req.id,
                        attachment,
                        mapping_id,
                        window_id,
                        point,
                        hit,
                        supports_root_drag: false,
                        supports_ordered_release: false,
                        supports_source_landing: false,
                        layout_generation: None,
                        presented_landings: false,
                        preserves_drag_modifiers: false,
                        caption_menu: is_caption,
                    },
                )
                .await;
            }
            Command::SetCursorWatch { enabled } => {
                cursor_watch = enabled;
                if enabled {
                    let (hash, shape) = crate::launchers::read_current_cursor().unwrap_or((
                        1,
                        anyremote_session::CursorShape::Standard(
                            anyremote_session::StandardCursor::Arrow,
                        ),
                    ));
                    last_cursor_hash = Some(hash);
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::CursorChanged {
                            request_id: Some(req.id),
                            shape,
                        },
                    )
                    .await;
                } else {
                    last_cursor_hash = None;
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::CursorChanged {
                            request_id: Some(req.id),
                            shape: anyremote_session::CursorShape::Standard(
                                anyremote_session::StandardCursor::Arrow,
                            ),
                        },
                    )
                    .await;
                }
            }
            Command::SetWindowOcclusion { .. } => {
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::WindowOcclusionSet { request_id: req.id },
                )
                .await;
            }
            Command::RequestKeyframe { attachment } => {
                if let Some(stream) = active_streams.get(&attachment) {
                    stream.force_keyframe.store(true, Ordering::Release);
                }
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::KeyframeRequested {
                        request_id: req.id,
                        attachment,
                    },
                )
                .await;
            }
            Command::Detach { attachment } => {
                if let Some(stream) = active_streams.remove(&attachment) {
                    stream.shutdown();
                }
                attachment_pids.remove(&attachment);
                attachment_windows.remove(&attachment);
                attachment_viewports.remove(&attachment);
                attachment_origins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&attachment);
                attachment_keyframes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&attachment);
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Detached {
                        request_id: req.id,
                        attachment,
                        cleanup: CleanupResult::Complete,
                    },
                )
                .await;
            }
            Command::StartAppAudio {
                attachment,
                profile,
            } => {
                if let Some(old) = active_audio.take() {
                    old.shutdown();
                }
                let generation = next_audio_generation;
                next_audio_generation += 1;
                let target_pid = attachment_pids.get(&attachment).copied();
                match start_audio_stream(
                    attachment,
                    generation,
                    profile,
                    target_pid,
                    audio_sender.clone(),
                ) {
                    Ok(stream) => {
                        active_audio = Some(stream);
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::AppAudioStarted {
                                request_id: req.id,
                                attachment,
                                generation,
                                profile,
                            },
                        )
                        .await;
                    }
                    Err(err) => {
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::Error {
                                request_id: req.id,
                                attachment: Some(attachment),
                                error: Failure {
                                    code: ErrorCode::SourceClosed,
                                    message: err.to_string(),
                                },
                            },
                        )
                        .await;
                    }
                }
            }
            Command::StartSessionMicrophone { profile } => {
                match crate::audio::MacVirtualMicSink::open_detected() {
                    Ok(sink) => {
                        let generation = next_mic_generation;
                        next_mic_generation += 1;
                        *active_virtual_mic.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((generation, sink));
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::SessionMicrophoneStarted {
                                request_id: req.id,
                                generation,
                                profile,
                            },
                        )
                        .await;
                    }
                    Err(err) => {
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::Error {
                                request_id: req.id,
                                attachment: None,
                                error: Failure {
                                    code: ErrorCode::Unavailable,
                                    message: format!("virtual microphone unavailable: {err:?}"),
                                },
                            },
                        )
                        .await;
                    }
                }
            }
            Command::StopSessionMicrophone { generation } => {
                {
                    let mut guard = active_virtual_mic.lock().unwrap_or_else(|e| e.into_inner());
                    if guard
                        .as_ref()
                        .is_some_and(|(g, _)| generation == 0 || *g == generation)
                    {
                        *guard = None;
                    }
                }
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::SessionMicrophoneStopped {
                        request_id: Some(req.id),
                        generation,
                        reason: None,
                    },
                )
                .await;
            }
            Command::StopAppAudio {
                attachment,
                generation,
            } => {
                if let Some(old) = active_audio.take() {
                    if old.attachment == attachment
                        && (generation == 0 || old.generation == generation)
                    {
                        old.shutdown();
                    } else {
                        active_audio = Some(old);
                    }
                }
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::AppAudioStopped {
                        request_id: Some(req.id),
                        attachment,
                        generation,
                        reason: None,
                    },
                )
                .await;
            }
            _ => {
                let _ = write_message(
                    &mut ctrl_send,
                    &ServerEvent::Error {
                        request_id: req.id,
                        attachment: None,
                        error: Failure {
                            code: ErrorCode::Unavailable,
                            message: "command not supported by macOS host".into(),
                        },
                    },
                )
                .await;
            }
        }
    }

    if let Some(audio) = active_audio.take() {
        audio.shutdown();
    }
    for (_, stream) in active_streams.drain() {
        stream.shutdown();
    }
    *active_virtual_mic.lock().unwrap_or_else(|e| e.into_inner()) = None;
    mic_rx_task.abort();
    clipboard_task.abort();
    input_task.abort();
    Ok(())
}

fn spawn_clipboard_sync_task(connection: quinn::Connection) -> tokio::task::JoinHandle<()> {
    let state = Arc::new(ClipboardSyncState::new(Box::new(MacHostClipboard::new())));
    tokio::spawn(async move {
        let mut child_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        while let Ok(client_stream) = ClientStream::accept(&connection).await {
            let ClientStream::ClipboardSync(mut stream) = client_stream else {
                continue;
            };
            let state_cl = state.clone();
            let conn_cl = connection.clone();
            child_tasks.push(tokio::spawn(async move {
                let Ok(open) = stream.read_open().await else {
                    return;
                };
                match open {
                    StreamOpen::Offers => {
                        let (mut offer_send, mut offer_recv) = stream.into_parts();
                        let state_rx = state_cl.clone();
                        let conn_rx = conn_cl.clone();
                        let rx_task = tokio::spawn(async move {
                            while let Ok(msg) =
                                read_message::<_, OfferMessage>(&mut offer_recv).await
                            {
                                if let OfferMessage::Offer(offer) = msg {
                                    if !offer.files.is_empty() {
                                        let total_bytes: u64 = offer
                                            .files
                                            .iter()
                                            .filter(|e| !e.is_dir)
                                            .try_fold(0u64, |acc, e| acc.checked_add(e.size))
                                            .unwrap_or(u64::MAX);
                                        let all_top_files = offer
                                            .files
                                            .iter()
                                            .all(|e| !e.is_dir && !e.rel_path.contains('/'));
                                        if total_bytes > LAZY_FILE_PROMISE_THRESHOLD_BYTES
                                            && all_top_files
                                        {
                                            let items: Vec<(u32, String)> = offer
                                                .files
                                                .iter()
                                                .enumerate()
                                                .map(|(i, e)| (i as u32, e.rel_path.clone()))
                                                .collect();
                                            let conn_lazy = conn_rx.clone();
                                            let rt_handle = tokio::runtime::Handle::current();
                                            let fetcher: crate::clipboard::HostFilePromiseFetcher =
                                                Arc::new(move |gen_id, idx, dest| {
                                                    rt_handle
                                                        .block_on(
                                                            stream_single_remote_file_to_path(
                                                                &conn_lazy, gen_id, idx, dest,
                                                            ),
                                                        )
                                                        .is_ok()
                                                });
                                            let _ = state_rx.apply_remote_file_promises(
                                                offer.generation,
                                                &items,
                                                fetcher,
                                            );
                                        } else if let Ok(paths) =
                                            fetch_remote_clipboard_files(&conn_rx, &offer).await
                                            && !paths.is_empty()
                                        {
                                            let _ = state_rx.apply_remote_files(&paths);
                                        }
                                        continue;
                                    }
                                    // Prefer Text > Image > Html > Rtf for direct pasteboard hydration.
                                    let preferred = [
                                        ClipboardFormat::Text,
                                        ClipboardFormat::Image,
                                        ClipboardFormat::Html,
                                        ClipboardFormat::Rtf,
                                    ]
                                    .into_iter()
                                    .find(|fmt| offer.formats.contains(fmt));
                                    if let Some(format) = preferred {
                                        let fetch_open = StreamOpen::FetchFormat {
                                            generation: offer.generation,
                                            format,
                                        };
                                        if let Ok(mut fetch) =
                                            clipboard_sync::Stream::open(&conn_rx, &fetch_open)
                                                .await
                                            && let Ok(FetchReply::Ok { size }) =
                                                read_message::<_, FetchReply>(fetch.recv_mut())
                                                    .await
                                            && size > 0
                                            && size <= format.max_bytes()
                                        {
                                            let mut buf = vec![0u8; size as usize];
                                            if fetch.recv_mut().read_exact(&mut buf).await.is_ok() {
                                                let _ = state_rx.apply_remote_format(format, &buf);
                                                fetch.complete();
                                            }
                                        }
                                    }
                                }
                            }
                        });

                        // macOS `NSPasteboard` has no kernel push notification; checking
                        // the integer `changeCount` every 250 ms is Apple's documented pattern.
                        let mut interval = tokio::time::interval(Duration::from_millis(250));
                        loop {
                            interval.tick().await;
                            if let Some(msg) = state_cl.poll_local_change()
                                && write_message(&mut offer_send, &msg).await.is_err()
                            {
                                break;
                            }
                        }
                        rx_task.abort();
                    }
                    StreamOpen::FetchFormat { generation, format } => {
                        if let Some(bytes) = state_cl.fetch_local_format(generation, format) {
                            let reply = FetchReply::Ok {
                                size: bytes.len() as u64,
                            };
                            if write_message(stream.send_mut(), &reply).await.is_ok()
                                && stream.send_mut().write_all(&bytes).await.is_ok()
                            {
                                let _ = stream.send_mut().finish();
                                stream.complete();
                            }
                        } else {
                            let _ =
                                write_message(stream.send_mut(), &FetchReply::Unavailable).await;
                            let _ = stream.send_mut().finish();
                            stream.complete();
                        }
                    }
                    StreamOpen::FetchFile {
                        generation,
                        index,
                        offset,
                    } => {
                        if let Some(path) = state_cl.fetch_local_file(generation, index)
                            && serve_local_clipboard_file(&mut stream, &path, offset)
                                .await
                                .is_ok()
                        {
                            stream.complete();
                        } else {
                            let _ =
                                write_message(stream.send_mut(), &FetchReply::Unavailable).await;
                            let _ = stream.send_mut().finish();
                            stream.complete();
                        }
                    }
                }
            }));
        }
        for t in child_tasks {
            t.abort();
        }
    })
}

const LAZY_FILE_PROMISE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;
const MAX_AUTO_STAGED_CLIPBOARD_BYTES: u64 = LAZY_FILE_PROMISE_THRESHOLD_BYTES;

async fn stream_single_remote_file_to_path(
    conn: &quinn::Connection,
    generation: u64,
    index: u32,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    use std::io::Write as _;

    let open = StreamOpen::FetchFile {
        generation,
        index,
        offset: 0,
    };
    let mut fetch = clipboard_sync::Stream::open(conn, &open).await?;
    let FetchReply::Ok { size } = read_message::<_, FetchReply>(fetch.recv_mut()).await? else {
        anyhow::bail!("remote clipboard file unavailable");
    };
    anyhow::ensure!(
        size <= clipboard_sync::MAX_VIRTUAL_FILE_BYTES,
        "remote clipboard file exceeds protocol limit"
    );
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = std::fs::File::create(dest)?;
    let mut buf = vec![0u8; clipboard_sync::CHUNK_BYTES];
    let mut left = size;
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = fetch.recv_mut().read(&mut buf[..want]).await?.unwrap_or(0);
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        left -= n as u64;
    }
    out.flush()?;
    fetch.complete();
    Ok(())
}

async fn serve_local_clipboard_file(
    stream: &mut clipboard_sync::Stream,
    path: &std::path::Path,
    offset: u64,
) -> anyhow::Result<()> {
    use std::io::{Read as _, Seek as _};

    let meta = std::fs::metadata(path)?;
    anyhow::ensure!(meta.is_file(), "requested clipboard entry is not a file");
    let total = meta.len();
    anyhow::ensure!(offset <= total, "requested offset exceeds file size");
    let remaining = total - offset;

    let mut file = std::fs::File::open(path)?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))?;
    }
    write_message(stream.send_mut(), &FetchReply::Ok { size: remaining }).await?;
    let mut buf = vec![0u8; clipboard_sync::CHUNK_BYTES];
    let mut left = remaining;
    while left > 0 {
        let to_read = (left as usize).min(buf.len());
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        stream.send_mut().write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    let _ = stream.send_mut().finish();
    Ok(())
}

async fn fetch_remote_clipboard_files(
    conn: &quinn::Connection,
    offer: &anyremote_session::clipboard_sync::ClipboardOffer,
) -> anyhow::Result<Vec<std::path::PathBuf>> {
    use anyremote_session::exchange::valid_relative_path;
    use std::io::Write as _;

    let total_bytes: u64 = offer
        .files
        .iter()
        .filter(|e| !e.is_dir)
        .try_fold(0u64, |acc, e| acc.checked_add(e.size))
        .unwrap_or(u64::MAX);
    anyhow::ensure!(
        total_bytes <= MAX_AUTO_STAGED_CLIPBOARD_BYTES,
        "remote clipboard file batch exceeds auto-stage limit"
    );

    let stage_root = std::env::temp_dir().join(format!(
        "anyremote-macos-host-clip-{}-g{}",
        std::process::id(),
        offer.generation
    ));
    let _ = std::fs::remove_dir_all(&stage_root);
    std::fs::create_dir_all(&stage_root)?;

    let mut top_level = Vec::new();
    let mut seen_top = std::collections::HashSet::new();

    for (idx, entry) in offer.files.iter().enumerate() {
        if !valid_relative_path(&entry.rel_path) {
            continue;
        }
        let dest = stage_root.join(&entry.rel_path);
        if let Some(first) = entry.rel_path.split('/').next()
            && seen_top.insert(first.to_owned())
        {
            top_level.push(stage_root.join(first));
        }
        if entry.is_dir {
            std::fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let open = StreamOpen::FetchFile {
            generation: offer.generation,
            index: idx as u32,
            offset: 0,
        };
        let mut fetch = clipboard_sync::Stream::open(conn, &open).await?;
        let FetchReply::Ok { size } = read_message::<_, FetchReply>(fetch.recv_mut()).await? else {
            continue;
        };
        anyhow::ensure!(
            size <= MAX_AUTO_STAGED_CLIPBOARD_BYTES,
            "remote clipboard file exceeds limit"
        );
        let mut out = std::fs::File::create(&dest)?;
        let mut buf = vec![0u8; clipboard_sync::CHUNK_BYTES];
        let mut left = size;
        while left > 0 {
            let want = (left as usize).min(buf.len());
            let n = fetch.recv_mut().read(&mut buf[..want]).await?.unwrap_or(0);
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
        out.flush()?;
        fetch.complete();
    }
    Ok(top_level)
}

fn start_audio_stream(
    attachment: u64,
    generation: u64,
    profile: AudioProfile,
    target_pid: Option<u32>,
    mut audio_sender: AudioSender,
) -> Result<ActiveAudioStream, HostError> {
    let packetizer = MacAudioPacketizer::new(attachment, generation, profile)?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioPacket>(16);
    let sink = Box::new(QuicAudioPcmSink { packetizer, tx });
    let mut backend = MacAudioCaptureBackend::new();
    if attachment != SESSION_AUDIO_ATTACHMENT
        && let Some(pid) = target_pid
    {
        backend.start_app_loopback(pid, sink)?;
    } else {
        backend.start_session_loopback(sink)?;
    }

    let task = tokio::spawn(async move {
        while let Some(pkt) = rx.recv().await {
            if matches!(audio_sender.try_send_datagram(&pkt), Ok(true)) {
                continue;
            }
            let deadline = Instant::now() + Duration::from_millis(200);
            let _ = audio_sender.start_app(&pkt, deadline).await;
        }
    });

    Ok(ActiveAudioStream {
        attachment,
        generation,
        backend,
        task,
    })
}

fn spawn_stream_task(
    attachment_id: u64,
    target: CaptureTargetDescriptor,
    mut media_sender: anyremote_session::MediaSender,
    connection: quinn::Connection,
    persistent_stream: bool,
) -> ActiveStream {
    let stop = Arc::new(AtomicBool::new(false));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let force_frame = Arc::new(AtomicBool::new(false));
    let force_reconfigure = Arc::new(AtomicBool::new(false));
    let output_override: Arc<Mutex<Option<WindowOutputOverride>>> = Arc::new(Mutex::new(None));
    let stop_flag = stop.clone();
    let kf_flag = force_keyframe.clone();
    let frame_flag = force_frame.clone();
    let reconfig_flag = force_reconfigure.clone();
    let override_handle = output_override.clone();
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<VideoFrame>(2);

    // Run blocking ScreenCaptureKit Condvar waits + VideoToolbox hardware encoding
    // on a dedicated OS thread so QUIC async I/O is never stalled.
    let _encoder_thread = std::thread::Builder::new()
        .name(format!("anyremote-macos-enc-{attachment_id}"))
        .spawn(move || {
            let mut pipeline = MacHostMediaPipeline::new();
            if pipeline.configure_target(&target).is_err() {
                return;
            }
            let fallback_interval = Duration::from_millis(16);
            let mut consecutive_errors = 0u32;
            while !stop_flag.load(Ordering::Acquire) {
                if reconfig_flag.swap(false, Ordering::AcqRel) {
                    let next_ov = *override_handle.lock().unwrap_or_else(|e| e.into_inner());
                    pipeline.set_window_output_override(next_ov);
                    let _ = pipeline.configure_target(&target);
                }
                let need_kf = kf_flag.swap(false, Ordering::AcqRel);
                let need_frame = frame_flag.swap(false, Ordering::AcqRel);
                let deadline = Instant::now() + Duration::from_millis(250);
                match pipeline.encode_next_frame_with_options(need_kf, need_frame, deadline) {
                    Ok(Some(packet)) => {
                        consecutive_errors = 0;
                        let frame = VideoFrame {
                            header: packet.header,
                            h264: packet.bitstream.to_vec(),
                            alpha: packet.alpha.map(|a| a.to_vec()),
                        };
                        if frame_tx.blocking_send(frame).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        consecutive_errors = 0;
                    }
                    Err(HostError::SourceClosed) => break,
                    Err(err) => {
                        consecutive_errors += 1;
                        eprintln!(
                            "[anyremote-host-macos] encode error on attachment {attachment_id} (#{consecutive_errors}): {err}"
                        );
                        if consecutive_errors >= 5 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                if !pipeline.is_zero_copy_sck_active() {
                    std::thread::sleep(fallback_interval);
                }
            }
        });

    let send_stop = stop.clone();
    let task = tokio::spawn(async move {
        if persistent_stream
            && let Ok(stream) =
                VideoStreamSender::open(&connection, true, Instant::now() + Duration::from_secs(2))
                    .await
        {
            let (mut writer, mut acks) = stream.split();
            let ack_task = tokio::spawn(async move {
                while matches!(acks.recv_ack().await, Ok(Some(_))) {}
                acks.finish();
            });
            while !send_stop.load(Ordering::Acquire) {
                let Some(frame) = frame_rx.recv().await else {
                    break;
                };
                let deadline = Instant::now() + Duration::from_secs(2);
                if writer.write_frame(frame, deadline).await.is_err() {
                    send_stop.store(true, Ordering::Release);
                    break;
                }
            }
            writer.finish();
            ack_task.abort();
            return;
        }

        while !send_stop.load(Ordering::Acquire) {
            let Some(frame) = frame_rx.recv().await else {
                break;
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            if media_sender.send(&frame, deadline).await.is_err() {
                send_stop.store(true, Ordering::Release);
                break;
            }
        }
    });

    ActiveStream {
        stop,
        force_keyframe,
        force_frame,
        force_reconfigure,
        output_override,
        task,
    }
}

fn reject_input(message: impl ToString) -> InputOutcome {
    InputOutcome::Rejected {
        error: Failure {
            code: ErrorCode::InputRejected,
            message: message.to_string(),
        },
    }
}

fn apply_input_command(
    kb: &mut KeyboardReceiver<MacInputInjector>,
    injector: &mut MacInputInjector,
    text_host: &mut MacRemoteTextHost,
    buttons: &mut Buttons,
    (origin, input_scale, target_pid): ([i32; 2], f64, Option<u32>),
    cmd: &InputCommand,
) -> (Option<u64>, InputOutcome) {
    let scale = if input_scale.is_finite() && input_scale > 0.0 {
        input_scale
    } else {
        1.0
    };
    let to_screen = |point: [i32; 2]| -> [f64; 2] {
        [
            f64::from(origin[0]) + f64::from(point[0]) / scale,
            f64::from(origin[1]) + f64::from(point[1]) / scale,
        ]
    };
    let ensure_front_for_click = |screen: [f64; 2]| {
        if let Some(pid) = target_pid {
            // Window mode: raise the mapped window if another macOS window is covering it.
            if let Some((top_pid, _)) = MacDesktopObserver::window_at_point(screen[0], screen[1])
                && top_pid != pid
            {
                MacInputInjector::activate_window(pid, Some(origin));
            }
        } else if let Some((top_pid, top_origin)) =
            MacDesktopObserver::window_at_point(screen[0], screen[1])
        {
            // Desktop mode: bring the clicked window's application to frontmost so
            // unfocused windows become active on click under `kCGSessionEventTap`.
            MacInputInjector::activate_window(top_pid, Some(top_origin));
        }
    };
    match cmd {
        InputCommand::Text { command, .. } => {
            match text_host.apply_text_command(MacWindowHandle(0), command) {
                Ok(TextOutcome::Applied | TextOutcome::Cleaned(_)) => {
                    (None, InputOutcome::Accepted)
                }
                Ok(TextOutcome::Rejected { reason }) => (None, reject_input(reason)),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::Keyboard { sequence, events } => {
            // Skip exotic Windows-only keys with no macOS kVK mapping so pressing one
            // never returns `InputOutcome::Rejected` and invalidates the input epoch.
            let native_events: Vec<anyremote_input::KeyboardEvent> = events
                .iter()
                .cloned()
                .map(Into::into)
                .filter(|ev| match ev {
                    anyremote_input::KeyboardEvent::KeyboardReset { .. } => true,
                    anyremote_input::KeyboardEvent::KeyEvent { key, .. } => {
                        MacInputInjector::supports_key(*key)
                    }
                })
                .collect();
            if native_events.is_empty() {
                return (Some(*sequence), InputOutcome::Accepted);
            }
            match kb.apply(*sequence, &native_events) {
                Ok(_) => (Some(*sequence), InputOutcome::Accepted),
                Err(err) => {
                    eprintln!("[anyremote-host-macos] keyboard input rejected: {err}");
                    (Some(*sequence), reject_input(err))
                }
            }
        }
        InputCommand::BeginClick {
            sequence,
            epoch,
            point,
            button,
            ..
        } => {
            // Synchronize keyboard epoch with `BeginClick` so `ClientCore::input`
            // accepts the ACK (`state.epoch == self.epoch && state.synchronized`).
            let reset = [anyremote_input::KeyboardEvent::KeyboardReset { epoch: *epoch }];
            if let Err(err) = kb.apply(*sequence, &reset) {
                eprintln!("[anyremote-host-macos] BeginClick reset rejected: {err}");
                return (Some(*sequence), reject_input(err));
            }
            let screen = to_screen(*point);
            ensure_front_for_click(screen);
            let _ = injector.move_pointer(screen, false);
            injector.set_cursor_point(screen);
            let btn: Button = (*button).into();
            match buttons.set(btn, true, injector) {
                Ok(()) => (Some(*sequence), InputOutcome::Accepted),
                Err(err) => {
                    eprintln!("[anyremote-host-macos] BeginClick button rejected: {err}");
                    (Some(*sequence), reject_input(err))
                }
            }
        }
        InputCommand::Button {
            point,
            button,
            down,
            ..
        } => {
            let screen = to_screen(*point);
            if *down {
                ensure_front_for_click(screen);
            }
            let _ = injector.move_pointer(screen, !*down && buttons.contains(Button::Left));
            injector.set_cursor_point(screen);
            let btn: Button = (*button).into();
            match buttons.set(btn, *down, injector) {
                Ok(()) => (None, InputOutcome::Accepted),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::PointerMove { point, .. } | InputCommand::Hover { point, .. } => {
            let left_drag = buttons.contains(Button::Left);
            match injector.move_pointer(to_screen(*point), left_drag) {
                Ok(()) => (None, InputOutcome::Accepted),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::Wheel {
            point,
            delta,
            horizontal,
            ..
        }
        | InputCommand::HoverWheel {
            point,
            delta,
            horizontal,
            ..
        } => {
            let _ = injector.move_pointer(to_screen(*point), buttons.contains(Button::Left));
            match injector.scroll(i32::from(*delta), *horizontal) {
                Ok(()) => (None, InputOutcome::Accepted),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::Release => {
            let _ = kb.release_all();
            let _ = buttons.release_all(injector);
            (None, InputOutcome::Accepted)
        }
        _ => (None, InputOutcome::Accepted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{Identity, MediaPacket, RequestId, connect, generate_identity_pair};

    #[tokio::test]
    async fn macos_host_server_streams_real_videotoolbox_h264_over_quic_loopback() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-macos-host-quic-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        generate_identity_pair(&dir).expect("mTLS identity pair");
        let server_id: Identity =
            serde_json::from_str(&std::fs::read_to_string(dir.join("server.json")).unwrap())
                .unwrap();
        let client_id: Identity =
            serde_json::from_str(&std::fs::read_to_string(dir.join("client.json")).unwrap())
                .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let trust = ServerTrust::legacy_identity(server_id);
        let mut host =
            MacHostServer::bind("127.0.0.1:0".parse().unwrap(), trust).expect("bind MacHostServer");
        let addr = host.local_addr().unwrap();
        let active_clients = host.active_clients_handle();
        let change_events = Arc::new(AtomicU64::new(0));
        let change_events_cb = change_events.clone();
        host.set_on_clients_changed(move || {
            change_events_cb.fetch_add(1, Ordering::AcqRel);
        });

        let server_task = tokio::spawn(async move {
            let _ = host.serve_next_client(1).await;
            host.close();
        });

        let mut link = connect(addr, &client_id).await.expect("QUIC connect");
        let welcome: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        welcome.validate().expect("Welcome valid");
        assert!(matches!(welcome, ServerEvent::Welcome { .. }));
        assert_eq!(active_clients.lock().unwrap().len(), 1);
        assert!(change_events.load(Ordering::Acquire) >= 1);

        let session_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        session_ev.validate().expect("WindowsSessionChanged valid");
        assert!(matches!(
            session_ev,
            ServerEvent::WindowsSessionChanged { .. }
        ));
        let desktop_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        desktop_ev.validate().expect("InputDesktopChanged valid");
        assert!(matches!(
            desktop_ev,
            ServerEvent::InputDesktopChanged { .. }
        ));
        let ready_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        ready_ev.validate().expect("InputDesktopReady valid");
        assert!(matches!(ready_ev, ServerEvent::InputDesktopReady { .. }));

        let displays_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        displays_ev.validate().expect("DisplaysChanged valid");
        let ServerEvent::DisplaysChanged { displays } = displays_ev else {
            panic!("expected DisplaysChanged, got {displays_ev:?}");
        };
        assert!(!displays.is_empty());
        let display_id = displays[0].display_id;

        // Verify ListWindows + Attach + SetWindowViewport + Activate all pass `ServerEvent::validate()`.
        write_message(
            &mut link.control.send,
            &ControlRequest {
                id: RequestId::new(11).unwrap(),
                command: Command::ListWindows,
            },
        )
        .await
        .unwrap();
        let list_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        list_ev.validate().expect("Windows valid");
        if let ServerEvent::Windows { windows, .. } = list_ev
            && let Some(first_win) = windows.first()
        {
            write_message(
                &mut link.control.send,
                &ControlRequest {
                    id: RequestId::new(12).unwrap(),
                    command: Command::Attach {
                        window_id: first_win.window_id,
                    },
                },
            )
            .await
            .unwrap();
            let win_att: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
            win_att.validate().expect("Window Attached valid");
            let ServerEvent::Attached {
                attachment: win_attachment,
                ..
            } = win_att
            else {
                panic!("expected Window Attached");
            };
            write_message(
                &mut link.control.send,
                &ControlRequest {
                    id: RequestId::new(13).unwrap(),
                    command: Command::SetWindowViewport {
                        workspace: None,
                        attachment: win_attachment.id,
                        size: [800, 600],
                        dpi: 96,
                    },
                },
            )
            .await
            .unwrap();
            let changed_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
            changed_ev.validate().expect("WindowChanged valid");
            assert!(matches!(changed_ev, ServerEvent::WindowChanged { .. }));
            let vp_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
            vp_ev.validate().expect("WindowViewport valid");
            assert!(matches!(vp_ev, ServerEvent::WindowViewport { .. }));
            write_message(
                &mut link.control.send,
                &ControlRequest {
                    id: RequestId::new(14).unwrap(),
                    command: Command::Activate {
                        attachment: win_attachment.id,
                    },
                },
            )
            .await
            .unwrap();
            let act_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
            act_ev.validate().expect("Activation valid");
            write_message(
                &mut link.control.send,
                &ControlRequest {
                    id: RequestId::new(15).unwrap(),
                    command: Command::Detach {
                        attachment: win_attachment.id,
                    },
                },
            )
            .await
            .unwrap();
            let det_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
            det_ev.validate().expect("Window Detached valid");
        }

        // Negotiate HEVC downlink video and verify a real VideoToolbox HEVC IRAP arrives over QUIC.
        let cfg_video = ControlRequest {
            id: RequestId::new(10).unwrap(),
            command: Command::ConfigureVideo {
                codec: VideoCodec::Hevc,
                persistent_stream: false,
            },
        };
        write_message(&mut link.control.send, &cfg_video)
            .await
            .unwrap();
        let configured = read_message::<_, ServerEvent>(&mut link.control.recv)
            .await
            .unwrap();
        assert!(matches!(
            configured,
            ServerEvent::VideoConfigured {
                codec: VideoCodec::Hevc,
                ..
            }
        ));

        // Attach to the live macOS display and verify a real VideoToolbox HEVC IRAP arrives over QUIC.
        let attach_req = ControlRequest {
            id: RequestId::new(1).unwrap(),
            command: Command::AttachDesktop { display_id },
        };
        write_message(&mut link.control.send, &attach_req)
            .await
            .unwrap();
        let attached: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        let ServerEvent::Attached { attachment, .. } = attached else {
            panic!("expected Attached, got {attached:?}");
        };

        let mut media_recv = link.media_receiver();
        let frame = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let packet = media_recv.recv_packet().await.expect("media packet");
                if let MediaPacket::Video(frame) = packet
                    && frame.header.attachment == attachment.id
                {
                    return frame;
                }
            }
        })
        .await
        .expect("media frame timeout");
        assert_eq!(frame.header.attachment, attachment.id);
        assert_eq!(frame.header.codec, VideoCodec::Hevc);
        assert!(frame.header.keyframe);
        assert!(!frame.h264.is_empty());
        frame.validate().expect("HEVC frame passes wire validation");

        // Detach cleanly.
        let detach_req = ControlRequest {
            id: RequestId::new(2).unwrap(),
            command: Command::Detach {
                attachment: attachment.id,
            },
        };
        write_message(&mut link.control.send, &detach_req)
            .await
            .unwrap();
        let detached: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        assert!(matches!(detached, ServerEvent::Detached { .. }));

        // Verify session-wide Opus10 audio start/stop control handshake over QUIC.
        let start_audio = ControlRequest {
            id: RequestId::new(3).unwrap(),
            command: Command::StartAppAudio {
                attachment: SESSION_AUDIO_ATTACHMENT,
                profile: AudioProfile::Opus10,
            },
        };
        write_message(&mut link.control.send, &start_audio)
            .await
            .unwrap();
        let audio_started: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        let ServerEvent::AppAudioStarted {
            attachment: audio_att,
            generation: audio_gen,
            profile: audio_profile,
            ..
        } = audio_started
        else {
            panic!("expected AppAudioStarted, got {audio_started:?}");
        };
        assert_eq!(audio_att, SESSION_AUDIO_ATTACHMENT);
        assert_eq!(audio_profile, AudioProfile::Opus10);

        let stop_audio = ControlRequest {
            id: RequestId::new(4).unwrap(),
            command: Command::StopAppAudio {
                attachment: audio_att,
                generation: audio_gen,
            },
        };
        write_message(&mut link.control.send, &stop_audio)
            .await
            .unwrap();
        let audio_stopped: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
        assert!(matches!(audio_stopped, ServerEvent::AppAudioStopped { .. }));

        drop(link);
        let _ = server_task.await;
        assert!(active_clients.lock().unwrap().is_empty());
        assert!(change_events.load(Ordering::Acquire) >= 2);
    }

    #[tokio::test]
    async fn online_pairing_succeeds_while_another_client_is_connected() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-macos-concurrent-pair-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let server_id = Identity::generate_server().unwrap();
        let trust = ServerTrust::open_directory(server_id, "macOS Test Host", dir.clone()).unwrap();
        let (_auth, bundle) = trust
            .issue_pairing_bundle("Existing Client", vec!["127.0.0.1:24946".to_owned()])
            .unwrap();
        let existing_client_id = bundle.identity;

        let mut host = MacHostServer::bind("127.0.0.1:0".parse().unwrap(), trust.clone())
            .expect("bind MacHostServer");
        let addr = host.local_addr().unwrap();
        let active_clients = host.active_clients_handle();

        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let next_conn_id = Arc::new(AtomicU64::new(1));

        let stop_srv = stop.clone();
        let shutdown_srv = shutdown.clone();
        let next_id_srv = next_conn_id.clone();
        let server_task = tokio::spawn(async move {
            host.serve_until_shutdown(stop_srv, shutdown_srv, next_id_srv)
                .await;
        });

        // 1. Keep an authenticated client connected and active.
        let mut existing_link = connect(addr, &existing_client_id)
            .await
            .expect("existing client connect");
        let welcome: ServerEvent = read_message(&mut existing_link.control.recv)
            .await
            .expect("welcome");
        assert!(matches!(welcome, ServerEvent::Welcome { .. }));
        assert_eq!(active_clients.lock().unwrap().len(), 1);

        // 2. While the existing client remains connected, issue a pairing code and pair a new client.
        let issued = trust
            .issue_pairing_code(std::time::Duration::from_secs(60))
            .expect("issue pairing code");
        let paired = anyremote_session::pair_online(
            addr,
            &issued.code,
            Some(trust.server_fingerprint()),
            "Windows Pairing Client",
        )
        .await
        .expect("online pairing must succeed while another client is connected");
        assert_eq!(paired.server_name, "macOS Test Host");

        // 3. The newly paired client can also connect concurrently.
        let mut second_link = connect(addr, &paired.identity)
            .await
            .expect("second client connect");
        let second_welcome: ServerEvent = read_message(&mut second_link.control.recv)
            .await
            .expect("second welcome");
        assert!(matches!(second_welcome, ServerEvent::Welcome { .. }));
        assert_eq!(active_clients.lock().unwrap().len(), 2);

        stop.store(true, Ordering::Release);
        shutdown.notify_waiters();
        let _ = server_task.await;
        drop(existing_link);
        drop(second_link);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
