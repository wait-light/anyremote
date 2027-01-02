//! Concurrent multi-APP remote audio playback.
//!
//! The network thread decodes negotiated packets into each active stream's
//! WASAPI shared-mode playback ring. The viewer thread reconciles desired
//! mapped-window streams (deduplicated per remote process tree so multiple
//! windows of the same browser never double-play audio). Each active stream
//! runs WASAPI open/render/teardown on its own lightweight background worker
//! so neither the viewer UI thread nor the network thread ever blocks on COM.
use crate::core::ClientCore;
use anyhow::Result;
use anyremote_session::{
    Command, ErrorCode, ServerEvent, ViewTarget, WindowRole,
    audio::{AudioPacket, AudioProfile, SESSION_AUDIO_ATTACHMENT},
};
use anyremote_windows_audio_render::{
    AppDecoder, AudioReorder, Endpoint, Playback, RenderEndpointChanged,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_EARLY_AUDIO_STREAMS: usize = 4;
const MAX_EARLY_AUDIO_PACKETS: usize = 16;
const EARLY_AUDIO_TTL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    attachment: u64,
    generation: u64,
}

struct Stream {
    binding: Binding,
    output: Playback,
    profile: AudioProfile,
    decoder: Mutex<(AudioReorder, AppDecoder)>,
    wake: Arc<dyn Fn() + Send + Sync>,
    error: Mutex<Option<String>>,
    endpoint_changed: AtomicBool,
}

type PendingAudioMap = HashMap<(u64, u64), VecDeque<(Instant, AudioPacket)>>;

struct PendingReopen {
    binding: Binding,
    profile: AudioProfile,
    tray_key: Option<(String, u32)>,
}

#[derive(Default)]
struct Shared {
    streams: Mutex<HashMap<u64, Arc<Stream>>>,
    /// Bounded staging queue for QUIC audio datagrams that overtake the
    /// reliable `AppAudioStarted` control event by a few milliseconds.
    pending: Mutex<PendingAudioMap>,
}

#[derive(Clone, Default)]
pub(crate) struct Receiver(Arc<Shared>);

impl Receiver {
    fn deliver_to_stream(stream: &Stream, frame: AudioPacket) {
        let mut state = stream.decoder.lock().unwrap();
        let (reorder, decoder) = &mut *state;
        let ordered = reorder.push(frame);
        for packet in ordered {
            match decoder.decode(packet) {
                Ok(Some(pcm)) => {
                    let _ = stream.output.push(&pcm);
                }
                Ok(None) => {}
                Err(error) => {
                    drop(state);
                    let _ = stream.output.stop();
                    let mut failure = stream.error.lock().unwrap();
                    if failure.is_none() {
                        *failure = Some(error.to_string());
                        drop(failure);
                        (stream.wake)();
                    }
                    return;
                }
            }
        }
    }

    pub(crate) fn packet(&self, frame: AudioPacket) {
        let header = frame.header();
        let key = (header.attachment, header.generation);
        let stream = {
            let streams = self.0.streams.lock().unwrap_or_else(|e| e.into_inner());
            streams
                .get(&header.attachment)
                .filter(|s| s.binding.generation == header.generation)
                .cloned()
        };
        let Some(stream) = stream else {
            if key.0 != 0 && key.1 != 0 {
                let now = Instant::now();
                let mut pending = self.0.pending.lock().unwrap_or_else(|e| e.into_inner());
                pending.retain(|_, queue| {
                    while queue.front().is_some_and(|(at, _)| {
                        now.saturating_duration_since(*at) >= EARLY_AUDIO_TTL
                    }) {
                        queue.pop_front();
                    }
                    !queue.is_empty()
                });
                if pending.len() >= MAX_EARLY_AUDIO_STREAMS && !pending.contains_key(&key) {
                    return;
                }
                let queue = pending.entry(key).or_default();
                while queue.len() >= MAX_EARLY_AUDIO_PACKETS {
                    queue.pop_front();
                }
                queue.push_back((now, frame));
            }
            return;
        };
        Self::deliver_to_stream(&stream, frame);
    }

