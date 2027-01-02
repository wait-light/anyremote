//! macOS Tauri bridge managing real `MacEmbeddedClient` sessions, saved
//! connection profiles, live `Host::directory` synchronization, online pairing
//! (`anyremote_session::pair_online`), and main-thread AppKit + Metal presentation.

#![cfg(target_os = "macos")]

use crate::{
    host::{Host, authorize},
    model::{
        Application, ApplicationSearch, Backend, Capabilities, LaunchEntry, LaunchTarget, Mapping,
        RemoteCommands, RemoteDisplay, RemoteWindow, SessionAudioView, SessionMicrophoneView,
        TrayCatalogState, WindowThumbnail,
    },
    profiles::{
        InspectedCredential, PairProfileDraft, Profile, ProfileDraft, ProfileStore,
        apply_bundle_defaults, choose_paired_profile_name, format_pairing_error,
        inspect_credential_file, parse_pairing_target,
    },
    window_layout_store::WindowLayoutStore,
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
use anyremote_session::pair_online;
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

fn encode_rgba_artwork(width: u32, height: u32, rgba: &[u8]) -> Result<serde_json::Value, String> {
    use base64::Engine as _;
    use image::ImageEncoder as _;

    let w = std::num::NonZeroU32::new(width).ok_or("无效的图像宽度。")?;
    let h = std::num::NonZeroU32::new(height).ok_or("无效的图像高度。")?;
    let mut encoded = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut encoded);
    encoder
        .write_image(rgba, w.get(), h.get(), image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    let thumb = WindowThumbnail {
        url: format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(encoded)
        ),
        width: w,
        height: h,
    };
    Ok(serde_json::json!({ "kind": "image", "value": thumb }))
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
    closed_attachments: Arc<Mutex<std::collections::HashSet<u64>>>,
    superseded: Arc<AtomicBool>,
    last_error: Option<String>,
}

struct SurfaceRoute {
    client: Arc<MacEmbeddedClient>,
    attachment: u64,
    is_root: bool,
    /// For independent `TransientPopup` panels (`!is_root`), holds the popup's
    /// pixel origin inside the root capture canvas (`[rel_l, rel_t]`) and the
    /// root canvas dimensions (`[w, h]`) so clicks/moves map accurately.
    popup_canvas_offset: Option<([i32; 2], [u32; 2])>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SurfaceFrameGeom {
    drawable_size: Option<[u32; 2]>,
    crop: [i32; 4],
    has_alpha: bool,
}

struct MainThreadViewer {
    host: MacWindowHost,
    presenter: MacVideoPresenter,
    surfaces: HashMap<(String, u64), MacSurfaceId>,
    surface_groups: HashMap<(String, u64), String>,
    popup_surfaces: HashMap<(String, u64, u64), MacSurfaceId>,
    surface_clients: Arc<Mutex<HashMap<MacSurfaceId, SurfaceRoute>>>,
    last_frames: HashMap<MacSurfaceId, MacDecodedFrame>,
    last_geoms: HashMap<MacSurfaceId, SurfaceFrameGeom>,
    layout_store: Option<Arc<WindowLayoutStore>>,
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
        | MacViewEvent::CloseRequested { surface, .. }
        | MacViewEvent::FilesDropped { surface, .. } => surface,
    }
}

type PendingImeMap = HashMap<(String, u64), (bool, Option<SurfaceRectPx>)>;

thread_local! {
    static MAIN_VIEWER: RefCell<Option<MainThreadViewer>> = const { RefCell::new(None) };
    static PENDING_IME: RefCell<PendingImeMap> = RefCell::new(HashMap::new());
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

fn root_surface_crop(header: &anyremote_session::media::VideoHeader) -> SurfaceRectPx {
    // Match `anyremote-client-core::viewport::Crop::for_frame(header, true)`:
    // for mapped windows, crop strictly to `geometry.client` relative to
    // `capture_origin` so transient DWM border/shadow or owned-popup overhang
    // fluctuations (`header.size` varying by 1–2px) never shift or jitter the
    // aspect-fitted presentation rectangle. Desktop views remain full-frame.
    let crop = anyremote_client_core::viewport::Crop::for_frame(header, true);
    SurfaceRectPx::new(
        crop.origin[0] as i32,
        crop.origin[1] as i32,
        (crop.origin[0] + crop.size[0]) as i32,
        (crop.origin[1] + crop.size[1]) as i32,
    )
}

/// Returns `true` if `surface` was repainted synchronously, or `false` if
/// `MAIN_VIEWER` is currently borrowed and the caller should defer via `run_on_main_thread`.
fn try_repaint_surface_on_main_thread(surface: MacSurfaceId) -> bool {
    MAIN_VIEWER.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return false;
        };
        let Some(viewer) = slot.as_mut() else {
            return true;
        };
        viewer.host.sync_surface_layer_size(surface);
        if let Some(decoded) = viewer.last_frames.get(&surface) {
            let target = PresentTarget {
                surface,
                crop: root_surface_crop(&decoded.header),
                alpha_composed: decoded.frame.has_alpha,
            };
            let _ = viewer
                .presenter
                .present_batch(&decoded.header, &decoded.frame, &[target]);
        }
        true
    })
}

