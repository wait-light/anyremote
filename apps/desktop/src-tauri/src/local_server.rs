//! Local AnyRemote Server management from the unified desktop application.
//!
//! Supervises configuration, pairing, and elevated setup for the
//! `AnyRemoteServer` Windows System Service (native loopback-RDP exclusive
//! virtual session hosting).

use crate::{host::authorize, profiles::save_pairing_bundle_file};
use anyremote_session::{Identity, ServerTrust, format_pairing_uri, pairing::unix_now_ms};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0},
        Security::{
            Authorization::ConvertSidToStringSidW,
            Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
                CryptProtectData,
            },
            GetTokenInformation, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        },
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE,
                REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
                RegSetValueExW,
            },
            RemoteDesktop::{
                WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOW, WTSQuerySessionInformationW,
                WTSSessionInfo,
            },
            Services::{
                CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
                SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
                SERVICE_STATUS,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken,
                SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::{PCWSTR, PWSTR},
};

const SERVICE_ROOT: &str = r"C:\ProgramData\AnyRemote\Server";
const SERVICE_NAME: &str = "AnyRemoteServer";
const DEFAULT_LISTEN_ADDRESS: &str = "0.0.0.0:24946";
const SERVER_CONFIG_FILE: &str = "server-config.json";
const HOST_STATUS_FILE: &str = "host-status.json";
const SERVICE_STATUS_FILE: &str = "service-status.json";
const INSTALLED_MANIFEST_FILE: &str = "installed-manifest.json";
const SERVICE_COMMAND_FILE: &str = "service-command.json";
const DISCONNECT_CLIENTS_SIGNAL: &str = "disconnect-clients.signal";
const CURRENT_CONFIG_SCHEMA_VERSION: u32 = 3;
const TIP_CLSID_INPROC_SUBKEY: &str =
    r"Software\Classes\CLSID\{E09D810A-12EB-4381-9A61-11E23AC0F66D}\InprocServer32";
const HOST_BUNDLE_BINARIES: [&str; 4] = [
    "anyremote-windows-host.exe",
    "anyremote-windows-input-broker.exe",
    "anyremote-windows-text-service.exe",
    "anyremote_windows_text_tip.dll",
];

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
    fn default_server_name() -> String {
        std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Windows Host".to_owned())
    }

    fn effective_server_name(&self) -> String {
        let trimmed = self.server_name.trim();
        if trimmed.is_empty() {
            Self::default_server_name()
        } else {
            trimmed.to_owned()
        }
    }

    fn effective_listen_address(&self) -> &str {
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
        let session_account = current_session_account();
        let exclusive_user = session_account
            .as_ref()
            .map(|(user, _)| user.clone())
            .or_else(|| {
                std::env::var("USERNAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let exclusive_domain = session_account
            .as_ref()
            .map(|(_, domain)| domain.clone())
            .or_else(|| {
                std::env::var("USERDOMAIN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("COMPUTERNAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        Self {
            enabled: false,
            server_name: String::new(),
            listen_address: String::new(),
            allow_app_audio: true,
            allow_microphone: true,
            allow_clipboard_exchange: true,
            allow_passkey: true,
            exclusive_user,
            exclusive_domain,
            owner_sid: current_user_sid().ok(),
            direct_mode: false,
            config_schema_version: CURRENT_CONFIG_SCHEMA_VERSION,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveClientRecord {
    peer_id: String,
    paired_client: bool,
    remote_address: String,
    connected_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostStatusRecord {
    pid: u32,
    listen: String,
    started_at_ms: u64,
    updated_at_ms: u64,
    active_clients: Vec<ActiveClientRecord>,
    #[serde(default)]
    host_version: Option<String>,
    #[serde(default)]
    host_build: Option<String>,
    #[serde(default)]
    protocol_version: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ServicePhase {
    Stopped,
    ExclusiveStandby,
    ExclusiveStarting,
    ExclusiveReady,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceStatusRecord {
    service_pid: u32,
    service_running: bool,
    phase: ServicePhase,
    updated_at_ms: u64,
    run_id: Option<String>,
    last_error: Option<String>,
    #[serde(default)]
    host_version: Option<String>,
    #[serde(default)]
    host_build: Option<String>,
    #[serde(default)]
    protocol_version: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstalledHostManifestRecord {
    #[serde(default)]
    host_version: Option<String>,
    #[serde(default)]
    host_build: Option<String>,
    #[serde(default)]
    protocol_version: Option<u32>,
    #[serde(default)]
    config_schema_version: u32,
    #[serde(default)]
    tip_registered: bool,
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedCredential {
    user: String,
    domain: String,
}

fn default_true() -> bool {
    true
}

struct CachedPairing {
    code: String,
    expires_at_ms: u64,
}

struct StateWatcher {
    stop_event: isize,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StateWatcher {
    fn drop(&mut self) {
        if self.stop_event != 0 {
            // SAFETY: signal and close owned manual-reset stop event after joining watcher thread.
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event as *mut core::ffi::c_void));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if self.stop_event != 0 {
            // SAFETY: close owned stop event handle once thread has exited.
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event as *mut core::ffi::c_void));
            }
            self.stop_event = 0;
        }
    }
}

struct DirectHostChild {
    child: std::process::Child,
    listen_address: String,
    server_name: String,
}

pub(crate) struct LocalServer {
    user_root: PathBuf,
    cached_pairing: Mutex<Option<CachedPairing>>,
    watcher: Mutex<Option<StateWatcher>>,
    direct_host: Mutex<Option<DirectHostChild>>,
    direct_host_error: Mutex<Option<String>>,
    op_lock: Mutex<()>,
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    let mut out: Vec<u16> = text.as_ref().encode_wide().collect();
    out.push(0);
    out
}

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_transient_replace_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(5 | 32))
}

fn rename_with_retry<F>(mut rename: F) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    let mut last_error = None;
    for attempt in 0..16u32 {
        match rename() {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_replace_error(&error) => {
                last_error = Some(error);
                if attempt < 15 {
                    std::thread::sleep(Duration::from_millis(10 + u64::from(attempt).min(4) * 5));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path.parent().ok_or("无效的配置文件路径。")?;
    fs::create_dir_all(parent).map_err(|e| format!("无法创建配置目录：{e}"))?;
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{}-{}-{}-{seq}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("json"),
        std::process::id(),
        unix_now_ms()
    ));
    let written = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| format!("无法写入临时文件：{e}"))?;
        serde_json::to_writer_pretty(&mut file, value)
            .map_err(|e| format!("序列化配置失败：{e}"))?;
        file.write_all(b"\n")
            .map_err(|e| format!("写入配置失败：{e}"))?;
        file.sync_all().map_err(|e| format!("同步配置失败：{e}"))?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    // Close the temp file before renaming and retry across transient Windows
    // ERROR_ACCESS_DENIED (5) / ERROR_SHARING_VIOLATION (32) collisions with
    // DirectoryWatch readers in AnyRemoteServer.
    if let Err(error) = rename_with_retry(|| fs::rename(&temp, path)) {
        let _ = fs::remove_file(&temp);
        return Err(format!("保存配置失败：{error}"));
    }
    Ok(())
}

fn token_user_sid(token: HANDLE) -> Result<String, String> {
    let mut buf = [0usize; 64];
    let mut returned = 0u32;
    // SAFETY: query TokenUser into aligned local buffer large enough for maximum SID.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut returned,
        )
    }
    .map_err(|e| format!("无法读取用户 SID：{e}"))?;
    let mut str_ptr = PWSTR::null();
    // SAFETY: convert valid SID from TokenUser output into LocalAlloc UTF-16 string.
    unsafe {
        let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        ConvertSidToStringSidW(user.User.Sid, &mut str_ptr)
    }
    .map_err(|e| format!("无法转换用户 SID：{e}"))?;
    // SAFETY: read terminated UTF-16 SID string and free LocalAlloc buffer once.
    let sid = unsafe {
        let text = str_ptr.to_string().map_err(|e| e.to_string());
        let _ = LocalFree(Some(HLOCAL(str_ptr.0.cast())));
        text?
    };
    Ok(sid)
}

fn current_user_sid() -> Result<String, String> {
    let mut token = HANDLE::default();
    // SAFETY: open current process token with read-only TOKEN_QUERY access.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| format!("无法读取当前用户令牌：{e}"))?;
    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            // SAFETY: close owned token handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = TokenGuard(token);
    token_user_sid(token)
}

/// Returns the `(UserName, Domain)` recorded on the current Windows WTS session
/// — the account authenticated by `AnyRemoteServer` during native loopback RDP logon.
fn current_session_account() -> Option<(String, String)> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: Windows allocates the output WTSINFOW buffer; freed below via WTSFreeMemory.
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfo,
            &mut buffer,
            &mut bytes,
        )
        .ok()?;
    }
    struct WtsAlloc(PWSTR);
    impl Drop for WtsAlloc {
        fn drop(&mut self) {
            // SAFETY: pointer was returned by WTSQuerySessionInformationW.
            unsafe {
                WTSFreeMemory(self.0.0.cast());
            }
        }
    }
    let buffer = WtsAlloc(buffer);
    if buffer.0.is_null() || (bytes as usize) < size_of::<WTSINFOW>() {
        return None;
    }
    // SAFETY: WTSQuerySessionInformationW returned at least one full WTSINFOW struct.
    let info = unsafe { &*buffer.0.0.cast::<WTSINFOW>() };
    let decode = |slice: &[u16]| {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len]).trim().to_owned()
    };
    let user = decode(&info.UserName);
    let domain = decode(&info.Domain);
    if user.is_empty() || domain.is_empty() {
        return None;
    }
    Some((user, domain))
}

fn current_account_display(config: &ServerConfig) -> Option<String> {
    if let Some((user, domain)) = current_session_account() {
        return Some(format!("{domain}\\{user}"));
    }
    let user = config
        .exclusive_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("USERNAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })?;
    let domain = config
        .exclusive_domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("USERDOMAIN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::env::var("COMPUTERNAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| ".".to_owned());
    Some(format!("{domain}\\{user}"))
}

fn resolve_and_check_session_account(
    user: Option<&str>,
    domain: Option<&str>,
    session_account: Option<&(String, String)>,
) -> Result<(String, String), String> {
    let resolved_user = user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| session_account.map(|(u, _)| u.clone()))
        .ok_or_else(|| "请填写当前 Windows 会话的用户名。".to_owned())?;
    let resolved_domain = domain
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_owned)
        .or_else(|| session_account.map(|(_, d)| d.clone()))
        .ok_or_else(|| "请填写当前 Windows 会话的域或主机名。".to_owned())?;

    for (label, value) in [
        ("Windows 账户", &resolved_user),
        ("域 / 主机", &resolved_domain),
    ] {
        if value.contains('\0') || value.encode_utf16().count() >= 256 {
            return Err(format!("{label}格式无效或长度超限。"));
        }
    }

    if let Some((session_user, session_domain)) = session_account
        && (!resolved_user.eq_ignore_ascii_case(session_user)
            || !resolved_domain.eq_ignore_ascii_case(session_domain))
    {
        return Err(format!(
            "独占会话只能绑定当前登录账户（{session_domain}\\{session_user}），当前填写的是 {resolved_domain}\\{resolved_user}。"
        ));
    }

    Ok((resolved_user, resolved_domain))
}

