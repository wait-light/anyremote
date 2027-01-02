//! macOS local AnyRemote Server management wired to `anyremote-host-macos` (`MacHostServer`).
//!
//! Exposes the same Tauri command contract and JSON snapshot shape as the Windows
//! `local_server` module so the React "Local Hosting" settings UI works seamlessly on macOS.

#![cfg(target_os = "macos")]

use crate::host::authorize;
use anyremote_host_core::SessionAuthority;
use anyremote_host_macos::{
    ConnectedClientInfo, HidBrokerClient, MacHostServer, MacSessionAuthority,
};
use anyremote_session::{Identity, ServerTrust, format_pairing_uri, pairing::unix_now_ms};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    net::{IpAddr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

const DEFAULT_LISTEN_ADDRESS: &str = "0.0.0.0:24946";
const SERVER_CONFIG_FILE: &str = "server-config.json";
const SERVER_IDENTITY_FILE: &str = "server-identity.json";
const LAUNCH_AGENT_LABEL: &str = "com.anyremote.desktop";
const PAIRING_TTL: Duration = Duration::from_secs(300);

fn default_true() -> bool {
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
    #[serde(default)]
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
    fn default_server_name() -> String {
        std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "macOS Host".to_owned())
    }

    fn effective_server_name(&self) -> String {
        let trimmed = self.server_name.trim();
        if trimmed.is_empty() {
            Self::default_server_name()
        } else {
            trimmed.to_owned()
        }
    }

    fn effective_listen_address(&self) -> String {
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
            config_schema_version: 3,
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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacosVirtualHidStatus {
    pub driver_installed: bool,
    pub broker_running: bool,
    pub pointing_ready: bool,
}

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
    pub macos_virtual_hid: MacosVirtualHidStatus,
    pub macos_permissions: MacosPermissionsStatus,
}

struct RunningHost {
    stop: Arc<AtomicBool>,
    shutdown: Arc<tokio::sync::Notify>,
    disconnect_clients: Arc<tokio::sync::Notify>,
    active_clients: Arc<Mutex<Vec<ConnectedClientInfo>>>,
    handle: Option<JoinHandle<()>>,
}

impl RunningHost {
    fn signal_shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.shutdown.notify_waiters();
    }

    fn shutdown(mut self) {
        self.signal_shutdown();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    fn shutdown_for_exit(mut self) {
        self.signal_shutdown();
        // This runs in Tauri's Exit callback on the UI thread. An active session
        // may be inside ScreenCaptureKit's audio stop path, which is allowed to
        // wait up to one second for its completion callback. Do not hold app
        // termination behind that teardown: detach the already-signalled server
        // thread and let process teardown release its sockets and capture handles.
        self.handle.take();
    }
}

struct CachedPairing {
    code: String,
    expires_at_ms: u64,
}

/// Tauri-managed macOS local host server controller.
pub(crate) struct MacLocalServer {
    root_dir: PathBuf,
    trust: Arc<ServerTrust>,
    running: Mutex<Option<RunningHost>>,
    pairing: Mutex<Option<CachedPairing>>,
    last_error: Mutex<Option<String>>,
    next_conn_id: Arc<AtomicU64>,
}

impl MacLocalServer {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        let root_dir = config_dir.join("macos-server");
        let _ = fs::create_dir_all(&root_dir);
        let trust = load_or_create_trust(&root_dir);
        Self {
            root_dir,
            trust,
            running: Mutex::new(None),
            pairing: Mutex::new(None),
            last_error: Mutex::new(None),
            next_conn_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn initialize(&self, app: &AppHandle) {
        let cfg = self.load_config();
        if cfg.enabled
            && let Err(err) = self.start_host(Some(app), &cfg)
        {
            *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
        }
        self.emit_changed(app);
    }

    fn emit_changed(&self, app: &AppHandle) {
        if let Ok(snap) = self.snapshot() {
            let _ = app.emit("local-server-changed", &snap);
        }
    }

    fn load_config(&self) -> ServerConfig {
        let path = self.root_dir.join(SERVER_CONFIG_FILE);
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn store_config(&self, cfg: &ServerConfig) -> Result<(), String> {
        fs::create_dir_all(&self.root_dir).map_err(|e| e.to_string())?;
        let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
        fs::write(self.root_dir.join(SERVER_CONFIG_FILE), json).map_err(|e| e.to_string())
    }

    fn start_host(&self, app: Option<&AppHandle>, cfg: &ServerConfig) -> Result<(), String> {
        self.stop_host();
        let listen_addr: SocketAddr = cfg
            .effective_listen_address()
            .parse()
            .map_err(|e| format!("invalid listen address: {e}"))?;
        let trust = self.trust.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let shutdown_notify = shutdown.clone();
        let conn_counter = self.next_conn_id.clone();
        let app_handle = app.cloned();

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<
            Result<
                (
                    Arc<Mutex<Vec<ConnectedClientInfo>>>,
                    Arc<tokio::sync::Notify>,
                ),
                String,
            >,
        >(1);
        let handle = thread::Builder::new()
            .name("anyremote-macos-host".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                else {
                    let _ = ready_tx.send(Err("failed to start Tokio runtime".into()));
                    return;
                };
                rt.block_on(async move {
                    let mut host = match MacHostServer::bind(listen_addr, trust) {
                        Ok(h) => h,
                        Err(err) => {
                            let _ = ready_tx.send(Err(format!("{err:#}")));
                            return;
                        }
                    };
                    if let Some(app_cb) = app_handle {
                        host.set_on_clients_changed(move || {
                            if let Some(state) = app_cb.try_state::<MacLocalServer>() {
                                state.emit_changed(&app_cb);
                            }
                        });
                    }
                    let clients_handle = host.active_clients_handle();
                    let disconnect_handle = host.disconnect_clients_handle();
                    let _ = ready_tx.send(Ok((clients_handle, disconnect_handle)));
                    host.serve_until_shutdown(stop_flag, shutdown_notify, conn_counter)
                        .await;
                });
            })
            .map_err(|e| format!("spawn macOS host thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok((active_clients, disconnect_clients))) => {
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *self.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(RunningHost {
                    stop,
                    shutdown,
                    disconnect_clients,
                    active_clients,
                    handle: Some(handle),
                });
                Ok(())
            }
            Ok(Err(err)) => {
                stop.store(true, Ordering::Release);
                shutdown.notify_waiters();
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                shutdown.notify_waiters();
                Err("macOS host startup timed out".into())
            }
        }
    }

    fn stop_host(&self) {
        if let Some(running) = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            running.shutdown();
        }
    }

    pub(crate) fn snapshot(&self) -> Result<LocalServerSnapshot, String> {
        let config = self.load_config();
        let (is_running, live_clients) = {
            let guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(running) => (
                    true,
                    running
                        .active_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone(),
                ),
                None => (false, Vec::new()),
            }
        };
        let last_err = self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let authority = MacSessionAuthority::new();
        let perms = authority.check_permissions();

        let status = if last_err.is_some() {
            "error"
        } else if is_running {
            "running"
        } else {
            "stopped"
        };
        let status_detail = if let Some(err) = last_err {
            err
        } else if is_running {
            if perms.fully_ready() {
                "macOS 被控服务运行中（已授权屏幕录制与辅助功能）".into()
            } else {
                let mut missing = Vec::new();
                if !perms.screen_capture_granted {
                    missing.push("屏幕录制（授权后需重启应用生效）");
                }
                if !perms.input_injection_granted {
                    missing.push("辅助功能");
                }
                format!("macOS 被控服务运行中，待授权：{}", missing.join("、"))
            }
        } else if !perms.fully_ready() {
            let mut missing = Vec::new();
            if !perms.screen_capture_granted {
                missing.push("屏幕录制（授权后需重启应用生效）");
            }
            if !perms.input_injection_granted {
                missing.push("辅助功能");
            }
            format!("macOS 被控服务未开启；待授权：{}", missing.join("、"))
        } else {
            "macOS 被控服务未开启".into()
        };

        let server_fingerprint = self.trust.server_fingerprint().to_owned();
        let listen_addr_str = config.effective_listen_address();
        let candidate_addresses = detect_candidate_addresses(&listen_addr_str);
        let port = listen_addr_str
            .parse::<SocketAddr>()
            .map(|a| a.port())
            .unwrap_or(24946);

        let now = unix_now_ms();
        let active_pairing = {
            let mut guard = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_some_and(|p| p.expires_at_ms <= now) {
                *guard = None;
            }
            guard.as_ref().map(|p| {
                let primary_addr = candidate_addresses
                    .first()
                    .cloned()
                    .unwrap_or_else(|| format!("127.0.0.1:{port}"));
                let uri = format_pairing_uri(
                    &primary_addr,
                    &server_fingerprint,
                    &p.code,
                    &config.effective_server_name(),
                );
                ActivePairingView {
                    code: p.code.clone(),
                    uri,
                    addresses: candidate_addresses.clone(),
                    expires_at_ms: p.expires_at_ms,
                }
            })
        };

        let authorized_clients = self
            .trust
            .list_clients()
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                let live = live_clients
                    .iter()
                    .find(|l| l.fingerprint.eq_ignore_ascii_case(&c.fingerprint));
                AuthorizedClientView {
                    id: c.id,
                    name: c.name,
                    fingerprint: c.fingerprint,
                    paired_at_ms: c.paired_at_ms,
                    last_connected_at_ms: c.last_connected_at_ms,
                    online: live.is_some(),
                    remote_address: live.map(|l| l.remote_address.to_string()),
                }
            })
            .collect();

        Ok(LocalServerSnapshot {
            default_server_name: ServerConfig::default_server_name(),
            default_listen_address: DEFAULT_LISTEN_ADDRESS,
            session_account: config.exclusive_user.clone(),
            status,
            status_detail,
            auto_start_user_login: is_auto_start_enabled(),
            server_fingerprint,
            candidate_addresses,
            active_client_count: live_clients.len(),
            active_pairing,
            authorized_clients,
            exclusive_readiness: ExclusiveReadiness {
                service_installed: true,
                service_running: is_running,
                credential_configured: true,
                rds_service_available: true,
                rds_allowed: true,
                ready: perms.fully_ready(),
                host_binary_found: true,
                tip_registered: true,
                service_update_available: false,
                service_update_reasons: Vec::new(),
                installed_host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                installed_host_build: Some("macos-host".to_owned()),
                bundled_app_version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            macos_virtual_hid: probe_macos_virtual_hid(),
            macos_permissions: probe_macos_permissions(&perms),
            config,
        })
    }

    pub(crate) fn save_config(
        &self,
        app: &AppHandle,
        draft: ServerConfigDraft,
    ) -> Result<LocalServerSnapshot, String> {
        let mut cfg = self.load_config();
        cfg.enabled = draft.enabled;
        cfg.server_name = draft.server_name;
        cfg.listen_address = draft.listen_address;
        if draft.exclusive_user.is_some() {
            cfg.exclusive_user = draft.exclusive_user;
        }
        if draft.exclusive_domain.is_some() {
            cfg.exclusive_domain = draft.exclusive_domain;
        }
        if let Some(auto_start) = draft.auto_start_user_login {
            set_auto_start_enabled(auto_start)?;
        }
        self.store_config(&cfg)?;
        if cfg.enabled {
            if let Err(err) = self.start_host(Some(app), &cfg) {
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
            }
        } else {
            self.stop_host();
            *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        self.emit_changed(app);
        self.snapshot()
    }

    pub(crate) fn generate_pairing_code(
        &self,
        app: &AppHandle,
    ) -> Result<LocalServerSnapshot, String> {
        let issued = self
            .trust
            .issue_pairing_code(PAIRING_TTL)
            .map_err(|e| format!("{e:#}"))?;
        *self.pairing.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedPairing {
            code: issued.code,
            expires_at_ms: issued.expires_at_ms,
        });
        self.emit_changed(app);
        self.snapshot()
    }

    pub(crate) fn clear_pairing_code(
        &self,
        app: &AppHandle,
    ) -> Result<LocalServerSnapshot, String> {
        self.trust
            .clear_pairing_code()
            .map_err(|e| format!("{e:#}"))?;
        *self.pairing.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.emit_changed(app);
        self.snapshot()
    }

    pub(crate) fn revoke_client(
        &self,
        app: &AppHandle,
        client_id: &str,
    ) -> Result<LocalServerSnapshot, String> {
        self.trust
            .revoke_client(client_id)
            .map_err(|e| format!("{e:#}"))?;
        self.emit_changed(app);
        self.snapshot()
    }

    pub(crate) fn disconnect_clients(
        &self,
        app: &AppHandle,
    ) -> Result<LocalServerSnapshot, String> {
        {
            let guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(running) = guard.as_ref() {
                running
                    .active_clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                running.disconnect_clients.notify_waiters();
            }
        }
        self.emit_changed(app);
        self.snapshot()
    }

    pub(crate) fn shutdown(&self) {
        if let Some(running) = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            running.shutdown_for_exit();
        }
    }
}