fn repaint_surface_on_main_thread(surface: MacSurfaceId) {
    let _ = try_repaint_surface_on_main_thread(surface);
}

fn present_on_main_thread(
    app_handle: AppHandle,
    profile_id: String,
    decoded: MacDecodedFrame,
    client: Arc<MacEmbeddedClient>,
    layout_store: Arc<WindowLayoutStore>,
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
            let surface_clients: Arc<Mutex<HashMap<MacSurfaceId, SurfaceRoute>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let host = MacWindowHost::with_native_appkit(renderer);
            let routes = surface_clients.clone();
            let repaint_app = app_handle.clone();
            // Event-driven input forwarding: dispatch every AppKit NSEvent immediately
            // to the owning `MacEmbeddedClient` without waiting for the next video frame.
            host.event_queue().set_listener(move |ev| {
                let surface = view_event_surface(&ev);
                let route = routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&surface)
                    .map(|r| {
                        (
                            r.client.clone(),
                            r.attachment,
                            r.is_root,
                            r.popup_canvas_offset,
                        )
                    });
                if let Some((target, attachment, is_root, popup_offset)) = route {
                    if let anyremote_client_macos::MacViewEvent::CloseRequested { .. } = ev {
                        if is_root {
                            let _ = target.detach_attachment(attachment);
                        }
                        return;
                    }
                    if let anyremote_client_macos::MacViewEvent::Resize { surface, .. } = ev {
                        let _ = target.send_attachment_view_event(attachment, ev);
                        if !try_repaint_surface_on_main_thread(surface) {
                            let _ = repaint_app.run_on_main_thread(move || {
                                repaint_surface_on_main_thread(surface);
                            });
                        }
                        return;
                    }
                    if let anyremote_client_macos::MacViewEvent::FilesDropped { paths, .. } = ev {
                        let _ = target.send_dropped_files(paths);
                        return;
                    }
                    let ev = if let Some(([ox, oy], root_sz)) = popup_offset {
                        match ev {
                            anyremote_client_macos::MacViewEvent::PointerButton {
                                surface,
                                button,
                                down,
                                surface_px,
                                ..
                            } => anyremote_client_macos::MacViewEvent::PointerButton {
                                surface,
                                button,
                                down,
                                surface_px: [surface_px[0] + ox, surface_px[1] + oy],
                                surface_size_px: root_sz,
                            },
                            anyremote_client_macos::MacViewEvent::PointerMove {
                                surface,
                                surface_px,
                                ..
                            } => anyremote_client_macos::MacViewEvent::PointerMove {
                                surface,
                                surface_px: [surface_px[0] + ox, surface_px[1] + oy],
                                surface_size_px: root_sz,
                            },
                            anyremote_client_macos::MacViewEvent::Scroll {
                                surface,
                                delta,
                                phase,
                                surface_px,
                                ..
                            } => anyremote_client_macos::MacViewEvent::Scroll {
                                surface,
                                delta,
                                phase,
                                surface_px: [surface_px[0] + ox, surface_px[1] + oy],
                                surface_size_px: root_sz,
                            },
                            other => other,
                        }
                    } else {
                        ev
                    };
                    let _ = target.send_attachment_view_event(attachment, ev);
                }
            });
            *slot = Some(MainThreadViewer {
                host,
                presenter,
                surfaces: HashMap::new(),
                surface_groups: HashMap::new(),
                popup_surfaces: HashMap::new(),
                surface_clients,
                last_frames: HashMap::new(),
                last_geoms: HashMap::new(),
                layout_store: Some(layout_store.clone()),
            });
        }
        let Some(viewer) = slot.as_mut() else {
            return;
        };
        if viewer.layout_store.is_none() {
            viewer.layout_store = Some(layout_store.clone());
        }

        let key = (profile_id.clone(), decoded.header.attachment);
        let root_crop = root_surface_crop(&decoded.header);
        let surface_id = if let Some(&id) = viewer.surfaces.get(&key) {
            id
        } else {
            let w = root_crop.right.saturating_sub(root_crop.left).max(1) as u32;
            let h = root_crop.bottom.saturating_sub(root_crop.top).max(1) as u32;
            let snap = client.snapshot();
            let (app_group, title) = match &decoded.header.mapping {
                anyremote_session::media::ViewMapping::Window { window_id, .. } => {
                    let title = snap
                        .windows
                        .iter()
                        .find(|win| win.window_id == *window_id)
                        .map(|win| win.title.clone())
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| "AnyRemote".into());
                    (format!("win-{window_id}"), title)
                }
                anyremote_session::media::ViewMapping::Desktop { display_id, .. } => {
                    let title = snap
                        .displays
                        .iter()
                        .find(|d| d.display_id == *display_id)
                        .map(|d| d.name.clone())
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| "AnyRemote".into());
                    (format!("desktop-{display_id}"), title)
                }
            };
            let initial_bounds = layout_store
                .resolve_app_placement(
                    &profile_id,
                    "macos-default",
                    &app_group,
                    &std::collections::BTreeSet::new(),
                    None,
                )
                .map(|(_, p)| {
                    VirtualRectPx::new(p.bounds[0], p.bounds[1], p.bounds[2], p.bounds[3])
                })
                .unwrap_or_else(|| VirtualRectPx::new(120, 120, 120 + w as i32, 120 + h as i32));
            let spec = SurfaceSpec {
                title,
                kind: SurfaceKind::Independent,
                alpha_composed: decoded.frame.has_alpha,
                no_activate: false,
                initial_bounds: Some(initial_bounds),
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
            viewer.surfaces.insert(key.clone(), id);
            viewer.surface_groups.insert(key.clone(), app_group);
            let cached_ime = PENDING_IME.with(|cell| cell.borrow().get(&key).copied());
            if let Some((active, caret_in_surface)) = cached_ime {
                viewer
                    .host
                    .sync_surface_ime_context(id, active, caret_in_surface);
            }
            viewer
                .surface_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    id,
                    SurfaceRoute {
                        client: client.clone(),
                        attachment: decoded.header.attachment,
                        is_root: true,
                        popup_canvas_offset: None,
                    },
                );
            // `create_surface` synchronously makes the new window key before its
            // route is installed in `surface_clients`, so notify focus explicitly.
            let _ = client.send_attachment_view_event(
                decoded.header.attachment,
                anyremote_client_macos::MacViewEvent::FocusChanged {
                    surface: id,
                    focused: true,
                },
            );
            id
        };

        let [w, h] = decoded.header.size;
        let mut targets = vec![PresentTarget {
            surface: surface_id,
            crop: root_crop,
            alpha_composed: decoded.frame.has_alpha,
        }];

        // Synchronize independent transient popup surfaces when the remote host
        // reports multi-surface window families (e.g. menus, popovers, dialogs).
        let mut active_popup_keys = std::collections::HashSet::new();
        if let anyremote_session::media::ViewMapping::Window {
            window_id: root_wid,
            geometry: root_geom,
            surfaces: wire_surfaces,
        } = &decoded.header.mapping
            && wire_surfaces.len() > 1
        {
            let root_virtual = viewer
                .host
                .surface_virtual_rect(surface_id)
                .unwrap_or_else(|| VirtualRectPx::new(120, 120, 120 + w as i32, 120 + h as i32));
            let origin_x = root_geom.capture_origin[0];
            let origin_y = root_geom.capture_origin[1];
            for s in wire_surfaces {
                if s.window_id == *root_wid {
                    continue;
                }
                let rel_l = (s.geometry.window[0] - origin_x).clamp(0, w as i32);
                let rel_t = (s.geometry.window[1] - origin_y).clamp(0, h as i32);
                let rel_r = (s.geometry.window[2] - origin_x).clamp(0, w as i32);
                let rel_b = (s.geometry.window[3] - origin_y).clamp(0, h as i32);
                if rel_r <= rel_l || rel_b <= rel_t {
                    continue;
                }
                // Only spawn an independent NSPanel popup when the popup extends near
                // or outside the main root bounds; in-bounds overlays already paint inside root.
                let outside_root = s.geometry.window[0] < root_geom.window[0]
                    || s.geometry.window[1] < root_geom.window[1]
                    || s.geometry.window[2] > root_geom.window[2]
                    || s.geometry.window[3] > root_geom.window[3];
                if !outside_root {
                    continue;
                }
                let pkey = (profile_id.clone(), decoded.header.attachment, s.window_id);
                active_popup_keys.insert(pkey.clone());
                let popup_bounds = VirtualRectPx::new(
                    root_virtual.left + rel_l,
                    root_virtual.top + rel_t,
                    root_virtual.left + rel_r,
                    root_virtual.top + rel_b,
                );
                let popup_sid = if let Some(&sid) = viewer.popup_surfaces.get(&pkey) {
                    let _ = viewer.host.update_surface(
                        sid,
                        &anyremote_client_core::platform::SurfacePatch {
                            bounds: Some(popup_bounds),
                            visible: Some(true),
                            ..Default::default()
                        },
                    );
                    if let Some(route) = viewer
                        .surface_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&sid)
                    {
                        route.popup_canvas_offset = Some(([rel_l, rel_t], [w, h]));
                    }
                    sid
                } else {
                    let pspec = SurfaceSpec {
                        title: String::new(),
                        kind: SurfaceKind::TransientPopup,
                        alpha_composed: decoded.frame.has_alpha,
                        no_activate: true,
                        initial_bounds: Some(popup_bounds),
                        frame_caps: None,
                    };
                    let Ok(sid) = viewer.host.create_surface(&pspec) else {
                        continue;
                    };
                    if let Some(layer) = viewer.host.surface_metal_layer(sid) {
                        viewer.presenter.attach_metal_layer(sid, layer);
                    }
                    viewer.popup_surfaces.insert(pkey, sid);
                    viewer
                        .surface_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            sid,
                            SurfaceRoute {
                                client: client.clone(),
                                attachment: decoded.header.attachment,
                                is_root: false,
                                popup_canvas_offset: Some(([rel_l, rel_t], [w, h])),
                            },
                        );
                    sid
                };
                targets.push(PresentTarget {
                    surface: popup_sid,
                    crop: SurfaceRectPx::new(rel_l, rel_t, rel_r, rel_b),
                    alpha_composed: decoded.frame.has_alpha,
                });
            }
        }
        let stale_popups: Vec<(String, u64, u64)> = viewer
            .popup_surfaces
            .keys()
            .filter(|k| {
                k.0 == profile_id
                    && k.1 == decoded.header.attachment
                    && !active_popup_keys.contains(*k)
            })
            .cloned()
            .collect();
        for pkey in stale_popups {
            if let Some(sid) = viewer.popup_surfaces.remove(&pkey) {
                viewer
                    .surface_clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&sid);
                viewer.presenter.destroy_surface(sid);
                viewer.host.destroy_surface(sid);
            }
        }

        viewer.host.sync_surface_layer_size(surface_id);

        let drawable_size = viewer.host.surface_client_size_px(surface_id);
        let geom = SurfaceFrameGeom {
            drawable_size,
            crop: [
                root_crop.left,
                root_crop.top,
                root_crop.right,
                root_crop.bottom,
            ],
            has_alpha: decoded.frame.has_alpha,
        };
        if viewer.last_geoms.get(&surface_id) != Some(&geom) {
            let src_size = [
                root_crop.right.saturating_sub(root_crop.left).max(1) as u32,
                root_crop.bottom.saturating_sub(root_crop.top).max(1) as u32,
            ];
            let fit =
                drawable_size.map(|ds| anyremote_client_core::viewport::fit_rect(src_size, ds));
            diagnostic!(
                "macOS surface {:?} crop={:?} drawable={:?} fit={:?} alpha={}",
                surface_id,
                geom.crop,
                geom.drawable_size,
                fit,
                geom.has_alpha
            );
            viewer.last_geoms.insert(surface_id, geom);
        }

        let present_res = viewer
            .presenter
            .present_batch(&decoded.header, &decoded.frame, &targets);
        viewer.last_frames.insert(surface_id, decoded);
        match present_res {
            Ok(anyremote_client_core::platform::PresentOutcome::Busy { will_wake: false }) => {
                // Swapchain had all 3 drawables in flight; schedule one deferred
                // main-thread repaint so the latest static frame is never lost.
                let _ = app_handle.run_on_main_thread(move || {
                    repaint_surface_on_main_thread(surface_id);
                });
            }
            Ok(_) => {}
            Err(err) => {
                diagnostic!("macOS present_batch failed: {err:?}");
            }
        }
    });
}

