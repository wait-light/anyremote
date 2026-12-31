//! Shared persistent server configuration, live status files, and event-driven
//! directory notifications for `anyremote-windows-host` and its Windows Service.

use anyhow::{Context, Result};
use anyremote_session::pairing::unix_now_ms;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        },
        System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
    },
    core::PCWSTR,
};

pub const DEFAULT_SERVICE_ROOT: &str = r"C:\ProgramData\AnyRemote\Server";
pub const DEFAULT_LISTEN_ADDRESS: &str = "0.0.0.0:24946";
pub const HOST_STATUS_FILE: &str = "host-status.json";
pub const SERVICE_STATUS_FILE: &str = "service-status.json";
pub const SERVER_CONFIG_FILE: &str = "server-config.json";
pub const INSTALLED_MANIFEST_FILE: &str = "installed-manifest.json";
pub const SERVICE_COMMAND_FILE: &str = "service-command.json";
pub const STOP_HOST_SIGNAL: &str = "stop-host.signal";
pub const DISCONNECT_CLIENTS_SIGNAL: &str = "disconnect-clients.signal";
pub const CURRENT_CONFIG_SCHEMA_VERSION: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub enabled: bool,
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub listen_address: String,
    pub allow_app_audio: bool,
    #[serde(default = "default_true")]
    pub allow_microphone: bool,
    pub allow_clipboard_exchange: bool,
    #[serde(default = "default_true")]
    pub allow_passkey: bool,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
    #[serde(default)]
    pub owner_sid: Option<String>,
    #[serde(default)]
    pub direct_mode: bool,
    #[serde(default)]
    pub config_schema_version: u32,
}

impl ServerConfig {
    pub fn default_server_name() -> String {
        std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Windows Host".to_owned())
    }

    pub fn effective_server_name(&self) -> String {
        let trimmed = self.server_name.trim();
        if trimmed.is_empty() {
            Self::default_server_name()
        } else {
            trimmed.to_owned()
        }
    }

