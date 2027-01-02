use crate::model::{Directory, Mapping, MediaAction, Progress};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

#[cfg(windows)]
mod remotes;
#[cfg(windows)]
use {
    crate::remote::{RemoteConfig, RemoteSession},
    remotes::Remotes,
};

/// Echoed as an opaque string by the launcher so JS never rounds a native u64
/// identity. Every field is rechecked against the live viewer before focusing.
#[derive(serde::Serialize, serde::Deserialize)]
struct OpenReceipt {
    #[cfg(windows)]
    activation: u64,
    #[cfg(windows)]
    target: crate::remote::PresentedView,
}

impl OpenReceipt {
    fn encode(self) -> Result<String, String> {
        serde_json::to_string(&self).map_err(|e| e.to_string())
    }

    #[cfg(windows)]
    async fn focus(
        self,
        host: &Host,
        app: &AppHandle,
        origin: isize,
        current: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), String> {
        let (remote, _) = host.route(&self.target.target_id)?;
        let activation = self.activation;
        remote
            .focus_presented(
                &self.target,
                app.state::<std::sync::Arc<crate::task_view::TaskView>>()
                    .inner()
                    .clone(),
                origin,
                move || {
                    let fg = crate::launcher::foreground();
                    let active = crate::launcher::activation() == activation;
                    let owned = fg == origin
                        || crate::launcher::is_owned_by(fg, origin)
                        || anyremote_debug_client::is_uac_viewer_window(fg);
                    let ok = active && owned && current();
                    if !ok {
                        diagnostic!(
                            "Skipping launcher focus handoff: active={active} fg=0x{:X} origin=0x{:X}",
                            fg as usize,
                            origin as usize
                        );
                    }
                    ok
                },
            )
            .await?;
        remote.restore_parked_after_desktop().await;
        Ok(())
    }
}

#[cfg(windows)]
#[tauri::command]
pub async fn focus_presented_window(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    receipt: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let result: OpenReceipt = serde_json::from_str(&receipt).map_err(|_| "窗口打开请求已失效。")?;
    let entry = view.hwnd().map_err(|e| e.to_string())?.0 as isize;
    result.focus(&host, view.app_handle(), entry, || true).await
}

pub struct Host {
    directory: Mutex<Directory>,
    #[cfg(windows)]
    remotes: Mutex<Remotes>,
    #[cfg(windows)]
    preview_refresh_pending: std::sync::atomic::AtomicBool,
    #[cfg(windows)]
    mapped_asset_reads:
        Mutex<std::collections::HashMap<(String, anyremote_session::WindowAssetKind), bool>>,
    // Serializes native window creation and commands across all renderer processes.
    operations: tokio::sync::Mutex<()>,
}

impl Host {
    pub fn new(directory: Directory) -> Self {
        Self {
            directory: Mutex::new(directory),
            #[cfg(windows)]
            remotes: Default::default(),
            #[cfg(windows)]
            preview_refresh_pending: Default::default(),
            #[cfg(windows)]
            mapped_asset_reads: Default::default(),
            operations: tokio::sync::Mutex::new(()),
        }
    }

    #[cfg(windows)]
    pub(crate) fn check_remote_update(&self, config: &RemoteConfig) -> Result<(), String> {
        self.remotes.lock().unwrap().check(config)
    }

    #[cfg(windows)]
    pub(crate) fn install_remote(
        &self,
        app: &AppHandle,
        config: RemoteConfig,
        start: bool,
    ) -> Result<(), String> {
        let id = config.backend_id.clone();
        let appearance = config.appearance.clone();
        let allow_microphone = config.allow_microphone;
        crate::icons::set_remote_appearance(&id, appearance);
        let mut remotes = self.remotes.lock().unwrap();
        if !remotes.install(config)? {
            return Ok(());
        }
        let existing_session = remotes
            .entry(&id)
            .ok()
            .and_then(|entry| entry.session.clone());
        let result = if start {
            remotes.set_desired_online(&id, true)?;
            self.start_remote(app, &mut remotes, &id)
        } else {
            Ok(())
        };
        if let Err(reason) = &result {
            let entry = remotes.entry_mut(&id)?;
            entry.directory = entry.config.directory("offline", reason);
        }
        self.publish_remote(app, remotes)?;
        if let Some(session) = existing_session {
            let device_id = app
                .try_state::<crate::settings::AppSettings>()
                .and_then(|s| s.microphone_device_id());
            session.set_session_microphone(allow_microphone, device_id);
        }
        crate::shell::refresh_remote_badges(&id);
        result
    }

    #[cfg(windows)]
    pub(crate) fn connect_remote(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        let mut remotes = self.remotes.lock().unwrap();
        remotes.set_desired_online(id, true)?;
        self.start_remote(app, &mut remotes, id)?;
        self.publish_remote(app, remotes)
    }

    #[cfg(windows)]
    pub(crate) fn retry_pending_reconnects(&self, app: &AppHandle) {
        let mut remotes = self.remotes.lock().unwrap();
        let due = remotes.take_immediate_reconnects();
        if due.is_empty() {
            return;
        }
        for id in due {
            if let Err(reason) = self.start_remote(app, &mut remotes, &id)
                && let Ok(entry) = remotes.entry_mut(&id)
            {
                entry.waking_until = None;
                entry.directory = entry.config.directory("offline", &reason);
            }
        }
        if let Err(error) = self.publish_remote(app, remotes) {
            diagnostic!("Cannot publish immediate remote reconnect: {error}");
        }
    }