fn toggle_profile_fullscreen_on_main_thread(profile_id: &str) {
    MAIN_VIEWER.with(|cell| {
        if let Some(viewer) = cell.borrow_mut().as_mut() {
            let ids: Vec<MacSurfaceId> = viewer
                .surfaces
                .iter()
                .filter_map(|((pid, _), &sid)| (pid == profile_id).then_some(sid))
                .collect();
            for sid in ids {
                let next = !viewer.host.is_surface_full_screen(sid);
                let _ = viewer.host.set_surface_full_screen(sid, next);
            }
        }
    });
}

fn focus_attachment_surface(profile_id: &str, attachment: u64) {
    MAIN_VIEWER.with(|cell| {
        if let Some(viewer) = cell.borrow_mut().as_mut()
            && let Some(&id) = viewer.surfaces.get(&(profile_id.to_owned(), attachment))
        {
            let _ = viewer.host.focus_surface(id);
        }
    });
}

fn sync_attachment_ime_context_on_main_thread(
    profile_id: &str,
    attachment: u64,
    active: bool,
    caret_in_surface: Option<SurfaceRectPx>,
) {
    let key = (profile_id.to_owned(), attachment);
    PENDING_IME.with(|cell| {
        let mut map = cell.borrow_mut();
        if active {
            map.insert(key.clone(), (true, caret_in_surface));
        } else {
            map.remove(&key);
        }
    });
    MAIN_VIEWER.with(|cell| {
        if let Some(viewer) = cell.borrow_mut().as_mut()
            && let Some(&id) = viewer.surfaces.get(&key)
        {
            viewer
                .host
                .sync_surface_ime_context(id, active, caret_in_surface);
        }
    });
}

