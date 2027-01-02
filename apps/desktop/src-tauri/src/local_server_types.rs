//! Shared local AnyRemote Server configuration and snapshot DTOs used by both
//! Windows (`local_server`) and macOS (`macos_local_server`) desktop backends.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

pub const DEFAULT_LISTEN_ADDRESS: &str = "0.0.0.0:24946";
pub const SERVER_CONFIG_FILE: &str = "server-config.json";
pub const CURRENT_CONFIG_SCHEMA_VERSION: u32 = 3;

pub(crate) fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub enabled: bool,
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub listen_address: String,
    #[serde(default = "default_true")]
    pub allow_app_audio: bool,
    #[serde(default = "default_true")]
    pub allow_microphone: bool,
    #[serde(default = "default_true")]
    pub allow_clipboard_exchange: bool,
    #[cfg_attr(windows, serde(default = "default_true"))]
    #[cfg_attr(not(windows), serde(default))]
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
    pub(crate) fn default_server_name() -> String {
        #[cfg(windows)]
        {
            std::env::var("COMPUTERNAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Windows Host".to_owned())
        }
        #[cfg(not(windows))]
        {
            std::env::var("HOSTNAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "macOS Host".to_owned())
        }
    }

    pub(crate) fn effective_server_name(&self) -> String {
        let trimmed = self.server_name.trim();
        if trimmed.is_empty() {
            Self::default_server_name()
        } else {
            trimmed.to_owned()
        }
    }

    pub(crate) fn effective_listen_address(&self) -> String {
        let trimmed = self.listen_address.trim();
        if trimmed.is_empty() {
            DEFAULT_LISTEN_ADDRESS.to_owned()
        } else if let Ok(ip) = trimmed.parse::<IpAddr>() {
            SocketAddr::new(ip, 24946).to_string()
        } else {
            trimmed.to_owned()
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        #[cfg(windows)]
        {
            crate::local_server::default_windows_server_config()
        }
        #[cfg(not(windows))]
        {
            Self {
                enabled: false,
                server_name: String::new(),
                listen_address: String::new(),
                allow_app_audio: true,
                allow_microphone: true,
                allow_clipboard_exchange: true,
                allow_passkey: false,
                exclusive_user: std::env::var("USER").ok(),
                exclusive_domain: None,
                owner_sid: None,
                direct_mode: false,
                config_schema_version: CURRENT_CONFIG_SCHEMA_VERSION,
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfigDraft {
    pub enabled: bool,
    pub server_name: String,
    pub listen_address: String,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
    #[serde(default)]
    pub direct_mode: Option<bool>,
    #[serde(default)]
    pub auto_start_user_login: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupServiceDraft {
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
    #[serde(default = "default_true")]
    pub enable_rds: bool,
    #[serde(default)]
    pub auto_enable: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivePairingView {
    pub code: String,
    pub uri: String,
    pub addresses: Vec<String>,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizedClientView {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: Option<u64>,
    pub online: bool,
    pub remote_address: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExclusiveReadiness {
    pub service_installed: bool,
    pub service_running: bool,
    pub credential_configured: bool,
    pub rds_service_available: bool,
    pub rds_allowed: bool,
    pub ready: bool,
    pub host_binary_found: bool,
    pub tip_registered: bool,
    pub service_update_available: bool,
    pub service_update_reasons: Vec<String>,
    pub installed_host_version: Option<String>,
    pub installed_host_build: Option<String>,
    pub bundled_app_version: String,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacosVirtualHidStatus {
    pub driver_installed: bool,
    pub broker_running: bool,
    pub pointing_ready: bool,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacosPermissionsStatus {
    pub screen_capture: bool,
    pub accessibility: bool,
    pub input_monitoring: bool,
    pub virtual_mic_device: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalServerSnapshot {
    pub config: ServerConfig,
    pub default_server_name: String,
    pub default_listen_address: &'static str,
    pub session_account: Option<String>,
    pub status: &'static str,
    pub status_detail: String,
    pub auto_start_user_login: bool,
    pub server_fingerprint: String,
    pub candidate_addresses: Vec<String>,
    pub active_client_count: usize,
    pub active_pairing: Option<ActivePairingView>,
    pub authorized_clients: Vec<AuthorizedClientView>,
    pub exclusive_readiness: ExclusiveReadiness,
    #[cfg(target_os = "macos")]
    pub macos_virtual_hid: MacosVirtualHidStatus,
    #[cfg(target_os = "macos")]
    pub macos_permissions: MacosPermissionsStatus,
}