fn format_logon_error(code: u32, raw_message: &str) -> String {
    match code {
        1326 => "Windows 用户名或密码不正确（注意：Windows Hello PIN 不能用于独占会话登录，请使用该账户的 Windows / Microsoft 账户密码）。".to_owned(),
        1327 => "该账户受策略限制，无法进行网络登录验证（例如空密码账户需先设置非空 Windows 密码）。".to_owned(),
        1330 | 1907 => "该 Windows 账户密码已过期或要求下次登录修改密码。".to_owned(),
        1331 => "该 Windows 账户已被禁用。".to_owned(),
        1385 => "该账户未被授予网络登录权限（LOGON32_LOGON_NETWORK）。".to_owned(),
        1909 => "该 Windows 账户当前已被锁定，请稍后再试。".to_owned(),
        _ => format!("Windows 凭据验证失败（错误码 {code}）：{raw_message}"),
    }
}

struct ZeroizeWide(Vec<u16>);

impl Drop for ZeroizeWide {
    fn drop(&mut self) {
        for unit in &mut self.0 {
            // SAFETY: volatile zeroization of owned password UTF-16 buffer.
            unsafe {
                std::ptr::write_volatile(unit, 0);
            }
        }
    }
}

/// Validates credentials with `LogonUserW(LOGON32_LOGON_NETWORK)` + SID +
/// current session `(UserName, Domain)` matching before storing them for
/// `AnyRemoteServer`'s loopback RDP `ExclusiveVirtual` session.
fn verify_exclusive_credential_blocking(
    user: Option<&str>,
    domain: Option<&str>,
    password: &str,
) -> Result<VerifiedCredential, String> {
    let mut pw_units: Vec<u16> = password.encode_utf16().collect();
    let pw_len = pw_units.len();
    let has_nul = pw_units.contains(&0);
    pw_units.push(0);
    let pw_buf = ZeroizeWide(pw_units);
    if pw_len == 0 || pw_len >= 255 || has_nul {
        return Err("Windows 登录密码不能为空且长度不能超过 254 个字符。".into());
    }

    let session_account = current_session_account();
    let (resolved_user, resolved_domain) =
        resolve_and_check_session_account(user, domain, session_account.as_ref())?;
    let expected_sid = current_user_sid()?;

    let user_w = wide(&resolved_user);
    let domain_w = wide(&resolved_domain);
    let mut token = HANDLE::default();
    // SAFETY: NUL-terminated UTF-16 credentials remain live during LogonUserW;
    // password buffer is volatile-zeroed on drop and token handle is closed via TokenGuard.
    let logon_res = unsafe {
        LogonUserW(
            PCWSTR(user_w.as_ptr()),
            PCWSTR(domain_w.as_ptr()),
            PCWSTR(pw_buf.0.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    if let Err(err) = logon_res {
        let code = (err.code().0 as u32) & 0xFFFF;
        return Err(format_logon_error(code, &err.message()));
    }

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            // SAFETY: close token handle returned by LogonUserW.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _token_guard = TokenGuard(token);
    let logon_sid = token_user_sid(token)?;
    if !logon_sid.eq_ignore_ascii_case(&expected_sid) {
        return Err(format!(
            "该密码验证通过，但对应账户与当前登录会话用户不一致（{resolved_domain}\\{resolved_user}）。"
        ));
    }

    Ok(VerifiedCredential {
        user: resolved_user,
        domain: resolved_domain,
    })
}

fn query_windows_service() -> (bool, bool) {
    // SAFETY: read-only connection to local Service Control Manager.
    let Ok(scm) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
        return (false, false);
    };
    let name_w = wide(SERVICE_NAME);
    // SAFETY: open AnyRemoteServer service with read-only status permission.
    let result = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) } {
        Ok(svc) => {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: query live service status into local struct.
            let ok = unsafe { QueryServiceStatus(svc, &mut status) }.is_ok();
            // SAFETY: close owned service handle.
            let _ = unsafe { CloseServiceHandle(svc) };
            let running = ok
                && (status.dwCurrentState == SERVICE_RUNNING
                    || status.dwCurrentState == SERVICE_START_PENDING);
            (true, running)
        }
        Err(_) => (false, false),
    };
    // SAFETY: close owned SCM handle.
    let _ = unsafe { CloseServiceHandle(scm) };
    result
}

fn query_rds_service_available() -> bool {
    // SAFETY: read-only connection to local Service Control Manager.
    let Ok(scm) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
        return false;
    };
    let name_w = wide("TermService");
    // SAFETY: check whether Windows Remote Desktop Services (TermService) is installed.
    let available =
        match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) } {
            Ok(svc) => {
                // SAFETY: close owned service handle.
                let _ = unsafe { CloseServiceHandle(svc) };
                true
            }
            Err(_) => false,
        };
    // SAFETY: close owned SCM handle.
    let _ = unsafe { CloseServiceHandle(scm) };
    available
}