fn load_or_create_trust(root_dir: &Path) -> Arc<ServerTrust> {
    let id_path = root_dir.join(SERVER_IDENTITY_FILE);
    let identity = fs::read_to_string(&id_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Identity>(&s).ok())
        .unwrap_or_else(|| {
            let generated = Identity::generate_server().expect("generate macOS server identity");
            if let Ok(json) = serde_json::to_string_pretty(&generated) {
                let _ = fs::write(&id_path, json);
            }
            generated
        });
    ServerTrust::open_directory(
        identity,
        ServerConfig::default_server_name(),
        root_dir.to_path_buf(),
    )
    .unwrap_or_else(|_| ServerTrust::legacy_identity(Identity::generate_server().unwrap()))
}

fn detect_candidate_addresses(listen_addr: &str) -> Vec<String> {
    let parsed = listen_addr.parse::<SocketAddr>().ok();
    let port = parsed.map(|a| a.port()).unwrap_or(24946);

    // If the user explicitly bound a non-unspecified IP (e.g. `100.64.0.1:24946`),
    // advertise that exact address rather than overriding it with the default route IP.
    if let Some(addr) = parsed
        && !addr.ip().is_unspecified()
    {
        return vec![addr.to_string()];
    }

    let mut out: Vec<String> = Vec::new();
    let mut push_ip = |ip: std::net::Ipv4Addr| {
        if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
            return;
        }
        let formatted = format!("{ip}:{port}");
        if !out.contains(&formatted) {
            out.push(formatted);
        }
    };

    // Put the default-route interface first when reachable.
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(local) = sock.local_addr()
        && let IpAddr::V4(ip) = local.ip()
    {
        push_ip(ip);
    }

    // Enumerate all active macOS IPv4 interfaces (LAN, Tailscale/WireGuard 100.64.x.x, VPN, etc.).
    for ip in enumerate_macos_ipv4_addresses() {
        push_ip(ip);
    }

    if out.is_empty() {
        out.push(format!("127.0.0.1:{port}"));
    }
    out
}

