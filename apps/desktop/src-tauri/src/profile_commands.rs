//! The launcher owns profile management. Serialize changes to the saved settings
//! and the live host registry so a concurrent connect cannot use an old address.
use crate::{
    host::{Host, authorize},
    profiles::{Profile, ProfileDraft, ProfileStore, RemoteAppearance},
    remote::RemoteConfig,
};
use anyremote_session::{ImportedCredential, pair_online, parse_pairing_uri};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf, sync::Mutex};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use uuid::Uuid;

pub(crate) struct Profiles {
    store: ProfileStore,
    changes: Mutex<()>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairProfileDraft {
    #[serde(default)]
    pub name: String,
    pub pairing_input: String,
    #[serde(default)]
    pub pairing_code: String,
    #[serde(default = "default_auto_connect")]
    pub auto_connect: bool,
    #[serde(default = "default_auto_connect")]
    pub allow_microphone: bool,
    #[serde(default)]
    pub appearance: Option<RemoteAppearance>,
}

fn default_auto_connect() -> bool {
    true
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectedCredential {
    pub path: PathBuf,
    pub is_bundle: bool,
    pub suggested_name: Option<String>,
    pub suggested_address: Option<String>,
}

fn config(profile: &Profile) -> RemoteConfig {
    RemoteConfig::profile(
        profile.id.clone(),
        profile.name.clone(),
        profile.address,
        profile.identity_path.clone(),
    )
    .with_appearance(profile.appearance.clone())
    .with_mapped_tray_icons(profile.mapped_tray_icons.clone())
    .with_allow_audio(profile.allow_audio)
    .with_allow_microphone(profile.allow_microphone)
}

fn local_client_device_name() -> String {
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
                    return name;
                }
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| anyremote_session::sanitize_device_name(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Windows 客户端".to_owned())
}

impl Profiles {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self {
            store: ProfileStore::new(directory),
            changes: Mutex::new(()),
        }
    }

    pub(crate) fn initialize(&self, app: &AppHandle) {
        let host = app.state::<Host>();
        match self.store.list() {
            Ok(profiles) => {
                for profile in profiles {
                    if let Err(error) =
                        host.install_remote(app, config(&profile), profile.auto_connect)
                    {
                        diagnostic!("Cannot initialize remote profile: {error}");
                    }
                }
            }
            Err(error) => diagnostic!("Cannot load remote profiles: {error}"),
        }
        match RemoteConfig::from_env() {
            Ok(Some(config)) => {
                if let Err(error) = host.install_remote(app, config, true) {
                    diagnostic!("Cannot initialize environment connection: {error}");
                }
            }
            Ok(None) => {}
            Err(error) => diagnostic!("Invalid environment connection: {error}"),
        }
    }

    pub(crate) fn set_mapped_tray_icons(
        &self,
        id: &str,
        icon_ids: Vec<String>,
    ) -> Result<(), String> {
        let _change = self.changing()?;
        let _ = self.store.set_mapped_tray_icons(id, icon_ids)?;
        Ok(())
    }

    pub(crate) fn set_allow_audio(&self, id: &str, allow: bool) -> Result<(), String> {
        let _change = self.changing()?;
        let _ = self.store.set_allow_audio(id, allow)?;
        Ok(())
    }

    pub(crate) fn set_allow_microphone(&self, id: &str, allow: bool) -> Result<(), String> {
        let _change = self.changing()?;
        let _ = self.store.set_allow_microphone(id, allow)?;
        Ok(())
    }

    fn changing(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        self.changes
            .lock()
            .map_err(|_| "远端配置暂时不可用。".into())
    }

    fn store_managed_identity(
        &self,
        identity: &anyremote_session::Identity,
    ) -> Result<PathBuf, String> {
        let dir = self.store.config_dir().join("identities");
        let file = dir.join(format!("{}.json", Uuid::new_v4()));
        identity
            .save_atomic(&file)
            .map_err(|error| format!("无法保存配对身份文件：{error}"))?;
        Ok(file)
    }
}

#[tauri::command]
pub(crate) async fn list_remote_profiles(
    view: WebviewWindow,
    profiles: State<'_, Profiles>,
) -> Result<Vec<Profile>, String> {
    authorize(&view, None)?;
    profiles.store.list()
}

#[tauri::command]
pub(crate) async fn save_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: Option<String>,
    mut draft: ProfileDraft,
) -> Result<Profile, String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    if let Ok(ImportedCredential::Bundle(bundle)) = ImportedCredential::load(&draft.identity_path) {
        if draft.name.trim().is_empty() {
            draft.name = bundle.name;
        }
        if draft.address.trim().is_empty()
            && let Some(first_addr) = bundle.addresses.first()
        {
            draft.address = first_addr.clone();
        }
        draft.identity_path = profiles.store_managed_identity(&bundle.identity)?;
    }
    let profile = profiles.store.save(id.as_deref(), draft, |profile| {
        host.check_remote_update(&config(profile))
    })?;
    host.install_remote(view.app_handle(), config(&profile), false)?;
    Ok(profile)
}

