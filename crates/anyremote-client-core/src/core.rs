//! Platform-neutral protocol orchestration. All native and network effects are
//! returned to the GUI-thread adapter; attachment identity lives only here.
// Linux builds these private state modules for tests without their Windows adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use crate::{
    attachment_switch::{AttachmentSwitch, Plan, Selection, SelectionTarget, Step},
    input_state::{FocusRecovery, InputState, PlannedPointer, Pointer},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    AppInfo, Attachment, CleanupResult, Command, ControlRequest, DisplayInfo, InputCommand,
    InputOutcome, InputRequest, LauncherInfo, LeaseState, MappedPointerPoint, PointerGestureSample,
    RequestId, ServerEvent, TextCommand, ViewInfo, ViewTarget, WindowInfo, WindowsSessionInfo,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
mod authority;
mod catalog;
pub use catalog::AssetRead;
mod parallel;
pub use parallel::ViewAction;
pub const MAX_WINDOW_VIEWS: usize = anyremote_session::MAX_MAPPED_WINDOWS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
}

pub enum Effect {
    ApplicationSearchResults {
        id: u64,
        connection_id: u64,
        applications: Vec<LauncherInfo>,
        truncated: bool,
    },
    AppLaunched {
        id: u64,
        connection_id: u64,
        app: AppInfo,
    },
    AppExited {
        connection_id: u64,
        app_id: u64,
        exit_code: Option<u32>,
    },
    LauncherIcon {
        id: u64,
        connection_id: u64,
        launcher_id: String,
        icon: Option<anyremote_session::WindowBitmap>,
    },
    WindowAttention {
        connection_id: u64,
        window_id: u64,
    },
    WindowAsset {
        id: u64,
        connection_id: u64,
        window_id: u64,
        asset: anyremote_session::WindowAsset,
    },
    WindowAssetChanged {
        connection_id: u64,
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
    },
    NotificationPosted {
        connection_id: u64,
        notification: anyremote_session::SystemNotification,
    },
    NotificationRemoved {
        connection_id: u64,
        notification_id: u32,
    },
    NotificationActivated {
        id: u64,
        connection_id: u64,
        notification_id: u32,
        window_id: Option<u64>,
    },
    MediaControlsChanged {
        connection_id: u64,
        controls: Vec<anyremote_session::WindowMediaControls>,
    },
    Control(ControlRequest),
    Input(InputRequest),
    Connect(u64),
    Disconnect(u64),
    ClearVideo {
        queue: bool,
    },
    SelectWindow(u64),
    SelectDisplay(u64),
    WindowsChanged,
    SelectionResult(u64, Result<(), String>),
    Log(Value),
}

mod lifecycle;
pub use lifecycle::DesktopAction;

struct Pending {
    search: bool,
    action: Option<DesktopAction>,
    local_audio: bool,
    view: Option<parallel::ViewRequest>,
    asset: Option<AssetRead>,
    ids: Vec<u64>,
    epoch: Option<u64>,
    input_kind: PendingInput,
    started: Instant,
    timeout: Duration,
}

enum InputBinding {
    None,
    Root(RequestId),
    Begin(MappedPointerPoint),
    Gesture(PointerGestureSample, Option<RequestId>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingInput {
    Other,
    Release,
    Reset,
    Hover,
    UnfocusedHover,
}

#[derive(Clone, Copy)]
struct ResumeAfterCleanup {
    /// Host epoch that was cleaned. Repeated observations of this same epoch
    /// can supply or tighten the mapping floor after the local sender has been
    /// invalidated (for example, `Pending` text cleanup followed by `Complete`).
    epoch: u64,
    mapping: Option<u64>,
    deadline: Instant,
    intent: ResumeIntent,
}

#[derive(Clone, Copy)]
enum ResumeIntent {
    Viewer,
    Focus(FocusRecovery),
}

struct TextObservation {
    attachment: u64,
    generation: u64,
    cleanup: Option<CleanupResult>,
}

/// Retained session-scoped drag input lease on the client when the drag's
/// origin attachment closed (`SourceClosed`) mid-drag while the host kept the
/// accepted press alive on a same-thread sibling window until physical UP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainedGestureLease {
    pub attachment: u64,
    pub press: RequestId,
    pub epoch: u64,
}

pub struct ClientCore {
    pub connection: Connection,
    pub session: Option<u64>,
    pub connection_id: Option<u64>,
    pub input_desktop: Option<(u64, anyremote_session::InputDesktopState)>,
    pub desktop_ready_revision: Option<u64>,
    clipboard_exchange: bool,
    pub app_audio: bool,
    pub app_audio_opus10: bool,
    pub session_audio: bool,
    pub tray_audio: bool,
    pub window_mode_control: bool,
    pub window_close: bool,
    pub mapped_pointer_gestures: bool,
    pub mapped_window_layout: bool,
    pub workspace_displays: bool,
    pub workspace_launch: bool,
    pub exclusive_session: bool,
    /// Host twin-workspace coordinate offset relative to client coordinates
    /// (`[0, 0]` for exclusive remote displays; non-zero for coexisting
    /// console twin virtual monitors).
    pub workspace_origin: [i32; 2],
    /// Most recent client workspace monitor layout sent to the host.
    pub client_workspace_monitors: Vec<anyremote_session::WorkspaceMonitor>,
    pub host_protocol_version: Option<u32>,
    pub host_version: Option<String>,
    pub host_build: Option<String>,
    pub tray_icons_supported: bool,
    pub tray_icons: Option<Vec<anyremote_session::TrayIconInfo>>,
    pub watched_tray_icons: std::collections::BTreeSet<String>,
    pub hover_pointer: bool,
    pub cursor_shape: bool,
    cursor_watching: bool,
    pub notifications_supported: bool,
    notifications_watching: bool,
    pub media_controls_supported: bool,
    media_controls_watching: bool,
    pub media_controls: Vec<anyremote_session::WindowMediaControls>,
    pub window_occlusion_supported: bool,
    pub client_telemetry_supported: bool,
    pub client_identity_supported: bool,
    client_device_name: Option<String>,
    pub video_config_supported: bool,
    pub pointer_input: bool,
    pub host_video_codecs: Vec<anyremote_session::media::VideoCodec>,
    pub local_hevc_decoder: bool,
    pub active_video_codec: anyremote_session::media::VideoCodec,
    pub persistent_video_stream: bool,
    pub desktop_text: bool,
    pub microphone: bool,
    pub microphone_session: bool,
    pub attachment: Option<Attachment>,
    gesture_lease: Option<RetainedGestureLease>,
    pub retained: std::collections::BTreeMap<u64, Attachment>,
    pub switching: AttachmentSwitch,
    remembered: Option<SelectionTarget>,
    resume_after_cleanup: Option<ResumeAfterCleanup>,
    /// Highest control or presented mapping observed for the current attachment;
    /// this is only a recovery floor, never an input authorization snapshot.
    observed_mapping: u64,
    presented_desktop: Option<anyremote_session::media::ViewMapping>,
    text_observation: Option<TextObservation>,
    lease: LeaseState,
    wire: u64,
    pending: HashMap<u64, Pending>,
    pub input: InputState,
    pub windows: Vec<WindowInfo>,
    pub displays: Vec<DisplayInfo>,
    pub apps: Vec<AppInfo>,
    pub launchers: Vec<LauncherInfo>,
    pub launcher_icons: bool,
    pub app_search: bool,
    pub launch_by_path: bool,
    search_results: Vec<LauncherInfo>,
    icon_results: std::collections::BTreeSet<String>,
    authority: authority::Authority,
    effects: Vec<Effect>,
}

impl ClientCore {
    fn has_asset_window(windows: &[WindowInfo], window_id: u64) -> bool {
        windows.iter().any(|w| {
            w.window_id == window_id
                && w.role == anyremote_session::WindowRole::Independent
                && (w.visible || w.minimized)
        })
    }

    fn retire_asset_reads(&mut self, revoke_all: bool) {
        let windows = &self.windows;
        let launchers = &self.launchers;
        let icon_results = &self.icon_results;
        let launcher_icons = self.launcher_icons;
        let retired: Vec<_> = self
            .pending
            .extract_if(|_, p| {
                p.asset.as_ref().is_some_and(|asset| {
                    revoke_all
                        || !asset.authorized(windows, launchers, icon_results, launcher_icons)
                })
            })
            .flat_map(|(_, p)| p.ids)
            .collect();
        for id in retired {
            self.error(id, "asset_unavailable", "window asset authorization ended");
        }
    }
    pub fn new(remembered: Option<u64>) -> Self {
        Self {
            connection: Connection::Disconnected,
            session: None,
            connection_id: None,
            input_desktop: None,
            desktop_ready_revision: None,
            clipboard_exchange: false,
            app_audio: false,
            app_audio_opus10: false,
            session_audio: false,
            tray_audio: false,
            window_mode_control: false,
            window_close: false,
            mapped_pointer_gestures: false,
            mapped_window_layout: false,
            workspace_displays: false,
            workspace_launch: false,
            exclusive_session: false,
            workspace_origin: [0, 0],
            client_workspace_monitors: Vec::new(),
            host_protocol_version: None,
            host_version: None,
            host_build: None,
            tray_icons_supported: false,
            tray_icons: None,
            watched_tray_icons: std::collections::BTreeSet::new(),
            hover_pointer: false,
            cursor_shape: false,
            cursor_watching: false,
            notifications_supported: false,
            notifications_watching: false,
            media_controls_supported: false,
            media_controls_watching: false,
            media_controls: Vec::new(),
            window_occlusion_supported: false,
            client_telemetry_supported: false,
            client_identity_supported: false,
            client_device_name: local_client_hostname(),
            video_config_supported: false,
            pointer_input: false,
            host_video_codecs: Vec::new(),
            local_hevc_decoder: false,
            active_video_codec: anyremote_session::media::VideoCodec::H264,
            persistent_video_stream: false,
            desktop_text: false,
            microphone: false,
            microphone_session: false,
            attachment: None,
            gesture_lease: None,
            retained: Default::default(),
            switching: AttachmentSwitch::default(),
            remembered: remembered.map(SelectionTarget::Window),
            resume_after_cleanup: None,
            observed_mapping: 0,
            presented_desktop: None,
            text_observation: None,
            lease: LeaseState::Available,
            wire: 0,
            pending: HashMap::new(),
            input: InputState::default(),
            windows: Vec::new(),
            displays: Vec::new(),
            apps: Vec::new(),
            launchers: Vec::new(),
            launcher_icons: false,
            app_search: false,
            launch_by_path: false,
            search_results: Vec::new(),
            icon_results: std::collections::BTreeSet::new(),
            authority: authority::Authority::default(),
            effects: Vec::new(),
        }
    }
    pub fn retained_gesture(&self) -> Option<RetainedGestureLease> {
        self.gesture_lease
    }