    #[cfg(windows)]
    fn schedule_reconnect(
        app: AppHandle,
        remotes: &mut Remotes,
        id: &str,
        generation: u64,
        delay: std::time::Duration,
    ) {
        let backend = id.to_owned();
        let task = tauri::async_runtime::spawn(async move {
            tokio::time::sleep(delay).await;
            let host = app.state::<Host>();
            let mut registry = host.remotes.lock().unwrap();
            if !registry.should_reconnect(&backend, generation) {
                return;
            }
            if let Err(reason) = host.start_remote(&app, &mut registry, &backend)
                && let Ok(entry) = registry.entry_mut(&backend)
            {
                entry.waking_until = None;
                entry.directory = entry.config.directory("offline", &reason);
            }
            if let Err(error) = host.publish_remote(&app, registry) {
                diagnostic!("Cannot publish scheduled remote reconnect: {error}");
            }
        });
        remotes.set_reconnect_task(id, generation, task);
    }

    #[cfg(windows)]
    pub(crate) fn disconnect_remote(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        let mut remotes = self.remotes.lock().unwrap();
        remotes.disconnect(id, false)?;
        self.publish_remote(app, remotes)
    }

    #[cfg(windows)]
    pub(crate) fn disconnect_all_remotes(&self, app: &AppHandle) -> Result<usize, String> {
        let mut remotes = self.remotes.lock().unwrap();
        let count = remotes.disconnect_all();
        if count > 0 {
            self.publish_remote(app, remotes)?;
        }
        Ok(count)
    }

    #[cfg(windows)]
    pub(crate) fn tray_remotes(&self) -> Vec<crate::tray_menu::TrayRemoteItem> {
        self.remotes.lock().unwrap().tray_items()
    }