    pub(crate) fn clear(&self) {
        self.0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let old: Vec<Arc<Stream>> = self
            .0
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, s)| s)
            .collect();
        for stream in old {
            let _ = stream.output.stop();
        }
    }

    fn insert(&self, stream: Arc<Stream>) {
        let key = (stream.binding.attachment, stream.binding.generation);
        let early = self
            .0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        let previous = self
            .0
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(stream.binding.attachment, Arc::clone(&stream));
        if let Some(previous) = previous {
            let _ = previous.output.stop();
        }
        if let Some(early) = early {
            let now = Instant::now();
            for (at, frame) in early {
                if now.saturating_duration_since(at) < EARLY_AUDIO_TTL {
                    Self::deliver_to_stream(&stream, frame);
                }
            }
        }
    }

    fn remove(&self, attachment: u64) {
        self.0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&(att, _), _| att != attachment);
        let previous = self
            .0
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&attachment);
        if let Some(previous) = previous {
            let _ = previous.output.stop();
        }
    }
}

/// Per-attachment audio route. Its terminal `AppAudioStopped` event is the
/// release barrier before that attachment can start a new capture generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Idle,
    Starting { request: u64, profile: AudioProfile },
    Active(Binding),
    Stopping { binding: Binding, request: u64 },
}

/// Bounded backoff schedule for recovering transient APP audio start failures
/// (such as initial viewport/catalog settling during display mode switches) or
/// local WASAPI output endpoint transitions (such as speaker/headset changes).
const RETRY_BACKOFF_MS: [u64; 5] = [500, 1_000, 2_000, 4_000, 5_000];

fn is_retryable_start_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::StaleGeometry
            | ErrorCode::Busy
            | ErrorCode::SessionUnavailable
            | ErrorCode::CleanupPending
    )
}

#[derive(Debug)]
struct RouteEntry {
    route: Route,
    /// True while this attachment remains in the desired mapped audio set and
    /// has already issued a Start; leaving the desired set or hitting a
    /// scheduled transient retry clears it.
    requested: bool,
    render_error: Option<String>,
    retry_after: Option<Instant>,
    retry_attempts: usize,
    retry_after_stop: bool,
}

impl Default for RouteEntry {
    fn default() -> Self {
        Self {
            route: Route::Idle,
            requested: false,
            render_error: None,
            retry_after: None,
            retry_attempts: 0,
            retry_after_stop: false,
        }
    }
}

impl RouteEntry {
    fn schedule_retry(&mut self, now: Instant) -> Option<Duration> {
        let delay_ms = *RETRY_BACKOFF_MS.get(self.retry_attempts)?;
        self.retry_attempts += 1;
        let delay = Duration::from_millis(delay_ms);
        self.retry_after = Some(now + delay);
        Some(delay)
    }

    fn clear_retry(&mut self) {
        self.retry_after = None;
        self.retry_attempts = 0;
        self.retry_after_stop = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AudioGroupKey {
    Process(u32, Option<u64>),
    App(u64),
}

pub(crate) struct Output {
    receiver: Receiver,
    workers: Vec<thread::JoinHandle<()>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    connection: Option<u64>,
    speaker_allowed: bool,
    routes: BTreeMap<u64, RouteEntry>,
    tray_routes: BTreeMap<(String, u32), RouteEntry>,
}

impl Output {
    pub(crate) fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            receiver: Receiver::default(),
            workers: Vec::new(),
            wake,
            connection: None,
            speaker_allowed: true,
            routes: BTreeMap::new(),
            tray_routes: BTreeMap::new(),
        }
    }

    pub(crate) fn set_speaker_allowed(&mut self, allowed: bool) {
        self.speaker_allowed = allowed;
    }

    pub(crate) fn receiver(&self) -> Receiver {
        self.receiver.clone()
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.routes
            .values()
            .chain(self.tray_routes.values())
            .filter(|entry| entry.route == Route::Idle)
            .filter_map(|entry| entry.retry_after)
            .min()
    }

