//! Mode-aware remote audio route reconciliation for the macOS client:
//! - Full Desktop mode (`core.is_desktop()`): global session loopback
//!   (`SESSION_AUDIO_ATTACHMENT`, or the active desktop attachment when the
//!   host does not advertise `session_audio`).
//! - Independent Window mode: per-mapped-window process-tree audio
//!   (deduplicated per remote process so multiple windows of the same app
//!   share one stream).
//! - Idle (no Desktop and no mapped windows): immediately silences local
//!   playback and sends `StopAppAudio` for any active stream.

use crate::audio::pipeline::{AudioPlaybackSink, MacAudioReceiver};
use anyremote_client_core::core::ClientCore;
use anyremote_session::{
    Command, ControlRequest, ErrorCode, RequestId, ServerEvent, ViewTarget, WindowRole,
    audio::{AudioProfile, SESSION_AUDIO_ATTACHMENT},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RouteState {
    #[default]
    Idle,
    Starting {
        request: u64,
        profile: AudioProfile,
    },
    Active {
        generation: u64,
    },
    Stopping {
        generation: u64,
        request: u64,
    },
}

#[derive(Debug, Default)]
struct RouteEntry {
    state: RouteState,
    requested: bool,
    stop_needed: bool,
    retry_after: Option<Instant>,
    retry_attempts: usize,
}

impl RouteEntry {
    fn schedule_retry(&mut self, now: Instant) {
        if let Some(&delay_ms) = RETRY_BACKOFF_MS.get(self.retry_attempts) {
            self.retry_attempts += 1;
            self.retry_after = Some(now + Duration::from_millis(delay_ms));
        }
    }

    fn clear_retry(&mut self) {
        self.retry_after = None;
        self.retry_attempts = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AudioGroupKey {
    Process(u32, Option<u64>),
    App(u64),
}

/// Pure-Rust audio route state machine reconciling desired remote audio
/// streams against `ClientCore`'s live view attachments.
#[derive(Debug)]
pub struct MacAudioRoutes {
    connection: Option<u64>,
    speaker_allowed: bool,
    app_audio_supported: bool,
    session_audio_supported: bool,
    opus10_supported: bool,
    routes: BTreeMap<u64, RouteEntry>,
}

impl Default for MacAudioRoutes {
    fn default() -> Self {
        Self {
            connection: None,
            speaker_allowed: true,
            app_audio_supported: false,
            session_audio_supported: false,
            opus10_supported: false,
            routes: BTreeMap::new(),
        }
    }
}

impl MacAudioRoutes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_welcome_capabilities(&mut self, app_audio: bool, session_audio: bool, opus10: bool) {
        self.app_audio_supported = app_audio;
        self.session_audio_supported = session_audio;
        self.opus10_supported = opus10;
    }

    pub const fn speaker_allowed(&self) -> bool {
        self.speaker_allowed
    }

    pub const fn audio_supported(&self) -> bool {
        self.session_audio_supported || self.app_audio_supported
    }

    pub const fn opus10_supported(&self) -> bool {
        self.opus10_supported
    }

    pub fn set_speaker_allowed(&mut self, allowed: bool) {
        self.speaker_allowed = allowed;
    }

    pub fn reset_connection<S: AudioPlaybackSink>(&mut self, receiver: &MacAudioReceiver<S>) {
        self.connection = None;
        self.app_audio_supported = false;
        self.session_audio_supported = false;
        self.opus10_supported = false;
        self.routes.clear();
        receiver.clear_streams();
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.routes
            .values()
            .filter(|entry| entry.state == RouteState::Idle)
            .filter_map(|entry| entry.retry_after)
            .min()
    }

    fn preferred_profile(&self) -> AudioProfile {
        if self.opus10_supported {
            AudioProfile::Opus10
        } else {
            AudioProfile::Pcm
        }
    }

    /// Computes the exact set of remote attachments that should stream audio:
    /// - Full Desktop mode -> `SESSION_AUDIO_ATTACHMENT` (or active desktop
    ///   attachment if the host lacks `session_audio`).
    /// - Window mode -> one attachment per unique mapped remote process tree.
    /// - No open views -> empty set (all remote audio stops immediately).
    pub fn desired_attachments(&self, core: &ClientCore, connection: u64) -> BTreeSet<u64> {
        if !self.speaker_allowed
            || !core.remote_allowed()
            || (!self.app_audio_supported && !self.session_audio_supported)
        {
            return BTreeSet::new();
        }
        if core.is_desktop() {
            if self.session_audio_supported {
                return BTreeSet::from([SESSION_AUDIO_ATTACHMENT]);
            }
            if self.app_audio_supported
                && let Some(att) = core
                    .attachment
                    .as_ref()
                    .filter(|att| att.connection_id == connection)
            {
                return BTreeSet::from([att.id]);
            }
            return BTreeSet::new();
        }
        if !self.app_audio_supported {
            return BTreeSet::new();
        }

        let selected_id = core.attachment.as_ref().map(|a| a.id);
        let mut grouped: BTreeMap<AudioGroupKey, Vec<u64>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for att in core.retained.values().chain(core.attachment.iter()) {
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
            let chosen = ids
                .iter()
                .copied()
                .find(|id| {
                    self.routes.get(id).is_some_and(|entry| {
                        entry.requested
                            && matches!(
                                entry.state,
                                RouteState::Active { .. } | RouteState::Starting { .. }
                            )
                    })
                })
                .or_else(|| selected_id.filter(|sel| ids.contains(sel)))
                .unwrap_or(ids[0]);
            desired.insert(chosen);
        }
        desired
    }

    /// Reconciles active routes against `core` and returns `ControlRequest`s
    /// (`StartAppAudio` / `StopAppAudio`) to transmit to the host.
    pub fn reconcile<S: AudioPlaybackSink>(
        &mut self,
        core: &ClientCore,
        receiver: &MacAudioReceiver<S>,
        next_req_id: &mut u64,
        now: Instant,
    ) -> Vec<ControlRequest> {
        let connection = core.connection_id.filter(|_| core.connected());
        if self.connection != connection {
            self.connection = connection;
            self.routes.clear();
            receiver.clear_streams();
        }
        let Some(connection) = connection else {
            return Vec::new();
        };

        let desired = self.desired_attachments(core, connection);
        let mut commands = Vec::new();

        // 1. Mark routes that left the desired set as unrequested and silence
        // local playback immediately without waiting for `AppAudioStopped`.
        let existing_attachments: Vec<u64> = self.routes.keys().copied().collect();
        for attachment in existing_attachments {
            if desired.contains(&attachment) {
                continue;
            }
            receiver.remove_attachment(attachment);
            if let Some(entry) = self.routes.get_mut(&attachment) {
                entry.requested = false;
                entry.clear_retry();
            }
        }
        for &attachment in &desired {
            self.routes.entry(attachment).or_default();
        }

        // 2. Drive each tracked route's transitions.
        let profile = self.preferred_profile();
        let mut to_prune = Vec::new();
        for (&attachment, entry) in &mut self.routes {
            let is_desired = desired.contains(&attachment);
            match entry.state {
                RouteState::Idle => {
                    if is_desired && entry.retry_after.is_some_and(|until| now >= until) {
                        entry.retry_after = None;
                        entry.requested = false;
                    }
                    if is_desired && !entry.requested {
                        let id = *next_req_id;
                        *next_req_id = next_req_id.saturating_add(1);
                        if let Some(req_id) = RequestId::new(id) {
                            entry.state = RouteState::Starting {
                                request: id,
                                profile,
                            };
                            entry.requested = true;
                            entry.stop_needed = false;
                            entry.retry_after = None;
                            commands.push(ControlRequest {
                                id: req_id,
                                command: Command::StartAppAudio {
                                    attachment,
                                    profile,
                                },
                            });
                        }
                    } else if !is_desired {
                        to_prune.push(attachment);
                    }
                }
                RouteState::Active { generation } => {
                    if !is_desired || !entry.requested || entry.stop_needed {
                        entry.stop_needed = false;
                        receiver.remove_attachment(attachment);
                        let id = *next_req_id;
                        *next_req_id = next_req_id.saturating_add(1);
                        if let Some(req_id) = RequestId::new(id) {
                            entry.state = RouteState::Stopping {
                                generation,
                                request: id,
                            };
                            commands.push(ControlRequest {
                                id: req_id,
                                command: Command::StopAppAudio {
                                    attachment,
                                    generation,
                                },
                            });
                        } else {
                            entry.state = RouteState::Idle;
                        }
                    }
                }
                RouteState::Starting { .. } | RouteState::Stopping { .. } => {}
            }
        }
        for attachment in to_prune {
            self.routes.remove(&attachment);
        }

        commands
    }

    /// Handles `AppAudioStarted`, `AppAudioStopped`, and audio-scoped `Error`
    /// events. Returns `true` if the event was consumed by audio routing.
    pub fn on_server_event<S: AudioPlaybackSink>(
        &mut self,
        event: &ServerEvent,
        receiver: &MacAudioReceiver<S>,
        now: Instant,
    ) -> bool {
        match event {
            ServerEvent::AppAudioStarted {
                request_id,
                attachment,
                generation,
                profile,
            } => {
                let Some(entry) = self.routes.get_mut(attachment) else {
                    return true;
                };
                let RouteState::Starting {
                    request,
                    profile: requested_profile,
                } = entry.state
                else {
                    return true;
                };
                if request != request_id.get() {
                    return true;
                }
                entry.state = RouteState::Active {
                    generation: *generation,
                };
                entry.clear_retry();
                if entry.requested && requested_profile == *profile {
                    if let Err(err) = receiver.start_stream(*attachment, *generation, *profile) {
                        eprintln!(
                            "[anyremote-client-macos] audio start_stream failed (att={attachment} gen={generation}): {err:?}"
                        );
                        entry.stop_needed = true;
                        entry.schedule_retry(now);
                    }
                } else {
                    // Desired set changed before start completed, or the host
                    // confirmed a different profile; next `reconcile` will
                    // immediately emit `StopAppAudio`.
                    entry.stop_needed = true;
                    receiver.remove_attachment(*attachment);
                }
                true
            }
            ServerEvent::AppAudioStopped {
                request_id,
                attachment,
                generation,
                ..
            } => {
                receiver.stop_stream(*attachment, *generation);
                if let Some(entry) = self.routes.get_mut(attachment) {
                    let released = match entry.state {
                        RouteState::Active { generation: active } => {
                            active == *generation && request_id.is_none()
                        }
                        RouteState::Stopping {
                            generation: active,
                            request,
                        } => {
                            active == *generation && request_id.is_none_or(|id| id.get() == request)
                        }
                        _ => false,
                    };
                    if released {
                        entry.state = RouteState::Idle;
                        entry.stop_needed = false;
                    }
                }
                true
            }
            ServerEvent::Error {
                request_id,
                attachment,
                error,
            } => {
                let req = request_id.get();
                let target_att = attachment.or_else(|| {
                    self.routes
                        .iter()
                        .find_map(|(&att, entry)| match entry.state {
                            RouteState::Starting { request, .. }
                            | RouteState::Stopping { request, .. }
                                if request == req =>
                            {
                                Some(att)
                            }
                            _ => None,
                        })
                });
                let Some(att) = target_att else {
                    return false;
                };
                let Some(entry) = self.routes.get_mut(&att) else {
                    return false;
                };
                match entry.state {
                    RouteState::Starting { request, .. } if request == req => {
                        entry.state = RouteState::Idle;
                        if entry.requested && is_retryable_start_error(error.code) {
                            entry.schedule_retry(now);
                        }
                        true
                    }
                    RouteState::Stopping { request, .. } if request == req => {
                        entry.state = RouteState::Idle;
                        entry.stop_needed = false;
                        true
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }
}
