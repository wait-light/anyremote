//! The launcher owns profile management. Serialize changes to the saved settings
//! and the live host registry so a concurrent connect cannot use an old address.
use crate::{
    host::{Host, authorize},
    profiles::{
        InspectedCredential, PairProfileDraft, Profile, ProfileDraft, ProfileStore,
        apply_bundle_defaults, choose_paired_profile_name, format_pairing_error,
        inspect_credential_file, parse_pairing_target, resolve_remote_display_id,
        resolve_remote_window_id,
    },
    remote::RemoteConfig,
};
use anyremote_session::pair_online;
use std::{path::PathBuf, sync::Mutex};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use uuid::Uuid;

pub(crate) struct Profiles {
    store: ProfileStore,
    changes: Mutex<()>,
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
    apply_bundle_defaults(&mut draft, |identity| {
        profiles.store_managed_identity(identity)
    })?;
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
    let target = parse_pairing_target(&draft)?;

    let paired = pair_online(
        target.address,
        &target.code,
        target.expected_fingerprint.as_deref(),
        &local_client_device_name(),
    )
    .await
    .map_err(format_pairing_error)?;

    let _change = profiles.changing()?;
    let identity_path = profiles.store_managed_identity(&paired.identity)?;
    let chosen_name = choose_paired_profile_name(
        &draft.name,
        target.uri_name,
        paired.server_name,
        target.address,
    );
    let profile = profiles.store.save(
        None,
        ProfileDraft {
            name: chosen_name,
            address: target.address.to_string(),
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
    inspect_credential_file(path)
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
            let display_id = resolve_remote_display_id(&snapshot, &id, target_id)?;
            crate::host::select_remote_display(view, host, display_id, true).await?;
            Ok(())
        }
        "window" => {
            let window_id = resolve_remote_window_id(&snapshot, &id, target_id)?;
            let app = view.app_handle().clone();
            crate::host::open_mapped_window(app, view, host, window_id).await?;
            Ok(())
        }
        other => Err(format!("不支持的视图模式 '{other}'。")),
    }
}