fn sync_profile_display_layers_on_main_thread(profile_id: &str) {
    MAIN_VIEWER.with(|cell| {
        if let Some(viewer) = cell.borrow_mut().as_mut() {
            let ids: Vec<MacSurfaceId> = viewer
                .surfaces
                .iter()
                .filter_map(|((pid, _), &sid)| (pid == profile_id).then_some(sid))
                .collect();
            for sid in ids {
                viewer.host.sync_surface_layer_size(sid);
                if let Some(decoded) = viewer.last_frames.get(&sid) {
                    let target = PresentTarget {
                        surface: sid,
                        crop: root_surface_crop(&decoded.header),
                        alpha_composed: decoded.frame.has_alpha,
                    };
                    let _ =
                        viewer
                            .presenter
                            .present_batch(&decoded.header, &decoded.frame, &[target]);
                }
            }
        }
    });
}

fn close_attachment_surface(profile_id: &str, attachment: u64) {
    PENDING_IME.with(|cell| {
        cell.borrow_mut()
            .remove(&(profile_id.to_owned(), attachment));
    });
    MAIN_VIEWER.with(|cell| {
        if let Some(viewer) = cell.borrow_mut().as_mut() {
            let key = (profile_id.to_owned(), attachment);
            if let Some(id) = viewer.surfaces.remove(&key) {
                if let (Some(store), Some(group), Some(rect)) = (
                    viewer.layout_store.as_ref(),
                    viewer.surface_groups.remove(&key),
                    viewer.host.surface_virtual_rect(id),
                ) {
                    store.record_app_placement(
                        &key.0,
                        "macos-default",
                        &group,
                        0,
                        anyremote_client_core::platform::MappedWindowPlacement {
                            bounds: [rect.left, rect.top, rect.right, rect.bottom],
                            maximized: false,
                            minimized: false,
                        },
                    );
                }
                viewer
                    .surface_clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                viewer.last_frames.remove(&id);
                viewer.last_geoms.remove(&id);
                viewer.presenter.destroy_surface(id);
                viewer.host.destroy_surface(id);
            }
            let stale_popups: Vec<(String, u64, u64)> = viewer
                .popup_surfaces
                .keys()
                .filter(|(pid, att, _)| pid == profile_id && *att == attachment)
                .cloned()
                .collect();
            for pkey in stale_popups {
                if let Some(id) = viewer.popup_surfaces.remove(&pkey) {
                    viewer
                        .surface_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    viewer.last_frames.remove(&id);
                    viewer.last_geoms.remove(&id);
                    viewer.presenter.destroy_surface(id);
                    viewer.host.destroy_surface(id);
                }
            }
        }
    });
}

