//! Complete macOS embedded client runtime connecting `anyremote-client-core::ClientCore`,
//! `anyremote-session` QUIC mTLS channels, VideoToolbox decoding, Metal rendering, and
//! CoreAudio playback into an embeddable handle for Tauri (`apps/desktop`) or native CLI tools.

#![cfg(target_os = "macos")]

use crate::{
    appkit_view::MacViewEvent,
    audio::{MacAudioInput, MacAudioOutput, MacOpusDecoder, MacOpusEncoder},
    clipboard::MacClipboardBackend,
    graphics::{MacFrame, MacGraphicsPipeline},
    keymap::{ModifierPolicy, macos_keycode_to_win32},
};
use anyhow::{Context, Result};
use anyremote_client_core::{
    attachment_switch::SelectionTarget,
    core::{ClientCore, Effect, ViewAction},
    input_bridge::{ClientInputBridge, ViewInputEvent},
    platform::{
        AudioInputBackend, AudioOutputBackend, ClipboardBackend, GraphicsPipeline, PcmCaptureSink,
        VideoDecoder,
    },
};
use anyremote_input::{RawKey, ScrollDelta};
use anyremote_session::{
    AppInfo, Attachment, Command, ControlRequest, DisplayInfo, Identity, InputRequest,
    LauncherInfo, MediaPacket, RequestId, ServerEvent, WindowInfo,
    audio::{AudioPacket, AudioProfile, SESSION_AUDIO_ATTACHMENT},
    clipboard_sync::{self, ClipboardFormat, ClipboardOffer, FetchReply, OfferMessage, StreamOpen},
    connect,
    media::{VideoCodec, VideoFrame, VideoHeader},
    read_message,
    uac::ServerStream,
    write_message,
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
    ClipboardOffer(ClipboardOffer),
    CursorChanged(anyremote_session::CursorShape),
    DragFeedback { attachment: u64, visible: bool },
    Disconnected(String),
}

enum RuntimeIntent {
    Connect,
    Disconnect,
    OpenWindow(u64),
    OpenDisplay(u64),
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
    ViewEvent(MacViewEvent),
    PublishClipboard(ClipboardOffer),
    SendFiles(Vec<std::path::PathBuf>),
    SetMicrophone(bool),
    SetSystemKeyGrab(bool),
    Shutdown,
}

/// Thread-safe handle to a running macOS client runtime (QUIC + ClientCore +
/// VideoToolbox decode worker + CoreAudio output).
pub struct MacEmbeddedClient {
    tx: mpsc::UnboundedSender<RuntimeIntent>,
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
        let (tx, rx) = mpsc::unbounded_channel();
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
            tx,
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
        self.send(RuntimeIntent::ViewEvent(event))
    }

    /// Publishes an inbound remote clipboard offer to the macOS `NSPasteboard` backend.
    pub fn publish_clipboard_offer(&self, offer: ClipboardOffer) -> Result<()> {
        self.send(RuntimeIntent::PublishClipboard(offer))
    }

    /// Enables or disables session-scoped macOS microphone uplink (`Opus10`).
    pub fn set_microphone(&self, enabled: bool) -> Result<()> {
        self.send(RuntimeIntent::SetMicrophone(enabled))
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
        self.tx
            .send(intent)
            .map_err(|_| anyhow::anyhow!("macOS client runtime has stopped"))
    }
}

