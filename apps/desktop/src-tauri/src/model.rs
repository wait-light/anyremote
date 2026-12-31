use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    pub revision: u64,
    pub mode: String,
    pub backends: Vec<Backend>,
    pub applications: Vec<Application>,
    pub windows: Vec<RemoteWindow>,
    #[serde(default)]
    pub displays: Vec<RemoteDisplay>,
    #[serde(default)]
    pub tray_icons: Vec<RemoteTrayIcon>,
    pub media_sessions: Vec<MediaSession>,
    pub mappings: Vec<Mapping>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayCatalogState {
    #[default]
    Unsupported,
    Loading,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTrayIcon {
    pub id: String,
    pub backend_id: String,
    /// Stable host-side tray icon identifier (`NotifyIconSettings` subkey)
    /// preserved across reconnects and restarts for deterministic local `uID`.
    #[serde(skip)]
    pub source_id: String,
    pub title: String,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    pub mapped: bool,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCommands {
    pub launchers: Vec<LaunchEntry>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub launcher_windows: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub launch_scope: Option<String>,
    #[serde(default)]
    pub app_search: bool,
    #[serde(default)]
    pub launch_by_path: bool,
    pub close_apps: std::collections::BTreeMap<String, String>,
    pub return_control: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum LaunchTarget {
    Launcher { token: String },
    Path { path: String },
}

#[derive(Debug, Serialize)]
pub struct ApplicationSearch {
    pub applications: Vec<LaunchEntry>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchEntry {
    pub token: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeTarget {
    pub target_id: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrophoneTarget {
    pub target_id: String,
    pub token: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAudioView {
    pub supported: bool,
    pub allowed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMicrophoneView {
    pub supported: bool,
    pub allowed: bool,
    pub demanded: bool,
    pub capturing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDisplay {
    pub id: String,
    pub backend_id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub mapped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAppearanceView {
    pub color: String,
    pub color_hex: String,
    pub icon: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_icon_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
}

impl Default for RemoteAppearanceView {
    fn default() -> Self {
        Self {
            color: "cobalt".into(),
            color_hex: "#3B8CE2".into(),
            icon: "grid".into(),
            custom_icon_path: None,
            icon_url: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendCompatibility {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    pub client_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_build: Option<String>,
    pub protocol_version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Backend {
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub description: String,
    pub status: String,
    pub latency_ms: Option<u32>,
    #[serde(default)]
    pub appearance: RemoteAppearanceView,
    #[serde(default)]
    pub commands: RemoteCommands,
    #[serde(default)]
    pub tray_state: TrayCatalogState,
    pub exchange: Option<ExchangeTarget>,
    pub microphone: Option<MicrophoneTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_audio: Option<SessionAudioView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_microphone: Option<SessionMicrophoneView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<BackendCompatibility>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Application {
    pub id: String,
    pub backend_id: String,
    pub name: String,
    pub kind: String,
    pub icon_url: Option<String>,
    pub capabilities: Capabilities,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub media: bool,
    pub progress: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWindow {
    pub id: String,
    pub application_id: String,
    pub title: String,
    pub subtitle: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opening: bool,
    pub progress: Option<Progress>,
    pub thumbnail: Option<WindowThumbnail>,
    #[serde(skip)]
    pub aspect_size: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowThumbnail {
    pub url: String,
    pub width: NonZeroU32,
    pub height: NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Progress {
    pub state: ProgressState,
    pub value: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProgressState {
    Normal,
    Paused,
    Error,
    Indeterminate,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSession {
    pub id: String,
    pub application_id: String,
    pub playing: bool,
    pub track_index: usize,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub duration: String,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaAction {
    Toggle,
    Previous,
    Next,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mapping {
    pub window_id: String,
}

impl Directory {
    #[cfg(any(windows, target_os = "macos"))]
    pub fn empty_remote() -> Self {
        Self {
            revision: 0,
            mode: "remote".into(),
            backends: Vec::new(),
            applications: Vec::new(),
            windows: Vec::new(),
            displays: Vec::new(),
            tray_icons: Vec::new(),
            media_sessions: Vec::new(),
            mappings: Vec::new(),
        }
    }

    #[cfg(any(test, not(windows)))]
    pub fn demo() -> Result<Self, serde_json::Error> {
        serde_json::from_str(include_str!("../../src/demo/workspace.json"))
    }

    pub fn window(&self, id: &str) -> Result<&RemoteWindow, String> {
        self.windows
            .iter()
            .find(|window| window.id == id)
            .ok_or_else(|| "这个窗口已不可用，请刷新窗口列表。".into())
    }

    pub fn validate_open(&self, id: &str) -> Result<&RemoteWindow, String> {
        let window = self.window(id)?;
        let app = self
            .applications
            .iter()
            .find(|app| app.id == window.application_id)
            .ok_or("应用已不可用。")?;
        if !self
            .backends
            .iter()
            .any(|backend| backend.id == app.backend_id && backend.status == "online")
        {
            return Err("后端已离线，请连接后重试。".into());
        }
        Ok(window)
    }

    pub fn control_media(&mut self, id: &str, action: MediaAction) -> Result<(), String> {
        let session = self
            .media_sessions
            .iter_mut()
            .find(|session| session.id == id)
            .ok_or("媒体会话已结束。")?;
        match action {
            MediaAction::Toggle => session.playing = !session.playing,
            MediaAction::Previous => {
                session.track_index =
                    (session.track_index + session.tracks.len() - 1) % session.tracks.len()
            }
            MediaAction::Next => {
                session.track_index = (session.track_index + 1) % session.tracks.len()
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