    /// Downgrade the active session codec from HEVC to H.264 after a runtime
    /// hardware decoder error without disconnecting the session.
    pub fn downgrade_video_to_h264(&mut self, now: Instant) -> Result<()> {
        if !self.local_hevc_decoder
            && self.active_video_codec == anyremote_session::media::VideoCodec::H264
        {
            return Ok(());
        }
        self.local_hevc_decoder = false;
        self.active_video_codec = anyremote_session::media::VideoCodec::H264;
        if self.connection == Connection::Connected && self.video_config_supported {
            self.control(
                0,
                Command::ConfigureVideo {
                    codec: anyremote_session::media::VideoCodec::H264,
                    persistent_stream: self.persistent_video_stream,
                },
                now,
            )?;
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn connected_for_test(&mut self, session: u64, connection: u64) {
        self.connection = Connection::Connected;
        self.session = Some(session);
        self.connection_id = Some(connection);
        self.desktop_ready_revision = Some(1);
        self.input_desktop = Some((1, anyremote_session::InputDesktopState::DefaultActive));
        self.authority
            .observe(&WindowsSessionInfo {
                windows_session_id: 1,
                session_identity: "ab".repeat(32),
                generation: session,
                revision: 1,
                state: anyremote_session::WindowsSessionState::RemoteAllowed,
                reason: None,
                cleanup: CleanupResult::Complete,
            })
            .unwrap();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn last_wire_for_test(&self) -> u64 {
        self.wire
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_wire_for_test(&mut self, wire: u64) {
        self.wire = wire;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_lease_for_test(&mut self, lease: LeaseState) {
        self.lease = lease;
    }

    pub fn active_input_attachment(&self) -> Option<u64> {
        self.attachment
            .as_ref()
            .map(|a| a.id)
            .or_else(|| self.gesture_lease.map(|g| g.attachment))
    }

    pub fn connected(&self) -> bool {
        self.connection == Connection::Connected
    }
    pub fn remote_allowed(&self) -> bool {
        self.connected()
            && self.authority.allowed()
            && self.input_desktop.is_some_and(|(revision, state)| {
                state == anyremote_session::InputDesktopState::DefaultActive
                    && self.desktop_ready_revision == Some(revision)
            })
    }
    fn refresh_tray_icons(&mut self, now: Instant) -> Result<()> {
        if self.tray_icons_supported
            && self.remote_allowed()
            && self.tray_icons.is_none()
            && self.ensure_request_slot().is_ok()
        {
            self.control(0, Command::ListTrayIcons, now)?;
        }
        if self.cursor_shape
            && self.remote_allowed()
            && !self.cursor_watching
            && self.ensure_request_slot().is_ok()
        {
            self.cursor_watching = true;
            self.control(0, Command::SetCursorWatch { enabled: true }, now)?;
        }
        self.sync_notification_watch(now)?;
        if self.media_controls_supported
            && self.remote_allowed()
            && !self.media_controls_watching
            && self.ensure_request_slot().is_ok()
        {
            self.media_controls_watching = true;
            self.control(0, Command::SetMediaControlsWatch { enabled: true }, now)?;
        }
        Ok(())
    }
    fn sync_notification_watch(&mut self, now: Instant) -> Result<()> {
        if self.notifications_supported
            && self.remote_allowed()
            && self.ensure_request_slot().is_ok()
        {
            let want = !self.is_desktop();
            if self.notifications_watching != want {
                self.notifications_watching = want;
                self.control(0, Command::SetNotificationWatch { enabled: want }, now)?;
            }
        }
        Ok(())
    }
    fn reopen_remembered(&mut self, now: Instant) -> Result<()> {
        if self.attachment.is_none()
            && !self.switching.busy()
            && self.remote_allowed()
            && let Some(target) = self.remembered
        {
            self.select_target(0, Some(target), now)?;
        }
        Ok(())
    }
    pub fn exchange_attachment(&self) -> Option<u64> {
        let binding = self.attachment.as_ref()?;
        (self.clipboard_exchange
            && self.remote_allowed()
            && !self.switching.busy()
            && self.connection_id == Some(binding.connection_id))
        .then_some(binding.id)
    }
    pub fn windows_session(&self) -> Option<&WindowsSessionInfo> {
        self.authority.status.as_ref()
    }
    fn require_remote(&self) -> Result<()> {
        ensure!(
            self.remote_allowed(),
            "Windows session does not permit remote control; local authorization is required"
        );
        Ok(())
    }
    fn revoke_intent(&mut self) -> Result<()> {
        self.clear_search();
        let launched: Vec<_> = self
            .pending
            .extract_if(|_, p| p.action.as_ref().is_some_and(DesktopAction::is_launch))
            .flat_map(|(_, p)| p.ids)
            .collect();
        for id in launched {
            self.error(id, "launch_unavailable", "remote launch authority changed");
        }
        self.retained.clear();
        self.tray_icons = None;
        self.watched_tray_icons.clear();
        self.media_controls_watching = false;
        if !self.media_controls.is_empty() {
            self.media_controls.clear();
            if let Some(connection_id) = self.connection_id {
                self.effects.push(Effect::MediaControlsChanged {
                    connection_id,
                    controls: Vec::new(),
                });
            }
        }
        self.effects.push(Effect::WindowsChanged);
        self.retire_asset_reads(true);
        self.invalidate()?;
        self.remembered = None;
        self.cancel_selection("session_unavailable", "Windows session authority changed");
        self.effects.push(Effect::ClearVideo { queue: true });
        Ok(())
    }
    pub fn return_local(&mut self, id: u64, expected_revision: u64, now: Instant) -> Result<u64> {
        ensure!(
            self.connected() && self.authority.allowed(),
            "Windows session has no remote grant to return"
        );
        ensure!(
            self.windows_session()
                .is_some_and(|s| s.revision == expected_revision),
            "Windows session revision changed; query it before returning local"
        );
        self.revoke_intent()?;
        let wire = self.control(id, Command::ReturnLocal { expected_revision }, now)?;
        self.authority.requested_return(wire);
        Ok(wire)
    }
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    pub fn pending_layout_input(&self) -> bool {
        self.pending
            .values()
            .any(|p| p.epoch == Some(self.input.epoch()) && p.input_kind != PendingInput::Hover)
    }
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }
    fn log(&mut self, value: Value) {
        self.effects.push(Effect::Log(value));
    }
    fn error(&mut self, id: u64, code: &str, message: impl std::fmt::Display) {
        if id != 0 {
            self.effects
                .push(Effect::SelectionResult(id, Err(message.to_string())));
        }
        self.log(json!({"event":"error","id":id,"code":code,"message":message.to_string()}));
    }
    fn reject_view(&mut self, id: u64, error: &anyremote_session::Failure) {
        if id != 0 {
            let message = match error.code {
                anyremote_session::ErrorCode::CleanupPending => {
                    "远端尚未完成上一次窗口操作，请稍后重试。"
                }
                _ if error.message == "this window already has a live view" => {
                    "该窗口已有活动映射，或上一次连接正在清理，请稍后重试。"
                }
                _ => &error.message,
            };
            self.effects
                .push(Effect::SelectionResult(id, Err(message.to_owned())));
        }
    }
    pub fn duplicate(&self, id: u64) -> bool {
        id != 0
            && (self.pending.values().any(|p| p.ids.contains(&id))
                || self.input.contains_id(id)
                || self.switching.desired().is_some_and(|s| s.id == id))
    }
    pub fn attached(&self) -> Result<u64> {
        ensure!(!self.switching.busy(), "window switch is in progress");
        self.attachment
            .as_ref()
            .map(|a| a.id)
            .context("no active attachment")
    }
    pub fn foreground(&self) -> bool {
        if self.is_desktop() {
            return true;
        }
        self.windows.iter().any(|w| {
            w.foreground
                && w.visible
                && !w.minimized
                && crate::window_catalog::root(&self.windows, w.window_id).is_some_and(|root| {
                    Some(root) == self.attachment.as_ref().and_then(|a| a.target.window_id())
                })
        })
    }
    pub fn is_desktop(&self) -> bool {
        self.attachment
            .as_ref()
            .is_some_and(|a| matches!(a.target, ViewTarget::Desktop { .. }))
    }
    fn next_id(&mut self, ids: Vec<u64>, epoch: Option<u64>, now: Instant) -> Result<RequestId> {
        ensure!(self.connected(), "not connected");
        if self.pending.len() >= 256 {
            self.disconnect(0)?;
            anyhow::bail!("request queue overflow; closing connection for input cleanup");
        }
        self.wire = self
            .wire
            .checked_add(1)
            .context("wire request ID exhausted")?;
        self.pending.insert(
            self.wire,
            Pending {
                search: false,
                local_audio: false,
                view: None,
                asset: None,
                action: None,
                ids,
                epoch,
                input_kind: PendingInput::Other,
                started: now,
                timeout: Duration::from_secs(10),
            },
        );
        Ok(RequestId::new(self.wire).expect("incremented from zero"))
    }

    /// Admission for stateful input which must not mutate before it has a
    /// request slot. The normal request path still owns overflow recovery.
    fn ensure_request_slot(&self) -> Result<()> {
        ensure!(self.connected(), "not connected");
        ensure!(
            self.pending.len() < 256,
            "request queue is full; input was not started"
        );
        self.wire
            .checked_add(1)
            .context("wire request ID exhausted")?;
        Ok(())
    }

    fn retire_failed_activation(&mut self, had_forwarded_input: bool, now: Instant) {
        let cleanup = if had_forwarded_input {
            self.release(now)
        } else {
            self.invalidate().map(|_| ())
        };
        if let Err(error) = cleanup {
            self.log(json!({
                "event": "activation_cleanup_failed",
                "message": error.to_string(),
            }));
        }
    }

    /// A cleanup observation proves an empty remote state only for input which
    /// preceded it. An independently delivered observation must not erase a
    /// newer command already committed to the ordered request queue.
    fn confirm_input_release(
        &mut self,
        wire: Option<u64>,
        state: Option<&anyremote_session::InputSnapshot>,
        cleanup: Option<&CleanupResult>,
    ) {
        let Some(state) = state else {
            return;
        };
        if !matches!(cleanup, Some(CleanupResult::Complete))
            || state.keyboard.epoch != self.input.epoch()
            || !state.buttons.is_empty()
            || !state.keyboard.pressed.is_empty()
            || self.pending.iter().any(|(id, pending)| {
                pending.epoch == Some(self.input.epoch()) && wire.is_none_or(|wire| *id > wire)
            })
        {
            return;
        }
        self.input.confirm_release();
    }

    pub fn control(&mut self, id: u64, command: Command, now: Instant) -> Result<u64> {
        ControlRequest {
            id: RequestId::new(1).expect("nonzero"),
            command: command.clone(),
        }
        .validate()?;
        if matches!(
            command,
            Command::Attach { .. }
                | Command::AttachDesktop { .. }
                | Command::Activate { .. }
                | Command::Resize { .. }
                | Command::SetWindowViewport { .. }
                | Command::SetMappedWindowLayout { .. }
                | Command::SetWindowMode { .. }
                | Command::WindowHitTest { .. }
                | Command::LaunchApp { .. }
                | Command::LaunchExecutable { .. }
                | Command::SearchApplications { .. }
                | Command::RequestWindowClose { .. }
                | Command::CloseWindow { .. }
                | Command::CloseApp { .. }
                | Command::ListTrayIcons
                | Command::SetTrayIconWatch { .. }
                | Command::ActivateTrayIcon { .. }
                | Command::SetCursorWatch { .. }
                | Command::SetNotificationWatch { .. }
                | Command::ActivateNotification { .. }
                | Command::DismissNotification { .. }
                | Command::SetMediaControlsWatch { .. }
                | Command::InvokeMediaControl { .. }
                | Command::SetWindowOcclusion { .. }
        ) {
            self.require_remote()?;
        }
        if matches!(command, Command::SetWindowOcclusion { .. }) {
            ensure!(
                self.window_occlusion_supported,
                "remote does not support window occlusion hints"
            );
        }
        if matches!(command, Command::ReportClientDiagnostics { .. }) {
            ensure!(
                self.client_telemetry_supported,
                "remote does not support client telemetry reporting"
            );
        }
        if matches!(command, Command::IdentifyClient { .. }) {
            ensure!(
                self.client_identity_supported,
                "remote does not support client identity reporting"
            );
        }
        if matches!(
            command,
            Command::SetMediaControlsWatch { .. } | Command::InvokeMediaControl { .. }
        ) {
            ensure!(
                self.media_controls_supported,
                "remote does not support media controls"
            );
        }
        if matches!(command, Command::SetCursorWatch { .. }) {
            ensure!(
                self.cursor_shape,
                "remote does not support cursor shape observation"
            );
        }
        if matches!(
            command,
            Command::ListTrayIcons
                | Command::SetTrayIconWatch { .. }
                | Command::ActivateTrayIcon { .. }
        ) {
            ensure!(
                self.tray_icons_supported,
                "remote does not support tray icon observation"
            );
        }
        if let Command::SetMappedWindowLayout {
            anchor, windows, ..
        } = &command
        {
            ensure!(
                self.mapped_window_layout
                    && !self.view_transition()
                    && self.attachment.as_ref().is_some_and(|a| a.id == *anchor)
                    && windows.iter().all(|w| self
                        .retained
                        .get(&w.attachment)
                        .is_some_and(|a| Some(a.connection_id) == self.connection_id
                            && a.target.window_id().is_some())),
                "window layout requires retained APP views on the selected connection"
            );
        }
        if let Command::SetWindowMode { attachment, .. } = &command {
            ensure!(
                self.window_mode_control
                    && !self.switching.busy()
                    && self.attachment.as_ref().is_some_and(
                        |view| view.id == *attachment && view.target.window_id().is_some()
                    ),
                "window mode requires a selected APP and host support"
            );
        }
        let asset = AssetRead::from_command(&command);
        let search = matches!(command, Command::SearchApplications { .. });
        if search {
            ensure!(
                self.app_search,
                "remote does not support application search"
            );
            self.supersede_search();
        }
        if matches!(command, Command::LaunchExecutable { .. }) {
            ensure!(
                self.launch_by_path,
                "remote does not allow launching by path"
            );
        }
        if let Some(asset) = &asset {
            self.require_remote()?;
            ensure!(
                asset.authorized(
                    &self.windows,
                    &self.launchers,
                    &self.icon_results,
                    self.launcher_icons
                ),
                "asset is not in the authorized directory"
            );
            ensure!(
                self.pending.values().filter(|p| p.asset.is_some()).count() < 8,
                "too many outstanding asset requests"
            );
        }
        let wire = self.next_id(vec![id], None, now)?;
        let pending = self.pending.get_mut(&wire.get()).expect("inserted request");
        pending.asset = asset;
        pending.action = match &command {
            Command::LaunchApp { launcher_id, .. } => {
                Some(DesktopAction::Launch(launcher_id.clone()))
            }
            Command::LaunchExecutable { path, .. } => {
                Some(DesktopAction::LaunchExecutable(path.clone()))
            }
            _ => None,
        };
        pending.search = search;
        if let Command::SetTrayIconWatch { icon_ids } = &command {
            self.watched_tray_icons = icon_ids.iter().cloned().collect();
        }
        pending.local_audio = matches!(
            command,
            Command::StartAppAudio { .. }
                | Command::StartTrayAudio { .. }
                | Command::StopAppAudio { .. }
                | Command::RequestMicrophone { .. }
                | Command::StopMicrophone { .. }
                | Command::StartSessionMicrophone { .. }
                | Command::StopSessionMicrophone { .. }
        );
        if matches!(
            command,
            Command::SetWindowViewport { .. } | Command::SetMappedWindowLayout { .. }
        ) {
            // Cover host CHANGE_TIMEOUT + virtual-display topology extension
            // during monitor/VR hotplug without falsely disconnecting the peer.
            pending.timeout = Duration::from_secs(18);
        }
        self.log(
            json!({"event":"send_control","id":id,"wire_id":wire,"command":command.diagnostic()}),
        );
        self.effects
            .push(Effect::Control(ControlRequest { id: wire, command }));
        Ok(wire.get())
    }
    pub fn send_input(&mut self, ids: Vec<u64>, command: InputCommand, now: Instant) -> Result<()> {
        self.submit_input(ids, command, InputBinding::None, now)
            .map(|_| ())
    }

    pub fn send_bound_input(
        &mut self,
        ids: Vec<u64>,
        command: InputCommand,
        hit: Option<RequestId>,
        landing: Option<PointerGestureSample>,
        now: Instant,
    ) -> Result<RequestId> {
        let binding = self.bound_input_binding(&command, hit, landing)?;
        self.submit_input(ids, command, binding, now)
    }

    fn bound_input_binding(
        &self,
        command: &InputCommand,
        hit: Option<RequestId>,
        landing: Option<PointerGestureSample>,
    ) -> Result<InputBinding> {
        let binding = if let Some(sample) = landing {
            let attachment = if self.gesture_lease.is_some() {
                ensure!(!self.switching.busy(), "view switch in progress");
                self.active_input_attachment()
                    .context("no attachment is selected")?
            } else {
                self.attached()?
            };
            let continuation = match (command, hit) {
                (InputCommand::PointerMove { .. }, Some(query)) => query < sample.press,
                (
                    InputCommand::Button {
                        button: anyremote_session::Button::Left,
                        down: false,
                        ..
                    },
                    None,
                ) => true,
                _ => false,
            };
            ensure!(continuation, "invalid source gesture continuation");
            // SourceDrag already restricted this sample to the layout accepted
            // for its DOWN. A queued sample must still belong to this connection.
            if let Some(over) = sample.over.filter(|p| p.attachment != attachment) {
                ensure!(
                    self.mapped_window_layout
                        && self
                            .retained
                            .get(&over.attachment)
                            .is_some_and(|target| Some(target.connection_id) == self.connection_id
                                && target.target.window_id().is_some()),
                    "gesture destination is no longer a mapped window"
                );
            }
            InputBinding::Gesture(sample, hit)
        } else {
            hit.map_or(InputBinding::None, InputBinding::Root)
        };
        Ok(binding)
    }

    /// Submit one pointer command and commit its local ownership only after
    /// the request has entered the ordered input queue.
    fn submit_pointer(
        &mut self,
        ids: Vec<u64>,
        planned: PlannedPointer,
        binding: InputBinding,
        now: Instant,
    ) -> Result<RequestId> {
        let pointer = planned.pointer();
        let request = self.submit_input(ids, planned.into_command(), binding, now)?;
        self.input.commit_pointer(pointer);
        Ok(request)
    }

    pub fn send_hover(
        &mut self,
        attachment: u64,
        mapping_id: u64,
        point: [i32; 2],
        now: Instant,
    ) -> Result<Option<RequestId>> {
        if !self.hover_pointer
            || !self.remote_allowed()
            || self.input_view_changing()
            || self.input.has_pressed_buttons()
            || !self.retained.contains_key(&attachment)
            || self.ensure_request_slot().is_err()
        {
            return Ok(None);
        }
        let wire = self.next_id(vec![0], None, now)?;
        let pending = self
            .pending
            .get_mut(&wire.get())
            .expect("request registered");
        pending.input_kind = PendingInput::UnfocusedHover;
        let command = InputCommand::Hover { mapping_id, point };
        self.effects.push(Effect::Input(InputRequest {
            id: wire,
            attachment,
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            command,
        }));
        Ok(Some(wire))
    }

    pub fn send_hover_wheel(
        &mut self,
        attachment: u64,
        mapping_id: u64,
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
        now: Instant,
    ) -> Result<Option<RequestId>> {
        if delta == 0
            || !self.hover_pointer
            || !self.remote_allowed()
            || self.input_view_changing()
            || self.input.has_pressed_buttons()
            || !self.retained.contains_key(&attachment)
            || self.ensure_request_slot().is_err()
        {
            return Ok(None);
        }
        let wire = self.next_id(vec![0], None, now)?;
        let pending = self
            .pending
            .get_mut(&wire.get())
            .expect("request registered");
        pending.input_kind = PendingInput::UnfocusedHover;
        let command = InputCommand::HoverWheel {
            mapping_id,
            point,
            delta,
            horizontal,
        };
        self.effects.push(Effect::Input(InputRequest {
            id: wire,
            attachment,
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            command,
        }));
        Ok(Some(wire))
    }

    pub fn send_pointer(
        &mut self,
        ids: Vec<u64>,
        mapping: u64,
        pointer: Pointer,
        now: Instant,
    ) -> Result<Option<RequestId>> {
        let Some(planned) = self.input.pointer_command(mapping, pointer) else {
            return Ok(None);
        };
        self.submit_pointer(ids, planned, InputBinding::None, now)
            .map(Some)
    }

    pub fn send_bound_pointer(
        &mut self,
        ids: Vec<u64>,
        mapping: u64,
        pointer: Pointer,
        hit: Option<RequestId>,
        landing: Option<PointerGestureSample>,
        now: Instant,
    ) -> Result<Option<RequestId>> {
        let Some(planned) = self.input.pointer_command(mapping, pointer) else {
            return Ok(None);
        };
        let binding = self.bound_input_binding(planned.command(), hit, landing)?;
        self.submit_pointer(ids, planned, binding, now).map(Some)
    }

    pub fn send_planned_pointer(
        &mut self,
        ids: Vec<u64>,
        planned: PlannedPointer,
        now: Instant,
    ) -> Result<RequestId> {
        self.submit_pointer(ids, planned, InputBinding::None, now)
    }

    pub fn continue_pointer(
        &mut self,
        mapping: u64,
        pointer: Pointer,
        sample: PointerGestureSample,
        now: Instant,
    ) -> Result<RequestId> {
        ensure!(
            self.mapped_pointer_gestures,
            "mapped pointer gestures unavailable"
        );
        let planned = self
            .input
            .pointer_command(mapping, pointer)
            .context("pointer command does not belong to the current input state")?;
        self.submit_pointer(vec![0], planned, InputBinding::Gesture(sample, None), now)
    }

    fn submit_input(
        &mut self,
        ids: Vec<u64>,
        command: InputCommand,
        binding: InputBinding,
        now: Instant,
    ) -> Result<RequestId> {
        if !matches!(
            command,
            InputCommand::Release
                | InputCommand::Text {
                    command: TextCommand::Close { .. },
                    ..
                }
        ) {
            ensure!(
                !self.input_view_changing(),
                "view selection is awaiting native cleanup"
            );
            self.require_remote()?;
        }
        let attachment = self
            .active_input_attachment()
            .context("no attachment is selected")?;
        let wire = self.next_id(ids, Some(self.input.epoch()), now)?;
        let pending = self
            .pending
            .get_mut(&wire.get())
            .expect("request registered");
        pending.input_kind = match &command {
            InputCommand::Release => PendingInput::Release,
            InputCommand::Keyboard { events, .. }
                if matches!(
                    events.as_slice(),
                    [anyremote_session::KeyboardEvent::KeyboardReset { .. }]
                ) =>
            {
                PendingInput::Reset
            }
            InputCommand::BeginPointer { .. } => PendingInput::Reset,
            InputCommand::PointerMove { .. } | InputCommand::Wheel { .. }
                if matches!(binding, InputBinding::None)
                    && self.input.synchronized()
                    && !self.input.has_pressed_buttons() =>
            {
                PendingInput::Hover
            }
            _ => PendingInput::Other,
        };
        self.log(
            json!({"event":"send_input","wire_id":wire,"attachment":attachment,"command":command.diagnostic()}),
        );
        let (observe_root_drag, gesture) = match binding {
            InputBinding::None => (None, None),
            InputBinding::Root(hit) => (Some(hit), None),
            InputBinding::Begin(over) => (
                None,
                Some(PointerGestureSample {
                    press: wire,
                    over: Some(over),
                }),
            ),
            InputBinding::Gesture(sample, hit) => (hit, Some(sample)),
        };
        self.effects.push(Effect::Input(InputRequest {
            gesture,
            observe_root_drag,
            observe_root_resize: observe_root_drag.is_some()
                && matches!(
                    command,
                    InputCommand::BeginClick {
                        button: anyremote_session::Button::Left,
                        ..
                    } | InputCommand::Button {
                        button: anyremote_session::Button::Left,
                        down: true,
                        ..
                    }
                ),
            id: wire,
            attachment,
            command,
        }));
        Ok(wire)
    }
    /// Explicit debug text requests have their own terminal replies. They do
    /// not create keyboard transitions, infer composition IDs, or replay text.
    pub fn text(&mut self, id: u64, command: TextCommand, now: Instant) -> Result<()> {
        self.text_request(id, command, now).map(|_| ())
    }
    pub fn text_request(&mut self, id: u64, command: TextCommand, now: Instant) -> Result<u64> {
        command.validate()?;
        match command {
            TextCommand::Close { .. } => {}
            TextCommand::OpenDesktop { .. } => ensure!(
                self.desktop_text && self.is_desktop(),
                "desktop text is unavailable"
            ),
            TextCommand::Open { .. } => {
                ensure!(!self.is_desktop(), "APP text requires a window mapping")
            }
            _ if self.is_desktop() => ensure!(self.desktop_text, "desktop text is unavailable"),
            _ => {}
        }
        ensure!(self.input.epoch() != 0, "text requires an input epoch");
        ensure!(
            matches!(command, TextCommand::Close { .. }) || self.input.synchronized(),
            "text requires synchronized input"
        );
        self.send_input(
            vec![id],
            InputCommand::Text {
                epoch: self.input.epoch(),
                command,
            },
            now,
        )?;
        Ok(self.wire)
    }
    pub fn invalidate(&mut self) -> Result<anyremote_input::KeyboardEvent> {
        self.resume_after_cleanup = None;
        let (reset, cancelled) = self.input.invalidate()?;
        for id in cancelled {
            self.error(id, "input_reset", "queued input invalidated by reset");
        }
        Ok(reset)
    }
    pub fn release(&mut self, now: Instant) -> Result<()> {
        self.release_with_id(0, now)
    }
    pub fn release_input(&mut self, id: u64, now: Instant) -> Result<()> {
        self.attached()?;
        ensure!(self.connected(), "not connected");
        self.release_with_id(id, now)
    }
    fn release_with_id(&mut self, id: u64, now: Instant) -> Result<()> {
        let had_attachment = self.active_input_attachment().is_some();
        self.invalidate()?;
        if had_attachment && !self.switching.busy() && self.connected() {
            self.send_input(vec![id], InputCommand::Release, now)?;
        }
        self.gesture_lease = None;
        Ok(())
    }
    pub fn reset_input(&mut self, id: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        self.attached()?;
        ensure!(
            !self.is_desktop(),
            "desktop reset requires a presented mapping"
        );
        let reset = self.invalidate()?;
        self.input.queue_reset(reset, id);
        self.flush_keys(now)
    }

    pub fn focus_desktop(
        &mut self,
        id: u64,
        header: &anyremote_session::media::VideoHeader,
        now: Instant,
    ) -> Result<()> {
        self.require_remote()?;
        let attachment = self.attached()?;
        let target = self.attachment.as_ref().expect("attachment checked").target;
        ensure!(
            matches!(target, ViewTarget::Desktop { .. })
                && header.attachment == attachment
                && header.mapping.matches_target(target),
            "presented frame does not belong to this desktop attachment"
        );
        let reset = self.invalidate()?;
        self.presented_desktop = Some(header.mapping.clone());
        self.input.queue_view_reset(reset, header, id, now);
        self.flush_keys(now)?;
        Ok(())
    }

    /// Resume after proven cleanup and a fresh presented mapping. Membership
    /// changes require local focus; a rejected activation reset carries its own
    /// one-shot explicit focus intent, including for the stdio debug interface.
    pub fn resume_input(
        &mut self,
        header: Option<&anyremote_session::media::VideoHeader>,
        now: Instant,
    ) -> Result<()> {
        if let Some(header) = header
            && self
                .attachment
                .as_ref()
                .is_some_and(|a| a.id == header.attachment)
        {
            ensure!(
                header
                    .mapping
                    .matches_target(self.attachment.as_ref().expect("attachment matched").target),
                "presented mapping belongs to another view source"
            );
            self.observed_mapping = self.observed_mapping.max(header.mapping_id);
            if self.is_desktop() {
                if self
                    .presented_desktop
                    .as_ref()
                    .is_some_and(|old| old != &header.mapping)
                {
                    self.release(now)?;
                }
                self.presented_desktop = Some(header.mapping.clone());
            }
        }
        let Some(resume) = self.resume_after_cleanup else {
            return Ok(());
        };
        if now >= resume.deadline
            || matches!(resume.intent, ResumeIntent::Viewer) && !self.input.focused()
            || !self.remote_allowed()
            || self.switching.busy()
        {
            if now >= resume.deadline && matches!(resume.intent, ResumeIntent::Focus(_)) {
                self.error(0, "focus_recovery_timeout", "focus reset recovery did not receive a fresh foreground mapping before its deadline");
            }
            self.resume_after_cleanup = None;
            return Ok(());
        }
        let Some(resume_mapping) = resume.mapping else {
            return Ok(());
        };
        let Some(attachment) = self.attachment.as_ref() else {
            return Ok(());
        };
        let Some(header) = header.filter(|header| header.attachment == attachment.id) else {
            return Ok(());
        };
        if header.mapping_id <= resume_mapping
            || !self.foreground()
            || !crate::input_gate::input_ready(&header.mapping)
            || matches!(resume.intent, ResumeIntent::Focus(focus) if !focus.matches(header, &self.windows))
        {
            return Ok(());
        }
        let attachment = attachment.id;
        let reset = self.invalidate()?;
        match resume.intent {
            ResumeIntent::Viewer => self.input.queue_resume(reset, header, now),
            ResumeIntent::Focus(focus) => self.input.queue_focus_retry(reset, focus, header),
        }
        self.flush_keys(now)?;
        self.log(
            json!({"event":"input_resume","attachment":attachment,"epoch":self.input.epoch(),"resume_after_mapping":resume_mapping,"presented_mapping":header.mapping_id}),
        );
        Ok(())
    }
    pub fn flush_keys(&mut self, now: Instant) -> Result<()> {
        if self.remote_allowed()
            && self.active_input_attachment().is_some()
            && !self.switching.busy()
            && let Some((ids, command)) = self.input.prepare()?
        {
            let forwarded = matches!(
                &command,
                InputCommand::Keyboard { events, .. }
                    if events
                        .iter()
                        .any(|event| matches!(event, anyremote_session::KeyboardEvent::KeyEvent { .. }))
            );
            let had_forwarded_input = self.input.has_forwarded_input();
            if let Err(error) = self.send_input(ids.clone(), command, now) {
                let queued = match self.input.abort_prepared_keyboard() {
                    Ok(queued) => queued,
                    Err(abort) => {
                        self.log(json!({
                            "event": "keyboard_abort_failed",
                            "message": abort.to_string(),
                        }));
                        Vec::new()
                    }
                };
                for id in ids.into_iter().chain(queued).filter(|id| *id != 0) {
                    self.error(
                        id,
                        "input_not_submitted",
                        "queued keyboard input was not submitted",
                    );
                }
                if had_forwarded_input && let Err(cleanup) = self.release(now) {
                    self.log(json!({
                        "event": "keyboard_cleanup_failed",
                        "message": cleanup.to_string(),
                    }));
                }
                return Err(error);
            }
            self.input.commit_keyboard(forwarded);
        }
        Ok(())
    }
    pub fn pending_input_count(&self) -> usize {
        self.pending.len()
    }

    pub fn begin_pointer(
        &mut self,
        header: &anyremote_session::media::VideoHeader,
        device: anyremote_session::PointerDevice,
        contacts: Vec<anyremote_session::PointerContact>,
        now: Instant,
    ) -> Result<()> {
        self.require_remote()?;
        let attachment = self.attached()?;
        ensure!(
            !self.input_view_changing(),
            "view selection is awaiting native cleanup"
        );
        ensure!(
            header.attachment == attachment,
            "displayed mapping belongs to another attachment"
        );
        self.ensure_request_slot()?;
        let had_forwarded_input = self.input.has_forwarded_input();
        let (sequence, cancelled) = match self.input.begin_pointer() {
            Ok(started) => started,
            Err(error) => {
                self.retire_failed_activation(had_forwarded_input, now);
                return Err(error);
            }
        };
        for id in cancelled {
            self.error(id, "input_reset", "queued input invalidated by touch/pen");
        }
        if let Err(error) = self.submit_input(
            vec![0],
            InputCommand::BeginPointer {
                sequence,
                epoch: self.input.epoch(),
                mapping_id: header.mapping_id,
                device,
                contacts,
            },
            InputBinding::None,
            now,
        ) {
            self.retire_failed_activation(had_forwarded_input, now);
            return Err(error);
        }
        self.resume_after_cleanup = None;
        Ok(())
    }

    pub fn pointer_frame(
        &mut self,
        header: &anyremote_session::media::VideoHeader,
        device: anyremote_session::PointerDevice,
        contacts: Vec<anyremote_session::PointerContact>,
        now: Instant,
    ) -> Result<()> {
        self.require_remote()?;
        let attachment = self.attached()?;
        ensure!(
            !self.input_view_changing(),
            "view selection is awaiting native cleanup"
        );
        ensure!(
            header.attachment == attachment,
            "displayed mapping belongs to another attachment"
        );
        ensure!(
            self.input.synchronized() || self.input.pointer_epoch_active(),
            "touch/pen frame requires an active input epoch"
        );
        self.ensure_request_slot()?;
        self.input.mark_pointer_active();
        let _ = self.submit_input(
            vec![0],
            InputCommand::PointerFrame {
                epoch: self.input.epoch(),
                mapping_id: header.mapping_id,
                device,
                contacts,
            },
            InputBinding::None,
            now,
        )?;
        Ok(())
    }

    pub fn begin_click(
        &mut self,
        id: u64,
        header: &anyremote_session::media::VideoHeader,
        point: [i32; 2],
        button: anyremote_input::Button,
        now: Instant,
    ) -> Result<()> {
        self.activation_click(id, header, point, button, InputBinding::None, now)
            .map(|_| ())
    }

    pub fn start_pointer(
        &mut self,
        header: &anyremote_session::media::VideoHeader,
        over: MappedPointerPoint,
        button: anyremote_input::Button,
        now: Instant,
    ) -> Result<RequestId> {
        ensure!(
            self.mapped_pointer_gestures && !self.is_desktop(),
            "mapped pointer gestures unavailable"
        );
        self.require_remote()?;
        ensure!(
            !self.input_view_changing(),
            "view selection is awaiting native cleanup"
        );
        ensure!(
            self.attached()? == over.attachment
                && over.attachment == header.attachment
                && over.mapping_id == header.mapping_id
                && crate::input_gate::in_view(over.point, header.size, &header.mapping),
            "gesture DOWN no longer belongs to the visible source"
        );
        let point = over.point;
        if self.input.synchronized() && !self.input.arming() && self.foreground() {
            let planned = self
                .input
                .pointer_command(
                    header.mapping_id,
                    Pointer::Button {
                        point,
                        button,
                        down: true,
                    },
                )
                .context("cannot start pointer gesture")?;
            self.submit_pointer(vec![0], planned, InputBinding::Begin(over), now)
        } else {
            self.activation_click(0, header, point, button, InputBinding::Begin(over), now)
        }
    }

    /// Bind the foreground-establishing DOWN to the same hit observation as
    /// an already active source. BeginClick also starts a new keyboard epoch.
    pub fn activate_source_press(
        &mut self,
        header: &anyremote_session::media::VideoHeader,
        point: [i32; 2],
        hit: RequestId,
        now: Instant,
    ) -> Result<RequestId> {
        self.activation_click(
            0,
            header,
            point,
            anyremote_input::Button::Left,
            InputBinding::Root(hit),
            now,
        )
    }

    fn activation_click(
        &mut self,
        id: u64,
        header: &anyremote_session::media::VideoHeader,
        point: [i32; 2],
        button: anyremote_input::Button,
        binding: InputBinding,
        now: Instant,
    ) -> Result<RequestId> {
        self.require_remote()?;
        let attachment = self.attached()?;
        ensure!(
            !self.input_view_changing(),
            "view selection is awaiting native cleanup"
        );
        ensure!(
            header.attachment == attachment,
            "displayed mapping belongs to another attachment"
        );
        let (_, _, surfaces) = header
            .mapping
            .window()
            .context("activation clicks require a window view")?;
        let target = crate::input_gate::hit_surface(point, header.size, surfaces)
            .context("click has no captured native target")?;
        self.ensure_request_slot()?;
        let had_forwarded_input = self.input.has_forwarded_input();
        let (sequence, cancelled) =
            match self
                .input
                .begin_click(header, target.window_id, button, now)
            {
                Ok(click) => click,
                Err(error) => {
                    self.retire_failed_activation(had_forwarded_input, now);
                    return Err(error);
                }
            };
        for id in cancelled {
            self.error(
                id,
                "input_reset",
                "queued input invalidated by activation click",
            );
        }
        let press = match self.submit_input(
            vec![id],
            InputCommand::BeginClick {
                sequence,
                epoch: self.input.epoch(),
                mapping_id: header.mapping_id,
                point,
                button: button.into(),
            },
            binding,
            now,
        ) {
            Ok(press) => press,
            Err(error) => {
                self.retire_failed_activation(had_forwarded_input, now);
                return Err(error);
            }
        };
        self.resume_after_cleanup = None;
        Ok(press)
    }

    pub fn activate(&mut self, id: u64, mapping: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        let attachment = self.attached()?;
        ensure!(
            !self.is_desktop(),
            "desktop input uses a presented frame reset, not window activation"
        );
        self.invalidate()?;
        let wire = self.control(id, Command::Activate { attachment }, now)?;
        self.input.activate(wire, attachment, mapping, now);
        Ok(())
    }
    pub fn select(&mut self, id: u64, window: Option<u64>, now: Instant) -> Result<()> {
        ensure!(self.connected(), "not connected");
        if window.is_some() {
            self.require_remote()?;
        }
        ensure!(window != Some(0), "window id must be nonzero");
        let window = match window {
            Some(id) if self.windows.iter().any(|w| w.window_id == id) => Some(
                crate::window_catalog::root(&self.windows, id)
                    .context("popup has no confirmed independent owner")?,
            ),
            other => other,
        };
        self.select_target(id, window.map(SelectionTarget::Window), now)
    }

    pub fn select_desktop(&mut self, id: u64, display: u64, now: Instant) -> Result<()> {
        ensure!(display != 0, "display ID must be nonzero");
        self.select_target(id, Some(SelectionTarget::Desktop(display)), now)
    }

    pub fn select_target(
        &mut self,
        id: u64,
        target: Option<SelectionTarget>,
        now: Instant,
    ) -> Result<()> {
        ensure!(self.connected(), "not connected");
        ensure!(
            !self.view_transition() && self.retained.len() <= 1,
            "close other APP views before a single-view switch"
        );
        if target.is_some() {
            self.require_remote()?;
        }
        if let Some(old) = self.switching.select(Selection { id, target }) {
            self.error(
                old.id,
                "superseded",
                "a newer view selection replaced this request",
            );
        }
        self.log(json!({"event":"selection","id":id,"target":target,"attachment":self.attachment}));
        self.drive_switch(None, now)
    }
    fn cancel_selection(&mut self, code: &str, reason: &str) {
        if let Some(selection) = self.switching.cancel() {
            self.error(selection.id, code, reason);
        }
    }
    fn clear_attachment(&mut self, queue: bool) -> Result<()> {
        self.gesture_lease = None;
        self.invalidate()?;
        self.attachment = None;
        self.observed_mapping = 0;
        self.presented_desktop = None;
        self.effects.push(Effect::ClearVideo { queue });
        Ok(())
    }
    fn drive_switch(&mut self, completion: Option<&ServerEvent>, now: Instant) -> Result<()> {
        let current = self.attachment.as_ref().map(|a| (a.id, a.target.into()));
        let Some(plan) = self.switching.plan(current) else {
            return Ok(());
        };
        match plan {
            Plan::Send(step) => {
                self.invalidate()?;
                self.remembered = None;
                self.effects.push(Effect::ClearVideo { queue: true });
                let command = match step {
                    Step::Detach(attachment) => Command::Detach { attachment },
                    Step::Attach(SelectionTarget::Window(window_id)) => {
                        Command::Attach { window_id }
                    }
                    Step::Attach(SelectionTarget::Desktop(display_id)) => {
                        Command::AttachDesktop { display_id }
                    }
                };
                let wire = self.control(0, command, now)?;
                self.switching.sent(wire, step);
            }
            Plan::Complete(selection) => {
                self.remembered = selection.target;
                if let Some(target) = selection.target {
                    self.select_effect(target);
                }
                if selection.id != 0 {
                    self.effects
                        .push(Effect::SelectionResult(selection.id, Ok(())));
                    // Local no-op is a local result, never a forged protocol reply with id=0.
                    let message = completion
                        .map(|e| serde_json::to_value(e).expect("protocol serialization"))
                        .unwrap_or_else(|| {
                            json!({"Attached":{"attachment":self.attachment,
                            "view":self.attached_view()}})
                        });
                    self.log(json!({"event":"reply","id":selection.id,"wire_id":completion.and_then(ServerEvent::request_id),"message":message,"unchanged":completion.is_none()}));
                } else {
                    self.log(json!({"event":"selection_complete","id":selection.id,"target":selection.target,"attachment":self.attachment,"unchanged":completion.is_none()}));
                }
            }
        }
        Ok(())
    }
    fn attached_view(&self) -> Option<ViewInfo> {
        match self.attachment.as_ref()?.target {
            ViewTarget::Window { window_id, .. } => self
                .windows
                .iter()
                .find(|window| window.window_id == window_id)
                .cloned()
                .map(ViewInfo::Window),
            ViewTarget::Desktop { display_id } => self
                .displays
                .iter()
                .find(|display| display.display_id == display_id)
                .cloned()
                .map(ViewInfo::Desktop),
        }
    }

    fn select_effect(&mut self, target: SelectionTarget) {
        self.effects.push(match target {
            SelectionTarget::Window(id) => Effect::SelectWindow(id),
            SelectionTarget::Desktop(id) => Effect::SelectDisplay(id),
        });
    }
    pub fn connect(&mut self, id: u64) -> Result<()> {
        ensure!(
            self.connection == Connection::Disconnected,
            "disconnect before reconnect"
        );
        self.connection = Connection::Connecting;
        self.effects.push(Effect::Connect(id));
        Ok(())
    }
    pub fn disconnect(&mut self, id: u64) -> Result<()> {
        self.cancel_selection("disconnected", "window selection cancelled by disconnect");
        self.invalidate()?;
        self.authority.disconnected();
        self.connection = Connection::Disconnecting;
        self.effects.push(Effect::WindowsChanged);
        self.effects.push(Effect::Disconnect(id));
        Ok(())
    }
    pub fn on_connected(&mut self) {
        if self.connection == Connection::Connecting {
            self.connection = Connection::Connected;
        }
    }
    pub fn on_disconnected(&mut self, reason: &str) -> Result<()> {
        self.input.forget_forwarded_input();
        self.input_desktop = None;
        self.desktop_ready_revision = None;
        self.retained.clear();
        self.tray_icons = None;
        self.watched_tray_icons.clear();
        self.media_controls_watching = false;
        if !self.media_controls.is_empty() {
            self.media_controls.clear();
            if let Some(connection_id) = self.connection_id {
                self.effects.push(Effect::MediaControlsChanged {
                    connection_id,
                    controls: Vec::new(),
                });
            }
        }
        self.effects.push(Effect::WindowsChanged);
        self.connection_id = None;
        self.launcher_icons = false;
        self.app_search = false;
        self.launch_by_path = false;
        self.search_results.clear();
        self.icon_results.clear();
        self.launchers.clear();
        self.clipboard_exchange = false;
        self.app_audio = false;
        self.app_audio_opus10 = false;
        self.session_audio = false;
        self.window_mode_control = false;
        self.window_close = false;
        self.mapped_pointer_gestures = false;
        self.mapped_window_layout = false;
        self.workspace_displays = false;
        self.workspace_launch = false;
        self.exclusive_session = false;
        self.workspace_origin = [0, 0];
        self.client_workspace_monitors.clear();
        self.host_protocol_version = None;
        self.host_version = None;
        self.host_build = None;
        self.tray_icons_supported = false;
        self.tray_icons = None;
        self.watched_tray_icons.clear();
        self.hover_pointer = false;
        self.cursor_shape = false;
        self.cursor_watching = false;
        self.notifications_supported = false;
        self.notifications_watching = false;
        self.media_controls_supported = false;
        self.media_controls_watching = false;
        self.media_controls.clear();
        self.window_occlusion_supported = false;
        self.client_telemetry_supported = false;
        self.client_identity_supported = false;
        self.video_config_supported = false;
        self.host_video_codecs.clear();
        self.active_video_codec = anyremote_session::media::VideoCodec::H264;
        self.persistent_video_stream = false;
        self.desktop_text = false;
        self.microphone = false;
        self.microphone_session = false;
        self.connection = Connection::Disconnected;
        self.authority.disconnected();
        self.text_observation = None;
        self.lease = LeaseState::Available;
        if self.switching.busy() {
            self.remembered = None;
        }
        if let Some(selection) = self.switching.disconnected() {
            self.error(selection.id, "disconnected", reason);
        }
        let pending: Vec<_> = self.pending.drain().map(|(_, p)| p).collect();
        for pending in pending {
            for id in pending.ids {
                if id != 0 {
                    self.error(id, "disconnected", reason);
                }
            }
        }
        self.clear_attachment(true)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|p| p.started + p.timeout)
            .chain(self.resume_after_cleanup.map(|resume| resume.deadline))
            .chain(self.switching.cleanup_deadline())
            .min()
    }
    pub fn timeout(&mut self, now: Instant) -> Result<()> {
        if self
            .switching
            .cleanup_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            let attachment = self
                .switching
                .cleanup_attachment()
                .expect("cleanup deadline");
            self.switching.fail_cleanup(attachment);
            self.cancel_selection(
                "cleanup_timeout",
                "attachment cleanup was not confirmed; select again only after recovery",
            );
        }
        if self
            .resume_after_cleanup
            .is_some_and(|resume| now >= resume.deadline)
        {
            if matches!(
                self.resume_after_cleanup.map(|r| r.intent),
                Some(ResumeIntent::Focus(_))
            ) {
                self.error(0, "focus_recovery_timeout", "focus reset recovery did not receive a fresh foreground mapping before its deadline");
            }
            self.resume_after_cleanup = None;
        }
        // An expired catalog image has no input or lease side effects.
        // Its absence must not disconnect an otherwise healthy mapped APP.
        let expired: Vec<_> = self
            .pending
            .extract_if(|_, p| {
                (p.asset.is_some()
                    || p.search
                    || p.local_audio
                    || p.action.as_ref().is_some_and(DesktopAction::is_launch))
                    && now >= p.started + p.timeout
            })
            .collect();
        for (_, pending) in expired {
            // Audio consent and native teardown have their own state machines.
            // Device deadlines must not close an active video/input connection.
            if pending.local_audio {
                continue;
            }
            for id in pending.ids {
                if pending
                    .action
                    .as_ref()
                    .is_some_and(DesktopAction::is_launch)
                {
                    self.error(
                        id,
                        "launch_timeout",
                        "remote launch was not confirmed; check the window list",
                    );
                } else if pending.search {
                    self.error(id, "search_timeout", "application search timed out");
                } else {
                    self.error(id, "asset_timeout", "window asset read timed out");
                }
            }
        }
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.error(
                0,
                "request_timeout",
                "server acknowledgment deadline exceeded; closing connection",
            );
            self.disconnect(0)?;
            let pending: Vec<_> = self.pending.drain().map(|(_, p)| p).collect();
            for pending in pending {
                for id in pending.ids {
                    if id != 0 {
                        self.error(
                            id,
                            "request_timeout",
                            "connection retired after missing acknowledgment",
                        );
                    }
                }
            }
        }
        Ok(())
    }
    pub fn update_window(&mut self, window: &WindowInfo) {
        if let Some(old) = self
            .windows
            .iter_mut()
            .find(|w| w.window_id == window.window_id)
        {
            *old = window.clone();
        } else {
            self.windows.push(window.clone());
        }
        if window.role != anyremote_session::WindowRole::Independent
            || !(window.visible || window.minimized)
        {
            self.retire_asset_reads(false);
        }
        self.effects.push(Effect::WindowsChanged);
    }
    fn update_app(&mut self, app: &AppInfo) -> Result<()> {
        if let Some(old) = self.apps.iter_mut().find(|old| old.app_id == app.app_id) {
            *old = app.clone();
        } else {
            ensure!(self.apps.len() < 64, "APP catalog exceeds limit");
            self.apps.push(app.clone());
        }
        Ok(())
    }

    fn observe_text(&mut self, attachment: u64, generation: u64, cleanup: Option<&CleanupResult>) {
        let relevant = self.attachment.as_ref().is_some_and(|a| a.id == attachment)
            || self.switching.cleanup_attachment() == Some(attachment);
        if !relevant
            || self
                .text_observation
                .as_ref()
                .is_some_and(|old| old.attachment == attachment && old.generation > generation)
        {
            return;
        }
        match &mut self.text_observation {
            Some(old) if old.attachment == attachment && old.generation == generation => {
                if let Some(cleanup) = cleanup {
                    old.cleanup = Some(cleanup.clone());
                }
            }
            slot => {
                *slot = Some(TextObservation {
                    attachment,
                    generation,
                    cleanup: cleanup.cloned(),
                })
            }
        }
    }

    fn resume_switch_after_cleanup(&mut self, now: Instant) -> Result<()> {
        let Some(attachment) = self.switching.cleanup_attachment() else {
            return Ok(());
        };
        if let Some(text) = &self.text_observation
            && text.attachment == attachment
        {
            if matches!(&text.cleanup, Some(CleanupResult::Pending { error }) if error.code != anyremote_session::ErrorCode::TextCleanupInProgress)
            {
                self.switching.fail_cleanup(attachment);
                self.cancel_selection(
                    "cleanup_pending",
                    "native text cleanup failed; automatic window switch cancelled",
                );
                return Ok(());
            }
            self.switching.text_cleanup(
                attachment,
                text.generation,
                matches!(text.cleanup, Some(CleanupResult::Complete)),
            );
        }
        // Another attachment can acquire control before this stream delivers
        // the retired text completion. Its lease also proves our old lease
        // ended; Held for the same attachment can still precede Releasing.
        self.switching.lease_released(match self.lease {
            LeaseState::Available => true,
            LeaseState::Held { attachment: owner }
            | LeaseState::Releasing { attachment: owner } => owner != attachment,
        });
        if self.switching.finish_cleanup() {
            self.drive_switch(None, now)?;
        }
        Ok(())
    }
    pub fn server(&mut self, event: ServerEvent, now: Instant) -> Result<()> {
        event.validate()?;
        if !self.connected() {
            return Ok(());
        }
        let wire = event.request_id().map(RequestId::get);
        if matches!(event, ServerEvent::AppLaunched { .. })
            && !wire
                .and_then(|id| self.pending.get(&id))
                .and_then(|p| p.action.as_ref())
                .is_some_and(DesktopAction::is_launch)
        {
            return Ok(());
        }
        if matches!(event, ServerEvent::ApplicationSearchResults { .. })
            && !wire
                .and_then(|id| self.pending.get(&id))
                .is_some_and(|p| p.search)
        {
            return Ok(());
        }
        if matches!(
            event,
            ServerEvent::WindowAsset { .. } | ServerEvent::LauncherIcon { .. }
        ) && !wire
            .and_then(|id| self.pending.get(&id))
            .is_some_and(|p| p.asset.is_some())
        {
            // Late or unsolicited observations cannot complete a different command.
            return Ok(());
        }
        let pending = wire.and_then(|id| self.pending.remove(&id));
        if let ServerEvent::AppLaunched { .. } = &event
            && let Some(pending) = &pending
            && let Some(action) = &pending.action
            && let Err(error) = action.result(&event)
        {
            self.error(pending.ids[0], "launch_mismatch", error);
            return Ok(());
        }
        if let Some(p) = &pending
            && p.search
        {
            self.finish_search(p.ids[0], event);
            return Ok(());
        }
        if let Some(p) = &pending
            && let Some(view) = p.view
        {
            self.finish_view(&p.ids, view, &event)?;
            return Ok(());
        }
        if let Some(Pending {
            asset: Some(asset),
            ids,
            ..
        }) = &pending
        {
            let id = ids[0];
            self.log(json!({"event":"reply","id":id,"wire_id":wire,"message":event.diagnostic()}));
            let effect = asset.complete(self, id, event);
            self.effects.push(effect);
            return Ok(());
        }
        if let ServerEvent::WindowAttention { window_id } = &event
            && let Some(connection_id) = self.connection_id
            && self.remote_allowed()
            && Self::has_asset_window(&self.windows, *window_id)
        {
            self.effects.push(Effect::WindowAttention {
                connection_id,
                window_id: *window_id,
            });
        }
        if let ServerEvent::WindowAssetChanged { window_id, kind } = &event
            && self.remote_allowed()
            && Self::has_asset_window(&self.windows, *window_id)
            && let Some(connection_id) = self.connection_id
        {
            self.effects.push(Effect::WindowAssetChanged {
                connection_id,
                window_id: *window_id,
                kind: *kind,
            });
        }
        if let ServerEvent::NotificationPosted { notification } = &event
            && self.remote_allowed()
            && let Some(connection_id) = self.connection_id
        {
            self.effects.push(Effect::NotificationPosted {
                connection_id,
                notification: notification.clone(),
            });
        }
        if let ServerEvent::NotificationRemoved { notification_id } = &event
            && self.remote_allowed()
            && let Some(connection_id) = self.connection_id
        {
            self.effects.push(Effect::NotificationRemoved {
                connection_id,
                notification_id: *notification_id,
            });
        }
        if let Some(p) = &pending
            && p.input_kind == PendingInput::UnfocusedHover
        {
            // Unfocused hover never claims a lease or mutates input state;
            // transient occlusion/geometry rejections are silently ignored.
            return Ok(());
        }
        let current = |attachment| self.attachment.as_ref().is_some_and(|a| a.id == attachment);
        let retained_gesture_match = |attachment| {
            self.gesture_lease
                .is_some_and(|g| g.attachment == attachment)
        };
        let relevant_input = match &event {
            ServerEvent::InputResult { attachment, .. }
            | ServerEvent::InputState { attachment, .. } => {
                (current(*attachment) || retained_gesture_match(*attachment))
                    && !self.switching.busy()
                    && self.remote_allowed()
            }
            _ => false,
        };
        match &event {
            ServerEvent::Welcome {
                version,
                session_id,
                connection_id,
                clipboard_exchange,
                app_audio,
                app_audio_opus10,
                session_audio,
                tray_audio,
                window_mode_control,
                window_close,
                mapped_pointer_gestures,
                mapped_window_layout,

                workspace_displays,
                workspace_launch,
                exclusive_session,
                tray_icons,
                hover_pointer,
                cursor_shape,
                notifications,
                media_controls,
                window_occlusion,
                video_config,
                pointer_input,
                client_telemetry,
                client_identity,
                video_codecs,
                host_version,
                host_build,
                desktop_text,
                microphone,
                microphone_session,
                ..
            } => {
                self.host_protocol_version = Some(*version);
                self.host_version.clone_from(host_version);
                self.host_build.clone_from(host_build);
                self.clipboard_exchange = *clipboard_exchange;
                self.app_audio = *app_audio;
                self.app_audio_opus10 = *app_audio_opus10;
                self.session_audio = *session_audio;
                self.tray_audio = *tray_audio;
                self.window_mode_control = *window_mode_control;
                self.window_close = *window_close;
                self.mapped_pointer_gestures = *mapped_pointer_gestures;
                self.mapped_window_layout = *mapped_window_layout;
                self.workspace_displays = *workspace_displays;
                self.workspace_launch = *workspace_launch;
                self.exclusive_session = *exclusive_session;
                self.workspace_origin = [0, 0];
                self.client_workspace_monitors.clear();
                self.tray_icons_supported = *tray_icons;
                self.tray_icons = None;
                self.watched_tray_icons.clear();
                self.hover_pointer = *hover_pointer;
                self.cursor_shape = *cursor_shape;
                self.notifications_supported = *notifications;
                self.notifications_watching = false;
                self.media_controls_supported = *media_controls;
                self.media_controls_watching = false;
                self.media_controls.clear();
                self.window_occlusion_supported = *window_occlusion;
                self.client_telemetry_supported = *client_telemetry;
                self.client_identity_supported = *client_identity;
                self.video_config_supported = *video_config;
                self.pointer_input = *pointer_input;
                self.host_video_codecs = video_codecs.clone();
                self.active_video_codec = anyremote_session::media::VideoCodec::H264;
                self.persistent_video_stream = false;
                self.desktop_text = *desktop_text;
                self.microphone = *microphone;
                self.microphone_session = *microphone_session;
                self.connection_id = Some(*connection_id);
                if self.session.is_some_and(|old| old != *session_id) {
                    self.remembered = None;
                    self.authority = authority::Authority::default();
                    self.apps.clear();
                    self.launchers.clear();
                    self.launcher_icons = false;
                    self.app_search = false;
                    self.launch_by_path = false;
                    self.clear_search();
                    self.windows.clear();
                    self.displays.clear();
                    self.effects.push(Effect::WindowsChanged);
                    self.log(json!({"event":"session_changed","previous":self.session,"current":session_id,"reattach_required":true}));
                }
                self.session = Some(*session_id);
                if *video_config {
                    let preferred_codec = video_codecs
                        .iter()
                        .copied()
                        .find(|&codec| match codec {
                            anyremote_session::media::VideoCodec::H264 => true,
                            anyremote_session::media::VideoCodec::Hevc => self.local_hevc_decoder,
                        })
                        .unwrap_or(anyremote_session::media::VideoCodec::H264);
                    self.control(
                        0,
                        Command::ConfigureVideo {
                            codec: preferred_codec,
                            persistent_stream: true,
                        },
                        now,
                    )?;
                }
                if *client_identity && let Some(name) = self.client_device_name.clone() {
                    self.control(0, Command::IdentifyClient { name }, now)?;
                }
                self.control(0, Command::WindowsSessionStatus, now)?;
                self.control(0, Command::ListWindows, now)?;
                self.control(0, Command::ListDisplays, now)?;
                self.control(0, Command::ListApps, now)?;
                self.control(0, Command::ListLaunchers, now)?;
            }
            ServerEvent::WindowsSessionStatus { status, .. }
            | ServerEvent::LocalReturnRequested { status, .. }
            | ServerEvent::WindowsSessionChanged { status } => {
                if self.authority.observe(status)? {
                    self.revoke_intent()?;
                }
                self.refresh_tray_icons(now)?;
                self.reopen_remembered(now)?;
            }
            ServerEvent::InputDesktopChanged { revision, state } => {
                let previous = self.input_desktop;
                if previous.is_some_and(|(r, _)| *revision < r) {
                    return Ok(());
                }
                ensure!(
                    !previous.is_some_and(|(r, s)| r == *revision && s != *state),
                    "desktop state changed without a new revision"
                );
                if previous != Some((*revision, *state)) {
                    self.desktop_ready_revision = None;
                    self.input_desktop = Some((*revision, *state));
                    if previous.is_some()
                        || *state != anyremote_session::InputDesktopState::DefaultActive
                    {
                        self.revoke_intent()?;
                        self.attachment = None;
                        self.observed_mapping = 0;
                        self.presented_desktop = None;
                    }
                    self.effects.push(Effect::WindowsChanged);
                }
            }
            ServerEvent::InputDesktopReady { revision } => {
                if self.input_desktop
                    == Some((
                        *revision,
                        anyremote_session::InputDesktopState::DefaultActive,
                    ))
                    && self.desktop_ready_revision != Some(*revision)
                {
                    self.desktop_ready_revision = Some(*revision);
                    self.effects.push(Effect::WindowsChanged);
                    self.refresh_tray_icons(now)?;
                    self.reopen_remembered(now)?;
                }
            }
            ServerEvent::Launchers {
                launchers,
                launcher_icons,
                app_search,
                launch_by_path,
                ..
            } => {
                self.launchers.clone_from(launchers);
                self.launcher_icons = *launcher_icons;
                self.app_search = *app_search;
                self.launch_by_path = *launch_by_path;
                if !self.app_search {
                    self.clear_search();
                }
                self.retire_asset_reads(false);
                self.effects.push(Effect::WindowsChanged);
            }
            ServerEvent::Apps { apps, .. } => self.apps.clone_from(apps),
            ServerEvent::AppLaunched {
                app,
                workspace_origin,
                ..
            } => {
                if self.workspace_displays {
                    self.workspace_origin = *workspace_origin;
                }
                self.update_app(app)?;
            }
            ServerEvent::AppCloseRequested { app, .. } | ServerEvent::AppChanged { app } => {
                self.update_app(app)?
            }
            ServerEvent::AppExited { app_id, exit_code } => {
                self.apps.retain(|app| app.app_id != *app_id);
                if let Some(connection_id) = self.connection_id {
                    self.effects.push(Effect::AppExited {
                        connection_id,
                        app_id: *app_id,
                        exit_code: *exit_code,
                    });
                }
            }
            ServerEvent::Attached {
                request_id,
                attachment,
                view,
                selected,
            } => {
                if !self
                    .switching
                    .confirmed(request_id.get(), Step::Attach(attachment.target.into()))
                {
                    self.error(
                        0,
                        "unexpected_attachment",
                        "unmatched attachment reply; closing connection",
                    );
                    self.disconnect(0)?;
                } else if !selected {
                    self.remember_view(attachment)?;
                    self.cancel_selection("view_only", "APP view opened without input selection");
                } else {
                    self.gesture_lease = None;
                    self.remember_view(attachment)?;
                    self.invalidate()?;
                    self.text_observation = None;
                    self.effects.push(Effect::ClearVideo { queue: false });
                    self.attachment = Some(attachment.clone());
                    self.observed_mapping = 0;
                    self.presented_desktop = None;
                    match view {
                        ViewInfo::Window(window) => self.update_window(window),
                        ViewInfo::Desktop(display) => {
                            self.displays.retain(|d| d.display_id != display.display_id);
                            self.displays.push(display.clone());
                            self.effects.push(Effect::WindowsChanged);
                        }
                    }
                    self.select_effect(attachment.target.into());
                    self.sync_notification_watch(now)?;
                    self.drive_switch(Some(&event), now)?;
                    if !self.remote_allowed() {
                        self.effects.push(Effect::ClearVideo { queue: true });
                    }
                }
            }
            ServerEvent::TrayIcons { icons, .. } => {
                self.tray_icons = Some(icons.clone());
                self.effects.push(Effect::WindowsChanged);
            }
            ServerEvent::TrayIconsChanged { icons } => {
                let mut prev_png: HashMap<String, Vec<u8>> = self
                    .tray_icons
                    .take()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|icon| icon.icon_png.map(|png| (icon.icon_id, png)))
                    .collect();
                let merged = icons
                    .iter()
                    .map(|icon| {
                        let mut item = icon.clone();
                        if item.icon_png.is_none() && item.icon_png_unchanged {
                            item.icon_png = prev_png.remove(&item.icon_id);
                        }
                        item.icon_png_unchanged = false;
                        item
                    })
                    .collect();
                self.tray_icons = Some(merged);
                self.effects.push(Effect::WindowsChanged);
            }
            ServerEvent::MediaControlsWatchSet {
                enabled, controls, ..
            } => {
                self.media_controls_watching = *enabled;
                self.media_controls.clone_from(controls);
                if let Some(connection_id) = self.connection_id {
                    self.effects.push(Effect::MediaControlsChanged {
                        connection_id,
                        controls: controls.clone(),
                    });
                }
            }
            ServerEvent::MediaControlsChanged { controls } => {
                self.media_controls.clone_from(controls);
                if self.remote_allowed()
                    && let Some(connection_id) = self.connection_id
                {
                    self.effects.push(Effect::MediaControlsChanged {
                        connection_id,
                        controls: controls.clone(),
                    });
                }
            }
            ServerEvent::Windows { windows, .. } => {
                self.windows.clone_from(windows);
                self.retire_asset_reads(false);
                self.effects.push(Effect::WindowsChanged);
            }
            ServerEvent::Displays { displays, .. } | ServerEvent::DisplaysChanged { displays } => {
                self.retained.retain(|_, view| match view.target {
                    ViewTarget::Desktop { display_id } => displays
                        .iter()
                        .any(|display| display.display_id == display_id),
                    ViewTarget::Window { .. } => true,
                });
                self.displays.clone_from(displays);
                self.effects.push(Effect::WindowsChanged);
                let display_exists = |target: SelectionTarget| match target {
                    SelectionTarget::Desktop(id) => displays.iter().any(|d| d.display_id == id),
                    SelectionTarget::Window(_) => true,
                };
                if self
                    .remembered
                    .is_some_and(|target| !display_exists(target))
                {
                    self.remembered = None;
                }
                if self
                    .switching
                    .desired()
                    .and_then(|s| s.target)
                    .is_some_and(|target| !display_exists(target))
                {
                    self.cancel_selection("display_removed", "selected display lifetime ended");
                }
                if self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| !display_exists(a.target.into()))
                {
                    self.clear_attachment(true)?;
                    self.sync_notification_watch(now)?;
                }
            }
            ServerEvent::WindowViewport {
                workspace_origin, ..
            }
            | ServerEvent::MappedWindowLayout {
                workspace_origin, ..
            } => {
                if self.workspace_displays {
                    self.workspace_origin = *workspace_origin;
                }
            }
            ServerEvent::Mapping {
                attachment,
                mapping_id,
                ..
            } if current(*attachment) => {
                self.observed_mapping = self.observed_mapping.max(*mapping_id);
            }
            ServerEvent::WindowOpened { window } | ServerEvent::WindowChanged { window, .. } => {
                self.update_window(window)
            }
            ServerEvent::Detached {
                request_id,
                attachment,
                cleanup,
            } => {
                let confirmed = self
                    .switching
                    .confirmed(request_id.get(), Step::Detach(*attachment));
                let was_current = current(*attachment);
                self.forget_view(*attachment);
                if was_current {
                    self.clear_attachment(true)?;
                    self.sync_notification_watch(now)?;
                }
                if confirmed && matches!(cleanup, CleanupResult::Complete) {
                    self.drive_switch(Some(&event), now)?;
                } else if confirmed
                    && matches!(cleanup, CleanupResult::Pending { error } if matches!(error.code,
                        anyremote_session::ErrorCode::TextCleanupInProgress | anyremote_session::ErrorCode::CleanupPending))
                {
                    let text_pending = matches!(cleanup, CleanupResult::Pending { error }
                        if error.code == anyremote_session::ErrorCode::TextCleanupInProgress);
                    self.switching.wait_cleanup(*attachment, now, text_pending);
                    if let Some(selection) = self.switching.complete_detach_intent() {
                        self.effects
                            .push(Effect::SelectionResult(selection.id, Ok(())));
                        self.log(json!({"event":"reply","id":selection.id,"wire_id":wire,"message":event.diagnostic()}));
                    }
                    self.resume_switch_after_cleanup(now)?;
                } else if confirmed || was_current {
                    self.remembered = None;
                    self.cancel_selection(
                        "cleanup_pending",
                        "retired attachment cleanup was not confirmed; select again to retry",
                    );
                }
            }
            ServerEvent::TextContext {
                attachment,
                generation,
                ..
            } => {
                self.observe_text(*attachment, *generation, None);
                self.resume_switch_after_cleanup(now)?;
            }
            ServerEvent::TextResult {
                attachment,
                generation: Some(generation),
                cleanup,
                ..
            } => {
                self.observe_text(*attachment, *generation, cleanup.as_ref());
                self.resume_switch_after_cleanup(now)?;
            }
            ServerEvent::TextState {
                attachment,
                generation,
                cleanup,
            } => {
                self.observe_text(*attachment, *generation, Some(cleanup));
                self.resume_switch_after_cleanup(now)?;
            }
            ServerEvent::ViewSelectionChanged {
                selected_attachment,
            } => {
                match selected_attachment {
                    Some(id) if self.retained.contains_key(id) => self.select_retained(*id)?,
                    _ => {
                        self.clear_attachment(false)?;
                        self.text_observation = None;
                        self.remembered = None;
                        self.effects.push(Effect::WindowsChanged);
                    }
                }
                self.sync_notification_watch(now)?;
            }
            ServerEvent::Lease { lease } => {
                self.lease = lease.clone();
                if matches!(self.lease, LeaseState::Available)
                    && let Some(gesture) = self.gesture_lease
                    && !self
                        .pending
                        .values()
                        .any(|p| p.epoch == Some(gesture.epoch))
                {
                    self.gesture_lease = None;
                    self.invalidate()?;
                }
                self.resume_switch_after_cleanup(now)?;
            }
            ServerEvent::AttachmentRetired {
                attachment,
                retained_press,
                ..
            } => {
                let selected = current(*attachment);
                self.forget_view(*attachment);
                if selected {
                    if let Some(press) = *retained_press
                        && self.input.synchronized()
                        && self.input.owns_button(anyremote_input::Button::Left)
                    {
                        self.remembered = None;
                        self.cancel_selection(
                            "attachment_retired",
                            "current attachment was retired by the host",
                        );
                        self.attachment = None;
                        self.observed_mapping = 0;
                        self.presented_desktop = None;
                        self.gesture_lease = Some(RetainedGestureLease {
                            attachment: *attachment,
                            press,
                            epoch: self.input.epoch(),
                        });
                        self.effects.push(Effect::ClearVideo { queue: true });
                    } else {
                        self.remembered = None;
                        self.cancel_selection(
                            "attachment_retired",
                            "current attachment was retired by the host",
                        );
                        self.clear_attachment(true)?;
                    }
                    self.sync_notification_watch(now)?;
                }
            }
            ServerEvent::Activation {
                request_id,
                attachment,
                outcome,
                window,
            } if current(*attachment) && !self.switching.busy() && self.remote_allowed() => {
                if self.input.activation(
                    request_id.get(),
                    *outcome,
                    window.window_id,
                    window.geometry.input_revision,
                )? {
                    self.update_window(window);
                    self.flush_keys(now)?;
                }
            }
            ServerEvent::InputResult {
                sequence,
                outcome,
                state,
                cleanup,
                ..
            } if relevant_input => {
                self.confirm_input_release(wire, state.as_ref(), cleanup.as_ref());
                if let Some(pending) = pending
                    .as_ref()
                    .filter(|p| p.epoch == Some(self.input.epoch()))
                {
                    let invalid = if let Some(state) = state {
                        self.input
                            .snapshot(*sequence, &state.keyboard.clone().into())?
                    } else {
                        false
                    };
                    // A hover can outlive the presented window family. Its rejection
                    // does not revoke keys the Host already acknowledged.
                    let input_or_geometry_rejected = matches!(outcome,
                        InputOutcome::Rejected { error } if matches!(error.code,
                            anyremote_session::ErrorCode::InputRejected | anyremote_session::ErrorCode::StaleGeometry));
                    let idle_hover = input_or_geometry_rejected
                        && (pending.input_kind == PendingInput::Hover
                            || (self.is_desktop() && pending.input_kind == PendingInput::Other))
                        && sequence.is_none()
                        && cleanup.is_none()
                        && state.as_ref().is_some_and(|s| {
                            s.keyboard.synchronized
                                && s.buttons.is_empty()
                                && self.input.matches_acknowledged_keyboard(&s.keyboard)
                        });
                    if invalid || (matches!(outcome, InputOutcome::Rejected { .. }) && !idle_hover)
                    {
                        #[cfg(windows)]
                        if let InputOutcome::Rejected { error } = outcome {
                            crate::log_diagnostic(&format!(
                                "input_rejected_invalidated kind={:?} code={:?} msg={} cleanup={:?} invalid={invalid}",
                                pending.input_kind, error.code, error.message, cleanup
                            ));
                        }
                        let recovery = if pending.input_kind == PendingInput::Reset
                            && matches!(cleanup, Some(CleanupResult::Complete))
                            && state.as_ref().is_some_and(|s| !s.keyboard.synchronized)
                            && input_or_geometry_rejected
                        {
                            self.input.focus_recovery(now)
                        } else {
                            None
                        };
                        let failed_retry = self.input.focus_retry();
                        let was_retained_gesture = self.gesture_lease.is_some();
                        self.invalidate()?;
                        if was_retained_gesture {
                            if cleanup.is_none() && pending.input_kind != PendingInput::Release {
                                let _ = self.send_input(vec![0], InputCommand::Release, now);
                            }
                            self.gesture_lease = None;
                        } else if let Some(focus) = recovery {
                            self.resume_after_cleanup = Some(ResumeAfterCleanup {
                                epoch: state.as_ref().map_or(0, |s| s.keyboard.epoch),
                                mapping: Some(self.observed_mapping),
                                deadline: focus.deadline(),
                                intent: ResumeIntent::Focus(focus),
                            });
                            let attachment = self.attached()?;
                            self.log(json!({"event":"focus_recovery","attachment":attachment,
                                "after_mapping":self.observed_mapping,"epoch":self.input.epoch()}));
                        } else if cleanup.is_none() && pending.input_kind != PendingInput::Release {
                            self.send_input(vec![0], InputCommand::Release, now)?;
                        }
                        if failed_retry {
                            self.error(
                                0,
                                "focus_recovery_failed",
                                "focus reset retry rejected; explicit focus is required",
                            );
                        }
                    } else if self.gesture_lease.is_some()
                        && (state
                            .as_ref()
                            .is_some_and(|s| !s.buttons.contains(&anyremote_session::Button::Left))
                            || (matches!(self.lease, LeaseState::Available)
                                && self.gesture_lease.is_some_and(|gesture| {
                                    !self
                                        .pending
                                        .values()
                                        .any(|p| p.epoch == Some(gesture.epoch))
                                })))
                    {
                        self.gesture_lease = None;
                        self.invalidate()?;
                    } else {
                        self.flush_keys(now)?;
                    }
                }
            }
            ServerEvent::InputState {
                state,
                cleanup,
                resume_after_mapping,
                ..
            } if relevant_input => {
                self.confirm_input_release(wire, Some(state), cleanup.as_ref());
                let repeated_cleanup = !state.keyboard.synchronized
                    && self
                        .resume_after_cleanup
                        .is_some_and(|resume| resume.epoch == state.keyboard.epoch);
                if repeated_cleanup {
                    let viewer_unfocused = self
                        .resume_after_cleanup
                        .is_some_and(|r| matches!(r.intent, ResumeIntent::Viewer))
                        && !self.input.focused();
                    if viewer_unfocused {
                        self.resume_after_cleanup = None;
                    } else if let Some(mapping) = resume_after_mapping {
                        let resume = self
                            .resume_after_cleanup
                            .as_mut()
                            .expect("pending cleanup checked");
                        resume.mapping =
                            Some(resume.mapping.map_or(*mapping, |old| old.max(*mapping)));
                    } else if matches!(cleanup, Some(CleanupResult::Pending { .. }))
                        && self
                            .resume_after_cleanup
                            .is_some_and(|r| r.mapping.is_none())
                    {
                        // Still waiting for terminal cleanup completion of this same epoch.
                    } else if !matches!(cleanup, Some(CleanupResult::Complete))
                        || !self
                            .resume_after_cleanup
                            .is_some_and(|r| matches!(r.intent, ResumeIntent::Focus(_)))
                    {
                        self.resume_after_cleanup = None;
                    }
                } else if self.input.snapshot(None, &state.keyboard.clone().into())? {
                    self.invalidate()?;
                    if self.input.focused()
                        && (resume_after_mapping.is_some()
                            || matches!(cleanup, Some(CleanupResult::Pending { .. })))
                    {
                        self.resume_after_cleanup = Some(ResumeAfterCleanup {
                            epoch: state.keyboard.epoch,
                            mapping: *resume_after_mapping,
                            deadline: now + Duration::from_secs(5),
                            intent: ResumeIntent::Viewer,
                        });
                    }
                    if cleanup.is_none() {
                        self.send_input(vec![0], InputCommand::Release, now)?;
                    }
                }
            }
            ServerEvent::VideoConfigured {
                codec,
                persistent_stream,
                ..
            } => {
                self.active_video_codec = *codec;
                self.persistent_video_stream = *persistent_stream;
                self.log(json!({
                    "event": "video_configured",
                    "codec": codec,
                    "persistent_stream": persistent_stream,
                }));
            }
            ServerEvent::WindowClosed { window_id } => {
                if self.remembered == Some(SelectionTarget::Window(*window_id)) {
                    self.remembered = None;
                }
                self.retained
                    .retain(|_, view| view.target.window_id() != Some(*window_id));
                self.windows.retain(|w| w.window_id != *window_id);
                self.retire_asset_reads(false);
                self.effects.push(Effect::WindowsChanged);
                if self
                    .switching
                    .desired()
                    .is_some_and(|s| s.target == Some(SelectionTarget::Window(*window_id)))
                {
                    self.cancel_selection(
                        "window_closed",
                        "selected window closed during transition",
                    );
                }
                if Some(*window_id) == self.attachment.as_ref().and_then(|a| a.target.window_id()) {
                    self.remembered = None;
                    self.cancel_selection(
                        "window_closed",
                        "current source closed during transition",
                    );
                    self.clear_attachment(true)?;
                }
            }
            ServerEvent::AppClosed { app_id } => {
                let removed = |id| {
                    self.windows
                        .iter()
                        .any(|w| w.window_id == id && w.app_id == *app_id)
                };
                let remembered_closed = self
                    .remembered
                    .and_then(SelectionTarget::window)
                    .is_some_and(removed);
                let selection_closed = self
                    .switching
                    .desired()
                    .and_then(|s| s.target.and_then(SelectionTarget::window))
                    .is_some_and(removed);
                let attachment_closed = self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.target.app_id() == Some(*app_id));
                self.retained
                    .retain(|_, view| view.target.app_id() != Some(*app_id));
                self.windows.retain(|w| w.app_id != *app_id);
                self.retire_asset_reads(false);
                self.effects.push(Effect::WindowsChanged);
                if remembered_closed || attachment_closed {
                    self.remembered = None;
                }
                if selection_closed || attachment_closed {
                    self.cancel_selection(
                        "app_closed",
                        "selected APP has no remaining admitted windows",
                    );
                }
                if attachment_closed {
                    self.clear_attachment(true)?;
                }
            }
            ServerEvent::Error {
                request_id, error, ..
            } => {
                if self.switching.failed(request_id.get()) {
                    if let Some(selection) = self.switching.cancel() {
                        self.reject_view(selection.id, error);
                        self.log(json!({"event":"reply","id":selection.id,"wire_id":wire,"message":event}));
                    }
                    if let Some(attachment) = self.attachment.clone() {
                        self.select_effect(attachment.target.into());
                        self.control(
                            0,
                            Command::RequestKeyframe {
                                attachment: attachment.id,
                            },
                            now,
                        )?;
                    }
                }
                if self.input.activating(request_id.get()) {
                    self.release(now)?;
                }
            }
            _ => {}
        }
        self.authority.completed(wire);
        if let Some(pending) = &pending
            && let Some(action) = &pending.action
        {
            self.effects
                .push(action.complete(self, pending.ids[0], &event));
        }
        let diagnostic = event.diagnostic();
        if let Some(pending) = pending {
            for id in pending.ids {
                if id == 0 {
                    self.log(json!({"event":"server","message":diagnostic}));
                } else {
                    self.log(json!({"event":"reply","id":id,"wire_id":wire,"message":diagnostic}));
                }
            }
        } else {
            self.log(json!({"event":"server","message":diagnostic}));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn set_client_device_name(&mut self, name: Option<String>) {
        self.client_device_name = name
            .map(|raw| anyremote_session::sanitize_device_name(&raw))
            .filter(|s| !s.is_empty());
    }
}

fn local_client_hostname() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::{
            Win32::System::SystemInformation::{
                ComputerNamePhysicalDnsHostname, GetComputerNameExW,
            },
            core::PWSTR,
        };
        let mut len = 0u32;
        // SAFETY: probes required UTF-16 buffer length for the local DNS hostname.
        let _ = unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, None, &mut len) };
        if len > 1 && len <= 256 {
            let mut buf = vec![0u16; len as usize];
            // SAFETY: buffer is sized to the reported UTF-16 length.
            if unsafe {
                GetComputerNameExW(
                    ComputerNamePhysicalDnsHostname,
                    Some(PWSTR(buf.as_mut_ptr())),
                    &mut len,
                )
            }
            .is_ok()
            {
                let name = anyremote_session::sanitize_device_name(&String::from_utf16_lossy(
                    &buf[..len as usize],
                ));
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| anyremote_session::sanitize_device_name(&s))
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod asset_tests;
#[cfg(test)]
mod catalog_tests;
#[cfg(test)]
mod desktop_tests;
#[cfg(test)]
mod focus_tests;
#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod text_tests;