impl Drop for MacEmbeddedClient {
    fn drop(&mut self) {
        let _ = self.tx.send(RuntimeIntent::Shutdown);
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

fn spawn_decode_worker(
    mut rx: mpsc::Receiver<VideoFrame>,
    frame_header_tx: mpsc::Sender<VideoHeader>,
    on_event: Arc<dyn Fn(MacEmbeddedEvent) + Send + Sync>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("anyremote-macos-vt-decode".into())
        .spawn(move || {
            let pipeline = MacGraphicsPipeline;
            let ctx = crate::MacGraphicsContext::shared();
            let mut active_codec = VideoCodec::H264;
            let Ok(mut decoder) = pipeline.create_decoder(&ctx, active_codec) else {
                return;
            };
            while let Some(frame) = rx.blocking_recv() {
                if frame.header.codec != active_codec {
                    if let Ok(next_dec) = pipeline.create_decoder(&ctx, frame.header.codec) {
                        decoder = next_dec;
                        active_codec = frame.header.codec;
                    } else {
                        continue;
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                let alpha = frame.alpha.as_deref();
                match decoder.decode(&frame.header, &frame.h264, alpha, deadline) {
                    Ok(Some(decoded)) => {
                        let _ = frame_header_tx.try_send(frame.header.clone());
                        on_event(MacEmbeddedEvent::DecodedFrame(Box::new(MacDecodedFrame {
                            header: frame.header,
                            frame: decoded,
                        })));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        eprintln!("[anyremote-client-macos] VideoToolbox decode error: {err:?}");
                    }
                }
            }
        })
        .expect("spawn VideoToolbox decode worker")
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
    offer: &ClipboardOffer,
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
        "anyremote-macos-client-clip-{}-g{}",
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

fn spawn_client_server_stream_task(
    connection: quinn::Connection,
    video_tx: mpsc::Sender<VideoFrame>,
    on_event: Arc<dyn Fn(MacEmbeddedEvent) + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let clipboard = Arc::new(Mutex::new(MacClipboardBackend::new()));

        // Run optional `ARC1` clipboard-sync setup independently so hosts that do
        // not expose `ARC1` (e.g. Windows host) never block or abort the
        // `ServerStream::accept` loop that receives `ARV2` persistent video streams.
        let clip_conn = connection.clone();
        let clip_backend = clipboard.clone();
        let clip_on_event = on_event.clone();
        let clipboard_task = tokio::spawn(async move {
            let Ok(offers_stream) =
                clipboard_sync::Stream::open(&clip_conn, &StreamOpen::Offers).await
            else {
                return;
            };
            let (mut offer_send, mut offer_recv) = offers_stream.into_parts();

            let conn_rx = clip_conn.clone();
            let cb_rx = clip_backend.clone();
            let ev_rx = clip_on_event;
            let rx_task = tokio::spawn(async move {
                while let Ok(msg) = read_message::<_, OfferMessage>(&mut offer_recv).await {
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
                            if total_bytes > LAZY_FILE_PROMISE_THRESHOLD_BYTES && all_top_files {
                                let items: Vec<(u32, String)> = offer
                                    .files
                                    .iter()
                                    .enumerate()
                                    .map(|(i, e)| (i as u32, e.rel_path.clone()))
                                    .collect();
                                let conn_lazy = conn_rx.clone();
                                let rt_handle = tokio::runtime::Handle::current();
                                let fetcher: crate::clipboard::ClientFilePromiseFetcher =
                                    Arc::new(move |gen_id, idx, dest| {
                                        rt_handle
                                            .block_on(stream_single_remote_file_to_path(
                                                &conn_lazy, gen_id, idx, dest,
                                            ))
                                            .is_ok()
                                    });
                                let _ = cb_rx
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .write_local_file_promises(offer.generation, &items, fetcher);
                            } else if let Ok(paths) =
                                fetch_remote_clipboard_files(&conn_rx, &offer).await
                                && !paths.is_empty()
                            {
                                let _ = cb_rx
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .write_local_file_paths(&paths);
                            }
                            let _ = cb_rx
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .publish_remote_offer(offer.clone());
                            ev_rx(MacEmbeddedEvent::ClipboardOffer(offer));
                            continue;
                        }
                        let preferred = [
                            ClipboardFormat::Text,
                            ClipboardFormat::Image,
                            ClipboardFormat::Html,
                            ClipboardFormat::Rtf,
                        ]
                        .into_iter()
                        .find(|fmt| offer.formats.contains(fmt));
                        if let Some(format) = preferred {
                            let open = StreamOpen::FetchFormat {
                                generation: offer.generation,
                                format,
                            };
                            if let Ok(mut fetch) =
                                clipboard_sync::Stream::open(&conn_rx, &open).await
                                && let Ok(FetchReply::Ok { size }) =
                                    read_message::<_, FetchReply>(fetch.recv_mut()).await
                                && size > 0
                                && size <= format.max_bytes()
                            {
                                let mut buf = vec![0u8; size as usize];
                                if fetch.recv_mut().read_exact(&mut buf).await.is_ok() {
                                    fetch.complete();
                                    let _ = cb_rx
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .write_local_format(format, &buf);
                                }
                            }
                        }
                        let _ = cb_rx
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .publish_remote_offer(offer.clone());
                        ev_rx(MacEmbeddedEvent::ClipboardOffer(offer));
                    }
                }
            });

            let cb_tx = clip_backend;
            let tx_task = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(250));
                loop {
                    interval.tick().await;
                    let next_msg = cb_tx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .poll_local_offer();
                    if let Some(msg) = next_msg
                        && write_message(&mut offer_send, &msg).await.is_err()
                    {
                        break;
                    }
                }
            });

            tokio::select! {
                _ = rx_task => {},
                _ = tx_task => {},
            }
        });

