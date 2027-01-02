//! macOS Tauri bridge managing real `MacEmbeddedClient` sessions, saved
//! connection profiles, live `Host::directory` synchronization, online pairing
//! (`anyremote_session::pair_online`), and main-thread AppKit + Metal presentation.

#![cfg(target_os = "macos")]

use crate::{
    host::{Host, authorize},
    model::{
        Application, Backend, Capabilities, Mapping, RemoteDisplay, RemoteWindow, TrayCatalogState,
    },
    profiles::{Profile, ProfileDraft, ProfileStore, RemoteAppearance},
};
use anyremote_client_core::{
    directory_projection::{parse_display_ui_id, parse_window_ui_id, project_remote_directory},
    platform::{
        GraphicsPipeline, MappedWindowHost, PresentTarget, SurfaceKind, SurfaceRectPx, SurfaceSpec,
        VideoPresenter, VirtualRectPx,
    },
};
use anyremote_client_macos::{
    MacClientConfig, MacDecodedFrame, MacEmbeddedClient, MacEmbeddedDirectory, MacEmbeddedEvent,
    MacGraphicsPipeline, MacSurfaceId, MacVideoPresenter, MacWindowHost, ModifierPolicy,
    session_cursor_to_platform,
};
use anyremote_session::{ImportedCredential, pair_online, parse_pairing_uri};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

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

fn local_macos_device_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .map(|s| anyremote_session::sanitize_device_name(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "macOS".to_owned())
}

struct ManagedSession {
    profile: Profile,
    client: Arc<MacEmbeddedClient>,
    last_error: Option<String>,
}

struct MainThreadViewer {
    host: MacWindowHost,
    presenter: MacVideoPresenter,
    surfaces: HashMap<(String, u64), MacSurfaceId>,
    surface_clients: Arc<Mutex<HashMap<MacSurfaceId, Arc<MacEmbeddedClient>>>>,
}

fn view_event_surface(ev: &anyremote_client_macos::MacViewEvent) -> MacSurfaceId {
    use anyremote_client_macos::MacViewEvent;
    match *ev {
        MacViewEvent::Key { surface, .. }
        | MacViewEvent::PointerButton { surface, .. }
        | MacViewEvent::PointerMove { surface, .. }
        | MacViewEvent::Scroll { surface, .. }
        | MacViewEvent::ImePreedit { surface, .. }
        | MacViewEvent::ImeCommit { surface, .. }
        | MacViewEvent::ImeCancel { surface, .. }
        | MacViewEvent::Resize { surface, .. }
        | MacViewEvent::FocusChanged { surface, .. }
        | MacViewEvent::CloseRequested { surface, .. } => surface,
    }
}

thread_local! {
    static MAIN_VIEWER: RefCell<Option<MainThreadViewer>> = const { RefCell::new(None) };
}

