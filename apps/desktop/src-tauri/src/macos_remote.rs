//! macOS Tauri bridge managing real `MacEmbeddedClient` sessions, saved
//! connection profiles, live `Host::directory` synchronization, online pairing
//! (`anyremote_session::pair_online`), and main-thread AppKit + Metal presentation.

#![cfg(target_os = "macos")]

use crate::{
    host::Host,
    model::{Application, Backend, Capabilities, RemoteDisplay, RemoteWindow, TrayCatalogState},
    profiles::{Profile, ProfileDraft, ProfileStore},
};
use anyremote_client_core::platform::{
    GraphicsPipeline, MappedWindowHost, PresentTarget, SurfaceKind, SurfaceRectPx, SurfaceSpec,
    VideoPresenter, VirtualRectPx,
};
use anyremote_client_macos::{
    MacClientConfig, MacDecodedFrame, MacEmbeddedClient, MacEmbeddedDirectory, MacEmbeddedEvent,
    MacGraphicsPipeline, MacSurfaceId, MacVideoPresenter, MacWindowHost, ModifierPolicy,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Emitter, Manager};

struct ManagedSession {
    profile: Profile,
    client: Arc<MacEmbeddedClient>,
    last_error: Option<String>,
}

struct MainThreadViewer {
    host: MacWindowHost,
    presenter: MacVideoPresenter,
    surfaces: HashMap<(String, u64), MacSurfaceId>,
}

thread_local! {
    static MAIN_VIEWER: RefCell<Option<MainThreadViewer>> = const { RefCell::new(None) };
}

fn present_on_main_thread(
    profile_id: String,
    decoded: MacDecodedFrame,
    client: Arc<MacEmbeddedClient>,
) {
    MAIN_VIEWER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let pipeline = MacGraphicsPipeline;
            let Ok(ctx) = pipeline.create_context() else {
                return;
            };
            let Some(renderer) = ctx.metal_renderer().cloned() else {
                return;
            };
            let Ok(presenter) = pipeline.create_presenter(&ctx) else {
                return;
            };
            *slot = Some(MainThreadViewer {
                host: MacWindowHost::with_native_appkit(renderer),
                presenter,
                surfaces: HashMap::new(),
            });
        }
        let Some(viewer) = slot.as_mut() else {
            return;
        };

        let key = (profile_id, decoded.header.attachment);
        let surface_id = if let Some(&id) = viewer.surfaces.get(&key) {
            id
        } else {
            let [w, h] = decoded.header.size;
            let spec = SurfaceSpec {
                title: "AnyRemote".into(),
                kind: SurfaceKind::Independent,
                alpha_composed: decoded.frame.has_alpha,
                no_activate: false,
                initial_bounds: Some(VirtualRectPx::new(120, 120, 120 + w as i32, 120 + h as i32)),
                frame_caps: None,
            };
            let Ok(id) = viewer.host.create_surface(&spec) else {
                return;
            };
            if let Some(layer) = viewer.host.surface_metal_layer(id) {
                viewer.presenter.attach_metal_layer(id, layer);
            }
            viewer.surfaces.insert(key, id);
            id
        };

        let [w, h] = decoded.header.size;
        let targets = [PresentTarget {
            surface: surface_id,
            crop: SurfaceRectPx::new(0, 0, w as i32, h as i32),
            alpha_composed: decoded.frame.has_alpha,
        }];
        let _ = viewer
            .presenter
            .present_batch(&decoded.header, &decoded.frame, &targets);

        // Drain native AppKit keyboard/pointer/scroll/IME events and forward them to QUIC.
        let mut events = Vec::new();
        viewer.host.event_queue().drain(&mut events);
        for ev in events {
            let _ = client.send_view_event(ev);
        }
    });
}