fn query_rds_allowed() -> bool {
    let subkey = wide(r"SYSTEM\CurrentControlSet\Control\Terminal Server");
    let value = wide("fDenyTSConnections");
    let mut key = HKEY::default();
    // SAFETY: read-only query of HKLM Terminal Server policy value.
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let mut data = [0u8; 4];
        let mut len = 4u32;
        let ok = RegQueryValueExW(
            key,
            PCWSTR(value.as_ptr()),
            None,
            None,
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(key);
        ok && len == 4 && u32::from_le_bytes(data) == 0
    }
}

pub(crate) fn query_user_autostart() -> bool {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = wide("AnyRemote");
    let mut key = HKEY::default();
    // SAFETY: read-only check of HKCU Run entry for AnyRemote.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let mut len = 0u32;
        let exists = RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, None, Some(&mut len))
            .is_ok()
            && len > 2;
        let _ = RegCloseKey(key);
        exists
    }
}

pub(crate) fn set_user_autostart(enabled: bool) -> Result<(), String> {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = wide("AnyRemote");
    let mut key = HKEY::default();
    // SAFETY: open current user's Run registry key with KEY_SET_VALUE access.
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut key,
        )
        .ok()
        .map_err(|e| format!("无法打开自启动注册表项：{e}"))?;
    }
    let res = if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd = format!("\"{}\" --background", exe.display());
        let cmd_w = wide(cmd);
        let bytes: &[u8] =
            // SAFETY: cmd_w is an initialized Vec<u16> slice reinterpreted as bytes for REG_SZ.
            unsafe { std::slice::from_raw_parts(cmd_w.as_ptr().cast(), cmd_w.len() * 2) };
        // SAFETY: write UTF-16 NUL-terminated command string to HKCU Run\AnyRemote.
        unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes)).ok() }
            .map_err(|e| format!("无法设置开机自启：{e}"))
    } else {
        // SAFETY: remove HKCU Run\AnyRemote if present.
        let _ = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
        Ok(())
    };
    // SAFETY: close HKCU Run registry handle.
    unsafe {
        let _ = RegCloseKey(key);
    }
    res
}

fn choose_newest_existing_binary(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    let mut best: Option<(PathBuf, Option<std::time::SystemTime>)> = None;
    for candidate in candidates {
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().ok();
        let replace = match &best {
            None => true,
            Some((_, best_modified)) => match (modified, *best_modified) {
                (Some(cur), Some(prev)) => cur > prev,
                (Some(_), None) => true,
                _ => false,
            },
        };
        if replace {
            best = Some((candidate, modified));
        }
    }
    best.map(|(path, _)| path)
}

fn find_bundled_host_binary_from(
    exe: Option<&Path>,
    env_override: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(explicit) = env_override
        && explicit.is_file()
    {
        return Some(explicit.to_path_buf());
    }
    if let Some(exe) = exe {
        let mut candidates = Vec::new();
        if let Some(dir) = exe.parent() {
            // Packaged NSIS / release resource layout (`<install-dir>\host\anyremote-windows-host.exe`).
            candidates.push(dir.join("host").join("anyremote-windows-host.exe"));
            // Flat portable directory layout (`<dir>\anyremote-windows-host.exe`).
            candidates.push(dir.join("anyremote-windows-host.exe"));
        }
        // Development checkout layout (`<workspace>\target\{release,debug}\anyremote-windows-host.exe`),
        // gated on a workspace `Cargo.toml` so clean end-user installs only inspect their own directory
        // while dev checkouts automatically prefer fresh workspace builds over stale `target\release\host\`.
        for ancestor in exe.ancestors().take(7) {
            if ancestor.join("Cargo.toml").is_file() {
                for profile in ["release", "debug"] {
                    candidates.push(
                        ancestor
                            .join("target")
                            .join(profile)
                            .join("anyremote-windows-host.exe"),
                    );
                }
            }
        }
        if let Some(found) = choose_newest_existing_binary(candidates) {
            return Some(found);
        }
    }
    None
}

fn find_bundled_host_binary() -> Option<PathBuf> {
    let env_override = std::env::var_os("ANYREMOTE_HOST_EXECUTABLE").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    find_bundled_host_binary_from(exe.as_deref(), env_override.as_deref())
}

fn find_host_binary() -> Option<PathBuf> {
    if let Some(bundled) = find_bundled_host_binary() {
        return Some(bundled);
    }
    let staged = Path::new(SERVICE_ROOT)
        .join("protected")
        .join("bin")
        .join("anyremote-windows-host.exe");
    staged.is_file().then_some(staged)
}

fn query_registered_tip_dll() -> Option<PathBuf> {
    let subkey = wide(TIP_CLSID_INPROC_SUBKEY);
    let mut key = HKEY::default();
    // SAFETY: read-only open of HKLM COM registration key for the AnyRemote TIP DLL.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
    }
    .is_err()
    {
        return None;
    }
    let mut kind = Default::default();
    let mut bytes = vec![0u8; 2048];
    let mut len = bytes.len() as u32;
    // SAFETY: query default REG_SZ value into bounded local buffer and close handle.
    let status = unsafe {
        let res = RegQueryValueExW(
            key,
            PCWSTR::null(),
            None,
            Some(&mut kind),
            Some(bytes.as_mut_ptr()),
            Some(&mut len),
        );
        let _ = RegCloseKey(key);
        res
    };
    if status.is_err() || kind != REG_SZ || len < 2 {
        return None;
    }
    let words = len as usize / 2;
    let mut u16s = Vec::with_capacity(words);
    for &chunk in bytes[..words * 2].as_chunks::<2>().0 {
        u16s.push(u16::from_le_bytes(chunk));
    }
    if let Some(end) = u16s.iter().position(|&c| c == 0) {
        u16s.truncate(end);
    }
    let text = String::from_utf16_lossy(&u16s);
    let cleaned = text.strip_prefix(r"\\?\").unwrap_or(&text).trim();
    let candidate = PathBuf::from(cleaned);
    candidate.is_file().then_some(candidate)
}

fn file_sha256(path: &Path) -> Option<[u8; 32]> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

fn evaluate_service_update(
    service_installed: bool,
    bundled_host: Option<&Path>,
    installed_bin_dir: &Path,
    service_base_dir: &Path,
    registered_tip: Option<&Path>,
    config_schema_version: u32,
    installed_protocol_version: Option<u32>,
) -> (bool, Vec<String>) {
    if !service_installed {
        return (false, Vec::new());
    }
    let mut reasons = Vec::new();
    if let Some(bundled_dir) = bundled_host.and_then(Path::parent) {
        let mut binary_diff = false;
        for name in HOST_BUNDLE_BINARIES {
            let src = bundled_dir.join(name);
            if !src.is_file() {
                continue;
            }
            let dst = installed_bin_dir.join(name);
            let same = dst.is_file()
                && file_sha256(&src)
                    .zip(file_sha256(&dst))
                    .is_some_and(|(a, b)| a == b);
            if !same {
                binary_diff = true;
                break;
            }
        }
        if !binary_diff
            && let Some(tip) = registered_tip
            && tip.starts_with(service_base_dir)
        {
            let bundled_tip = bundled_dir.join("anyremote_windows_text_tip.dll");
            if bundled_tip.is_file() {
                let same = file_sha256(&bundled_tip)
                    .zip(file_sha256(tip))
                    .is_some_and(|(a, b)| a == b);
                if !same {
                    binary_diff = true;
                }
            }
        }
        if binary_diff {
            reasons.push("binaries".to_owned());
        }
        if registered_tip.is_none()
            && bundled_dir.join("anyremote_windows_text_tip.dll").is_file()
            && bundled_dir
                .join("anyremote-windows-text-service.exe")
                .is_file()
        {
            reasons.push("textService".to_owned());
        }
    }
    if installed_protocol_version.is_some_and(|v| v != anyremote_session::PROTOCOL_VERSION) {
        reasons.push("protocol".to_owned());
    }
    if config_schema_version < CURRENT_CONFIG_SCHEMA_VERSION {
        reasons.push("config".to_owned());
    }
    (!reasons.is_empty(), reasons)
}

