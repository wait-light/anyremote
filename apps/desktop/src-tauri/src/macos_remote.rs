//! macOS Tauri bridge managing real `MacEmbeddedClient` sessions, saved
//! connection profiles, and online pairing (`anyremote_session::pair_online`).

#![cfg(target_os = "macos")]

use crate::profiles::{Profile, ProfileDraft, ProfileStore};
use anyremote_client_macos::{
    MacClientConfig, MacEmbeddedClient, MacEmbeddedDirectory, MacEmbeddedEvent, ModifierPolicy,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Emitter};

struct ManagedSession {
    profile: Profile,
    client: MacEmbeddedClient,
    last_error: Option<String>,
}

/// Tauri-managed registry of macOS remote profiles and live `MacEmbeddedClient` runtimes.
pub(crate) struct MacRemotes {
    store: ProfileStore,
    config_dir: PathBuf,
    sessions: Arc<Mutex<HashMap<String, ManagedSession>>>,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MacProfileStatus {
    pub id: String,
    pub name: String,
    pub address: String,
    pub connected: bool,
    pub remote_allowed: bool,
    pub window_count: usize,
    pub display_count: usize,
    pub last_error: Option<String>,
}

impl MacRemotes {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            store: ProfileStore::new(config_dir.clone()),
            config_dir,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Loads saved profiles on startup and auto-connects enabled remotes.
    pub(crate) fn initialize(&self, app: &AppHandle) {
        let profiles = match self.store.list() {
            Ok(list) => list,
            Err(err) => {
                diagnostic!("macOS failed to load remote profiles: {err}");
                return;
            }
        };
        for profile in profiles {
            if let Err(err) = self.install_profile(app, profile.clone(), profile.auto_connect) {
                diagnostic!(
                    "macOS failed to initialize remote profile {}: {err}",
                    profile.name
                );
            }
        }
    }

    fn install_profile(
        &self,
        app: &AppHandle,
        profile: Profile,
        connect_now: bool,
    ) -> Result<(), String> {
        let address = profile.address;
        let config = MacClientConfig {
            address,
            identity_path: profile.identity_path.clone(),
            device_name: Some("macOS".into()),
            modifier_policy: ModifierPolicy::SwapCommandAndControl,
        };
        let app_handle = app.clone();
        let profile_id = profile.id.clone();
        let sessions_ref = self.sessions.clone();
        let client = MacEmbeddedClient::spawn(config, move |event| match event {
            MacEmbeddedEvent::Directory(dir) => {
                let _ = app_handle.emit(
                    "anyremote://macos-directory",
                    serde_json::json!({
                        "profileId": profile_id,
                        "connected": dir.connected,
                        "remoteAllowed": dir.remote_allowed,
                        "windows": dir.windows.len(),
                        "displays": dir.displays.len(),
                    }),
                );
            }
            MacEmbeddedEvent::DecodedFrame(_) => {}
            MacEmbeddedEvent::Disconnected(reason) => {
                if let Some(entry) = sessions_ref
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&profile_id)
                {
                    entry.last_error = Some(reason.clone());
                }
                let _ = app_handle.emit(
                    "anyremote://macos-disconnected",
                    serde_json::json!({
                        "profileId": profile_id,
                        "reason": reason,
                    }),
                );
            }
        })
        .map_err(|e| format!("{e:#}"))?;

        if connect_now {
            client.connect().map_err(|e| format!("{e:#}"))?;
        }
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                profile.id.clone(),
                ManagedSession {
                    profile,
                    client,
                    last_error: None,
                },
            );
        Ok(())
    }

    pub(crate) fn status_list(&self) -> Vec<MacProfileStatus> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .map(|entry| {
                let snap: MacEmbeddedDirectory = entry.client.snapshot();
                MacProfileStatus {
                    id: entry.profile.id.clone(),
                    name: entry.profile.name.clone(),
                    address: entry.profile.address.to_string(),
                    connected: snap.connected,
                    remote_allowed: snap.remote_allowed,
                    window_count: snap.windows.len(),
                    display_count: snap.displays.len(),
                    last_error: entry.last_error.clone(),
                }
            })
            .collect()
    }

    pub(crate) fn shutdown(&self) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        for (_, session) in guard.drain() {
            let _ = session.client.disconnect();
            drop(session.client);
        }
    }
}

#[tauri::command]
pub(crate) fn list_remote_profiles(
    remotes: tauri::State<'_, MacRemotes>,
) -> Result<Vec<MacProfileStatus>, String> {
    Ok(remotes.status_list())
}

#[tauri::command]
pub(crate) fn save_remote_profile(
    app: AppHandle,
    remotes: tauri::State<'_, MacRemotes>,
    id: Option<String>,
    draft: ProfileDraft,
) -> Result<Profile, String> {
    let saved = remotes
        .store
        .save(id.as_deref(), draft, |_| Ok(()))
        .map_err(|e| e.to_string())?;
    remotes.install_profile(&app, saved.clone(), saved.auto_connect)?;
    Ok(saved)
}

#[tauri::command]
pub(crate) fn remove_remote_profile(
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
) -> Result<(), String> {
    remotes.store.remove(&id).map_err(|e| e.to_string())?;
    if let Some(session) = remotes
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
    {
        let _ = session.client.disconnect();
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn connect_remote_profile(
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
) -> Result<(), String> {
    let guard = remotes.sessions.lock().unwrap_or_else(|e| e.into_inner());
    let session = guard
        .get(&id)
        .ok_or_else(|| format!("unknown remote profile: {id}"))?;
    session.client.connect().map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub(crate) fn disconnect_remote_profile(
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
) -> Result<(), String> {
    let guard = remotes.sessions.lock().unwrap_or_else(|e| e.into_inner());
    let session = guard
        .get(&id)
        .ok_or_else(|| format!("unknown remote profile: {id}"))?;
    session.client.disconnect().map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub(crate) async fn pair_remote_profile(
    app: AppHandle,
    remotes: tauri::State<'_, MacRemotes>,
    name: String,
    address: String,
    code: String,
) -> Result<Profile, String> {
    let addr: SocketAddr = address
        .trim()
        .parse()
        .map_err(|e| format!("invalid address '{address}': {e}"))?;
    let paired = anyremote_session::pair_online(addr, &code, None, "macOS")
        .await
        .map_err(|e| format!("pairing failed: {e:#}"))?;

    let identities_dir = remotes.config_dir.join("identities");
    std::fs::create_dir_all(&identities_dir).map_err(|e| e.to_string())?;
    let file_path = identities_dir.join(format!("{}.anyremote.json", uuid::Uuid::new_v4()));
    let json = serde_json::to_string_pretty(&paired.identity).map_err(|e| e.to_string())?;
    std::fs::write(&file_path, json).map_err(|e| e.to_string())?;

    let draft = ProfileDraft {
        name: if name.trim().is_empty() {
            paired.server_name
        } else {
            name.trim().to_owned()
        },
        address: addr.to_string(),
        identity_path: file_path,
        auto_connect: true,
        allow_microphone: false,
        appearance: None,
    };
    let saved = remotes
        .store
        .save(None, draft, |_| Ok(()))
        .map_err(|e| e.to_string())?;
    remotes.install_profile(&app, saved.clone(), true)?;
    Ok(saved)
}