    pub(crate) fn diagnostic(&self) -> serde_json::Value {
        let streams = self
            .receiver
            .0
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if streams.is_empty() {
            return serde_json::Value::Null;
        }
        let mut entries: Vec<_> = streams.values().collect();
        entries.sort_by_key(|s| s.binding.attachment);
        let stream_diag = |stream: &Stream| {
            let stats = stream.output.stats();
            let guard = stream.decoder.lock().unwrap();
            serde_json::json!({
                "attachment": stream.binding.attachment,
                "generation": stream.binding.generation,
                "profile": stream.profile,
                "last_sequence": guard.1.sequence(),
                "rendered_frames": stats.rendered_frames,
                "underruns": stats.underruns,
                "target_ms": stats.target_ms,
                "buffered_ms": stats.buffered_ms,
                "plc_frames": guard.1.plc_frames(),
                "gap_resets": guard.1.gap_resets(),
                "reorder_skips": guard.0.skipped_packets(),
            })
        };
        if entries.len() == 1 {
            return stream_diag(entries[0]);
        }
        serde_json::json!({
            "streams": entries.into_iter().map(|s| stream_diag(s)).collect::<Vec<_>>()
        })
    }

    fn reap_finished_workers(&mut self) {
        let mut alive = Vec::with_capacity(self.workers.len());
        for handle in self.workers.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                alive.push(handle);
            }
        }
        self.workers = alive;
    }

    fn desired_attachments(
        &self,
        core: &ClientCore,
        connection: u64,
        desired_tray: &BTreeSet<(String, u32)>,
    ) -> BTreeSet<u64> {
        if !self.speaker_allowed
            || !core.remote_allowed()
            || (!core.app_audio && !core.session_audio)
        {
            return BTreeSet::new();
        }
        if core.is_desktop() {
            if core.session_audio {
                return BTreeSet::from([SESSION_AUDIO_ATTACHMENT]);
            }
            let mut desired = BTreeSet::new();
            if core.app_audio
                && let Some(att) = core
                    .attachment
                    .as_ref()
                    .filter(|att| att.connection_id == connection)
            {
                desired.insert(att.id);
            }
            return desired;
        }
        if !core.app_audio {
            return BTreeSet::new();
        }
        // When a mapped tray icon owns a healthy continuous ProcessTree audio
        // route for an application, keep that single stream uninterrupted
        // across window open/close/minimize transitions instead of tearing down
        // and cold-starting WASAPI on every window <-> tray handoff.
        let mut tray_covered_pids: BTreeSet<u32> = BTreeSet::new();
        let mut tray_covered_groups: BTreeSet<&str> = BTreeSet::new();
        let live_icons = core.tray_icons.as_deref().unwrap_or(&[]);
        for key in desired_tray {
            let permanently_failed = self.tray_routes.get(key).is_some_and(|entry| {
                entry.route == Route::Idle && entry.requested && entry.retry_after.is_none()
            });
            if permanently_failed {
                continue;
            }
            tray_covered_pids.insert(key.1);
            if let Some(group) = live_icons
                .iter()
                .find(|icon| icon.icon_id == key.0)
                .and_then(|icon| icon.app_group_id.as_deref())
            {
                tray_covered_groups.insert(group);
            }
        }

        let selected_id = core.attachment.as_ref().map(|a| a.id);
        // Group all mapped independent APP attachments by remote process tree so
        // two mapped windows of the same browser share one ProcessTree capture.
        let mut grouped: BTreeMap<AudioGroupKey, Vec<u64>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let candidates = core.retained.values().chain(core.attachment.iter());
        for att in candidates {
            if att.connection_id != connection || !seen.insert(att.id) {
                continue;
            }
            let ViewTarget::Window { app_id, window_id } = att.target else {
                continue;
            };
            let win_info = core.windows.iter().find(|w| w.window_id == window_id);
            if let Some(info) = win_info
                && (info.role != WindowRole::Independent || info.transient_popup)
            {
                continue;
            }
            if let Some(info) = win_info
                && (tray_covered_pids.contains(&info.process_id)
                    || info
                        .app_group_id
                        .as_deref()
                        .is_some_and(|g| tray_covered_groups.contains(g)))
            {
                continue;
            }
            let key = match win_info {
                Some(info) if info.process_id != 0 => {
                    AudioGroupKey::Process(info.process_id, info.process_start_time)
                }
                _ => AudioGroupKey::App(app_id),
            };
            grouped.entry(key).or_default().push(att.id);
        }

        let mut desired = BTreeSet::new();
        for mut ids in grouped.into_values() {
            ids.sort_unstable();
            // Keep an already-active/starting attachment stable to avoid audio
            // glitches when another window of the same app opens or gains focus.
            let chosen = ids
                .iter()
                .copied()
                .find(|id| {
                    self.routes.get(id).is_some_and(|entry| {
                        entry.requested
                            && matches!(entry.route, Route::Active(_) | Route::Starting { .. })
                    })
                })
                .or_else(|| selected_id.filter(|sel| ids.contains(sel)))
                .unwrap_or(ids[0]);
            desired.insert(chosen);
        }
        desired
    }

    fn desired_tray_icons(&self, core: &ClientCore) -> BTreeSet<(String, u32)> {
        if !self.speaker_allowed
            || !core.app_audio
            || !core.tray_audio
            || !core.remote_allowed()
            || core.is_desktop()
        {
            return BTreeSet::new();
        }
        let Some(live_icons) = &core.tray_icons else {
            return BTreeSet::new();
        };

        // Group eligible mapped tray icons by root process ID so two tray icons
        // from the same process share one ProcessTree capture.
        let mut by_pid: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        for icon in live_icons {
            if !core.watched_tray_icons.contains(&icon.icon_id) {
                continue;
            }
            let Some(pid) = icon.process_id.filter(|&p| p != 0) else {
                continue;
            };
            by_pid.entry(pid).or_default().push(icon.icon_id.clone());
        }

        let mut desired = BTreeSet::new();
        for (pid, mut ids) in by_pid {
            ids.sort();
            let chosen = ids
                .iter()
                .find(|id| {
                    self.tray_routes
                        .get(&((*id).clone(), pid))
                        .is_some_and(|entry| {
                            entry.requested
                                && matches!(entry.route, Route::Active(_) | Route::Starting { .. })
                        })
                })
                .cloned()
                .unwrap_or_else(|| ids.remove(0));
            desired.insert((chosen, pid));
        }
        desired
    }

    pub(crate) fn sync(&mut self, core: &mut ClientCore) -> Result<()> {
        self.reap_finished_workers();
        let connection = core.connection_id.filter(|_| core.connected());
        if self.connection != connection {
            self.receiver.clear();
            self.connection = connection;
            self.routes.clear();
            self.tray_routes.clear();
        }
        let Some(connection) = connection else {
            return Ok(());
        };

        let desired_tray = self.desired_tray_icons(core);
        let desired = self.desired_attachments(core, connection, &desired_tray);

        // Mark routes that left the desired set as undesired and silence local
        // playback immediately without waiting for the host Stop round-trip.
        let tracked_ids: Vec<u64> = self.routes.keys().copied().collect();
        for attachment in tracked_ids {
            if !desired.contains(&attachment) {
                self.receiver.remove(attachment);
                if let Some(entry) = self.routes.get_mut(&attachment) {
                    entry.requested = false;
                    entry.clear_retry();
                }
            }
        }
        for &attachment in &desired {
            self.routes.entry(attachment).or_default();
        }

        let tracked_tray: Vec<(String, u32)> = self.tray_routes.keys().cloned().collect();
        for key in tracked_tray {
            if !desired_tray.contains(&key)
                && let Some(entry) = self.tray_routes.get_mut(&key)
            {
                if let Route::Active(binding) | Route::Stopping { binding, .. } = entry.route {
                    self.receiver.remove(binding.attachment);
                }
                entry.requested = false;
                entry.clear_retry();
            }
        }
        for key in &desired_tray {
            self.tray_routes.entry(key.clone()).or_default();
        }

        // Prefer Opus10 (48 kHz stereo 192 kbps CBR, 10 ms frames — ~240 B per
        // single QUIC UDP packet) when advertised by the host, falling back to
        // raw PCM only for older peers without Opus10 support.
        let profile = if core.app_audio_opus10 {
            AudioProfile::Opus10
        } else {
            AudioProfile::Pcm
        };
        let now = Instant::now();

        let mut to_prune = Vec::new();
        let mut to_reopen: Vec<PendingReopen> = Vec::new();
        for (&attachment, entry) in &mut self.routes {
            let is_desired = desired.contains(&attachment);
            match entry.route {
                Route::Idle => {
                    let retry_due = is_desired && entry.retry_after.is_some_and(|at| now >= at);
                    if retry_due {
                        entry.retry_after = None;
                        entry.requested = false;
                    }
                    if is_desired && !entry.requested {
                        let request = core.control(
                            0,
                            Command::StartAppAudio {
                                attachment,
                                profile,
                            },
                            now,
                        )?;
                        entry.route = Route::Starting { request, profile };
                        entry.requested = true;
                        entry.retry_after = None;
                        entry.retry_after_stop = false;
                    } else if !is_desired {
                        to_prune.push(attachment);
                    }
                }
                Route::Active(binding) => {
                    let (local_render_error, endpoint_switched) = {
                        let streams = self
                            .receiver
                            .0
                            .streams
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(stream) = streams.get(&attachment) {
                            let err = stream.error.lock().unwrap().take();
                            let switched = stream
                                .endpoint_changed
                                .swap(false, Ordering::AcqRel)
                                .then_some(stream.profile);
                            (err, switched)
                        } else {
                            (None, None)
                        }
                    };
                    if entry.requested
                        && entry.render_error.is_none()
                        && local_render_error.is_none()
                        && let Some(active_profile) = endpoint_switched
                    {
                        to_reopen.push(PendingReopen {
                            binding,
                            profile: active_profile,
                            tray_key: None,
                        });
                        continue;
                    }
                    let error = entry.render_error.take().or_else(|| {
                        if local_render_error.is_some() {
                            entry.retry_after_stop = true;
                        }
                        local_render_error
                    });
                    if !entry.requested || error.is_some() {
                        self.receiver.remove(attachment);
                        if let Some(error) = error {
                            crate::log_diagnostic(&format!(
                                "Remote audio stopped (attachment={attachment}): {error}"
                            ));
                        }
                        let request = core.control(
                            0,
                            Command::StopAppAudio {
                                attachment: binding.attachment,
                                generation: binding.generation,
                            },
                            now,
                        )?;
                        entry.route = Route::Stopping { binding, request };
                    }
                }
                Route::Starting { .. } | Route::Stopping { .. } => {}
            }
        }
        for attachment in to_prune {
            self.routes.remove(&attachment);
        }

        let mut to_prune_tray = Vec::new();
        for (key, entry) in &mut self.tray_routes {
            let is_desired = desired_tray.contains(key);
            match entry.route {
                Route::Idle => {
                    let retry_due = is_desired && entry.retry_after.is_some_and(|at| now >= at);
                    if retry_due {
                        entry.retry_after = None;
                        entry.requested = false;
                    }
                    if is_desired && !entry.requested {
                        let request = core.control(
                            0,
                            Command::StartTrayAudio {
                                icon_id: key.0.clone(),
                                profile,
                            },
                            now,
                        )?;
                        entry.route = Route::Starting { request, profile };
                        entry.requested = true;
                        entry.retry_after = None;
                        entry.retry_after_stop = false;
                    } else if !is_desired {
                        to_prune_tray.push(key.clone());
                    }
                }
                Route::Active(binding) => {
                    let (local_render_error, endpoint_switched) = {
                        let streams = self
                            .receiver
                            .0
                            .streams
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(stream) = streams.get(&binding.attachment) {
                            let err = stream.error.lock().unwrap().take();
                            let switched = stream
                                .endpoint_changed
                                .swap(false, Ordering::AcqRel)
                                .then_some(stream.profile);
                            (err, switched)
                        } else {
                            (None, None)
                        }
                    };
                    if entry.requested
                        && entry.render_error.is_none()
                        && local_render_error.is_none()
                        && let Some(active_profile) = endpoint_switched
                    {
                        to_reopen.push(PendingReopen {
                            binding,
                            profile: active_profile,
                            tray_key: Some(key.clone()),
                        });
                        continue;
                    }
                    let error = entry.render_error.take().or_else(|| {
                        if local_render_error.is_some() {
                            entry.retry_after_stop = true;
                        }
                        local_render_error
                    });
                    if !entry.requested || error.is_some() {
                        self.receiver.remove(binding.attachment);
                        if let Some(error) = error {
                            crate::log_diagnostic(&format!(
                                "Remote tray audio stopped (icon={} pid={} attachment={}): {error}",
                                key.0, key.1, binding.attachment
                            ));
                        }
                        let request = core.control(
                            0,
                            Command::StopAppAudio {
                                attachment: binding.attachment,
                                generation: binding.generation,
                            },
                            now,
                        )?;
                        entry.route = Route::Stopping { binding, request };
                    }
                }
                Route::Starting { .. } | Route::Stopping { .. } => {}
            }
        }
        for key in to_prune_tray {
            self.tray_routes.remove(&key);
        }

        for reopen in to_reopen {
            crate::log_diagnostic(&format!(
                "Remote audio render endpoint changed (attachment={} generation={}); reopening local speaker in-place",
                reopen.binding.attachment, reopen.binding.generation
            ));
            if let Err(error) = self.start_stream(reopen.binding, reopen.profile) {
                let entry = if let Some(ref key) = reopen.tray_key {
                    self.tray_routes.get_mut(key)
                } else {
                    self.routes.get_mut(&reopen.binding.attachment)
                };
                if let Some(entry) = entry {
                    entry.render_error = Some(error.to_string());
                    entry.retry_after_stop = true;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn server(&mut self, event: &ServerEvent) {
        match event {
            ServerEvent::AppAudioStarted {
                request_id,
                attachment,
                generation,
                profile,
            } => {
                let tray_key = if self.routes.contains_key(attachment) {
                    None
                } else {
                    self.tray_routes.iter().find_map(|(k, e)| {
                        matches!(e.route, Route::Starting { request, .. } if request == request_id.get())
                            .then(|| k.clone())
                    })
                };
                let entry = if let Some(ref key) = tray_key {
                    self.tray_routes.get_mut(key)
                } else {
                    self.routes.get_mut(attachment)
                };
                let Some(entry) = entry else {
                    return;
                };
                let Route::Starting {
                    request,
                    profile: requested,
                } = entry.route
                else {
                    return;
                };
                if request != request_id.get() {
                    return;
                }
                let binding = Binding {
                    attachment: *attachment,
                    generation: *generation,
                };
                entry.route = Route::Active(binding);
                entry.clear_retry();
                if entry.requested {
                    if requested != *profile {
                        entry.render_error =
                            Some("Host confirmed a different APP audio profile".into());
                    } else if let Err(error) = self.start_stream(binding, *profile) {
                        let entry = if let Some(ref key) = tray_key {
                            self.tray_routes.get_mut(key)
                        } else {
                            self.routes.get_mut(attachment)
                        };
                        if let Some(entry) = entry {
                            entry.render_error = Some(error.to_string());
                            entry.retry_after_stop = true;
                        }
                    } else {
                        crate::log_diagnostic(&format!(
                            "Remote audio started (attachment={attachment} generation={generation} profile={profile:?} tray={})",
                            tray_key
                                .as_ref()
                                .map(|(icon_id, _)| icon_id.as_str())
                                .unwrap_or("none")
                        ));
                    }
                }
            }
            ServerEvent::AppAudioStopped {
                request_id,
                attachment,
                generation,
                reason,
            } => {
                let binding = Binding {
                    attachment: *attachment,
                    generation: *generation,
                };
                let entry = if self.routes.contains_key(attachment) {
                    self.routes.get_mut(attachment)
                } else {
                    self.tray_routes.values_mut().find(|e| match e.route {
                        Route::Active(active) => active == binding,
                        Route::Stopping {
                            binding: active, ..
                        } => active == binding,
                        _ => false,
                    })
                };
                let Some(entry) = entry else {
                    return;
                };
                let released = match entry.route {
                    Route::Active(active) => active == binding && request_id.is_none(),
                    Route::Stopping {
                        binding: active,
                        request,
                    } => active == binding && request_id.is_none_or(|id| id.get() == request),
                    _ => false,
                };
                if released {
                    self.receiver.remove(*attachment);
                    entry.render_error = None;
                    entry.route = Route::Idle;
                    if let Some(reason) = reason {
                        crate::log_diagnostic(&format!(
                            "Remote audio stopped (attachment={attachment}): {}",
                            reason.message
                        ));
                    }
                    if (entry.retry_after_stop
                        || (request_id.is_none() && *attachment == SESSION_AUDIO_ATTACHMENT))
                        && entry.requested
                    {
                        entry.retry_after_stop = false;
                        if let Some(delay) = entry.schedule_retry(Instant::now()) {
                            crate::log_diagnostic(&format!(
                                "Remote audio scheduling recovery retry (attachment={attachment} in={}ms attempt={})",
                                delay.as_millis(),
                                entry.retry_attempts
                            ));
                        }
                    }
                }
            }
            ServerEvent::Error {
                request_id,
                attachment,
                error,
            } => {
                let entry = if let Some(att) = attachment {
                    self.routes.get_mut(att).or_else(|| {
                        self.tray_routes.values_mut().find(|e| match e.route {
                            Route::Starting { request, .. } | Route::Stopping { request, .. } => {
                                request == request_id.get()
                            }
                            _ => false,
                        })
                    })
                } else {
                    self.tray_routes.values_mut().find(|e| match e.route {
                        Route::Starting { request, .. } | Route::Stopping { request, .. } => {
                            request == request_id.get()
                        }
                        _ => false,
                    })
                };
                let Some(entry) = entry else {
                    return;
                };
                let label = attachment
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "tray".to_owned());
                match entry.route {
                    Route::Starting { request, .. } if request == request_id.get() => {
                        entry.route = Route::Idle;
                        if entry.requested && is_retryable_start_error(error.code) {
                            if let Some(delay) = entry.schedule_retry(Instant::now()) {
                                crate::log_diagnostic(&format!(
                                    "Remote audio start deferred (attachment={label} code={:?}): {}; retrying in {}ms (attempt {})",
                                    error.code,
                                    error.message,
                                    delay.as_millis(),
                                    entry.retry_attempts
                                ));
                            } else {
                                crate::log_diagnostic(&format!(
                                    "Remote audio start failed permanently after {} retries (attachment={label} code={:?}): {}",
                                    entry.retry_attempts, error.code, error.message
                                ));
                            }
                        } else {
                            crate::log_diagnostic(&format!(
                                "Remote audio start failed (attachment={label} code={:?}): {}",
                                error.code, error.message
                            ));
                        }
                    }
                    Route::Stopping { request, .. } if request == request_id.get() => {
                        crate::log_diagnostic(&format!(
                            "Remote audio stop unconfirmed (attachment={label} code={:?}): {}",
                            error.code, error.message
                        ));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn start_stream(&mut self, binding: Binding, profile: AudioProfile) -> Result<()> {
        let decoder = AppDecoder::new(binding.attachment, binding.generation, profile)?;
        let output = Playback::new()?;
        let stream = Arc::new(Stream {
            binding,
            output,
            profile,
            decoder: Mutex::new((AudioReorder::for_profile(profile), decoder)),
            wake: self.wake.clone(),
            error: Default::default(),
            endpoint_changed: AtomicBool::new(false),
        });
        let worker_stream = Arc::clone(&stream);
        let wake = self.wake.clone();
        let worker = thread::Builder::new()
            .name(format!("remote-audio-{}", binding.attachment))
            .spawn(move || {
                if let Err(error) = worker_stream.output.run(Endpoint::DefaultSpeaker, || {}) {
                    if error.is::<RenderEndpointChanged>() {
                        worker_stream
                            .endpoint_changed
                            .store(true, Ordering::Release);
                    } else {
                        worker_stream
                            .error
                            .lock()
                            .unwrap()
                            .replace(format!("{error:#}"));
                    }
                    wake();
                }
            })?;
        self.receiver.insert(stream);
        self.workers.push(worker);
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.receiver.clear();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;