    pub fn effective_listen_address(&self) -> &str {
        let trimmed = self.listen_address.trim();
        if trimmed.is_empty() {
            DEFAULT_LISTEN_ADDRESS
        } else {
            trimmed
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server_name: String::new(),
            listen_address: String::new(),
            allow_app_audio: true,
            allow_microphone: true,
            allow_clipboard_exchange: true,
            allow_passkey: true,
            exclusive_user: None,
            exclusive_domain: None,
            owner_sid: None,
            direct_mode: false,
            config_schema_version: CURRENT_CONFIG_SCHEMA_VERSION,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveClientStatus {
    pub peer_id: String,
    pub paired_client: bool,
    pub remote_address: String,
    pub connected_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    pub pid: u32,
    pub listen: String,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub active_clients: Vec<ActiveClientStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServicePhase {
    Stopped,
    ExclusiveStandby,
    ExclusiveStarting,
    ExclusiveReady,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub service_pid: u32,
    pub service_running: bool,
    pub phase: ServicePhase,
    pub updated_at_ms: u64,
    pub run_id: Option<String>,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledHostManifest {
    pub host_version: String,
    pub host_build: String,
    pub protocol_version: u32,
    pub config_schema_version: u32,
    pub tip_registered: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceAction {
    ReturnControl,
    DisconnectClients,
    Restart,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCommand {
    pub id: u64,
    pub action: ServiceAction,
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("path needs parent")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}-{}-{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("json"),
        std::process::id(),
        unix_now_ms()
    ));
    let bytes = serde_json::to_vec_pretty(value)?;
    let write_res = (|| -> Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    let mut last_error = None;
    for attempt in 0..16u32 {
        match fs::rename(&temp, path) {
            Ok(()) => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(5 | 32)) =>
            {
                last_error = Some(error);
                if attempt < 15 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        10 + u64::from(attempt).min(4) * 5,
                    ));
                }
            }
            Err(error) => {
                let _ = fs::remove_file(&temp);
                return Err(error.into());
            }
        }
    }
    let _ = fs::remove_file(&temp);
    Err(last_error.expect("retry loop records error").into())
}

struct LivePeer {
    status: ActiveClientStatus,
    close: Arc<dyn Fn(u32, &'static [u8]) + Send + Sync>,
}

pub struct HostStatusTracker {
    state_dir: PathBuf,
    listen: String,
    started_at_ms: u64,
    peers: Mutex<HashMap<u64, LivePeer>>,
}

impl HostStatusTracker {
    pub fn new(state_dir: PathBuf, listen: String) -> Result<Arc<Self>> {
        fs::create_dir_all(&state_dir)?;
        let _ = fs::remove_file(state_dir.join(STOP_HOST_SIGNAL));
        let _ = fs::remove_file(state_dir.join(DISCONNECT_CLIENTS_SIGNAL));
        let tracker = Arc::new(Self {
            state_dir,
            listen,
            started_at_ms: unix_now_ms(),
            peers: Mutex::new(HashMap::new()),
        });
        tracker.publish()?;
        Ok(tracker)
    }

    pub fn client_connected(
        &self,
        id: u64,
        peer_id: String,
        paired_client: bool,
        remote_address: String,
        close: Arc<dyn Fn(u32, &'static [u8]) + Send + Sync>,
    ) {
        {
            let mut guard = self.peers.lock().unwrap_or_else(|p| p.into_inner());
            guard.insert(
                id,
                LivePeer {
                    status: ActiveClientStatus {
                        peer_id,
                        paired_client,
                        remote_address,
                        connected_at_ms: unix_now_ms(),
                    },
                    close,
                },
            );
        }
        let _ = self.publish();
    }

    pub fn client_disconnected(&self, id: u64) {
        let removed = {
            let mut guard = self.peers.lock().unwrap_or_else(|p| p.into_inner());
            guard.remove(&id).is_some()
        };
        if removed {
            let _ = self.publish();
        }
    }

    pub fn disconnect_all(&self, reason: &'static [u8]) {
        let closers: Vec<_> = {
            let guard = self.peers.lock().unwrap_or_else(|p| p.into_inner());
            guard.values().map(|p| p.close.clone()).collect()
        };
        for close in closers {
            close(4, reason);
        }
    }

    pub fn disconnect_revoked(&self, trust: &anyremote_session::ServerTrust) {
        let _ = trust.reload_from_disk();
        let revoked: Vec<_> = {
            let guard = self.peers.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .values()
                .filter(|peer| {
                    peer.status.paired_client
                        && !trust.is_fingerprint_authorized(&peer.status.peer_id)
                })
                .map(|peer| peer.close.clone())
                .collect()
        };
        for close in revoked {
            close(3, b"client authorization revoked");
        }
    }

    pub fn take_signal(&self, file_name: &str) -> bool {
        let path = self.state_dir.join(file_name);
        if path.exists() {
            let _ = fs::remove_file(path);
            true
        } else {
            false
        }
    }

    fn publish(&self) -> Result<()> {
        let mut active_clients: Vec<ActiveClientStatus> = {
            let guard = self.peers.lock().unwrap_or_else(|p| p.into_inner());
            guard.values().map(|p| p.status.clone()).collect()
        };
        active_clients.sort_by_key(|c| c.connected_at_ms);
        let status = HostStatus {
            pid: std::process::id(),
            listen: self.listen.clone(),
            started_at_ms: self.started_at_ms,
            updated_at_ms: unix_now_ms(),
            active_clients,
            host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            host_build: Some(env!("ANYREMOTE_BUILD_ID").to_owned()),
            protocol_version: Some(anyremote_session::PROTOCOL_VERSION),
        };
        write_json_atomic(&self.state_dir.join(HOST_STATUS_FILE), &status)
    }

    pub fn clear_on_exit(&self) {
        let _ = fs::remove_file(self.state_dir.join(HOST_STATUS_FILE));
    }
}

/// Event-driven Win32 directory change watcher using `FindFirstChangeNotificationW`
/// with zero polling timers.
pub struct DirectoryWatch {
    stop_event: usize,
    thread: Option<std::thread::JoinHandle<()>>,
    pub receiver: watch::Receiver<u64>,
}

impl DirectoryWatch {
    pub fn start(directory: &Path) -> Result<Self> {
        fs::create_dir_all(directory)?;
        let mut wide: Vec<u16> = directory.as_os_str().encode_wide().collect();
        wide.push(0);
        // SAFETY: wide is NUL-terminated and live for this call.
        let notify = unsafe {
            FindFirstChangeNotificationW(
                PCWSTR(wide.as_ptr()),
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )?
        };
        // SAFETY: unnamed manual-reset event owned by DirectoryWatch.
        let stop = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(event) => event,
            Err(error) => {
                // SAFETY: close the owned notification handle on failure.
                let _ = unsafe { FindCloseChangeNotification(notify) };
                return Err(error.into());
            }
        };
        let (tx, receiver) = watch::channel(0u64);
        let notify_raw = notify.0 as usize;
        let stop_raw = stop.0 as usize;
        let thread = std::thread::Builder::new()
            .name("anyremote-dir-watch".into())
            .spawn(move || {
                let notify_handle = HANDLE(notify_raw as *mut _);
                let stop_handle = HANDLE(stop_raw as *mut _);
                let handles = [stop_handle, notify_handle];
                let mut seq = 0u64;
                loop {
                    // SAFETY: both handles remain owned until this thread exits.
                    let waited = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if waited == WAIT_OBJECT_0 {
                        break;
                    }
                    if waited.0 == WAIT_OBJECT_0.0 + 1 {
                        seq = seq.wrapping_add(1);
                        if tx.send(seq).is_err() {
                            break;
                        }
                        // SAFETY: re-arm the live directory notification handle.
                        if unsafe { FindNextChangeNotification(notify_handle) }.is_err() {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                // SAFETY: close the notification handle once the watch loop exits.
                let _ = unsafe { FindCloseChangeNotification(notify_handle) };
            })?;
        Ok(Self {
            stop_event: stop_raw,
            thread: Some(thread),
            receiver,
        })
    }
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        let stop = HANDLE(self.stop_event as *mut _);
        // SAFETY: signal the owned manual-reset stop event before joining.
        let _ = unsafe { SetEvent(stop) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: close the owned stop event handle after the worker thread exits.
        let _ = unsafe { CloseHandle(stop) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn directory_watch_and_host_status_tracker_publish_and_signal_immediately() -> Result<()>
    {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-server-state-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut watch = DirectoryWatch::start(&dir)?;
        let tracker = HostStatusTracker::new(dir.clone(), "0.0.0.0:24946".into())?;

        tokio::time::timeout(Duration::from_secs(3), watch.receiver.changed())
            .await
            .context("directory watch did not fire on host-status.json write")??;

        let raw = fs::read(dir.join(HOST_STATUS_FILE))?;
        let status: HostStatus = serde_json::from_slice(&raw)?;
        assert_eq!(status.listen, "0.0.0.0:24946");
        assert!(status.active_clients.is_empty());

        fs::write(dir.join(STOP_HOST_SIGNAL), b"stop")?;
        assert!(tracker.take_signal(STOP_HOST_SIGNAL));
        assert!(!tracker.take_signal(STOP_HOST_SIGNAL));

        tracker.clear_on_exit();
        assert!(!dir.join(HOST_STATUS_FILE).exists());
        drop(watch);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn empty_server_name_and_listen_address_resolve_to_defaults() {
        let config = ServerConfig::default();
        assert!(config.server_name.is_empty());
        assert!(config.listen_address.is_empty());
        assert_eq!(
            config.effective_server_name(),
            ServerConfig::default_server_name()
        );
        assert_eq!(config.effective_listen_address(), DEFAULT_LISTEN_ADDRESS);

        let custom = ServerConfig {
            server_name: "  Studio PC  ".to_owned(),
            listen_address: " 127.0.0.1:30000 ".to_owned(),
            ..ServerConfig::default()
        };
        assert_eq!(custom.effective_server_name(), "Studio PC");
        assert_eq!(custom.effective_listen_address(), "127.0.0.1:30000");
    }
}