    #[cfg(windows)]
    pub(crate) fn set_remote_session_audio(
        &self,
        app: &AppHandle,
        backend_id: &str,
        allowed: bool,
    ) -> Result<(), String> {
        if let Some(profiles) = app.try_state::<crate::profile_commands::Profiles>() {
            profiles.set_allow_audio(backend_id, allowed)?;
        }
        let session = self
            .remotes
            .lock()
            .unwrap()
            .set_allow_audio(backend_id, allowed)?;
        if let Some(session) = session {
            session.set_session_audio(allowed);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn set_remote_session_microphone(
        &self,
        app: &AppHandle,
        backend_id: &str,
        allowed: bool,
    ) -> Result<(), String> {
        if let Some(profiles) = app.try_state::<crate::profile_commands::Profiles>() {
            profiles.set_allow_microphone(backend_id, allowed)?;
        }
        let session = self
            .remotes
            .lock()
            .unwrap()
            .set_allow_microphone(backend_id, allowed)?;
        if let Some(session) = session {
            let device_id = app
                .try_state::<crate::settings::AppSettings>()
                .and_then(|s| s.microphone_device_id());
            session.set_session_microphone(allowed, device_id);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn sync_microphone_device(&self, device_id: Option<String>) {
        let sessions = self.remotes.lock().unwrap().live_sessions();
        for session in sessions {
            session.set_microphone_device(device_id.clone());
        }
    }

    #[cfg(windows)]
    pub(crate) fn remove_remote(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        let mut remotes = self.remotes.lock().unwrap();
        remotes.disconnect(id, true)?;
        crate::icons::remove_remote_appearance(id);
        if let Some(store) =
            app.try_state::<std::sync::Arc<crate::window_layout_store::WindowLayoutStore>>()
        {
            store.remove_remote(id);
        }
        self.publish_remote(app, remotes)
    }

    #[cfg(windows)]
    fn start_remote(&self, app: &AppHandle, remotes: &mut Remotes, id: &str) -> Result<(), String> {
        let Some(config) = remotes.check_start(id)? else {
            return Ok(());
        };
        let attempt = remotes.allocate()?;
        let layout_store = app
            .try_state::<std::sync::Arc<crate::window_layout_store::WindowLayoutStore>>()
            .map(|s| s.inner().clone());
        let handle = app.clone();
        let assets_handle = app.clone();
        let attention_handle = app.clone();
        let backend = id.to_owned();
        let session = RemoteSession::new(
            config,
            attempt,
            layout_store,
            move |directory| {
                let host = handle.state::<Host>();
                let mut registry = host.remotes.lock().unwrap();
                let outcome = registry.observe(&backend, attempt, directory);
                if let Some((generation, delay)) = outcome.reconnect {
                    Self::schedule_reconnect(
                        handle.clone(),
                        &mut registry,
                        &backend,
                        generation,
                        delay,
                    );
                }
                let restore_windows = outcome.restore_windows;
                if outcome.changed
                    && let Err(error) = host.publish_remote(&handle, registry)
                {
                    diagnostic!("Cannot publish remote directory: {error}");
                }
                if let Some((session, snapshots)) = restore_windows {
                    tauri::async_runtime::spawn(async move {
                        session.restore_reconnect_windows(snapshots).await;
                    });
                }
            },
            move |window_id, kind| {
                let host = assets_handle.state::<Host>();
                if host.route(&window_id).is_err() {
                    return;
                }
                let _ = assets_handle.emit_to("main", "window-asset-changed", (&window_id, kind));
                crate::shell::invalidate_remote_preview(&assets_handle, window_id.clone(), kind);
                Self::refresh_mapped_asset(&assets_handle, window_id, kind);
            },
            move |window_id| {
                let host = attention_handle.state::<Host>();
                if host.route(&window_id).is_err() {
                    return;
                }
                crate::shell::request_unmapped_remote_attention(&attention_handle, window_id);
            },
        );
        let mic_device_id = app
            .try_state::<crate::settings::AppSettings>()
            .and_then(|s| s.microphone_device_id());
        session.set_microphone_device(mic_device_id);
        remotes.begin(id, session)
    }

    #[cfg(windows)]
    fn route<'a>(&self, token: &'a str) -> Result<(RemoteSession, &'a str), String> {
        self.remotes.lock().unwrap().route(token)
    }

    #[cfg(windows)]
    fn session_for_backend(&self, backend_id: &str) -> Option<RemoteSession> {
        self.remotes
            .lock()
            .unwrap()
            .entry(backend_id)
            .ok()
            .and_then(|entry| entry.session.clone())
    }

    #[cfg(windows)]
    fn publish_remote(
        &self,
        app: &AppHandle,
        registry: std::sync::MutexGuard<'_, Remotes>,
    ) -> Result<(), String> {
        let mut directory = registry.aggregate();
        let (new_mappings, exited_desktop_backends) = {
            let mut current = self.directory.lock().map_err(|_| "工作区状态不可用。")?;
            // Remote geometry/focus can change continuously during a drag.
            // Only publish changes visible to the launcher.
            directory.revision = current.revision;
            if *current == directory {
                return Ok(());
            }
            directory.revision += 1;
            let added: Vec<_> = directory
                .mappings
                .iter()
                .filter(|mapping| !current.mappings.contains(mapping))
                .map(|mapping| mapping.window_id.clone())
                .collect();
            let exited_desktop: Vec<(String, bool)> = current
                .displays
                .iter()
                .filter(|d| d.mapped)
                .map(|d| d.backend_id.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .filter(|backend_id| {
                    !directory
                        .displays
                        .iter()
                        .any(|d| d.backend_id == *backend_id && d.mapped)
                })
                .filter_map(|backend_id| {
                    let status = directory
                        .backends
                        .iter()
                        .find(|b| b.id == backend_id)
                        .map(|b| b.status.as_str());
                    match status {
                        // Keep the user on the remote virtual desktop during
                        // transient UAC / secure desktop interruptions.
                        Some("restricted") => None,
                        Some("online") => {
                            let has_mapped_window = directory.mappings.iter().any(|m| {
                                directory
                                    .windows
                                    .iter()
                                    .find(|w| w.id == m.window_id)
                                    .and_then(|w| {
                                        directory
                                            .applications
                                            .iter()
                                            .find(|a| a.id == w.application_id)
                                    })
                                    .is_some_and(|a| a.backend_id == backend_id)
                            });
                            (!has_mapped_window).then_some((backend_id, true))
                        }
                        // Disconnected or removed: leave the empty virtual desktop.
                        _ => Some((backend_id, false)),
                    }
                })
                .collect();
            *current = directory;
            app.emit("directory-changed", &*current)
                .map_err(|e| e.to_string())?;
            (added, exited_desktop)
        };
        // Shell/COM may reenter on the main thread. Only directory publication
        // needs to be ordered across concurrent observers.
        drop(registry);
        for (backend_id, can_restore) in exited_desktop_backends {
            let session = self.session_for_backend(&backend_id);
            if session
                .as_ref()
                .is_some_and(RemoteSession::is_explicit_desktop_exit)
            {
                continue;
            }
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                finish_desktop_exit(&handle, &backend_id, session.filter(|_| can_restore)).await;
            });
        }
        for window in new_mappings {
            for kind in [
                anyremote_session::WindowAssetKind::Icon,
                anyremote_session::WindowAssetKind::TaskbarProgress,
            ] {
                Self::refresh_mapped_asset(app, window.clone(), kind);
            }
        }
        // The Shell consumes the latest directory on its owning thread. At most
        // one wakeup is queued even if several catalog events arrive together.
        use std::sync::atomic::Ordering;
        if !self.preview_refresh_pending.swap(true, Ordering::AcqRel) {
            let handle = app.clone();
            if let Err(error) = app.run_on_main_thread(move || {
                handle
                    .state::<Host>()
                    .preview_refresh_pending
                    .store(false, Ordering::Release);
                if let Some(window) = handle.get_webview_window("main")
                    && let Err(error) = crate::shell::refresh_library(&window)
                {
                    diagnostic!("Cannot refresh launcher taskbar previews: {error}");
                }
                if let Ok(snapshot) = handle.state::<Host>().snapshot() {
                    crate::shell::sync_jumplists(&snapshot);
                }
                crate::tray_bridge::reconcile(&handle);
            }) {
                self.preview_refresh_pending.store(false, Ordering::Release);
                return Err(error.to_string());
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    fn refresh_mapped_asset(
        app: &AppHandle,
        window: String,
        kind: anyremote_session::WindowAssetKind,
    ) {
        use std::collections::hash_map::Entry;
        if kind == anyremote_session::WindowAssetKind::Thumbnail {
            return;
        }
        let host = app.state::<Self>();
        let is_mapped = || {
            host.directory
                .lock()
                .is_ok_and(|d| d.mappings.iter().any(|m| m.window_id == window))
        };
        if !is_mapped() {
            return;
        }
        let key = (window, kind);
        {
            let mut reads = host.mapped_asset_reads.lock().unwrap();
            match reads.entry(key.clone()) {
                Entry::Occupied(mut busy) => {
                    busy.insert(true);
                    return;
                }
                Entry::Vacant(idle) => {
                    idle.insert(false);
                }
            }
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let host = app.state::<Self>();
            loop {
                let _ = host.read_remote_asset(&key.0, key.1).await;
                let mapped = host
                    .directory
                    .lock()
                    .is_ok_and(|d| d.mappings.iter().any(|m| m.window_id == key.0));
                let mut reads = host.mapped_asset_reads.lock().unwrap();
                if mapped && reads.get_mut(&key).is_some_and(std::mem::take) {
                    continue;
                }
                reads.remove(&key);
                break;
            }
        });
    }

    #[cfg(windows)]
    pub(crate) async fn read_remote_asset(
        &self,
        window_id: &str,
        kind: anyremote_session::WindowAssetKind,
    ) -> Result<anyremote_session::WindowAsset, String> {
        let (remote, local) = self.route(window_id)?;
        if !local.starts_with("launch-") || kind != anyremote_session::WindowAssetKind::Icon {
            let directory = self.directory.lock().map_err(|_| "工作区状态不可用。")?;
            directory.validate_open(window_id)?;
        }
        remote.read_asset(local, kind).await
    }

    #[cfg(windows)]
    pub(crate) async fn set_remote_tray_mapped(
        &self,
        token: &str,
        mapped: bool,
    ) -> Result<(String, Vec<String>), String> {
        let (remote, local) = self.route(token)?;
        let (backend_id, desired) = remote.set_tray_icon_mapped(local, mapped).await?;
        self.remotes
            .lock()
            .unwrap()
            .set_mapped_tray_icons(&backend_id, desired.clone());
        Ok((backend_id, desired))
    }

    #[cfg(windows)]
    pub(crate) async fn activate_remote_tray(
        &self,
        token: &str,
        action: anyremote_session::TrayIconAction,
    ) -> Result<Option<(String, bool)>, String> {
        let (remote, local) = self.route(token)?;
        remote.activate_tray_icon(local, action).await
    }

    #[cfg(windows)]
    pub(crate) async fn activate_remote_notification(
        &self,
        token: &str,
        app_group_id: Option<String>,
        app_name: Option<String>,
    ) -> Result<Option<(String, bool)>, String> {
        let (remote, local) = self.route(token)?;
        remote
            .activate_notification(local, app_group_id, app_name)
            .await
    }

    #[cfg(windows)]
    pub(crate) async fn dismiss_remote_notification(&self, token: &str) -> Result<(), String> {
        let (remote, local) = self.route(token)?;
        remote.dismiss_notification(local).await
    }

    #[cfg(windows)]
    pub fn shutdown(&self) {
        let pending = self.remotes.lock().unwrap().close();
        tauri::async_runtime::block_on(async {
            for stopped in pending {
                let _ = stopped.await;
            }
        });
    }

    pub(crate) fn snapshot(&self) -> Result<Directory, String> {
        self.directory
            .lock()
            .map(|state| state.clone())
            .map_err(|_| "工作区状态不可用，请重新启动客户端。".into())
    }

    pub(crate) fn update(
        &self,
        app: &AppHandle,
        change: impl FnOnce(&mut Directory) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut state = self.directory.lock().map_err(|_| "工作区状态不可用。")?;
        change(&mut state)?;
        state.revision += 1;
        app.emit("directory-changed", &*state)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn apply_media_action(
        &self,
        app: &AppHandle,
        session_id: &str,
        action: MediaAction,
    ) -> Result<(), String> {
        self.update(app, |state| state.control_media(session_id, action))?;
        crate::shell::sync_media(app, &self.snapshot()?);
        Ok(())
    }
}

pub(crate) fn authorize(view: &WebviewWindow, window_id: Option<&str>) -> Result<(), String> {
    let label = view.label();
    if label == "main" || window_id.is_some_and(|id| label == format!("mapped-{id}")) {
        Ok(())
    } else {
        Err("当前窗口不能执行这个操作。".into())
    }
}

#[tauri::command]
pub fn directory_snapshot(host: tauri::State<'_, Host>) -> Result<Directory, String> {
    host.snapshot()
}

#[tauri::command]
#[cfg(windows)]
pub async fn set_remote_microphone(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    token: String,
    enabled: bool,
) -> Result<(), String> {
    authorize(&view, None)?;
    let (remote, local) = host.route(&token)?;
    remote.set_microphone(local.into(), enabled).await
}

#[tauri::command]
#[cfg(windows)]
pub fn set_remote_session_audio(
    app: AppHandle,
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    backend_id: String,
    enabled: bool,
) -> Result<(), String> {
    authorize(&view, None)?;
    host.set_remote_session_audio(&app, &backend_id, enabled)
}

#[tauri::command]
#[cfg(windows)]
pub fn set_remote_session_microphone(
    app: AppHandle,
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    backend_id: String,
    enabled: bool,
) -> Result<(), String> {
    authorize(&view, None)?;
    host.set_remote_session_microphone(&app, &backend_id, enabled)
}

#[tauri::command]
#[cfg(target_os = "macos")]
pub fn set_remote_session_audio(
    view: WebviewWindow,
    remotes: tauri::State<'_, crate::macos_remote::MacRemotes>,
    backend_id: String,
    enabled: bool,
) -> Result<(), String> {
    authorize(&view, None)?;
    remotes.set_session_audio(&backend_id, enabled)
}

#[tauri::command]
#[cfg(target_os = "macos")]
pub fn set_remote_session_microphone(
    view: WebviewWindow,
    remotes: tauri::State<'_, crate::macos_remote::MacRemotes>,
    backend_id: String,
    enabled: bool,
) -> Result<(), String> {
    authorize(&view, None)?;
    remotes.set_session_microphone(&backend_id, enabled)
}

#[tauri::command]
#[cfg(windows)]
pub async fn exchange_clipboard(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    token: String,
    operation: String,
    action: crate::remote::exchange::ExchangeAction,
) -> Result<bool, String> {
    authorize(&view, None)?;
    let (remote, local) = host.route(&token)?;
    remote.exchange(view, local.into(), operation, action).await
}

#[tauri::command]
#[cfg(windows)]
pub fn cancel_exchange(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    token: String,
    operation: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let (remote, local) = host.route(&token)?;
    remote.cancel_exchange(local, &operation)
}

#[tauri::command]
#[cfg(windows)]
pub async fn read_window_asset(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    window_id: String,
    kind: anyremote_session::WindowAssetKind,
) -> Result<crate::remote::assets::Artwork, String> {
    authorize(&view, None)?;
    let asset = host.read_remote_asset(&window_id, kind).await?;
    if matches!(
        asset,
        anyremote_session::WindowAsset::Thumbnail(_) | anyremote_session::WindowAsset::Icon(_)
    ) {
        crate::shell::seed_remote_preview_asset(view.app_handle(), window_id, asset.clone());
    }
    crate::remote::assets::Artwork::from_asset(asset)
}

#[tauri::command]
#[cfg(target_os = "macos")]
pub async fn read_window_asset(
    view: WebviewWindow,
    remotes: tauri::State<'_, crate::macos_remote::MacRemotes>,
    window_id: String,
    kind: anyremote_session::WindowAssetKind,
) -> Result<serde_json::Value, String> {
    authorize(&view, None)?;
    remotes.read_window_asset(&window_id, kind).await
}

#[tauri::command]
pub async fn run_remote_command(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    token: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let snapshot = host.snapshot()?;
    if !snapshot.backends.iter().any(|b| {
        let commands = &b.commands;
        commands.launchers.iter().any(|l| l.token == token)
            || commands.close_apps.values().any(|t| t == &token)
            || commands.return_control.as_ref() == Some(&token)
    }) {
        return Err("此操作已不再可用。".into());
    }
    #[cfg(target_os = "macos")]
    if snapshot.mode == "remote" {
        return view
            .app_handle()
            .state::<crate::macos_remote::MacRemotes>()
            .run_command_by_token(&token);
    }
    #[cfg(windows)]
    if snapshot.mode == "remote" {
        let returning_backend = snapshot
            .backends
            .iter()
            .find(|b| b.commands.return_control.as_ref() == Some(&token))
            .map(|b| b.id.clone());
        let (remote, local) = host.route(&token)?;
        if let Some(backend_id) = returning_backend.as_deref() {
            host.remotes.lock().unwrap().mark_local_return(backend_id);
        }
        let result = remote.run_command(local).await;
        if result.is_err()
            && let Some(backend_id) = returning_backend.as_deref()
        {
            let mut remotes = host.remotes.lock().unwrap();
            if remotes
                .entry(backend_id)
                .is_ok_and(|entry| entry.connected_or_starting())
            {
                let _ = remotes.set_desired_online(backend_id, true);
            }
        }
        return result;
    }
    Err("当前连接不提供此操作。".into())
}

#[cfg(windows)]
#[tauri::command]
pub async fn search_remote_applications(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    scope: String,
    query: String,
) -> Result<crate::model::ApplicationSearch, String> {
    authorize(&view, None)?;
    let (remote, local) = host.route(&scope)?;
    remote.search_applications(local, query).await
}

#[cfg(windows)]
#[tauri::command]
pub async fn launch_remote_application(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    scope: String,
    target: crate::model::LaunchTarget,
) -> Result<String, String> {
    authorize(&view, None)?;
    let activation = crate::launcher::activation();
    let (remote, local) = host.route(&scope)?;
    OpenReceipt {
        activation,
        target: remote.launch_application(local, target).await?,
    }
    .encode()
}

#[cfg(target_os = "macos")]
#[tauri::command]
pub async fn search_remote_applications(
    view: WebviewWindow,
    remotes: tauri::State<'_, crate::macos_remote::MacRemotes>,
    scope: String,
    query: String,
) -> Result<crate::model::ApplicationSearch, String> {
    authorize(&view, None)?;
    remotes.search_applications(&scope, query).await
}

#[cfg(target_os = "macos")]
#[tauri::command]
pub async fn launch_remote_application(
    view: WebviewWindow,
    remotes: tauri::State<'_, crate::macos_remote::MacRemotes>,
    scope: String,
    target: crate::model::LaunchTarget,
) -> Result<String, String> {
    authorize(&view, None)?;
    remotes.launch_application(&scope, target)
}

#[tauri::command]
pub async fn select_remote_display(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    display_id: String,
    open: bool,
) -> Result<Option<String>, String> {
    authorize(&view, None)?;
    let snapshot = host.snapshot()?;
    if !snapshot
        .displays
        .iter()
        .any(|display| display.id == display_id)
    {
        return Err("远端显示器已不可用。".into());
    }
    #[cfg(windows)]
    if snapshot.mode == "remote" {
        let activation = crate::launcher::activation();
        let (remote, local) = host.route(&display_id)?;
        let backend_id = remote.backend_id().to_owned();
        let _exit_guard = (!open).then(|| remote.begin_explicit_desktop_exit());
        let result = remote
            .select_display(local, open)
            .await?
            .map(|target| OpenReceipt { activation, target }.encode())
            .transpose()?;
        if !open {
            if let Some(task_view) = view
                .app_handle()
                .try_state::<std::sync::Arc<crate::task_view::TaskView>>()
            {
                task_view.leave_without_window(&backend_id);
            }
            if let Some(restored) = remote
                .restore_after_desktop_close()
                .await?
                .map(|target| OpenReceipt { activation, target }.encode())
                .transpose()?
            {
                remote.restore_parked_after_desktop().await;
                return Ok(Some(restored));
            }
        }
        return Ok(result);
    }
    #[cfg(target_os = "macos")]
    if snapshot.mode == "remote" {
        let remotes = view.app_handle().state::<crate::macos_remote::MacRemotes>();
        if open {
            remotes.open_display_by_ui_id(&display_id)?;
        } else {
            remotes.close_display_by_ui_id(&display_id)?;
        }
        return Ok(None);
    }
    let _ = open;
    Err("当前连接不提供桌面。".into())
}

#[tauri::command]
pub async fn open_mapped_window(
    app: AppHandle,
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    window_id: String,
) -> Result<Option<String>, String> {
    authorize(&view, Some(&window_id))?;
    #[cfg(target_os = "macos")]
    if host.snapshot()?.mode == "remote" {
        app.state::<crate::macos_remote::MacRemotes>()
            .open_window_by_ui_id(&window_id)?;
        return Ok(None);
    }
    open_window(app, &host, window_id, None)
        .await?
        .map(OpenReceipt::encode)
        .transpose()
}

#[cfg(windows)]
pub(crate) async fn open_tray_window(
    app: AppHandle,
    window_id: String,
    is_popup: bool,
) -> Result<(), String> {
    let host = app.state::<Host>();
    let activation = crate::launcher::activation();
    let (session, local) = host.route(&window_id)?;
    let presented = session.open(local).await?;
    let task_view = app
        .state::<std::sync::Arc<crate::task_view::TaskView>>()
        .inner()
        .clone();
    // Clicking a tray icon (especially inside Windows 11's overflow flyout)
    // naturally shifts local foreground away from the taskbar/flyout before
    // the remote popup/window finishes presenting. Guard only against a newer
    // launcher activation so tray-triggered menus and windows always focus.
    session
        .focus_presented(&presented, task_view, 0, move || {
            crate::launcher::activation() == activation
        })
        .await?;
    if !is_popup {
        session.restore_parked_after_desktop().await;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) async fn open_taskbar_window(
    app: AppHandle,
    window_id: String,
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _origin: isize,
) -> Result<(), String> {
    let host = app.state::<Host>();
    if let Some(receipt) = open_window(app.clone(), &host, window_id, Some(&alive)).await? {
        let (remote, _) = host.route(&receipt.target.target_id)?;
        let activation = receipt.activation;
        // Clicking a taskbar preview flyout naturally returns local foreground
        // to the prior app before the remote window's first frame arrives; guard
        // against newer launcher activations or retired previews instead.
        remote
            .focus_presented(
                &receipt.target,
                app.state::<std::sync::Arc<crate::task_view::TaskView>>()
                    .inner()
                    .clone(),
                0,
                move || {
                    crate::launcher::activation() == activation
                        && alive.load(std::sync::atomic::Ordering::Acquire)
                },
            )
            .await?;
        remote.restore_parked_after_desktop().await;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) async fn close_taskbar_window(
    app: AppHandle,
    window_id: String,
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    if !alive.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    let (remote, local) = {
        let host = app.state::<Host>();
        let (remote, local) = host.route(&window_id)?;
        (remote, local.to_owned())
    };
    remote.request_remote_window_close(&local).await
}

async fn open_window(
    app: AppHandle,
    host: &Host,
    window_id: String,
    alive: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Option<OpenReceipt>, String> {
    let cancelled = || alive.is_some_and(|alive| !alive.load(std::sync::atomic::Ordering::Acquire));
    if cancelled() {
        return Ok(None);
    }
    let snapshot = host.snapshot()?;
    let remote = snapshot.validate_open(&window_id)?;
    #[cfg(windows)]
    if snapshot.mode == "remote" {
        let activation = crate::launcher::activation();
        let (session, local) = host.route(&window_id)?;
        return Ok(Some(OpenReceipt {
            activation,
            target: session.open(local).await?,
        }));
    }
    let _operation = host.operations.lock().await;
    if cancelled() {
        return Ok(None);
    }
    let application = snapshot
        .applications
        .iter()
        .find(|app| app.id == remote.application_id)
        .ok_or("应用已不可用。")?;
    let label = format!("mapped-{window_id}");
    if let Some(window) = app.get_webview_window(&label) {
        window.unminimize().map_err(|error| error.to_string())?;
        return window
            .set_focus()
            .map(|()| None)
            .map_err(|error| error.to_string());
    }

    // Only validated fixture identities reach the URL. No arbitrary paths or scripts are accepted.
    let window = WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("index.html?window={window_id}").into()),
    )
    .title(format!("{} — AnyRemote", remote.title))
    .inner_size(1080.0, 760.0)
    .min_inner_size(720.0, 520.0)
    .icon(crate::icons::mapped_application(&application.id))
    .map_err(|error| error.to_string())?
    .visible(false)
    .build()
    .map_err(|error| error.to_string())?;
    let media = snapshot
        .media_sessions
        .iter()
        .find(|media| media.application_id == application.id && application.capabilities.media);
    if let Err(error) =
        crate::shell::prepare(&window, Some(application), media, remote.progress.as_ref()).await
    {
        let _ = window.destroy();
        return Err(error);
    }
    let destroyed_id = window_id.clone();
    let destroyed_app = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed)
            && let Err(error) = destroyed_app
                .state::<Host>()
                .update(&destroyed_app, |state| {
                    state
                        .mappings
                        .retain(|mapping| mapping.window_id != destroyed_id);
                    Ok(())
                })
        {
            diagnostic!("Failed to retire mapped window: {error}");
        }
    });
    let result = (|| {
        host.update(&app, |state| {
            state.mappings.push(Mapping { window_id });
            Ok(())
        })?;
        // Shell actions in another mapped window may have advanced the media
        // session while this window was being created on the UI thread.
        crate::shell::sync_media(&app, &host.snapshot()?);
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = window.destroy();
    }
    result.map(|()| None)
}

#[cfg(windows)]
async fn finish_desktop_exit(
    app: &AppHandle,
    backend_id: &str,
    restore_session: Option<RemoteSession>,
) {
    let task_view = app
        .try_state::<std::sync::Arc<crate::task_view::TaskView>>()
        .map(|tv| tv.inner().clone());
    // When saved windows exist, restore and focus the primary window BEFORE
    // leaving the remote virtual desktop so `leave_for_window` moves the
    // window onto the origin desktop and activates it without surrendering
    // foreground lock first.
    if let Some(remote) = restore_session
        && let Ok(Some(presented)) = remote.restore_after_desktop_close().await
    {
        if let Some(tv) = &task_view {
            let _ = remote
                .focus_presented(&presented, tv.clone(), 0, || true)
                .await;
            tv.leave_without_window(backend_id);
        }
        remote.restore_parked_after_desktop().await;
        return;
    }
    if let Some(tv) = &task_view {
        tv.leave_without_window(backend_id);
    }
}

#[cfg(windows)]
pub(crate) fn handle_shell_action(app: &AppHandle, action: crate::shell::jumplist::ShellAction) {
    use crate::shell::jumplist::{ShellAction, UnmapTarget};
    let handle = app.clone();
    match action {
        ShellAction::OpenLauncher(backend_id) => {
            crate::launcher::show_for_remote_or_report(app, &backend_id);
            return;
        }
        ShellAction::DisconnectRemote(backend_id) => {
            if let Err(error) = app.state::<Host>().disconnect_remote(app, &backend_id) {
                diagnostic!("Cannot disconnect remote {backend_id} from taskbar menu: {error}");
            }
            return;
        }
        ShellAction::OpenRemoteDesktop(backend_id) => {
            tauri::async_runtime::spawn(async move {
                let host = handle.state::<Host>();
                let Ok(snapshot) = host.snapshot() else {
                    return;
                };
                let display = snapshot
                    .displays
                    .iter()
                    .find(|d| d.backend_id == backend_id && d.primary)
                    .or_else(|| {
                        snapshot
                            .displays
                            .iter()
                            .find(|d| d.backend_id == backend_id)
                    });
                let Some(display) = display else {
                    crate::launcher::show_for_remote_or_report(&handle, &backend_id);
                    return;
                };
                let Ok((remote, local)) = host.route(&display.id) else {
                    return;
                };
                let local = local.to_owned();
                let activation = crate::launcher::activation();
                match remote.select_display(&local, true).await {
                    Ok(Some(presented)) => {
                        let task_view = handle
                            .state::<std::sync::Arc<crate::task_view::TaskView>>()
                            .inner()
                            .clone();
                        let _ = remote
                            .focus_presented(&presented, task_view, 0, move || {
                                crate::launcher::activation() == activation
                            })
                            .await;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        diagnostic!("Cannot open remote desktop from taskbar menu: {error}");
                    }
                }
            });
            return;
        }
        _ => {}
    }
    tauri::async_runtime::spawn(async move {
        let targets = match action {
            ShellAction::UnmapWindow(id) => vec![UnmapTarget::Window(id)],
            ShellAction::UnmapDisplay(id) => vec![UnmapTarget::Display(id)],
            ShellAction::UnmapGroup(aumid) => crate::shell::jumplist::group_targets(&aumid),
            ShellAction::OpenLauncher(_)
            | ShellAction::OpenRemoteDesktop(_)
            | ShellAction::DisconnectRemote(_) => Vec::new(),
        };
        let host = handle.state::<Host>();
        for target in targets {
            match target {
                UnmapTarget::Window(window_id) => {
                    if let Ok((remote, local)) = host.route(&window_id) {
                        let local = local.to_owned();
                        if let Err(error) = remote.close(&local).await {
                            diagnostic!("Cannot unmap window from taskbar menu: {error}");
                        }
                    }
                }
                UnmapTarget::Display(display_id) => {
                    if let Ok((remote, local)) = host.route(&display_id) {
                        let backend_id = remote.backend_id().to_owned();
                        let local = local.to_owned();
                        let _exit_guard = remote.begin_explicit_desktop_exit();
                        // SAFETY: grants foreground transfer right while the
                        // fullscreen desktop viewer still owns local foreground.
                        unsafe {
                            let _ =
                                windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                                    windows::Win32::UI::WindowsAndMessaging::ASFW_ANY,
                                );
                        }
                        let task_view = handle
                            .try_state::<std::sync::Arc<crate::task_view::TaskView>>()
                            .map(|tv| tv.inner().clone());
                        // If windows were mapped before entering desktop mode,
                        // transition directly from desktop -> primary window
                        // while preserving foreground rights across the Task View
                        // switch back to the origin desktop.
                        if let Ok(Some(presented)) = remote.restore_from_desktop().await {
                            if let Some(tv) = &task_view {
                                let _ = remote
                                    .focus_presented(&presented, tv.clone(), 0, || true)
                                    .await;
                                tv.leave_without_window(&backend_id);
                            }
                            remote.restore_parked_after_desktop().await;
                            continue;
                        }
                        if let Err(error) = remote.select_display(&local, false).await {
                            diagnostic!("Cannot unmap display from taskbar menu: {error}");
                            continue;
                        }
                        finish_desktop_exit(&handle, &backend_id, None).await;
                    }
                }
            }
        }
    });
}

#[tauri::command]
pub async fn close_mapped_window(
    app: AppHandle,
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    window_id: String,
) -> Result<(), String> {
    authorize(&view, Some(&window_id))?;
    #[cfg(windows)]
    if host.snapshot()?.mode == "remote" {
        let (remote, local) = host.route(&window_id)?;
        return remote.close(local).await;
    }
    #[cfg(target_os = "macos")]
    if host.snapshot()?.mode == "remote" {
        return app
            .state::<crate::macos_remote::MacRemotes>()
            .close_window_by_ui_id(&window_id);
    }
    let _operation = host.operations.lock().await;
    if let Some(window) = app.get_webview_window(&format!("mapped-{window_id}")) {
        window.destroy().map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn control_media(
    app: AppHandle,
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    session_id: String,
    action: MediaAction,
) -> Result<(), String> {
    let _operation = host.operations.lock().await;
    let snapshot = host.snapshot()?;
    let session = snapshot
        .media_sessions
        .iter()
        .find(|session| session.id == session_id)
        .ok_or("媒体会话已结束。")?;
    if view.label() != "main"
        && !snapshot.windows.iter().any(|window| {
            window.application_id == session.application_id
                && view.label() == format!("mapped-{}", window.id)
        })
    {
        return Err("当前窗口不能执行这个操作。".into());
    }
    host.apply_media_action(&app, &session_id, action)
}

#[tauri::command]
pub async fn set_window_progress(
    app: AppHandle,
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    window_id: String,
    progress: Progress,
) -> Result<(), String> {
    authorize(&view, Some(&window_id))?;
    let _operation = host.operations.lock().await;
    if progress.value > 100 {
        return Err("进度必须在 0 到 100 之间。".into());
    }
    let snapshot = host.snapshot()?;
    if snapshot.window(&window_id)?.progress.is_none() {
        return Err("这个窗口不支持进度状态。".into());
    }
    if let Some(window) = app.get_webview_window(&format!("mapped-{window_id}")) {
        crate::shell::set_progress(&window, &progress).await?;
    }
    host.update(&app, |state| {
        if let Some(window) = state
            .windows
            .iter_mut()
            .find(|window| window.id == window_id)
        {
            window.progress = Some(progress);
        }
        Ok(())
    })
}

#[tauri::command]
pub async fn show_library(app: AppHandle, host: tauri::State<'_, Host>) -> Result<(), String> {
    let _operation = host.operations.lock().await;
    crate::launcher::show(&app)
}

#[tauri::command]
pub fn dismiss_launcher(view: WebviewWindow) -> Result<(), String> {
    authorize(&view, None)?;
    crate::launcher::hide(&view).map_err(|error| error.to_string())
}