fn close_profile_surfaces(profile_id: &str) {
    PENDING_IME.with(|cell| {
        cell.borrow_mut().retain(|(pid, _), _| pid != profile_id);
    });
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
                    if let (Some(store), Some(group), Some(rect)) = (
                        viewer.layout_store.as_ref(),
                        viewer.surface_groups.remove(&key),
                        viewer.host.surface_virtual_rect(id),
                    ) {
                        store.record_app_placement(
                            &key.0,
                            "macos-default",
                            &group,
                            0,
                            anyremote_client_core::platform::MappedWindowPlacement {
                                bounds: [rect.left, rect.top, rect.right, rect.bottom],
                                maximized: false,
                                minimized: false,
                            },
                        );
                    }
                    viewer
                        .surface_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    viewer.last_frames.remove(&id);
                    viewer.last_geoms.remove(&id);
                    viewer.presenter.destroy_surface(id);
                    viewer.host.destroy_surface(id);
                }
            }
            let stale_popups: Vec<(String, u64, u64)> = viewer
                .popup_surfaces
                .keys()
                .filter(|(pid, _, _)| pid == profile_id)
                .cloned()
                .collect();
            for key in stale_popups {
                if let Some(id) = viewer.popup_surfaces.remove(&key) {
                    viewer
                        .surface_clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    viewer.last_frames.remove(&id);
                    viewer.last_geoms.remove(&id);
                    viewer.presenter.destroy_surface(id);
                    viewer.host.destroy_surface(id);
                }
            }
        }
    });
}