fn enumerate_macos_ipv4_addresses() -> Vec<std::net::Ipv4Addr> {
    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *mut std::ffi::c_char,
        ifa_flags: u32,
        ifa_addr: *mut SockAddr,
        ifa_netmask: *mut SockAddr,
        ifa_dstaddr: *mut SockAddr,
        ifa_data: *mut std::ffi::c_void,
    }

    #[repr(C)]
    struct SockAddr {
        sa_len: u8,
        sa_family: u8,
        sa_data: [u8; 14],
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_len: u8,
        sin_family: u8,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    const AF_INET: u8 = 2;
    const IFF_UP: u32 = 0x1;
    const IFF_LOOPBACK: u32 = 0x8;

    unsafe extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> i32;
        fn freeifaddrs(ifa: *mut IfAddrs);
    }

    let mut head: *mut IfAddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` allocates a linked list of interface addresses and returns 0 on success.
    if unsafe { getifaddrs(&mut head) } != 0 || head.is_null() {
        return Vec::new();
    }

    let mut ips = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in the linked list owned by `head` until `freeifaddrs`.
        let ifa = unsafe { &*cur };
        if (ifa.ifa_flags & IFF_UP) != 0
            && (ifa.ifa_flags & IFF_LOOPBACK) == 0
            && !ifa.ifa_addr.is_null()
        {
            // SAFETY: `ifa.ifa_addr` is non-null; check `sa_family == AF_INET` before reading `SockAddrIn`.
            let sa = unsafe { &*ifa.ifa_addr };
            if sa.sa_family == AF_INET {
                // SAFETY: `sa_family == AF_INET` guarantees `ifa.ifa_addr` points to a `SockAddrIn`.
                let sin = unsafe { &*(ifa.ifa_addr as *const SockAddrIn) };
                let octets = sin.sin_addr.to_ne_bytes();
                ips.push(std::net::Ipv4Addr::from(octets));
            }
        }
        cur = ifa.ifa_next;
    }

    // SAFETY: Releases the list allocated by `getifaddrs`.
    unsafe { freeifaddrs(head) };
    ips
}

#[tauri::command]
pub(crate) async fn get_local_server_snapshot(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.snapshot()
}

#[tauri::command]
pub(crate) async fn save_local_server_config(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
    draft: ServerConfigDraft,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.save_config(view.app_handle(), draft)
}

#[tauri::command]
pub(crate) async fn generate_local_pairing_code(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.generate_pairing_code(view.app_handle())
}

#[tauri::command]
pub(crate) async fn clear_local_pairing_code(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.clear_pairing_code(view.app_handle())
}

#[tauri::command]
pub(crate) async fn export_local_pairing_bundle(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
    device_name: String,
) -> Result<Option<PathBuf>, String> {
    authorize(&view, None)?;
    let cfg = server.load_config();
    let addresses = detect_candidate_addresses(&cfg.effective_listen_address());
    let (_authorized, bundle) = server
        .trust
        .issue_pairing_bundle(&device_name, addresses)
        .map_err(|e| format!("{e:#}"))?;
    let out_path = server.root_dir.join("pairing-bundle.anyremote.json");
    bundle
        .save_atomic(&out_path)
        .map_err(|e| format!("{e:#}"))?;
    server.emit_changed(view.app_handle());
    Ok(Some(out_path))
}

#[tauri::command]
pub(crate) async fn revoke_local_authorized_client(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
    client_id: String,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.revoke_client(view.app_handle(), &client_id)
}

#[tauri::command]
pub(crate) async fn disconnect_local_server_clients(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.disconnect_clients(view.app_handle())
}

#[tauri::command]
pub(crate) async fn control_local_server_session(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
    action: String,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    if action == "restart" {
        return server.disconnect_clients(view.app_handle());
    }
    server.snapshot()
}

#[tauri::command]
pub(crate) async fn setup_local_server_service(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
    draft: SetupServiceDraft,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    let mut cfg = server.load_config();
    if draft.auto_enable {
        cfg.enabled = true;
    }
    server.store_config(&cfg)?;
    if cfg.enabled {
        let _ = server.start_host(Some(view.app_handle()), &cfg);
    }
    server.emit_changed(view.app_handle());
    server.snapshot()
}

#[tauri::command]
pub(crate) async fn reset_local_server_service(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    let mut cfg = server.load_config();
    cfg.enabled = false;
    server.store_config(&cfg)?;
    server.stop_host();
    server.emit_changed(view.app_handle());
    server.snapshot()
}

/// Requests the macOS TCC prompt (registering this exact signed `.app` in System Settings)
/// and opens the corresponding macOS System Settings Privacy pane.
#[tauri::command]
pub(crate) async fn open_macos_privacy_settings(
    view: WebviewWindow,
    pane: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let url = match pane.as_str() {
        "screenCapture" | "screen_capture" => {
            #[link(name = "CoreGraphics", kind = "framework")]
            unsafe extern "C" {
                fn CGRequestScreenCaptureAccess() -> bool;
            }
            // SAFETY: Triggers macOS TCC registration for this running app bundle.
            let _ = unsafe { CGRequestScreenCaptureAccess() };
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        "accessibility" => {
            #[link(name = "CoreFoundation", kind = "framework")]
            unsafe extern "C" {
                static kCFBooleanTrue: *const std::ffi::c_void;
                static kCFTypeDictionaryKeyCallBacks: std::ffi::c_void;
                static kCFTypeDictionaryValueCallBacks: std::ffi::c_void;
                fn CFDictionaryCreate(
                    allocator: *const std::ffi::c_void,
                    keys: *const *const std::ffi::c_void,
                    values: *const *const std::ffi::c_void,
                    num_values: isize,
                    key_callbacks: *const std::ffi::c_void,
                    value_callbacks: *const std::ffi::c_void,
                ) -> *const std::ffi::c_void;
                fn CFRelease(cf: *const std::ffi::c_void);
            }
            #[link(name = "CoreGraphics", kind = "framework")]
            unsafe extern "C" {
                fn CGRequestPostEventAccess() -> bool;
            }
            #[link(name = "ApplicationServices", kind = "framework")]
            unsafe extern "C" {
                static kAXTrustedCheckOptionPrompt: *const std::ffi::c_void;
                fn AXIsProcessTrustedWithOptions(options: *const std::ffi::c_void) -> bool;
            }
            // SAFETY: Creates a 1-entry CFDictionary `{ kAXTrustedCheckOptionPrompt: true }`,
            // triggers both Accessibility and PostEvent TCC registration, and releases the dict.
            unsafe {
                let keys = [kAXTrustedCheckOptionPrompt];
                let values = [kCFBooleanTrue];
                let dict = CFDictionaryCreate(
                    std::ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    1,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                );
                if !dict.is_null() {
                    let _ = AXIsProcessTrustedWithOptions(dict);
                    CFRelease(dict);
                }
                let _ = CGRequestPostEventAccess();
            }
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        "microphone" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        }
        "inputMonitoring" | "input_monitoring" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
        }
        other => {
            return Err(format!(
                "unsupported macOS privacy pane '{other}' (expected 'screenCapture', 'accessibility', 'microphone', or 'inputMonitoring')"
            ));
        }
    };
    std::process::Command::new("/usr/bin/open")
        .arg(url)
        .spawn()
        .map_err(|e| format!("failed to open macOS System Settings: {e}"))?;
    Ok(())
}

fn launch_agent_plist_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
    )
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_launch_agent_plist(exe_path: &Path) -> String {
    let exe_escaped = xml_escape(&exe_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_escaped}</string>
        <string>--background</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn is_auto_start_enabled_at(path: &Path) -> bool {
    fs::read_to_string(path)
        .map(|content| content.contains(LAUNCH_AGENT_LABEL) && content.contains("<true/>"))
        .unwrap_or(false)
}

pub(crate) fn query_user_autostart() -> bool {
    is_auto_start_enabled()
}

pub(crate) fn set_user_autostart(enabled: bool) -> Result<(), String> {
    set_auto_start_enabled(enabled)
}

fn is_auto_start_enabled() -> bool {
    launch_agent_plist_path()
        .as_deref()
        .is_some_and(is_auto_start_enabled_at)
}

fn set_auto_start_enabled_at(path: &Path, exe_path: &Path, enabled: bool) -> Result<(), String> {
    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建 LaunchAgents 目录：{e}"))?;
        }
        let plist = render_launch_agent_plist(exe_path);
        let tmp = path.with_extension("plist.tmp");
        fs::write(&tmp, plist.as_bytes())
            .map_err(|e| format!("无法写入登录自启配置：{e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("无法保存登录自启配置：{e}"))?;
    } else if path.exists() {
        fs::remove_file(path).map_err(|e| format!("无法移除登录自启配置：{e}"))?;
    }
    Ok(())
}

fn set_auto_start_enabled(enabled: bool) -> Result<(), String> {
    let path = launch_agent_plist_path().ok_or("无法定位当前用户的 LaunchAgents 目录。")?;
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前应用路径：{e}"))?;
    set_auto_start_enabled_at(&path, &exe, enabled)?;
    // Best-effort sync with launchd user domain (ignore if running inside CI/sandbox).
    let uid_output = std::process::Command::new("/usr/bin/id").arg("-u").output();
    if let Ok(out) = uid_output
        && out.status.success()
    {
        let uid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !uid.is_empty() {
            let domain = format!("gui/{uid}");
            if enabled {
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["bootout", &domain, &path.to_string_lossy()])
                    .output();
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["bootstrap", &domain, &path.to_string_lossy()])
                    .output();
            } else {
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["bootout", &format!("{domain}/{LAUNCH_AGENT_LABEL}")])
                    .output();
            }
        }
    }
    Ok(())
}

fn probe_macos_permissions(
    perms: &anyremote_host_core::HostPermissionReport,
) -> MacosPermissionsStatus {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightListenEventAccess() -> bool;
    }
    // SAFETY: Read-only CoreGraphics Input Monitoring TCC preflight query.
    let input_monitoring = unsafe { CGPreflightListenEventAccess() };
    let virtual_mic_device =
        anyremote_host_macos::audio::detect_virtual_mic_device().map(|(name, _)| name);
    MacosPermissionsStatus {
        screen_capture: perms.screen_capture_granted,
        accessibility: perms.input_injection_granted,
        input_monitoring,
        virtual_mic_device,
    }
}

fn probe_macos_virtual_hid() -> MacosVirtualHidStatus {
    let driver_installed =
        Path::new("/Applications/.Karabiner-VirtualHIDDevice-Manager.app").exists();
    let mut client = HidBrokerClient::default();
    let (broker_running, pointing_ready) = match client.ping() {
        Some((_backend, ready)) => (true, ready),
        None => (false, false),
    };
    MacosVirtualHidStatus {
        driver_installed,
        broker_running,
        pointing_ready,
    }
}

fn shell_quote(path: &Path) -> String {
    let s = path.to_string_lossy();
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn locate_bundled_hid_installer() -> Result<(PathBuf, PathBuf, Option<PathBuf>), String> {
    let exe = std::env::current_exe().map_err(|e| format!("locate current executable: {e}"))?;
    let exe_dir = exe.parent().ok_or("invalid executable path")?;
    let contents_dir = exe_dir.parent();

    let mut script_candidates: Vec<PathBuf> = Vec::new();
    let mut broker_candidates: Vec<PathBuf> = Vec::new();
    let mut pkg_candidates: Vec<PathBuf> = Vec::new();

    if let Some(contents) = contents_dir {
        script_candidates.push(contents.join("Resources/Install-MacOsInputBroker.sh"));
        broker_candidates.push(contents.join("Helpers/anyremote-macos-input-broker"));
        pkg_candidates
            .push(contents.join("Resources/Karabiner-DriverKit-VirtualHIDDevice-8.0.0.pkg"));
    }

    let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent());
    if let Some(root) = manifest_root {
        script_candidates.push(root.join("scripts/Install-MacOsInputBroker.sh"));
        broker_candidates
            .push(root.join("apps/macos-input-broker/target/release/anyremote-macos-input-broker"));
        pkg_candidates.push(root.join("artifacts/Karabiner-DriverKit-VirtualHIDDevice-8.0.0.pkg"));
    }

    let script = script_candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or("未找到 Install-MacOsInputBroker.sh 安装脚本，请重新打包 AnyRemote.app。")?;
    let broker = broker_candidates.into_iter().find(|p| p.is_file()).ok_or(
        "未找到 anyremote-macos-input-broker 可执行文件，请重新运行 Build-MacOsRelease.sh。",
    )?;
    let pkg = pkg_candidates.into_iter().find(|p| p.is_file());
    Ok((script, broker, pkg))
}

/// One-click privileged setup for the macOS Virtual HID stack (Karabiner DriverKit
/// `.pkg` + `anyremote-macos-input-broker` + `LaunchDaemon`s).
#[tauri::command]
pub(crate) async fn install_macos_virtual_hid(
    view: WebviewWindow,
    server: State<'_, MacLocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    let (script, broker, pkg) = locate_bundled_hid_installer()?;

    let mut shell_cmd = format!(
        "/bin/bash {} --broker {}",
        shell_quote(&script),
        shell_quote(&broker)
    );
    if let Some(pkg_path) = pkg {
        shell_cmd.push_str(&format!(" --pkg {}", shell_quote(&pkg_path)));
    }
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let osa_script = format!("do shell script \"{escaped}\" with administrator privileges");

    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::task::spawn_blocking(move || {
            std::process::Command::new("/usr/bin/osascript")
                .arg("-e")
                .arg(osa_script)
                .output()
        }),
    )
    .await
    .map_err(|_| "安装 macOS 虚拟 HID 驱动超时，请检查系统设置中的扩展授权弹窗后重试。".to_owned())?
    .map_err(|e| format!("installer task failed: {e}"))?
    .map_err(|e| format!("failed to launch macOS privilege prompt: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            "安装 macOS 虚拟 HID 驱动已取消或失败。".to_owned()
        } else {
            format!("安装 macOS 虚拟 HID 驱动失败：{detail}")
        });
    }

    // Give LaunchDaemon a moment to bind `/tmp/anyremote-macos-hid.sock` and initialize.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let hid = probe_macos_virtual_hid();
    if !hid.pointing_ready {
        // macOS only shows the DriverKit approval modal once; open Login Items &
        // Extensions directly so the user can toggle the Driver Extension on.
        let _ = std::process::Command::new("/usr/bin/open")
            .arg("x-apple.systempreferences:com.apple.LoginItems-Settings.extension")
            .spawn();
    }
    server.emit_changed(view.app_handle());
    server.snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-macos-local-server-{label}-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn snapshot_and_pairing_lifecycle_work() {
        let root = temp_root("lifecycle");
        let server = MacLocalServer::new(root.clone());

        let snap = server.snapshot().expect("initial snapshot");
        assert_eq!(snap.status, "stopped");
        assert!(!snap.server_fingerprint.is_empty());
        assert!(!snap.candidate_addresses.is_empty());
        assert!(snap.active_pairing.is_none());
        assert!(snap.authorized_clients.is_empty());

        // Persist config draft and verify reload.
        let mut cfg = server.load_config();
        cfg.server_name = "Test Mac Studio".to_owned();
        cfg.listen_address = "127.0.0.1:25999".to_owned();
        server.store_config(&cfg).expect("store config");
        let reloaded = server.load_config();
        assert_eq!(reloaded.server_name, "Test Mac Studio");
        assert_eq!(reloaded.listen_address, "127.0.0.1:25999");

        // Issue pairing code and verify snapshot renders URI.
        let issued = server
            .trust
            .issue_pairing_code(PAIRING_TTL)
            .expect("issue pairing code");
        *server.pairing.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedPairing {
            code: issued.code.clone(),
            expires_at_ms: issued.expires_at_ms,
        });
        let snap_with_code = server.snapshot().expect("snapshot with code");
        let active = snap_with_code
            .active_pairing
            .expect("active pairing present");
        assert_eq!(active.code, issued.code);
        assert!(active.uri.starts_with("anyremote://pair?"));

        // Issue pairing bundle -> authorized client appears -> revoke removes it.
        let (client, _bundle) = server
            .trust
            .issue_pairing_bundle("iPad Pro", vec!["127.0.0.1:25999".to_owned()])
            .expect("issue bundle");
        let snap_with_client = server.snapshot().expect("snapshot with client");
        assert_eq!(snap_with_client.authorized_clients.len(), 1);
        assert_eq!(snap_with_client.authorized_clients[0].id, client.id);

        assert!(
            server
                .trust
                .revoke_client(&client.id)
                .expect("revoke client")
        );
        let snap_after_revoke = server.snapshot().expect("snapshot after revoke");
        assert!(snap_after_revoke.authorized_clients.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launch_agent_plist_writes_detects_and_removes_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-macos-launchagent-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let plist_path = dir.join("com.anyremote.desktop.plist");
        let exe_path = PathBuf::from("/Applications/AnyRemote & Co.app/Contents/MacOS/AnyRemote");

        assert!(!is_auto_start_enabled_at(&plist_path));
        set_auto_start_enabled_at(&plist_path, &exe_path, true).expect("enable autostart");
        assert!(is_auto_start_enabled_at(&plist_path));
        let content = fs::read_to_string(&plist_path).expect("read plist");
        assert!(content.contains("AnyRemote &amp; Co.app"));
        assert!(content.contains("<string>--background</string>"));
        assert!(content.contains("<key>RunAtLoad</key>"));

        set_auto_start_enabled_at(&plist_path, &exe_path, false).expect("disable autostart");
        assert!(!is_auto_start_enabled_at(&plist_path));
        assert!(!plist_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_listen_ip_is_advertised_verbatim_and_wildcard_enumerates_interfaces() {
        assert_eq!(
            detect_candidate_addresses("100.64.0.1:24946"),
            vec!["100.64.0.1:24946".to_owned()]
        );
        let cfg = ServerConfig {
            listen_address: "100.64.0.1".to_owned(),
            ..Default::default()
        };
        assert_eq!(cfg.effective_listen_address(), "100.64.0.1:24946");

        let wildcard = detect_candidate_addresses("0.0.0.0:24946");
        assert!(!wildcard.is_empty());
        assert!(wildcard.iter().all(|a| a.ends_with(":24946")));
    }

    #[test]
    fn exit_shutdown_detaches_a_busy_host_thread() {
        let worker = thread::spawn(|| thread::sleep(Duration::from_millis(500)));
        let running = RunningHost {
            stop: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            disconnect_clients: Arc::new(tokio::sync::Notify::new()),
            active_clients: Arc::new(Mutex::new(Vec::new())),
            handle: Some(worker),
        };
        let started = std::time::Instant::now();
        running.shutdown_for_exit();
        assert!(started.elapsed() < Duration::from_millis(250));
    }
}
