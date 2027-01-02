//! Authenticated QUIC mTLS macOS host server (`MacHostServer`) wiring
//! `MacDesktopObserver`, `MacSessionAuthority`, `MacHostMediaPipeline`, and
//! `MacInputInjector` onto `anyremote_session::Server` with live video
//! streaming and full input ownership cleanup.

use crate::{
    authority::MacSessionAuthority,
    input::MacInputInjector,
    media::WindowOutputOverride,
    observer::{MacDesktopObserver, MacWindowHandle},
    text::MacRemoteTextHost,
};
use anyhow::Result;
use anyremote_host_core::{CaptureTargetDescriptor, DesktopObserver, RemoteTextHost, VideoTier};
use anyremote_input::{Button, Buttons, KeyboardReceiver};
use anyremote_session::{
    ActivationOutcome, AppInfo, AppState, Attachment, CleanupResult, Command, ControlRequest,
    ErrorCode, Failure, InputCommand, InputDesktopState, InputRequest, InputSnapshot,
    PROTOCOL_VERSION, Server, ServerEvent, ServerTrust, ViewInfo, ViewTarget, WindowHit,
    WindowInfo, WindowViewportMode, WindowsSessionInfo, WindowsSessionState, audio::AudioPacket,
    media::VideoCodec, read_message, write_message,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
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

mod clipboard_loop;
mod input_loop;
mod media_loop;
#[cfg(test)]
mod tests;

use clipboard_loop::spawn_clipboard_sync_task;
use input_loop::apply_input_command;
use media_loop::{ActiveAudioStream, ActiveStream, spawn_stream_task, start_audio_stream};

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

pub(super) fn build_welcome(connection_id: u64, has_virtual_mic: bool) -> ServerEvent {
    ServerEvent::Welcome {
        version: PROTOCOL_VERSION,
        session_id: 1,
        connection_id,
        clipboard_exchange: false,
        app_audio: true,
        app_audio_opus10: true,
        session_audio: true,
        microphone: has_virtual_mic,
        microphone_session: has_virtual_mic,
        window_mode_control: true,
        window_close: true,
        desktop_text: true,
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

    let welcome = build_welcome(connection_id, has_virtual_mic);
    write_message(&mut ctrl_send, &welcome).await?;
    if has_virtual_mic {
        write_message(
            &mut ctrl_send,
            &ServerEvent::MicrophoneDemand { active: true },
        )
        .await?;
    }

    let mut authority = crate::authority::MacSessionAuthority::new();
    let perms = {
        use anyremote_host_core::SessionAuthority as _;
        authority.check_permissions()
    };
    if let Some(detail) = perms.detail {
        eprintln!("[anyremote-host-macos] permission notice: {detail}");
    }
    let mut input_desktop_state = {
        use anyremote_host_core::SessionAuthority as _;
        authority.input_desktop_state()
    };
    let mut input_desktop_revision = 1u64;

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
            revision: input_desktop_revision,
            state: input_desktop_state,
        },
    )
    .await?;
    if input_desktop_state == InputDesktopState::DefaultActive {
        write_message(
            &mut ctrl_send,
            &ServerEvent::InputDesktopReady {
                revision: input_desktop_revision,
            },
        )
        .await?;
    }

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
    let mut active_audios: HashMap<u64, ActiveAudioStream> = HashMap::new();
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
                    && let Some((gen_id, sink)) = guard.as_mut()
                    && audio_pkt.header().generation == *gen_id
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
                // System wake or screen unlock: re-check session authority state,
                // rebuild active SCStream capture sessions, and emit a fresh IDR keyframe.
                let next_desktop_state = {
                    use anyremote_host_core::SessionAuthority as _;
                    authority.input_desktop_state()
                };
                if next_desktop_state != input_desktop_state {
                    input_desktop_state = next_desktop_state;
                    input_desktop_revision = input_desktop_revision.saturating_add(1);
                    if write_message(
                        &mut ctrl_send,
                        &ServerEvent::InputDesktopChanged {
                            revision: input_desktop_revision,
                            state: input_desktop_state,
                        },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                    if input_desktop_state == InputDesktopState::DefaultActive
                        && write_message(
                            &mut ctrl_send,
                            &ServerEvent::InputDesktopReady {
                                revision: input_desktop_revision,
                            },
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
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
                            || updated.geometry.window != old.geometry.window
                            || updated.foreground != old.foreground)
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
                let codec_changed = active_codec != codec;
                active_codec = codec;
                persistent_video = persistent_stream;
                if codec_changed {
                    for stream in active_streams.values() {
                        *stream
                            .codec_override
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(codec);
                        stream.force_keyframe.store(true, Ordering::Release);
                        stream.force_reconfigure.store(true, Ordering::Release);
                    }
                }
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
                match catalog.find(&launcher_id).cloned() {
                    Some(entry) => {
                        let req_launch = anyremote_host_core::LaunchRequest {
                            launcher_id: Some(entry.id.clone()),
                            executable: entry.bundle_path.clone(),
                            args: Vec::new(),
                        };
                        let launched = {
                            use anyremote_host_core::SessionAuthority as _;
                            authority.launch_application(&req_launch)
                        };
                        match launched {
                            Ok(app_launched) => {
                                let _ = write_message(
                                    &mut ctrl_send,
                                    &ServerEvent::AppLaunched {
                                        request_id: req.id,
                                        app: AppInfo {
                                            app_id: app_launched.app_id,
                                            launcher_id: Some(entry.id),
                                            label: entry.label,
                                            process_id: Some(app_launched.process_id),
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
                                            message: format!("{err:?}"),
                                        },
                                    },
                                )
                                .await;
                            }
                        }
                    }
                    None => {
                        let _ = write_message(
                            &mut ctrl_send,
                            &ServerEvent::Error {
                                request_id: req.id,
                                attachment: None,
                                error: Failure {
                                    code: ErrorCode::InvalidRequest,
                                    message: format!("unknown launcher_id '{launcher_id}'"),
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
                if let Some(audio) = active_audios.remove(&attachment) {
                    let generation = audio.generation;
                    audio.shutdown();
                    let _ = write_message(
                        &mut ctrl_send,
                        &ServerEvent::AppAudioStopped {
                            request_id: None,
                            attachment,
                            generation,
                            reason: None,
                        },
                    )
                    .await;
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
                if let Some(old) = active_audios.remove(&attachment) {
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
                        active_audios.insert(attachment, stream);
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
                let generation = next_mic_generation;
                match crate::audio::MacVirtualMicSink::open_detected_for(generation, profile) {
                    Ok(sink) => {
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
                if let Some(old) = active_audios.remove(&attachment) {
                    if generation == 0 || old.generation == generation {
                        old.shutdown();
                    } else {
                        active_audios.insert(attachment, old);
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

    for (_, audio) in active_audios.drain() {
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