fn shutdown_main_thread_viewer() {
    PENDING_IME.with(|cell| cell.borrow_mut().clear());
    MAIN_VIEWER.with(|cell| {
        if let Some(mut viewer) = cell.borrow_mut().take() {
            viewer
                .surface_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            for (_, id) in viewer.surfaces.drain() {
                viewer.last_frames.remove(&id);
                viewer.last_geoms.remove(&id);
                viewer.presenter.destroy_surface(id);
                viewer.host.destroy_surface(id);
            }
            for (_, id) in viewer.popup_surfaces.drain() {
                viewer.last_frames.remove(&id);
                viewer.last_geoms.remove(&id);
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
    layout_store: Arc<WindowLayoutStore>,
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
    pub(crate) fn new(config_dir: PathBuf, layout_store: Arc<WindowLayoutStore>) -> Self {
        Self {
            store: ProfileStore::new(config_dir.clone()),
            config_dir,
            layout_store,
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
            let mut close_apps = std::collections::BTreeMap::new();
            for app_info in &snap.apps {
                // Match `anyremote_client_core::directory_projection::project_remote_directory`
                // (`{backend_id}-app-{app_id}`) so UI close buttons resolve cleanly.
                let ui_app_id = format!("{backend_id}-app-{}", app_info.app_id);
                close_apps.insert(
                    ui_app_id,
                    format!("{backend_id}::close-app::{}", app_info.app_id),
                );
            }
            let launchers: Vec<LaunchEntry> = snap
                .launchers
                .iter()
                .map(|l| LaunchEntry {
                    token: format!("{backend_id}::launcher::{}", l.id),
                    label: l.label.clone(),
                })
                .collect();
            let commands = RemoteCommands {
                launchers,
                launcher_windows: std::collections::BTreeMap::new(),
                launch_scope: snap.remote_allowed.then(|| backend_id.clone()),
                app_search: snap.app_search,
                launch_by_path: false,
                close_apps,
                return_control: None,
            };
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
                commands,
                tray_state: TrayCatalogState::Unsupported,
                exchange: None,
                microphone: None,
                session_audio: Some(SessionAudioView {
                    supported: snap.session_audio_supported,
                    allowed: snap.session_audio_allowed,
                }),
                session_microphone: Some(SessionMicrophoneView {
                    supported: snap.session_mic_supported,
                    allowed: entry.profile.allow_microphone,
                    demanded: snap.session_mic_demanded,
                    capturing: snap.session_mic_capturing,
                    error: None,
                }),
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
            let mapped_window_ids: std::collections::HashSet<u64> = snap
                .attachments
                .iter()
                .filter_map(|a| a.target.window_id())
                .collect();
            for win_item in projected.windows {
                let is_mapped = win_item.mapped
                    || parse_window_ui_id(&win_item.id)
                        .is_some_and(|(_, wid)| mapped_window_ids.contains(&wid));
                if is_mapped {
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
        let microphone_device_id = app
            .try_state::<crate::settings::AppSettings>()
            .and_then(|s| s.microphone_device_id());
        let config = MacClientConfig {
            address,
            identity_path: profile.identity_path.clone(),
            device_name: Some(local_macos_device_name()),
            modifier_policy: ModifierPolicy::SwapCommandAndControl,
            auto_reconnect: profile.auto_connect,
            microphone_device_id,
        };
        let app_handle = app.clone();
        let profile_id = profile.id.clone();
        let sessions_ref = self.sessions.clone();
        let layout_store_cb = self.layout_store.clone();
        let client_slot: Arc<Mutex<Option<Arc<MacEmbeddedClient>>>> = Arc::new(Mutex::new(None));
        let client_slot_cb = client_slot.clone();
        let pending_frames: Arc<Mutex<HashMap<u64, MacDecodedFrame>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed_attachments: Arc<Mutex<std::collections::HashSet<u64>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));
        let closed_attachments_session = closed_attachments.clone();
        let superseded = Arc::new(AtomicBool::new(false));
        let superseded_session = superseded.clone();
        let present_scheduled = Arc::new(AtomicBool::new(false));

        let client = Arc::new(
            MacEmbeddedClient::spawn(config, move |event| {
                if superseded.load(Ordering::Acquire) {
                    return;
                }
                match event {
                MacEmbeddedEvent::Directory(dir) => {
                    if dir.connected
                        && let Some(entry) = sessions_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_mut(&profile_id)
                    {
                        entry.last_error = None;
                    }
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
                    if closed_attachments
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&decoded.header.attachment)
                    {
                        return;
                    }
                    let Some(client_arc) = client_slot_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    else {
                        return;
                    };
                    pending_frames
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(decoded.header.attachment, *decoded);
                    if !present_scheduled.swap(true, Ordering::AcqRel) {
                        let pid = profile_id.clone();
                        let app_present = app_handle.clone();
                        let ls = layout_store_cb.clone();
                        let queue = pending_frames.clone();
                        let closed = closed_attachments.clone();
                        let scheduled = present_scheduled.clone();
                        let superseded_present = superseded.clone();
                        if app_handle
                            .run_on_main_thread(move || {
                                scheduled.store(false, Ordering::Release);
                                if superseded_present.load(Ordering::Acquire) {
                                    return;
                                }
                                let batch: Vec<MacDecodedFrame> = {
                                    let mut map = queue.lock().unwrap_or_else(|e| e.into_inner());
                                    map.drain().map(|(_, frame)| frame).collect()
                                };
                                let retired = closed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                for frame in batch {
                                    if retired.contains(&frame.header.attachment) {
                                        continue;
                                    }
                                    present_on_main_thread(
                                        app_present.clone(),
                                        pid.clone(),
                                        frame,
                                        client_arc.clone(),
                                        ls.clone(),
                                    );
                                }
                            })
                            .is_err()
                        {
                            present_scheduled.store(false, Ordering::Release);
                        }
                    }
                }
                MacEmbeddedEvent::AttachmentClosed(attachment) => {
                    closed_attachments
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(attachment);
                    pending_frames
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&attachment);
                    let pid = profile_id.clone();
                    let _ = app_handle.run_on_main_thread(move || {
                        close_attachment_surface(&pid, attachment);
                    });
                }
                MacEmbeddedEvent::FocusAttachment(attachment) => {
                    let pid = profile_id.clone();
                    let _ = app_handle.run_on_main_thread(move || {
                        focus_attachment_surface(&pid, attachment);
                    });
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
                MacEmbeddedEvent::ImeContextChanged {
                    attachment,
                    active,
                    caret_in_surface,
                } => {
                    let pid = profile_id.clone();
                    let _ = app_handle.run_on_main_thread(move || {
                        sync_attachment_ime_context_on_main_thread(
                            &pid,
                            attachment,
                            active,
                            caret_in_surface,
                        );
                    });
                }
                MacEmbeddedEvent::DisplayChanged => {
                    let pid = profile_id.clone();
                    let _ = app_handle.run_on_main_thread(move || {
                        sync_profile_display_layers_on_main_thread(&pid);
                    });
                }
                MacEmbeddedEvent::Disconnected(reason) => {
                    diagnostic!("macOS remote {} disconnected: {}", profile_id, reason);
                    closed_attachments
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    pending_frames
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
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
            }})
            .map_err(|e| format!("{e:#}"))?,
        );
        *client_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(client.clone());

        // Retire any previous session for this profile BEFORE connecting the
        // replacement so the old session's async Disconnected / DecodedFrame
        // callbacks cannot close the new session's windows or overwrite its error.
        let replaced = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                profile.id.clone(),
                ManagedSession {
                    profile: profile.clone(),
                    client: client.clone(),
                    closed_attachments: closed_attachments_session,
                    superseded: superseded_session,
                    last_error: None,
                },
            );
        if let Some(old) = replaced {
            old.superseded.store(true, Ordering::Release);
            let _ = old.client.disconnect();
            let pid_close = profile.id;
            let _ = app.run_on_main_thread(move || {
                close_profile_surfaces(&pid_close);
            });
        }
        let _ = client.set_session_audio(profile.allow_audio);
        if profile.allow_microphone {
            let _ = client.set_microphone(true);
        }
        if connect_now {
            client.connect().map_err(|e| format!("{e:#}"))?;
        }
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

    pub(crate) fn close_display_by_ui_id(&self, ui_display_id: &str) -> Result<(), String> {
        diagnostic!("macOS close_display_by_ui_id: {}", ui_display_id);
        let (profile_id, display_id) = parse_display_ui_id(ui_display_id)
            .ok_or_else(|| format!("invalid macOS remote display id: {ui_display_id}"))?;
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = guard
            .get(profile_id)
            .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
        session
            .client
            .close_display(display_id)
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) fn set_session_audio(&self, profile_id: &str, enabled: bool) -> Result<(), String> {
        self.store.set_allow_audio(profile_id, enabled)?;
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = guard
            .get_mut(profile_id)
            .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
        session.profile.allow_audio = enabled;
        session
            .client
            .set_session_audio(enabled)
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) fn set_session_microphone(
        &self,
        profile_id: &str,
        enabled: bool,
    ) -> Result<(), String> {
        self.store.set_allow_microphone(profile_id, enabled)?;
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = guard
            .get_mut(profile_id)
            .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
        session.profile.allow_microphone = enabled;
        session
            .client
            .set_microphone(enabled)
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) fn sync_microphone_device(&self, device_id: Option<String>) {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        for session in guard.values() {
            let _ = session.client.set_microphone_device(device_id.clone());
        }
    }

    pub(crate) fn close_window_by_ui_id(&self, ui_window_id: &str) -> Result<(), String> {
        let (profile_id, window_id) = parse_window_ui_id(ui_window_id)
            .ok_or_else(|| format!("invalid macOS remote window id: {ui_window_id}"))?;
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = guard
            .get(profile_id)
            .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
        session
            .client
            .unmap_window(window_id)
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) fn run_command_by_token(&self, token: &str) -> Result<(), String> {
        if let Some((profile_id, rest)) = token.split_once("::launcher::") {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let session = guard
                .get(profile_id)
                .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
            return session
                .client
                .launch(rest.to_owned())
                .map_err(|e| format!("{e:#}"));
        }
        if let Some((profile_id, app_id_str)) = token.split_once("::close-app::") {
            let app_id: u64 = app_id_str
                .parse()
                .map_err(|_| format!("invalid app id in token: {token}"))?;
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let session = guard
                .get(profile_id)
                .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?;
            return session
                .client
                .close_app(app_id)
                .map_err(|e| format!("{e:#}"));
        }
        Err("当前连接不提供此操作。".into())
    }

    pub(crate) async fn search_applications(
        &self,
        scope: &str,
        query: String,
    ) -> Result<ApplicationSearch, String> {
        let client = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(scope)
                .map(|s| s.client.clone())
                .ok_or_else(|| format!("unknown remote profile: {scope}"))?
        };
        let (apps, truncated) = client
            .search_applications(query)
            .await
            .map_err(|e| format!("{e:#}"))?;
        let applications = apps
            .into_iter()
            .map(|a| LaunchEntry {
                token: format!("{scope}::launcher::{}", a.id),
                label: a.label,
            })
            .collect();
        Ok(ApplicationSearch {
            applications,
            truncated,
        })
    }

    pub(crate) fn launch_application(
        &self,
        scope: &str,
        target: LaunchTarget,
    ) -> Result<String, String> {
        match target {
            LaunchTarget::Launcher { token } => {
                self.run_command_by_token(&token)?;
                Ok(scope.to_owned())
            }
            LaunchTarget::Path { .. } => Err("当前 macOS 远端不支持按路径直接启动。".into()),
        }
    }

    pub(crate) async fn read_window_asset(
        &self,
        ui_window_id: &str,
        kind: anyremote_session::WindowAssetKind,
    ) -> Result<serde_json::Value, String> {
        use base64::Engine as _;

        if let Some((profile_id, launcher_id)) = ui_window_id.split_once("::launcher::") {
            let client = {
                let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .get(profile_id)
                    .map(|s| s.client.clone())
                    .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?
            };
            let bitmap = client
                .read_launcher_icon(launcher_id.to_owned())
                .await
                .map_err(|e| format!("{e:#}"))?;
            let Some(bitmap) = bitmap else {
                return Ok(serde_json::json!({ "kind": "unavailable" }));
            };
            return encode_rgba_artwork(bitmap.width, bitmap.height, &bitmap.rgba);
        }

        let (profile_id, window_id) = parse_window_ui_id(ui_window_id)
            .ok_or_else(|| format!("invalid macOS remote window id: {ui_window_id}"))?;
        let client = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(profile_id)
                .map(|s| s.client.clone())
                .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?
        };
        let asset = client
            .read_window_asset(window_id, kind)
            .await
            .map_err(|e| format!("{e:#}"))?;
        match asset {
            anyremote_session::WindowAsset::Icon(bitmap) => {
                encode_rgba_artwork(bitmap.width, bitmap.height, &bitmap.rgba)
            }
            anyremote_session::WindowAsset::Thumbnail(png) => {
                let width = std::num::NonZeroU32::new(png.width).ok_or("无效的图像宽度。")?;
                let height = std::num::NonZeroU32::new(png.height).ok_or("无效的图像高度。")?;
                let thumb = WindowThumbnail {
                    url: format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(&png.png)
                    ),
                    width,
                    height,
                };
                Ok(serde_json::json!({ "kind": "image", "value": thumb }))
            }
            _ => Ok(serde_json::json!({ "kind": "unavailable" })),
        }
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
        let (client, closed_attachments) = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(profile_id)
                .map(|s| (s.client.clone(), s.closed_attachments.clone()))
                .ok_or_else(|| format!("unknown remote profile: {profile_id}"))?
        };
        let snap = client.snapshot();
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
                let to_close: Vec<u64> = snap
                    .attachments
                    .iter()
                    .filter(|att| {
                        !matches!(
                            att.target,
                            anyremote_session::ViewTarget::Desktop { display_id: d } if d == display_id
                        )
                    })
                    .map(|att| att.id)
                    .collect();
                if !to_close.is_empty() {
                    let mut retired = closed_attachments.lock().unwrap_or_else(|e| e.into_inner());
                    for &att_id in &to_close {
                        retired.insert(att_id);
                    }
                    let pid_owned = profile_id.to_owned();
                    let _ = app.run_on_main_thread(move || {
                        for att_id in to_close {
                            close_attachment_surface(&pid_owned, att_id);
                        }
                    });
                }
                client
                    .open_display(display_id)
                    .map_err(|e| format!("{e:#}"))
            }
            "window" => {
                let window_id = target_id
                    .or_else(|| snap.windows.first().map(|w| w.window_id))
                    .ok_or_else(|| "remote host has no visible windows".to_owned())?;
                let to_close: Vec<u64> = snap
                    .attachments
                    .iter()
                    .filter(|att| att.target.window_id() != Some(window_id))
                    .map(|att| att.id)
                    .collect();
                if !to_close.is_empty() {
                    let mut retired = closed_attachments.lock().unwrap_or_else(|e| e.into_inner());
                    for &att_id in &to_close {
                        retired.insert(att_id);
                    }
                    let pid_owned = profile_id.to_owned();
                    let _ = app.run_on_main_thread(move || {
                        for att_id in to_close {
                            close_attachment_surface(&pid_owned, att_id);
                        }
                    });
                }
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
            session.superseded.store(true, Ordering::Release);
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
    apply_bundle_defaults(&mut draft, |identity| {
        remotes.store_managed_identity(identity)
    })?;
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
        session.superseded.store(true, Ordering::Release);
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
pub(crate) fn toggle_remote_fullscreen(
    app: AppHandle,
    view: WebviewWindow,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let pid = id;
    app.run_on_main_thread(move || {
        toggle_profile_fullscreen_on_main_thread(&pid);
    })
    .map_err(|e| format!("failed to dispatch fullscreen toggle: {e}"))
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
    let target = parse_pairing_target(&draft)?;

    let paired = pair_online(
        target.address,
        &target.code,
        target.expected_fingerprint.as_deref(),
        &local_macos_device_name(),
    )
    .await
    .map_err(format_pairing_error)?;

    let identity_path = remotes.store_managed_identity(&paired.identity)?;
    let chosen_name = choose_paired_profile_name(
        &draft.name,
        target.uri_name,
        paired.server_name,
        target.address,
    );

    let profile_draft = ProfileDraft {
        name: chosen_name,
        address: target.address.to_string(),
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