fn normalize_endpoint_fields(
    server_name: &str,
    listen_address: &str,
) -> Result<(String, String), String> {
    let name = server_name.trim().to_owned();
    if name.chars().any(char::is_control) {
        return Err("请填写有效的本机名称。".into());
    }
    let listen_trimmed = listen_address.trim();
    let listen = if listen_trimmed.is_empty() {
        String::new()
    } else {
        let addr: SocketAddr = listen_trimmed
            .parse()
            .ok()
            .filter(|a: &SocketAddr| a.port() != 0)
            .ok_or("监听地址格式无效，请输入例如 0.0.0.0:24946，或留空使用默认地址。")?;
        addr.to_string()
    };
    Ok((name, listen))
}

fn candidate_endpoints(listen: &str) -> Vec<String> {
    let port = listen
        .parse::<SocketAddr>()
        .map(|a| a.port())
        .unwrap_or(24946);
    if let Ok(addr) = listen.parse::<SocketAddr>()
        && !addr.ip().is_unspecified()
    {
        return vec![addr.to_string()];
    }
    let mut ips: Vec<IpAddr> = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("198.51.100.1:443").is_ok()
        && let Ok(local) = sock.local_addr()
        && !local.ip().is_loopback()
        && !local.ip().is_unspecified()
        && seen.insert(local.ip())
    {
        ips.push(local.ip());
    }
    if let Ok(host) = std::env::var("COMPUTERNAME")
        && let Ok(addrs) = (host.as_str(), port).to_socket_addrs()
    {
        for addr in addrs {
            let ip = addr.ip();
            if let IpAddr::V4(v4) = ip
                && !v4.is_loopback()
                && !v4.is_unspecified()
                && !v4.is_link_local()
                && seen.insert(ip)
            {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() {
        vec![format!("127.0.0.1:{port}")]
    } else {
        ips.into_iter()
            .map(|ip| SocketAddr::new(ip, port).to_string())
            .collect()
    }
}

fn dpapi_encrypt_machine_password(password: &str) -> Result<Vec<u8>, String> {
    let utf16 = ZeroizeWide(password.encode_utf16().collect());
    if utf16.0.is_empty() || utf16.0.len() >= 255 || utf16.0.contains(&0) {
        return Err("Windows 登录密码不能为空且长度不能超过 254 个字符。".into());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: (utf16.0.len() * 2) as u32,
        pbData: utf16.0.as_ptr().cast_mut().cast(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: encrypt live UTF-16 bytes using machine-scoped DPAPI without UI prompts.
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|e| format!("加密 Windows 凭据失败：{e}"))?;
    // SAFETY: copy initialized ciphertext bytes and free LocalAlloc buffer once.
    let bytes = unsafe {
        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        slice
    };
    Ok(bytes)
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn run_elevated_and_wait(
    executable: &Path,
    arguments: &str,
    error_file: Option<&Path>,
) -> Result<(), String> {
    let verb = wide("runas");
    let file = wide(executable);
    let params = wide(arguments);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: launch elevated setup command via standard Windows UAC prompt.
    unsafe { ShellExecuteExW(&mut info) }
        .map_err(|_| "未完成管理员授权（UAC），系统服务配置已取消。".to_owned())?;
    if info.hProcess.is_invalid() {
        return Err("未能获取系统服务配置进程句柄。".into());
    }
    // SAFETY: wait on owned child process handle, read exit code, and close handle.
    let code = unsafe {
        let waited = WaitForSingleObject(info.hProcess, INFINITE);
        let mut exit_code = 1u32;
        if waited == WAIT_OBJECT_0 {
            let _ = GetExitCodeProcess(info.hProcess, &mut exit_code);
        }
        let _ = CloseHandle(info.hProcess);
        exit_code
    };
    if code != 0 {
        if let Some(path) = error_file
            && let Ok(detail) = fs::read_to_string(path)
        {
            let trimmed = strip_ansi_escapes(&detail).trim().to_owned();
            if !trimmed.is_empty() {
                return Err(format!("系统服务配置失败（代码 {code}）：{trimmed}"));
            }
        }
        return Err(format!("系统服务配置返回错误代码 {code}。"));
    }
    Ok(())
}

impl LocalServer {
    pub(crate) fn new(app_config_dir: PathBuf) -> Self {
        let user_root = app_config_dir.join("server");
        Self {
            user_root,
            cached_pairing: Mutex::new(None),
            watcher: Mutex::new(None),
            direct_host: Mutex::new(None),
            direct_host_error: Mutex::new(None),
            op_lock: Mutex::new(()),
        }
    }

    pub(crate) fn initialize(&self, app: &AppHandle) {
        let _ = fs::create_dir_all(&self.user_root);
        self.start_state_watcher(app.clone());
        let cfg = self.load_config();
        if cfg.direct_mode && cfg.enabled {
            let _ = self.reconcile_direct_host(&cfg);
        }
    }

    fn start_state_watcher(&self, app: AppHandle) {
        // SAFETY: create anonymous manual-reset stop event owned by StateWatcher.
        let Ok(stop_handle) = (unsafe { CreateEventW(None, true, false, None) }) else {
            return;
        };
        let stop_raw = stop_handle.0 as isize;
        let user_dir = self.user_root.clone();
        let svc_dir = Path::new(SERVICE_ROOT).join("state");
        let thread = std::thread::spawn(move || {
            let flags = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE;
            let mut watches = Vec::new();
            for dir in [user_dir, svc_dir] {
                if dir.is_dir() {
                    let w = wide(&dir);
                    // SAFETY: register Win32 directory change notification for existing state directory.
                    let notified =
                        unsafe { FindFirstChangeNotificationW(PCWSTR(w.as_ptr()), false, flags) };
                    if let Ok(h) = notified
                        && !h.is_invalid()
                    {
                        watches.push(h);
                    }
                }
            }
            loop {
                let mut handles = Vec::with_capacity(1 + watches.len());
                handles.push(HANDLE(stop_raw as *mut core::ffi::c_void));
                handles.extend(watches.iter().copied());
                // SAFETY: block on owned stop event and directory change handles.
                let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    break;
                }
                let idx = wait.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
                let watch_idx = idx.saturating_sub(1);
                if idx >= 1 && watch_idx < watches.len() {
                    let _ = app.emit("local-server-changed", ());
                    // SAFETY: re-arm notification handle before next wait iteration.
                    if unsafe { FindNextChangeNotification(watches[watch_idx]) }.is_err() {
                        let dead = watches.remove(watch_idx);
                        // SAFETY: close failed directory notification handle.
                        let _ = unsafe { FindCloseChangeNotification(dead) };
                    }
                    continue;
                }
                break;
            }
            for h in watches {
                // SAFETY: close owned directory notification handle on thread exit.
                let _ = unsafe { FindCloseChangeNotification(h) };
            }
        });
        *self.watcher.lock().unwrap_or_else(|p| p.into_inner()) = Some(StateWatcher {
            stop_event: stop_raw,
            thread: Some(thread),
        });
    }

    pub(crate) fn restart_watcher(&self, app: &AppHandle) {
        let _ = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        self.start_state_watcher(app.clone());
    }

    pub(crate) fn shutdown(&self) {
        self.stop_direct_host();
        let _ = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    }

    fn stop_direct_host(&self) {
        let mut guard = self.direct_host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut running) = guard.take() {
            let (_, state_dir) = self.active_paths();
            let _ = fs::write(state_dir.join("stop-host.signal"), b"stop");
            for _ in 0..10 {
                if running.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
    }

    fn reconcile_direct_host(&self, config: &ServerConfig) -> Result<(), String> {
        if !config.direct_mode || !config.enabled {
            self.stop_direct_host();
            *self
                .direct_host_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            return Ok(());
        }

        let listen = config.effective_listen_address().to_owned();
        let server_name = config.effective_server_name();
        {
            let mut guard = self.direct_host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(running) = guard.as_mut() {
                if running.child.try_wait().ok().flatten().is_none()
                    && running.listen_address == listen
                    && running.server_name == server_name
                {
                    return Ok(());
                }
            }
        }

        self.stop_direct_host();
        let Some(host_bin) = find_host_binary() else {
            let msg = "未找到 anyremote-windows-host.exe，无法启动直连被控服务。".to_owned();
            *self
                .direct_host_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(msg.clone());
            return Err(msg);
        };
        let (identity_path, state_dir) = self.active_paths();
        let _ = self.open_trust(&server_name)?;
        let _ = fs::remove_file(state_dir.join("stop-host.signal"));

        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new(&host_bin);
        cmd.args([
            "--listen",
            &listen,
            "--identity",
            &identity_path.to_string_lossy(),
            "--state-directory",
            &state_dir.to_string_lossy(),
            "--server-name",
            &server_name,
            "--desktop",
            "--workspace-drag",
            "--allow-app-search",
            "--allow-launch-by-path",
            "--allow-clipboard-exchange",
            "--allow-passkey",
            "--allow-app-audio",
        ])
        .creation_flags(CREATE_NO_WINDOW);

        match cmd.spawn() {
            Ok(child) => {
                *self
                    .direct_host_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
                *self.direct_host.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(DirectHostChild {
                        child,
                        listen_address: listen,
                        server_name,
                    });
                Ok(())
            }
            Err(err) => {
                let msg = format!("启动直连被控服务失败：{err}");
                *self
                    .direct_host_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(msg.clone());
                Err(msg)
            }
        }
    }

    fn is_direct_host_alive(&self) -> bool {
        let mut guard = self.direct_host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(running) = guard.as_mut() {
            match running.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(status)) => {
                    *self
                        .direct_host_error
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) =
                        Some(format!("直连被控进程已退出（{status}）。"));
                    *guard = None;
                }
                Err(_) => {
                    *guard = None;
                }
            }
        }
        false
    }

    /// Returns `(identity_path, state_dir)` using `C:\ProgramData\AnyRemote\Server`
    /// once the system service is configured, or the local app directory before
    /// first-time service installation.
    fn active_paths(&self) -> (PathBuf, PathBuf) {
        let svc_root = Path::new(SERVICE_ROOT);
        let svc_id = svc_root.join("protected").join("server.json");
        let svc_state = svc_root.join("state");
        if svc_id.is_file() && svc_state.is_dir() {
            return (svc_id, svc_state);
        }
        (self.user_root.join("server.json"), self.user_root.clone())
    }

    fn open_trust(&self, server_name: &str) -> Result<std::sync::Arc<ServerTrust>, String> {
        let (identity_path, state_dir) = self.active_paths();
        fs::create_dir_all(&state_dir).map_err(|e| format!("无法创建被控状态目录：{e}"))?;
        let identity = if identity_path.is_file() {
            Identity::load(&identity_path).map_err(|e| format!("无法读取服务器身份：{e}"))?
        } else {
            let generated =
                Identity::generate_server().map_err(|e| format!("无法生成服务器身份：{e}"))?;
            generated
                .save_atomic(&identity_path)
                .map_err(|e| format!("无法保存服务器身份：{e}"))?;
            generated
        };
        ServerTrust::open_directory(identity, server_name.to_owned(), state_dir)
            .map_err(|e| format!("无法打开被控信任存储：{e}"))
    }

    fn load_config(&self) -> ServerConfig {
        let (_, state_dir) = self.active_paths();
        let path = state_dir.join(SERVER_CONFIG_FILE);
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ServerConfig>(&bytes).ok())
            .unwrap_or_default()
    }

    fn readiness(
        &self,
        config: &ServerConfig,
        svc_status: Option<&ServiceStatusRecord>,
        host_status: Option<&HostStatusRecord>,
        manifest: Option<&InstalledHostManifestRecord>,
    ) -> ExclusiveReadiness {
        let (service_installed, service_running) = query_windows_service();
        let rds_service_available = query_rds_service_available();
        let rds_allowed = query_rds_allowed();
        let service_root = Path::new(SERVICE_ROOT);
        let credential_configured = service_root
            .join("protected")
            .join("credential.dpapi")
            .is_file();

        let bundled_host = find_bundled_host_binary();
        let host_binary_found = bundled_host.is_some()
            || service_root
                .join("protected")
                .join("bin")
                .join("anyremote-windows-host.exe")
                .is_file();
        let registered_tip = query_registered_tip_dll();
        let installed_protocol_version = svc_status
            .and_then(|s| s.protocol_version)
            .or_else(|| host_status.and_then(|h| h.protocol_version))
            .or_else(|| manifest.and_then(|m| m.protocol_version));
        let installed_host_version = svc_status
            .and_then(|s| s.host_version.clone())
            .or_else(|| host_status.and_then(|h| h.host_version.clone()))
            .or_else(|| manifest.and_then(|m| m.host_version.clone()));
        let installed_host_build = svc_status
            .and_then(|s| s.host_build.clone())
            .or_else(|| host_status.and_then(|h| h.host_build.clone()))
            .or_else(|| manifest.and_then(|m| m.host_build.clone()));
        let schema_version = config
            .config_schema_version
            .max(manifest.map_or(0, |m| m.config_schema_version));
        let (service_update_available, service_update_reasons) = evaluate_service_update(
            service_installed,
            bundled_host.as_deref(),
            &service_root.join("protected").join("bin"),
            service_root.parent().unwrap_or(service_root),
            registered_tip.as_deref(),
            schema_version,
            installed_protocol_version,
        );

        let ready = service_installed
            && service_running
            && credential_configured
            && rds_service_available
            && rds_allowed;

        ExclusiveReadiness {
            service_installed,
            service_running,
            credential_configured,
            rds_service_available,
            rds_allowed,
            ready,
            host_binary_found,
            tip_registered: registered_tip.is_some() || manifest.is_some_and(|m| m.tip_registered),
            service_update_available,
            service_update_reasons,
            installed_host_version,
            installed_host_build,
            bundled_app_version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    pub(crate) fn snapshot(&self) -> Result<LocalServerSnapshot, String> {
        let config = self.load_config();
        let effective_name = config.effective_server_name();
        let effective_listen = config.effective_listen_address();
        let trust = self.open_trust(&effective_name)?;
        let (_, state_dir) = self.active_paths();

        let host_status = fs::read(state_dir.join(HOST_STATUS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<HostStatusRecord>(&b).ok());
        let svc_status = fs::read(state_dir.join(SERVICE_STATUS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<ServiceStatusRecord>(&b).ok());
        let manifest = fs::read(state_dir.join(INSTALLED_MANIFEST_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<InstalledHostManifestRecord>(&b).ok());
        let readiness = self.readiness(
            &config,
            svc_status.as_ref(),
            host_status.as_ref(),
            manifest.as_ref(),
        );

        let active_clients_raw = host_status
            .as_ref()
            .map(|h| h.active_clients.as_slice())
            .unwrap_or(&[]);

        let (status, status_detail) = if config.direct_mode {
            if !config.enabled {
                ("stopped", String::new())
            } else if self.is_direct_host_alive() {
                if !active_clients_raw.is_empty() {
                    (
                        "connected",
                        "直连当前桌面模式（无需 Windows 密码）".to_owned(),
                    )
                } else {
                    (
                        "running",
                        "直连当前桌面模式（无需 Windows 密码）".to_owned(),
                    )
                }
            } else {
                let err = self
                    .direct_host_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                    .unwrap_or_else(|| "直连被控服务未运行".to_owned());
                ("error", err)
            }
        } else if !config.enabled || !readiness.service_installed {
            ("stopped", String::new())
        } else if readiness.service_running
            && let Some(svc) = &svc_status
            && svc.service_running
        {
            match svc.phase {
                ServicePhase::Error => (
                    "error",
                    svc.last_error
                        .as_deref()
                        .map(|raw| strip_ansi_escapes(raw).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_default(),
                ),
                ServicePhase::ExclusiveStarting => ("starting", String::new()),
                ServicePhase::ExclusiveStandby => ("running", String::new()),
                ServicePhase::ExclusiveReady => {
                    if !active_clients_raw.is_empty() {
                        ("connected", String::new())
                    } else {
                        ("running", String::new())
                    }
                }
                ServicePhase::Stopped | ServicePhase::Unknown => ("stopped", String::new()),
            }
        } else if !readiness.service_running {
            ("error", String::new())
        } else {
            ("starting", String::new())
        };

        let candidate_addresses = candidate_endpoints(effective_listen);
        let primary_addr = candidate_addresses
            .first()
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:24946".to_owned());

        let now = unix_now_ms();
        let live_expiry = trust.active_pairing_expiry_ms();
        let active_pairing = {
            let mut cached = self
                .cached_pairing
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(exp) = live_expiry
                && let Some(entry) = cached.as_ref()
                && entry.expires_at_ms == exp
                && now < exp
            {
                Some(ActivePairingView {
                    code: entry.code.clone(),
                    uri: format_pairing_uri(
                        &primary_addr,
                        trust.server_fingerprint(),
                        &entry.code,
                        &effective_name,
                    ),
                    addresses: candidate_addresses.clone(),
                    expires_at_ms: exp,
                })
            } else {
                *cached = None;
                None
            }
        };

        let authorized_clients = trust
            .list_clients()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|c| {
                let live = active_clients_raw
                    .iter()
                    .find(|a| a.peer_id.eq_ignore_ascii_case(&c.fingerprint));
                AuthorizedClientView {
                    id: c.id,
                    name: c.name,
                    fingerprint: c.fingerprint,
                    paired_at_ms: c.paired_at_ms,
                    last_connected_at_ms: c.last_connected_at_ms,
                    online: live.is_some(),
                    remote_address: live.map(|a| a.remote_address.clone()),
                }
            })
            .collect();

        let session_account = current_account_display(&config);
        Ok(LocalServerSnapshot {
            config,
            default_server_name: ServerConfig::default_server_name(),
            default_listen_address: DEFAULT_LISTEN_ADDRESS,
            session_account,
            status,
            status_detail,
            auto_start_user_login: query_user_autostart(),
            server_fingerprint: trust.server_fingerprint().to_owned(),
            candidate_addresses,
            active_client_count: active_clients_raw.len(),
            active_pairing,
            authorized_clients,
            exclusive_readiness: readiness,
        })
    }

    pub(crate) fn save_config(
        &self,
        draft: ServerConfigDraft,
    ) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正在更新中。")?;
        let (name, listen) = normalize_endpoint_fields(&draft.server_name, &draft.listen_address)?;

        if let Some(autostart) = draft.auto_start_user_login {
            set_user_autostart(autostart)?;
        }

        let previous = self.load_config();
        let next = ServerConfig {
            enabled: draft.enabled,
            server_name: name,
            listen_address: listen,
            allow_app_audio: true,
            allow_microphone: true,
            allow_clipboard_exchange: true,
            allow_passkey: true,
            exclusive_user: draft
                .exclusive_user
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or(previous.exclusive_user),
            exclusive_domain: draft
                .exclusive_domain
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or(previous.exclusive_domain),
            owner_sid: previous.owner_sid.or_else(|| current_user_sid().ok()),
            direct_mode: draft.direct_mode.unwrap_or(previous.direct_mode),
            config_schema_version: previous.config_schema_version,
        };

        let (_, state_dir) = self.active_paths();
        write_json_atomic(&state_dir.join(SERVER_CONFIG_FILE), &next)?;
        let _ = self.reconcile_direct_host(&next);

        self.snapshot()
    }

    pub(crate) fn generate_pairing_code(&self) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正忙。")?;
        let config = self.load_config();
        let trust = self.open_trust(&config.effective_server_name())?;
        let issued = trust
            .issue_pairing_code(Duration::from_secs(300))
            .map_err(|e| format!("生成配对码失败：{e}"))?;
        {
            let mut cached = self
                .cached_pairing
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *cached = Some(CachedPairing {
                code: issued.code,
                expires_at_ms: issued.expires_at_ms,
            });
        }
        self.snapshot()
    }

    pub(crate) fn clear_pairing_code(&self) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正忙。")?;
        let config = self.load_config();
        let trust = self.open_trust(&config.effective_server_name())?;
        trust.clear_pairing_code().map_err(|e| e.to_string())?;
        *self
            .cached_pairing
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.snapshot()
    }

    pub(crate) fn revoke_client(&self, client_id: &str) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正忙。")?;
        let config = self.load_config();
        let trust = self.open_trust(&config.effective_server_name())?;
        trust
            .revoke_client(client_id)
            .map_err(|e| format!("吊销设备失败：{e}"))?;
        self.snapshot()
    }

    pub(crate) fn disconnect_clients(&self) -> Result<LocalServerSnapshot, String> {
        let (_, state_dir) = self.active_paths();
        let _ = fs::write(state_dir.join(DISCONNECT_CLIENTS_SIGNAL), b"disconnect");
        self.snapshot()
    }

    pub(crate) fn send_service_action(&self, action: &str) -> Result<LocalServerSnapshot, String> {
        let (_, state_dir) = self.active_paths();
        let cmd = serde_json::json!({
            "id": unix_now_ms(),
            "action": action,
        });
        write_json_atomic(&state_dir.join(SERVICE_COMMAND_FILE), &cmd)?;
        self.snapshot()
    }

    pub(crate) async fn setup_service(
        &self,
        draft: SetupServiceDraft,
    ) -> Result<LocalServerSnapshot, String> {
        let host_bin =
            find_host_binary().ok_or("未找到 anyremote-windows-host.exe，无法安装系统服务。")?;
        let owner_sid = current_user_sid()?;

        // Always bind the exclusive session to the live Windows session account.
        let mut cfg = self.load_config();
        if let Some((session_user, session_domain)) = current_session_account() {
            cfg.exclusive_user = Some(session_user);
            cfg.exclusive_domain = Some(session_domain);
        } else {
            if let Some(u) = draft.exclusive_user.filter(|s| !s.trim().is_empty()) {
                cfg.exclusive_user = Some(u.trim().to_owned());
            }
            if let Some(d) = draft.exclusive_domain.filter(|s| !s.trim().is_empty()) {
                cfg.exclusive_domain = Some(d.trim().to_owned());
            }
        }

        // Verify password against Windows LogonUserW + current session identity
        // BEFORE stopping the active direct host or prompting UAC.
        let verified_password = if let Some(password) = draft.password.filter(|s| !s.is_empty()) {
            let check_user = cfg.exclusive_user.clone();
            let check_domain = cfg.exclusive_domain.clone();
            let check_password = password.clone();
            let verified = tokio::task::spawn_blocking(move || {
                verify_exclusive_credential_blocking(
                    check_user.as_deref(),
                    check_domain.as_deref(),
                    &check_password,
                )
            })
            .await
            .map_err(|e| format!("等待 Windows 凭据验证失败：{e}"))??;
            cfg.exclusive_user = Some(verified.user);
            cfg.exclusive_domain = Some(verified.domain);
            Some(password)
        } else {
            None
        };

        cfg.owner_sid = Some(owner_sid.clone());
        if draft.auto_enable {
            cfg.enabled = true;
        }
        let (_, current_state_dir) = self.active_paths();
        let _ = self.open_trust(&cfg.effective_server_name())?;
        write_json_atomic(&current_state_dir.join(SERVER_CONFIG_FILE), &cfg)?;

        let cred_temp_path = if let Some(password) = verified_password {
            let encrypted = dpapi_encrypt_machine_password(&password)?;
            fs::create_dir_all(&self.user_root).map_err(|e| e.to_string())?;
            let path = self
                .user_root
                .join(format!(".cred-setup-{}.dpapi", unix_now_ms()));
            fs::write(&path, &encrypted).map_err(|e| format!("无法暂存加密凭据：{e}"))?;
            Some(path)
        } else {
            None
        };

        let source_bin_dir = host_bin.parent().map(Path::to_path_buf);
        let seed_dir = self.user_root.clone();
        fs::create_dir_all(&seed_dir).map_err(|e| e.to_string())?;
        let error_file = seed_dir.join(format!(".setup-error-{}.txt", unix_now_ms()));
        let error_for_cleanup = error_file.clone();
        let enable_rds = draft.enable_rds;
        let cred_for_cleanup = cred_temp_path.clone();

        let outcome = tokio::task::spawn_blocking(move || {
            let mut args = format!(
                "--setup-service --config-root \"{SERVICE_ROOT}\" --owner-sid \"{owner_sid}\" --seed-state-dir \"{}\" --error-file \"{}\"",
                seed_dir.display(),
                error_file.display()
            );
            if let Some(bin_dir) = source_bin_dir {
                args.push_str(&format!(" --source-bin-dir \"{}\"", bin_dir.display()));
            }
            if let Some(cred) = cred_temp_path {
                args.push_str(&format!(" --dpapi-credential-file \"{}\"", cred.display()));
            }
            if enable_rds {
                args.push_str(" --enable-rds");
            }
            run_elevated_and_wait(&host_bin, &args, Some(&error_file))
        })
        .await
        .map_err(|e| format!("等待系统服务安装失败：{e}"))?;

        let _ = fs::remove_file(error_for_cleanup);
        if let Some(cred) = cred_for_cleanup {
            let _ = fs::remove_file(cred);
        }
        outcome?;
        std::thread::sleep(Duration::from_millis(250));
        self.snapshot()
    }

    pub(crate) async fn reset_service(&self) -> Result<LocalServerSnapshot, String> {
        let host_bin =
            find_host_binary().ok_or("未找到 anyremote-windows-host.exe，无法重置系统服务。")?;
        let seed_dir = self.user_root.clone();
        fs::create_dir_all(&seed_dir).map_err(|e| e.to_string())?;
        let error_file = seed_dir.join(format!(".reset-error-{}.txt", unix_now_ms()));
        let error_for_cleanup = error_file.clone();

        let outcome = tokio::task::spawn_blocking(move || {
            let args = format!(
                "--reset-service --config-root \"{SERVICE_ROOT}\" --error-file \"{}\"",
                error_file.display()
            );
            run_elevated_and_wait(&host_bin, &args, Some(&error_file))
        })
        .await
        .map_err(|e| format!("等待重置系统服务失败：{e}"))?;

        let _ = fs::remove_file(error_for_cleanup);
        outcome?;
        std::thread::sleep(Duration::from_millis(250));
        self.snapshot()
    }
}

#[tauri::command]
pub(crate) async fn get_local_server_snapshot(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.snapshot()
}

#[tauri::command]
pub(crate) async fn save_local_server_config(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    draft: ServerConfigDraft,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.save_config(draft)
}

#[tauri::command]
pub(crate) async fn generate_local_pairing_code(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.generate_pairing_code()
}

#[tauri::command]
pub(crate) async fn clear_local_pairing_code(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.clear_pairing_code()
}

#[tauri::command]
pub(crate) async fn export_local_pairing_bundle(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    device_name: String,
) -> Result<Option<PathBuf>, String> {
    authorize(&view, None)?;
    let config = server.load_config();
    let effective_name = config.effective_server_name();
    let safe_file: String = effective_name
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let default_name = format!(
        "{}.anyremote.json",
        if safe_file.trim().is_empty() {
            "remote"
        } else {
            safe_file.trim()
        }
    );
    let Some(destination) = save_pairing_bundle_file(view, default_name).await? else {
        return Ok(None);
    };
    let trust = server.open_trust(&effective_name)?;
    let addresses = candidate_endpoints(config.effective_listen_address());
    let (_, bundle) = trust
        .issue_pairing_bundle(&device_name, addresses)
        .map_err(|e| format!("生成配对包失败：{e}"))?;
    bundle
        .save_atomic(&destination)
        .map_err(|e| format!("保存配对包失败：{e}"))?;
    Ok(Some(destination))
}

#[tauri::command]
pub(crate) async fn revoke_local_authorized_client(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    client_id: String,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.revoke_client(&client_id)
}

#[tauri::command]
pub(crate) async fn disconnect_local_server_clients(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.disconnect_clients()
}

#[tauri::command]
pub(crate) async fn control_local_server_session(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    action: String,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    if !matches!(action.as_str(), "returnControl" | "restart") {
        return Err("不支持的会话操作。".into());
    }
    server.send_service_action(&action)
}

#[tauri::command]
pub(crate) async fn setup_local_server_service(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    draft: SetupServiceDraft,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    let snapshot = server.setup_service(draft).await?;
    server.restart_watcher(view.app_handle());
    Ok(snapshot)
}

#[tauri::command]
pub(crate) async fn reset_local_server_service(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    let snapshot = server.reset_service().await?;
    server.restart_watcher(view.app_handle());
    Ok(snapshot)
}

pub(crate) fn has_active_client(app: &AppHandle) -> bool {
    app.try_state::<LocalServer>()
        .and_then(|server| server.snapshot().ok())
        .is_some_and(|snapshot| snapshot.active_client_count > 0 || snapshot.status == "connected")
}

pub(crate) fn disconnect_from_tray(app: &AppHandle) {
    if let Some(server) = app.try_state::<LocalServer>()
        && let Ok(snapshot) = server.snapshot()
        && (snapshot.active_client_count > 0 || snapshot.status == "connected")
    {
        let _ = server.disconnect_clients();
        let _ = server.send_service_action("returnControl");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn user_state_pairing_and_revocation_round_trip() {
        let temp = TempDir::new().expect("tempdir");
        let server = LocalServer {
            user_root: temp.path().join("server"),
            cached_pairing: Mutex::new(None),
            watcher: Mutex::new(None),
            direct_host: Mutex::new(None),
            direct_host_error: Mutex::new(None),
            op_lock: Mutex::new(()),
        };
        let (_, state_dir) = (
            server.user_root.join("server.json"),
            server.user_root.clone(),
        );
        fs::create_dir_all(&state_dir).expect("state dir");
        let id = Identity::generate_server().expect("server identity");
        id.save_atomic(&server.user_root.join("server.json"))
            .expect("save identity");
        let trust =
            ServerTrust::open_directory(id, "LAB-HOST".to_owned(), state_dir).expect("trust");
        let issued = trust
            .issue_pairing_code(Duration::from_secs(300))
            .expect("issue code");
        assert_eq!(issued.code.len(), 14);
        assert!(trust.active_pairing_expiry_ms().is_some());

        let (client, bundle) = trust
            .issue_pairing_bundle("Laptop", vec!["192.168.1.9:24946".to_owned()])
            .expect("issue bundle");
        assert_eq!(bundle.name, "LAB-HOST");
        assert_eq!(trust.list_clients().expect("list").len(), 1);

        assert!(trust.revoke_client(&client.id).expect("revoke"));
        assert!(trust.list_clients().expect("list after revoke").is_empty());
        drop(server);
    }

    #[test]
    fn resolve_session_account_normalizes_dot_domain_and_rejects_mismatch() {
        let session = ("alice".to_owned(), "WORK-PC".to_owned());
        assert_eq!(
            resolve_and_check_session_account(Some("alice"), Some("."), Some(&session)),
            Ok(("alice".to_owned(), "WORK-PC".to_owned()))
        );
        assert_eq!(
            resolve_and_check_session_account(None, None, Some(&session)),
            Ok(("alice".to_owned(), "WORK-PC".to_owned()))
        );
        let wrong_user =
            resolve_and_check_session_account(Some("other"), Some("WORK-PC"), Some(&session))
                .expect_err("wrong user must be rejected");
        assert!(wrong_user.contains("WORK-PC\\alice"));
        let wrong_domain =
            resolve_and_check_session_account(Some("alice"), Some("OTHER-PC"), Some(&session))
                .expect_err("wrong domain must be rejected");
        assert!(wrong_domain.contains("WORK-PC\\alice"));
    }

    #[test]
    fn bundled_host_lookup_finds_clean_install_host_subfolder_without_workspace() {
        let temp = tempfile::tempdir().expect("tempdir");
        let install_dir = temp.path().join("AnyRemote");
        let host_dir = install_dir.join("host");
        fs::create_dir_all(&host_dir).expect("host dir");
        let desktop_exe = install_dir.join("anyremote-desktop.exe");
        let host_exe = host_dir.join("anyremote-windows-host.exe");
        fs::write(&desktop_exe, b"desktop").expect("desktop");
        fs::write(&host_exe, b"host").expect("host");

        assert_eq!(
            find_bundled_host_binary_from(Some(&desktop_exe), None),
            Some(host_exe)
        );
    }

    #[test]
    fn bundled_host_lookup_prefers_fresh_workspace_build_over_stale_target_host_copy() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("Cargo.toml"), "[workspace]\n").expect("workspace cargo");
        let desktop_dir = temp
            .path()
            .join("apps")
            .join("desktop")
            .join("src-tauri")
            .join("target")
            .join("release");
        let stale_host_dir = desktop_dir.join("host");
        let fresh_host_dir = temp.path().join("target").join("release");
        fs::create_dir_all(&stale_host_dir).expect("stale dir");
        fs::create_dir_all(&fresh_host_dir).expect("fresh dir");

        let desktop_exe = desktop_dir.join("anyremote-desktop.exe");
        let stale_host = stale_host_dir.join("anyremote-windows-host.exe");
        let fresh_host = fresh_host_dir.join("anyremote-windows-host.exe");
        fs::write(&desktop_exe, b"desktop").expect("desktop");
        fs::write(&stale_host, b"old-host").expect("stale host");
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&fresh_host, b"new-host").expect("fresh host");

        assert_eq!(
            find_bundled_host_binary_from(Some(&desktop_exe), None),
            Some(fresh_host)
        );
    }

    #[test]
    fn evaluate_service_update_detects_binary_config_tip_and_protocol_drift() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bundled = temp.path().join("bundled");
        let base = temp.path().join("ProgramData").join("AnyRemote");
        let installed_bin = base.join("Server").join("protected").join("bin");
        let tip_dir = base.join("text-service");
        fs::create_dir_all(&bundled).expect("bundled");
        fs::create_dir_all(&installed_bin).expect("installed_bin");
        fs::create_dir_all(&tip_dir).expect("tip_dir");

        for name in HOST_BUNDLE_BINARIES {
            fs::write(bundled.join(name), format!("v2-{name}")).expect("write bundled");
            fs::write(installed_bin.join(name), format!("v2-{name}")).expect("write installed");
        }
        let registered_tip = tip_dir.join("anyremote_windows_text_tip.dll");
        fs::write(&registered_tip, "v2-anyremote_windows_text_tip.dll").expect("write tip");
        let bundled_host = bundled.join("anyremote-windows-host.exe");

        // Up-to-date installation reports zero updates.
        let (needed, reasons) = evaluate_service_update(
            true,
            Some(&bundled_host),
            &installed_bin,
            &base,
            Some(&registered_tip),
            CURRENT_CONFIG_SCHEMA_VERSION,
            Some(anyremote_session::PROTOCOL_VERSION),
        );
        assert!(!needed, "expected clean up-to-date state: {reasons:?}");

        // Outdated host binary triggers "binaries".
        fs::write(installed_bin.join("anyremote-windows-host.exe"), "v1-old").expect("old bin");
        let (needed, reasons) = evaluate_service_update(
            true,
            Some(&bundled_host),
            &installed_bin,
            &base,
            Some(&registered_tip),
            CURRENT_CONFIG_SCHEMA_VERSION,
            Some(anyremote_session::PROTOCOL_VERSION),
        );
        assert!(needed);
        assert_eq!(reasons, vec!["binaries"]);

        // Matching binaries, but outdated schema + missing TIP + protocol mismatch reports all three.
        fs::write(
            installed_bin.join("anyremote-windows-host.exe"),
            "v2-anyremote-windows-host.exe",
        )
        .expect("restore bin");
        let (needed, reasons) = evaluate_service_update(
            true,
            Some(&bundled_host),
            &installed_bin,
            &base,
            None,
            1,
            Some(anyremote_session::PROTOCOL_VERSION + 1),
        );
        assert!(needed);
        assert!(reasons.contains(&"textService".to_owned()));
        assert!(reasons.contains(&"protocol".to_owned()));
        assert!(reasons.contains(&"config".to_owned()));
    }

    #[test]
    fn format_logon_error_covers_common_windows_auth_failures() {
        assert!(format_logon_error(1326, "bad").contains("Windows Hello PIN"));
        assert!(format_logon_error(1327, "restricted").contains("策略限制"));
        assert!(format_logon_error(1909, "locked").contains("锁定"));
        assert!(format_logon_error(9999, "boom").contains("9999"));
    }

    #[test]
    fn verify_exclusive_credential_rejects_empty_and_overlong_password() {
        assert!(verify_exclusive_credential_blocking(Some("u"), Some("d"), "").is_err());
        let long = "a".repeat(255);
        assert!(verify_exclusive_credential_blocking(Some("u"), Some("d"), &long).is_err());
    }

    #[test]
    fn write_json_atomic_retries_transient_access_denied_and_overwrites_cleanly() {
        let mut attempts = 0u32;
        rename_with_retry(|| {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from_raw_os_error(5))
            } else {
                Ok(())
            }
        })
        .expect("transient ERROR_ACCESS_DENIED should retry and succeed");
        assert_eq!(attempts, 3);

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("server-config.json");
        write_json_atomic(&path, &serde_json::json!({ "v": 1 })).expect("first write");
        write_json_atomic(&path, &serde_json::json!({ "v": 2 })).expect("overwrite");
        let parsed: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
        assert_eq!(parsed["v"], 2);
    }

    #[test]
    fn choose_newest_existing_binary_prefers_newer_workspace_build_over_stale_sibling() {
        let temp = tempfile::tempdir().expect("tempdir");
        let stale = temp.path().join("sibling-host.exe");
        let fresh = temp.path().join("workspace-host.exe");
        fs::write(&stale, b"old").expect("write stale");
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&fresh, b"new").expect("write fresh");

        assert_eq!(
            choose_newest_existing_binary(vec![stale.clone(), fresh.clone()]),
            Some(fresh.clone())
        );
        // When only the packaged sibling exists, it is returned.
        assert_eq!(
            choose_newest_existing_binary(vec![stale.clone(), temp.path().join("missing.exe")]),
            Some(stale)
        );
    }

    #[test]
    fn empty_server_name_and_listen_address_resolve_to_defaults_and_validate() {
        let cfg = ServerConfig::default();
        assert!(cfg.server_name.is_empty());
        assert!(cfg.listen_address.is_empty());
        assert_eq!(
            cfg.effective_server_name(),
            ServerConfig::default_server_name()
        );
        assert_eq!(cfg.effective_listen_address(), DEFAULT_LISTEN_ADDRESS);

        let endpoints = candidate_endpoints(cfg.effective_listen_address());
        assert!(
            endpoints.iter().all(|addr| addr.ends_with(":24946")),
            "default empty listen address must resolve to port 24946: {endpoints:?}"
        );

        assert_eq!(
            normalize_endpoint_fields("", ""),
            Ok((String::new(), String::new()))
        );
        assert_eq!(
            normalize_endpoint_fields("   ", "  "),
            Ok((String::new(), String::new()))
        );
        assert_eq!(
            normalize_endpoint_fields(" Studio PC ", " 127.0.0.1:24946 "),
            Ok(("Studio PC".to_owned(), "127.0.0.1:24946".to_owned()))
        );
        assert!(normalize_endpoint_fields("bad\nname", "").is_err());
        assert!(normalize_endpoint_fields("", "not-a-socket").is_err());
        assert!(normalize_endpoint_fields("", "0.0.0.0:0").is_err());
    }
}