        // Demultiplex host-initiated bidirectional streams (`ARV2` persistent video & `ARC1` clipboard).
        while let Ok(server_stream) = ServerStream::accept(&connection).await {
            match server_stream {
                ServerStream::Video(mut video_rx) => {
                    let v_tx_stream = video_tx.clone();
                    tokio::spawn(async move {
                        while let Ok(Some(frame)) =
                            video_rx.recv_frame(Duration::from_secs(10)).await
                        {
                            let _ = video_rx.ack_frame(frame.header.mapping_id).await;
                            let _ = v_tx_stream.try_send(frame);
                        }
                    });
                }
                ServerStream::ClipboardSync(mut stream) => {
                    let cb_srv = clipboard.clone();
                    tokio::spawn(async move {
                        let Ok(open) = stream.read_open().await else {
                            return;
                        };
                        match open {
                            StreamOpen::FetchFormat { generation, format } => {
                                let bytes = {
                                    let guard = cb_srv.lock().unwrap_or_else(|e| e.into_inner());
                                    guard
                                        .cached_local_format(generation, format)
                                        .or_else(|| guard.read_local_format(format).ok())
                                        .unwrap_or_default()
                                };
                                if !bytes.is_empty() {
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
                                        write_message(stream.send_mut(), &FetchReply::Unavailable)
                                            .await;
                                    let _ = stream.send_mut().finish();
                                    stream.complete();
                                }
                            }
                            StreamOpen::FetchFile {
                                generation,
                                index,
                                offset,
                            } => {
                                let path = cb_srv
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .cached_local_file(generation, index);
                                if let Some(path) = path
                                    && serve_local_clipboard_file(&mut stream, &path, offset)
                                        .await
                                        .is_ok()
                                {
                                    stream.complete();
                                } else {
                                    let _ =
                                        write_message(stream.send_mut(), &FetchReply::Unavailable)
                                            .await;
                                    let _ = stream.send_mut().finish();
                                    stream.complete();
                                }
                            }
                            _ => {
                                let _ = write_message(stream.send_mut(), &FetchReply::Unavailable)
                                    .await;
                                let _ = stream.send_mut().finish();
                                stream.complete();
                            }
                        }
                    });
                }
                _ => {}
            }
        }
        clipboard_task.abort();
    })
}