fn close_profile_surfaces(profile_id: &str) {
    MAIN_VIEWER.with(|cell| {
        if let Some(viewer) = cell.borrow_mut().as_mut() {
            let stale: Vec<(String, u64)> = viewer
                .surfaces
                .keys()
                .filter(|(pid, _)| pid == profile_id)
                .cloned()
                .collect();
            for key in stale {
                if let Some(id) = viewer.surfaces.remove(&key) {
                    viewer.presenter.destroy_surface(id);
                    viewer.host.destroy_surface(id);
                }
            }
        }
    });
}

fn shutdown_main_thread_viewer() {
    MAIN_VIEWER.with(|cell| {
        if let Some(mut viewer) = cell.borrow_mut().take() {
            for (_, id) in viewer.surfaces.drain() {
                viewer.presenter.destroy_surface(id);
                viewer.host.destroy_surface(id);
            }
        }
    });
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
        Self::sync_host_directory(app, &self.sessions);
    }

    fn sync_host_directory(
        app: &AppHandle,
        sessions: &Arc<Mutex<HashMap<String, ManagedSession>>>,
    ) {
        let guard = sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut backends = Vec::new();
        let mut applications = Vec::new();
        let mut windows = Vec::new();
        let mut displays = Vec::new();

        for entry in guard.values() {
            let snap: MacEmbeddedDirectory = entry.client.snapshot();
            let backend_id = entry.profile.id.clone();
            backends.push(Backend {
                id: backend_id.clone(),
                name: entry.profile.name.clone(),
                hostname: entry.profile.address.to_string(),
                description: entry.last_error.clone().unwrap_or_default(),
                status: if snap.connected {
                    "online".into()
                } else {
                    "offline".into()
                },
                latency_ms: None,
                appearance: entry.profile.appearance.to_view(),
                commands: Default::default(),
                tray_state: TrayCatalogState::Unsupported,
                exchange: None,
                microphone: None,
                session_audio: None,
                session_microphone: None,
                compatibility: None,
            });

            for app_info in &snap.apps {
                applications.push(Application {
                    id: format!("{backend_id}:app:{}", app_info.app_id),
                    backend_id: backend_id.clone(),
                    name: app_info.label.clone(),
                    kind: "app".into(),
                    icon_url: None,
                    capabilities: Capabilities {
                        media: false,
                        progress: false,
                    },
                });
            }

            for win in &snap.windows {
                windows.push(RemoteWindow {
                    id: format!("{backend_id}:win:{}", win.window_id),
                    application_id: format!("{backend_id}:app:{}", win.app_id),
                    title: win.title.clone(),
                    subtitle: win.app_name.clone().unwrap_or_default(),
                    opening: false,
                    progress: None,
                    thumbnail: None,
                    aspect_size: None,
                });
            }

            for disp in &snap.displays {
                let w = disp.bounds[2].saturating_sub(disp.bounds[0]).max(0) as u32;
                let h = disp.bounds[3].saturating_sub(disp.bounds[1]).max(0) as u32;
                displays.push(RemoteDisplay {
                    id: format!("{backend_id}:disp:{}", disp.display_id),
                    backend_id: backend_id.clone(),
                    name: disp.name.clone(),
                    width: w,
                    height: h,
                    primary: disp.primary,
                    mapped: snap.mapped_display == Some(disp.display_id),
                });
            }
        }
        drop(guard);

        if let Some(host) = app.try_state::<Host>() {
            let _ = host.update(app, |dir| {
                dir.mode = "remote".into();
                dir.backends = backends;
                dir.applications = applications;
                dir.windows = windows;
                dir.displays = displays;
                Ok(())
            });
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
        let client_slot: Arc<Mutex<Option<Arc<MacEmbeddedClient>>>> = Arc::new(Mutex::new(None));
        let client_slot_cb = client_slot.clone();

        let client = Arc::new(
            MacEmbeddedClient::spawn(config, move |event| match event {
                MacEmbeddedEvent::Directory(dir) => {
                    Self::sync_host_directory(&app_handle, &sessions_ref);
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
                MacEmbeddedEvent::DecodedFrame(decoded) => {
                    if let Some(client_arc) = client_slot_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    {
                        let pid = profile_id.clone();
                        let _ = app_handle.run_on_main_thread(move || {
                            present_on_main_thread(pid, *decoded, client_arc);
                        });
                    }
                }
                MacEmbeddedEvent::ClipboardOffer(_) => {}
                MacEmbeddedEvent::Disconnected(reason) => {
                    if let Some(entry) = sessions_ref
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&profile_id)
                    {
                        entry.last_error = Some(reason.clone());
                    }
                    Self::sync_host_directory(&app_handle, &sessions_ref);
                    let _ = app_handle.emit(
                        "anyremote://macos-disconnected",
                        serde_json::json!({
                            "profileId": profile_id,
                            "reason": reason,
                        }),
                    );
                }
            })
            .map_err(|e| format!("{e:#}"))?,
        );
        *client_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(client.clone());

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
        Self::sync_host_directory(app, &self.sessions);
        Ok(())
    }

    pub(crate) fn open_window_by_ui_id(&self, ui_window_id: &str) -> Result<(), String> {
        let (profile_id, raw_win) = ui_window_id
            .split_once(":win:")
            .ok_or_else(|| format!("invalid macOS remote window id: {ui_window_id}"))?;
        let window_id: u64 = raw_win
            .parse()
            .map_err(|_| format!("invalid window id number: {raw_win}"))?;
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = guard
            .get(profile_id)
            .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
        session
            .client
            .open_window(window_id)
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) fn open_display_by_ui_id(&self, ui_display_id: &str) -> Result<(), String> {
        let (profile_id, raw_disp) = ui_display_id
            .split_once(":disp:")
            .ok_or_else(|| format!("invalid macOS remote display id: {ui_display_id}"))?;
        let display_id: u64 = raw_disp
            .parse()
            .map_err(|_| format!("invalid display id number: {raw_disp}"))?;
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = guard
            .get(profile_id)
            .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
        session
            .client
            .open_display(display_id)
            .map_err(|e| format!("{e:#}"))
    }

    /// Switches an active macOS remote session between `"desktop"` (Full Desktop)
    /// and `"window"` (Independent App Window) modes over the same QUIC session.
    pub(crate) fn switch_view_mode(
        &self,
        app: &AppHandle,
        profile_id: &str,
        mode: &str,
        target_id: Option<u64>,
    ) -> Result<(), String> {
        let client = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(profile_id)
                .map(|s| s.client.clone())
                .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?
        };
        let snap = client.snapshot();
        let pid_owned = profile_id.to_owned();
        let _ = app.run_on_main_thread(move || {
            close_profile_surfaces(&pid_owned);
        });
        match mode {
            "desktop" => {
                let display_id = target_id
                    .or_else(|| {
                        snap.displays
                            .iter()
                            .find(|d| d.primary)
                            .or_else(|| snap.displays.first())
                            .map(|d| d.display_id)
                    })
                    .ok_or_else(|| "remote host has no available displays".to_owned())?;
                client
                    .open_display(display_id)
                    .map_err(|e| format!("{e:#}"))
            }
            "window" => {
                let window_id = target_id
                    .or_else(|| snap.windows.first().map(|w| w.window_id))
                    .ok_or_else(|| "remote host has no visible windows".to_owned())?;
                client.open_window(window_id).map_err(|e| format!("{e:#}"))
            }
            other => Err(format!(
                "unsupported view mode '{other}' (expected 'desktop' or 'window')"
            )),
        }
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
        shutdown_main_thread_viewer();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        for (_, session) in guard.drain() {
            let _ = session.client.disconnect();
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
    app: AppHandle,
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
    MacRemotes::sync_host_directory(&app, &remotes.sessions);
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
pub(crate) fn switch_remote_view_mode(
    app: AppHandle,
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
    mode: String,
    target_id: Option<u64>,
) -> Result<(), String> {
    remotes.switch_view_mode(&app, &id, &mode, target_id)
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