fn apply_cursor_on_main_thread(profile_id: &str, shape: &anyremote_session::CursorShape) {
    let platform_cursor = session_cursor_to_platform(shape);
    MAIN_VIEWER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(viewer) = slot.as_mut() else {
            return;
        };
        let target_surfaces: Vec<MacSurfaceId> = viewer
            .surfaces
            .iter()
            .filter_map(|((pid, _), &sid)| (pid == profile_id).then_some(sid))
            .collect();
        for sid in target_surfaces {
            viewer.host.set_cursor(sid, &platform_cursor);
        }
    });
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
            let ctx = anyremote_client_macos::MacGraphicsContext::shared();
            let Some(renderer) = ctx.metal_renderer().cloned() else {
                diagnostic!("macOS present_on_main_thread missing metal_renderer");
                return;
            };
            let presenter = match pipeline.create_presenter(&ctx) {
                Ok(p) => p,
                Err(err) => {
                    diagnostic!("macOS present_on_main_thread create_presenter failed: {err:?}");
                    return;
                }
            };
            let surface_clients: Arc<Mutex<HashMap<MacSurfaceId, Arc<MacEmbeddedClient>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let host = MacWindowHost::with_native_appkit(renderer);
            let routes = surface_clients.clone();
            // Event-driven input forwarding: dispatch every AppKit NSEvent immediately
            // to the owning `MacEmbeddedClient` without waiting for the next video frame.
            host.event_queue().set_listener(move |ev| {
                let surface = view_event_surface(&ev);
                if let Some(target) = routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&surface)
                    .cloned()
                {
                    if let anyremote_client_macos::MacViewEvent::FocusChanged { focused, .. } = ev {
                        let grab = focused && target.snapshot().mapped_display.is_some();
                        let _ = target.set_system_key_grab(grab);
                    }
                    let _ = target.send_view_event(ev);
                }
            });
            *slot = Some(MainThreadViewer {
                host,
                presenter,
                surfaces: HashMap::new(),
                surface_clients,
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
            let id = match viewer.host.create_surface(&spec) {
                Ok(id) => id,
                Err(err) => {
                    diagnostic!("macOS present_on_main_thread create_surface failed: {err:?}");
                    return;
                }
            };
            let has_layer = if let Some(layer) = viewer.host.surface_metal_layer(id) {
                viewer.presenter.attach_metal_layer(id, layer);
                true
            } else {
                false
            };
            diagnostic!(
                "macOS created surface {:?} size={}x{} alpha={} has_layer={}",
                id,
                w,
                h,
                decoded.frame.has_alpha,
                has_layer
            );
            viewer.surfaces.insert(key, id);
            viewer
                .surface_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, client.clone());
            id
        };

        let [w, h] = decoded.header.size;
        let targets = [PresentTarget {
            surface: surface_id,
            crop: SurfaceRectPx::new(0, 0, w as i32, h as i32),
            alpha_composed: decoded.frame.has_alpha,
        }];
        if let Err(err) = viewer
            .presenter
            .present_batch(&decoded.header, &decoded.frame, &targets)
        {
            diagnostic!("macOS present_batch failed: {err:?}");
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
                    viewer
                        .surface_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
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
            viewer
                .surface_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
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
        let mut mappings = Vec::new();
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

            let projected = project_remote_directory(
                &backend_id,
                &snap.apps,
                &snap.windows,
                &snap.displays,
                snap.mapped_window,
                snap.mapped_display,
            );
            for app_item in projected.applications {
                applications.push(Application {
                    id: app_item.id,
                    backend_id: app_item.backend_id,
                    name: app_item.name,
                    kind: app_item.kind.to_owned(),
                    icon_url: None,
                    capabilities: Capabilities {
                        media: false,
                        progress: false,
                    },
                });
            }
            for win_item in projected.windows {
                if win_item.mapped {
                    mappings.push(Mapping {
                        window_id: win_item.id.clone(),
                    });
                }
                windows.push(RemoteWindow {
                    id: win_item.id,
                    application_id: win_item.application_id,
                    title: win_item.title,
                    subtitle: win_item.subtitle,
                    opening: false,
                    progress: None,
                    thumbnail: None,
                    aspect_size: None,
                });
            }
            for disp_item in projected.displays {
                displays.push(RemoteDisplay {
                    id: disp_item.id,
                    backend_id: disp_item.backend_id,
                    name: disp_item.name,
                    width: disp_item.width,
                    height: disp_item.height,
                    primary: disp_item.primary,
                    mapped: disp_item.mapped,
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
                dir.mappings = mappings;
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
                    diagnostic!(
                        "macOS remote {} directory: connected={} remote_allowed={} apps={} windows={} displays={} launchers={}",
                        profile_id,
                        dir.connected,
                        dir.remote_allowed,
                        dir.apps.len(),
                        dir.windows.len(),
                        dir.displays.len(),
                        dir.launchers.len(),
                    );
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
                MacEmbeddedEvent::ClipboardOffer(offer) => {
                    diagnostic!(
                        "macOS remote {} clipboard offer: gen={} formats={:?} files={}",
                        profile_id,
                        offer.generation,
                        offer.formats,
                        offer.files.len()
                    );
                    let _ = app_handle.emit(
                        "anyremote://macos-clipboard-offer",
                        serde_json::json!({
                            "profileId": profile_id,
                            "generation": offer.generation,
                            "formatCount": offer.formats.len(),
                            "fileCount": offer.files.len(),
                        }),
                    );
                }
                MacEmbeddedEvent::CursorChanged(shape) => {
                    let pid = profile_id.clone();
                    let _ = app_handle.run_on_main_thread(move || {
                        apply_cursor_on_main_thread(&pid, &shape);
                    });
                }
                MacEmbeddedEvent::DragFeedback {
                    attachment,
                    visible,
                } => {
                    let _ = app_handle.emit(
                        "anyremote://macos-drag-feedback",
                        serde_json::json!({
                            "profileId": profile_id,
                            "attachment": attachment,
                            "visible": visible,
                        }),
                    );
                }
                MacEmbeddedEvent::Disconnected(reason) => {
                    diagnostic!("macOS remote {} disconnected: {}", profile_id, reason);
                    let pid_close = profile_id.clone();
                    let _ = app_handle.run_on_main_thread(move || {
                        close_profile_surfaces(&pid_close);
                    });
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
        diagnostic!("macOS open_window_by_ui_id: {}", ui_window_id);
        let (profile_id, window_id) = parse_window_ui_id(ui_window_id)
            .ok_or_else(|| format!("invalid macOS remote window id: {ui_window_id}"))?;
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
        diagnostic!("macOS open_display_by_ui_id: {}", ui_display_id);
        let (profile_id, display_id) = parse_display_ui_id(ui_display_id)
            .ok_or_else(|| format!("invalid macOS remote display id: {ui_display_id}"))?;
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

    fn store_managed_identity(
        &self,
        identity: &anyremote_session::Identity,
    ) -> Result<PathBuf, String> {
        let identities_dir = self.config_dir.join("identities");
        std::fs::create_dir_all(&identities_dir).map_err(|e| e.to_string())?;
        let file_path = identities_dir.join(format!("{}.anyremote.json", uuid::Uuid::new_v4()));
        identity
            .save_atomic(&file_path)
            .map_err(|e| format!("无法保存配对身份文件：{e}"))?;
        Ok(file_path)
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
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
) -> Result<Vec<Profile>, String> {
    authorize(&view, None)?;
    remotes.store.list()
}

#[tauri::command]
pub(crate) fn save_remote_profile(
    app: AppHandle,
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
    id: Option<String>,
    mut draft: ProfileDraft,
) -> Result<Profile, String> {
    authorize(&view, None)?;
    if let Ok(ImportedCredential::Bundle(bundle)) = ImportedCredential::load(&draft.identity_path) {
        if draft.name.trim().is_empty() {
            draft.name = bundle.name;
        }
        if draft.address.trim().is_empty()
            && let Some(first_addr) = bundle.addresses.first()
        {
            draft.address = first_addr.clone();
        }
        draft.identity_path = remotes.store_managed_identity(&bundle.identity)?;
    }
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
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    remotes.store.remove(&id).map_err(|e| e.to_string())?;
    if let Some(session) = remotes
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
    {
        let _ = session.client.disconnect();
    }
    let pid_close = id.clone();
    let _ = app.run_on_main_thread(move || {
        close_profile_surfaces(&pid_close);
    });
    MacRemotes::sync_host_directory(&app, &remotes.sessions);
    Ok(())
}

#[tauri::command]
pub(crate) fn connect_remote_profile(
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let guard = remotes.sessions.lock().unwrap_or_else(|e| e.into_inner());
    let session = guard
        .get(&id)
        .ok_or_else(|| format!("unknown remote profile: {id}"))?;
    session.client.connect().map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub(crate) fn disconnect_remote_profile(
    app: AppHandle,
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let pid_close = id.clone();
    let _ = app.run_on_main_thread(move || {
        close_profile_surfaces(&pid_close);
    });
    let guard = remotes.sessions.lock().unwrap_or_else(|e| e.into_inner());
    let session = guard
        .get(&id)
        .ok_or_else(|| format!("unknown remote profile: {id}"))?;
    session.client.disconnect().map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub(crate) fn switch_remote_view_mode(
    app: AppHandle,
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
    id: String,
    mode: String,
    target_id: Option<u64>,
) -> Result<(), String> {
    authorize(&view, None)?;
    remotes.switch_view_mode(&app, &id, &mode, target_id)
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
pub(crate) async fn pick_remote_identity(view: WebviewWindow) -> Result<Option<PathBuf>, String> {
    authorize(&view, None)?;
    let output = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "POSIX path of (choose file of type {\"json\"} with prompt \"选择 AnyRemote 配对包或身份文件\")",
        ])
        .output()
        .map_err(|e| format!("无法打开文件选择框：{e}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if path.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(path)))
    }
}

#[tauri::command]
pub(crate) async fn pair_remote_profile(
    app: AppHandle,
    view: WebviewWindow,
    remotes: tauri::State<'_, MacRemotes>,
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
        &local_macos_device_name(),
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

    let identity_path = remotes.store_managed_identity(&paired.identity)?;
    let chosen_name = if !draft.name.trim().is_empty() {
        draft.name.trim().to_owned()
    } else if let Some(name) = uri_name.filter(|s| !s.trim().is_empty()) {
        name
    } else if !paired.server_name.trim().is_empty() {
        paired.server_name
    } else {
        address.to_string()
    };

    let profile_draft = ProfileDraft {
        name: chosen_name,
        address: address.to_string(),
        identity_path,
        auto_connect: draft.auto_connect,
        allow_microphone: draft.allow_microphone,
        appearance: draft.appearance,
    };
    let saved = remotes
        .store
        .save(None, profile_draft, |_| Ok(()))
        .map_err(|e| e.to_string())?;
    remotes.install_profile(&app, saved.clone(), true)?;
    Ok(saved)
}