async fn run_client_loop(
    config: MacClientConfig,
    mut intents: mpsc::UnboundedReceiver<RuntimeIntent>,
    directory: Arc<Mutex<MacEmbeddedDirectory>>,
    alive: Arc<AtomicBool>,
    on_event: Arc<dyn Fn(MacEmbeddedEvent) + Send + Sync>,
) {
    let mut core = ClientCore::new(None);
    core.local_hevc_decoder = true;
    if let Some(name) = config.device_name.clone() {
        core.set_client_device_name(Some(name));
    }

    let (video_tx, video_rx) = mpsc::channel::<VideoFrame>(8);
    let (frame_header_tx, mut frame_header_rx) = mpsc::channel::<VideoHeader>(32);
    let _decode_worker = spawn_decode_worker(video_rx, frame_header_tx, on_event.clone());
    let mut input_bridge = ClientInputBridge::new();
    let (audio_tx, mut audio_rx) = mpsc::channel::<AudioPacket>(32);
    let (mic_tx, _mic_rx_unused) = mpsc::channel::<AudioPacket>(16);
    let mut active_mic_tx: Option<mpsc::Sender<AudioPacket>> = None;
    let mut mic_input = MacAudioInput::new();
    let mut mic_generation = 1u64;
    let mut audio_out = MacAudioOutput::new().ok();
    let mut opus_dec = MacOpusDecoder::new().ok();
    let mut clipboard = MacClipboardBackend::new();
    let mut local_input = crate::input::MacInputAdapter::new(config.modifier_policy);
    let (grab_key_tx, mut grab_key_rx) = mpsc::channel::<(u16, bool)>(64);
    local_input.set_grab_key_listener(move |keycode, down| {
        let _ = grab_key_tx.try_send((keycode, down));
    });
    let _ = mic_tx;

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
    // Keep out-of-band request IDs disjoint from `ClientCore`'s internal low
    // request IDs (1, 2, 3...) used for `ListWindows`, `ListDisplays`, `ListApps`, etc.
    let mut next_req_id = 1_000_000u64;

    let publish = |core: &ClientCore| {
        let snap = MacEmbeddedDirectory::from_core(core);
        *directory.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
        on_event(MacEmbeddedEvent::Directory(Box::new(snap)));
    };

    while alive.load(Ordering::Acquire) {
        tokio::select! {
            Some((keycode, down)) = grab_key_rx.recv() => {
                let ev = MacViewEvent::Key {
                    surface: crate::window::MacSurfaceId::new(0),
                    keycode,
                    physical: crate::keymap::macos_keycode_to_hid(keycode),
                    down,
                    repeat: false,
                };
                if let Some(normalized) = translate_view_event(config.modifier_policy, ev) {
                    let _ = input_bridge.on_event(&mut core, normalized, Instant::now());
                    drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                }
            }
            Some(header) = frame_header_rx.recv() => {
                if let Err(err) = input_bridge.on_frame(&mut core, header, Instant::now()) {
                    eprintln!("[anyremote-client-macos] input_bridge on_frame error: {err:#}");
                }
                drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
            }
            Some(packet) = audio_rx.recv() => {
                if let Some(audio) = audio_out.as_mut() {
                    play_audio_packet(audio, opus_dec.as_mut(), &packet);
                }
            }
            maybe_intent = intents.recv() => {
                let Some(intent) = maybe_intent else { break };
                match intent {
                    RuntimeIntent::Shutdown => break,
                    RuntimeIntent::Connect => {
                        if active_conn_task.is_some() {
                            continue;
                        }
                        let identity = match load_identity(&config.identity_path) {
                            Ok(id) => id,
                            Err(err) => {
                                on_event(MacEmbeddedEvent::Disconnected(format!("{err:#}")));
                                continue;
                            }
                        };
                        let addr = config.address;
                        let ev_tx = server_ev_tx.clone();
                        let conn_ok_tx = connected_tx.clone();
                        let disc_tx = disconnect_tx.clone();
                        let v_tx = video_tx.clone();
                        let a_tx = audio_tx.clone();
                        let on_ev_clip = on_event.clone();
                        let on_ev_drag = on_event.clone();
                        let (c_tx, mut c_rx) = mpsc::channel::<ControlRequest>(64);
                        let (i_tx, mut i_rx) = mpsc::channel::<InputRequest>(128);
                        let (m_tx, mut m_rx) = mpsc::channel::<AudioPacket>(16);
                        active_ctrl_tx = Some(c_tx);
                        active_input_tx = Some(i_tx);
                        active_mic_tx = Some(m_tx);
                        let conn_req_id = next_req_id;
                        next_req_id += 1;
                        let _ = core.connect(conn_req_id);
                        let _ = core.take_effects();
                        publish(&core);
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
                                while let Ok(event) = read_message::<_, ServerEvent>(&mut ctrl_recv).await {
                                    if ev_tx_ctrl.send(event).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            let ev_tx_input = ev_tx.clone();
                            let input_reader = tokio::spawn(async move {
                                while let Ok(event) = read_message::<_, ServerEvent>(&mut input_recv).await {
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
                                            let _ = v_tx.try_send(frame);
                                        }
                                        MediaPacket::Audio(audio_pkt) => {
                                            let _ = a_tx.try_send(audio_pkt);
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
                    RuntimeIntent::Disconnect => {
                        use anyremote_client_core::platform::LocalInputAdapter as _;
                        let _ = local_input.set_system_key_grab(false);
                        mic_input.stop_capture();
                        if let Some(task) = active_conn_task.take() {
                            task.abort();
                        }
                        active_ctrl_tx = None;
                        active_input_tx = None;
                        active_mic_tx = None;
                        input_bridge.reset();
                        let _ = core.on_disconnected("user disconnected");
                        publish(&core);
                    }
                    RuntimeIntent::OpenWindow(window_id) => {
                        let _ = core.request_native_view(ViewAction::OpenWindow(window_id), Instant::now());
                        drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                        publish(&core);
                    }
                    RuntimeIntent::OpenDisplay(display_id) => {
                        let id = next_req_id;
                        next_req_id += 1;
                        let _ = core.select_target(
                            id,
                            Some(SelectionTarget::Desktop(display_id)),
                            Instant::now(),
                        );
                        drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                        publish(&core);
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
                        drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                        publish(&core);
                    }
                    RuntimeIntent::CloseApp { app_id } => {
                        let id = next_req_id;
                        next_req_id += 1;
                        let _ = core.control(id, Command::CloseApp { app_id }, Instant::now());
                        drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                        publish(&core);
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
                        if !paths.is_empty() {
                            // Publish dropped local file URLs to the pasteboard so the
                            // active `ARC1` clipboard offer stream automatically shares
                            // them with the remote host for immediate paste/drop.
                            let _ = clipboard.write_local_file_paths(&paths);
                        }
                    }
                    RuntimeIntent::ViewEvent(view_event) => {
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
                                input_bridge.on_event(&mut core, normalized, Instant::now())
                        {
                            eprintln!(
                                "[anyremote-client-macos] input_bridge on_event error: {err:#}"
                            );
                        }
                        drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                    }
                    RuntimeIntent::PublishClipboard(offer) => {
                        let _ = clipboard.publish_remote_offer(offer.clone());
                        on_event(MacEmbeddedEvent::ClipboardOffer(offer));
                    }
                    RuntimeIntent::SetMicrophone(enabled) => {
                        if enabled {
                            if let Some(tx) = active_mic_tx.clone()
                                && let Ok(encoder) = MacOpusEncoder::new(mic_generation)
                            {
                                mic_generation += 1;
                                struct MicOpusSink {
                                    encoder: MacOpusEncoder,
                                    tx: mpsc::Sender<AudioPacket>,
                                }
                                impl PcmCaptureSink for MicOpusSink {
                                    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16]) {
                                        if let Ok(pkts) =
                                            self.encoder.push_pcm_48k_stereo(interleaved_s16)
                                        {
                                            for pkt in pkts {
                                                let _ = self.tx.try_send(pkt);
                                            }
                                        }
                                    }

                                    fn on_device_error(
                                        &mut self,
                                        _err: anyremote_client_core::platform::PlatformError,
                                    ) {
                                    }
                                }
                                if mic_input
                                    .start_capture(None, Box::new(MicOpusSink { encoder, tx }))
                                    .is_ok()
                                    && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                                {
                                    let id = next_req_id;
                                    next_req_id += 1;
                                    if let Some(req_id) = RequestId::new(id) {
                                        let _ = ctrl_tx.try_send(ControlRequest {
                                            id: req_id,
                                            command: Command::StartSessionMicrophone {
                                                profile: AudioProfile::Opus10,
                                            },
                                        });
                                    }
                                }
                            }
                        } else {
                            mic_input.stop_capture();
                            if let Some(ctrl_tx) = active_ctrl_tx.as_ref() {
                                let id = next_req_id;
                                next_req_id += 1;
                                if let Some(req_id) = RequestId::new(id) {
                                    let _ = ctrl_tx.try_send(ControlRequest {
                                        id: req_id,
                                        command: Command::StopSessionMicrophone {
                                            generation: mic_generation.saturating_sub(1).max(1),
                                        },
                                    });
                                }
                            }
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
                core.on_connected();
                drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                publish(&core);
            }
            Some(event) = server_ev_rx.recv() => {
                if !core.connected() {
                    core.on_connected();
                }
                // Auto-start session-wide Opus10 audio and cursor shape sync on Welcome.
                if let ServerEvent::Welcome {
                    session_audio,
                    app_audio_opus10,
                    cursor_shape,
                    ..
                } = event
                    && let Some(ctrl_tx) = active_ctrl_tx.as_ref()
                {
                    if session_audio {
                        let id = next_req_id;
                        next_req_id += 1;
                        if let Some(req_id) = RequestId::new(id) {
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
                    ServerEvent::Error {
                        request_id, error, ..
                    } => {
                        let id = request_id.get();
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
                let now = Instant::now();
                if let Err(err) = core.server(event, now) {
                    eprintln!("[anyremote-client-macos] ClientCore rejected {ev_diag}: {err:#}");
                }
                if let Err(err) = input_bridge.poll_pointer_effects(&mut core, now) {
                    eprintln!("[anyremote-client-macos] input_bridge poll error: {err:#}");
                }
                drain_core_effects(&mut core, active_ctrl_tx.as_ref(), active_input_tx.as_ref());
                publish(&core);
            }
            Some(reason) = disconnect_rx.recv() => {
                use anyremote_client_core::platform::LocalInputAdapter as _;
                let _ = local_input.set_system_key_grab(false);
                mic_input.stop_capture();
                if let Some(task) = active_conn_task.take() {
                    task.abort();
                }
                active_ctrl_tx = None;
                active_input_tx = None;
                active_mic_tx = None;
                input_bridge.reset();
                let _ = core.on_disconnected(&reason);
                publish(&core);
                on_event(MacEmbeddedEvent::Disconnected(reason));
            }
        }
    }

    mic_input.stop_capture();
    if let Some(task) = active_conn_task.take() {
        task.abort();
    }
    if let Some(audio) = audio_out.as_mut() {
        audio.set_muted(true);
    }
}

fn translate_view_event(policy: ModifierPolicy, event: MacViewEvent) -> Option<ViewInputEvent> {
    match event {
        MacViewEvent::Key {
            keycode,
            down,
            repeat,
            ..
        } => {
            let key = macos_keycode_to_win32(keycode, policy)?;
            Some(ViewInputEvent::Key {
                raw: RawKey {
                    key,
                    down,
                    repeat: down && repeat,
                    repeat_count: 1,
                    system: false,
                },
            })
        }
        MacViewEvent::PointerButton {
            button,
            down,
            surface_px,
            surface_size_px,
            ..
        } => Some(ViewInputEvent::PointerButton {
            button,
            down,
            point: surface_px,
            view_size: Some(surface_size_px),
        }),
        MacViewEvent::PointerMove {
            surface_px,
            surface_size_px,
            ..
        } => Some(ViewInputEvent::PointerMove {
            point: surface_px,
            view_size: Some(surface_size_px),
        }),
        MacViewEvent::Scroll {
            delta,
            surface_px,
            surface_size_px,
            ..
        } => {
            let (delta_x, delta_y) = match delta {
                ScrollDelta::Lines { x, y } => (
                    (x * 120.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                    (y * 120.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                ),
                ScrollDelta::Pixels { x, y } => (
                    (x * 4.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                    (y * 4.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                ),
            };
            Some(ViewInputEvent::Scroll {
                point: surface_px,
                view_size: Some(surface_size_px),
                delta_x,
                delta_y,
            })
        }
        MacViewEvent::FocusChanged { focused, .. } => {
            Some(ViewInputEvent::FocusChanged { focused })
        }
        MacViewEvent::ImeCommit { text_utf16, .. } => {
            Some(ViewInputEvent::ImeCommit { text_utf16 })
        }
        MacViewEvent::Resize { size_px, scale, .. } => Some(ViewInputEvent::Resize {
            size: size_px,
            dpi: (96.0 * scale.factor()).round() as u32,
        }),
        MacViewEvent::ImePreedit { .. }
        | MacViewEvent::ImeCancel { .. }
        | MacViewEvent::CloseRequested { .. }
        | MacViewEvent::FilesDropped { .. } => None,
    }
}

/// Helper feeding decoded PCM or Opus packets directly into `MacAudioOutput`.
pub fn play_audio_packet(
    audio: &mut MacAudioOutput,
    opus_dec: Option<&mut MacOpusDecoder>,
    packet: &AudioPacket,
) {
    match packet {
        AudioPacket::Pcm(frame) => {
            let mut samples = Vec::with_capacity(frame.pcm.len() / 2);
            for chunk in frame.pcm.chunks_exact(2) {
                samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            let _ = audio.write_pcm(&samples);
        }
        AudioPacket::Opus { payload, .. } => {
            if let Some(dec) = opus_dec
                && let Ok(pcm) = dec.decode_packet(payload)
            {
                let _ = audio.write_pcm(pcm);
            }
        }
    }
}

fn drain_core_effects(
    core: &mut ClientCore,
    ctrl_tx: Option<&mpsc::Sender<ControlRequest>>,
    input_tx: Option<&mpsc::Sender<InputRequest>>,
) {
    for effect in core.take_effects() {
        match effect {
            Effect::Control(req) => {
                if let Some(tx) = ctrl_tx {
                    let _ = tx.try_send(req);
                }
            }
            Effect::Input(req) => {
                if let Some(tx) = input_tx {
                    let _ = tx.try_send(req);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_client_spawns_snapshots_and_shuts_down_cleanly() {
        let cfg = MacClientConfig {
            address: "127.0.0.1:24946".parse().unwrap(),
            identity_path: PathBuf::from("/nonexistent/identity.json"),
            device_name: Some("MacBook-Test".into()),
            modifier_policy: ModifierPolicy::SwapCommandAndControl,
        };
        let client = MacEmbeddedClient::spawn(cfg, |_| {}).unwrap();
        assert!(client.is_alive());
        let snap = client.snapshot();
        assert!(!snap.connected);
        assert!(snap.windows.is_empty());
        drop(client);
    }
}