#[tauri::command]
pub(crate) async fn pair_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    draft: PairProfileDraft,
) -> Result<Profile, String> {
    authorize(&view, None)?;
    let input = draft.pairing_input.trim();
    let (address, expected_fp, code, uri_name) = if input
        .to_ascii_lowercase()
        .starts_with("anyremote://pair?")
    {
        let parsed = parse_pairing_uri(input).map_err(|e| e.to_string())?;
        (
            parsed.address,
            parsed.server_fingerprint,
            parsed.code,
            parsed.name,
        )
    } else {
        let address: SocketAddr = input
            .parse()
            .ok()
            .filter(|addr: &SocketAddr| addr.port() != 0)
            .ok_or("请输入有效的连接地址（例如 192.168.1.10:24946）或粘贴 anyremote://pair?... 配对链接。")?;
        let code = if !draft.pairing_code.trim().is_empty() {
            draft.pairing_code.trim().to_owned()
        } else {
            return Err("请输入被控端显示的 12 位一次性配对码。".into());
        };
        (address, None, code, None)
    };

    let paired = pair_online(
        address,
        &code,
        expected_fp.as_deref(),
        &local_client_device_name(),
    )
    .await
    .map_err(|error| {
        let detail = format!("{error:#}");
        let lower = detail.to_ascii_lowercase();
        if lower.contains("protocol version mismatch")
            || lower.contains("no application protocol")
            || lower.contains("peer doesn't support any known protocol")
            || lower.contains("error 120")
        {
            "与宿主机配对协议版本不兼容，请将客户端与宿主机升级到一致版本后重试。".to_owned()
        } else {
            detail
        }
    })?;

    let _change = profiles.changing()?;
    let identity_path = profiles.store_managed_identity(&paired.identity)?;
    let chosen_name = if !draft.name.trim().is_empty() {
        draft.name.trim().to_owned()
    } else if let Some(name) = uri_name.filter(|s| !s.trim().is_empty()) {
        name
    } else if !paired.server_name.trim().is_empty() {
        paired.server_name
    } else {
        address.to_string()
    };
    let profile = profiles.store.save(
        None,
        ProfileDraft {
            name: chosen_name,
            address: address.to_string(),
            identity_path,
            auto_connect: draft.auto_connect,
            allow_microphone: draft.allow_microphone,
            appearance: draft.appearance,
        },
        |profile| host.check_remote_update(&config(profile)),
    )?;
    host.install_remote(view.app_handle(), config(&profile), false)?;
    Ok(profile)
}

#[tauri::command]
pub(crate) async fn inspect_remote_identity(
    view: WebviewWindow,
    path: PathBuf,
) -> Result<InspectedCredential, String> {
    authorize(&view, None)?;
    match ImportedCredential::load(&path) {
        Ok(ImportedCredential::Bundle(bundle)) => Ok(InspectedCredential {
            path,
            is_bundle: true,
            suggested_name: Some(bundle.name),
            suggested_address: bundle.addresses.into_iter().next(),
        }),
        Ok(ImportedCredential::Identity(_)) => Ok(InspectedCredential {
            path,
            is_bundle: false,
            suggested_name: None,
            suggested_address: None,
        }),
        Err(error) => Err(format!("无法读取该文件：{error}")),
    }
}

#[tauri::command]
pub(crate) async fn remove_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    profiles.store.remove(&id)?;
    host.remove_remote(view.app_handle(), &id)
}

#[tauri::command]
pub(crate) async fn connect_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    host.connect_remote(view.app_handle(), &id)
}

#[tauri::command]
pub(crate) async fn disconnect_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    host.disconnect_remote(view.app_handle(), &id)
}

#[tauri::command]
pub(crate) async fn pick_remote_identity(view: WebviewWindow) -> Result<Option<PathBuf>, String> {
    authorize(&view, None)?;
    crate::profiles::pick_identity_file(view).await
}

#[tauri::command]
pub(crate) async fn switch_remote_view_mode(
    view: WebviewWindow,
    host: State<'_, Host>,
    id: String,
    mode: String,
    target_id: Option<u64>,
) -> Result<(), String> {
    authorize(&view, None)?;
    let snapshot = host.snapshot()?;
    match mode.as_str() {
        "desktop" => {
            let display_id = if let Some(raw) = target_id {
                format!("{id}:disp:{raw}")
            } else {
                snapshot
                    .displays
                    .iter()
                    .filter(|d| d.backend_id == id)
                    .find(|d| d.primary)
                    .or_else(|| snapshot.displays.iter().find(|d| d.backend_id == id))
                    .map(|d| d.id.clone())
                    .ok_or_else(|| "当前远端没有可用的显示器。".to_owned())?
            };
            crate::host::select_remote_display(view, host, display_id, true).await?;
            Ok(())
        }
        "window" => {
            let window_id = if let Some(raw) = target_id {
                format!("{id}:win:{raw}")
            } else {
                let prefix = format!("{id}:");
                snapshot
                    .windows
                    .iter()
                    .find(|w| w.id.starts_with(&prefix))
                    .map(|w| w.id.clone())
                    .ok_or_else(|| "当前远端没有可见窗口。".to_owned())?
            };
            let app = view.app_handle().clone();
            crate::host::open_mapped_window(app, view, host, window_id).await?;
            Ok(())
        }
        other => Err(format!("不支持的视图模式 '{other}'。")),
    }
}
