//! Persisted per-remote, per-display-topology client window placement store.
//!
//! Each remote profile remembers mapped window positions separately for every
//! client monitor setup (e.g. Surface built-in display alone, Surface + VR
//! glasses, or dual-4K workstation), keyed by monitor hardware identity,
//! physical bounds, and DPI.

use anyremote_client_core::platform::MappedWindowPlacement;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const STORE_FILE: &str = "window-layouts.json";
const MAX_SLOTS_PER_APP: usize = 8;
const MAX_APPS_PER_TOPOLOGY: usize = 256;
const MAX_TOPOLOGIES_PER_REMOTE: usize = 32;
const CASCADE_STEP_PX: i32 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedWindowPlacement {
    pub bounds: [i32; 4],
    pub maximized: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TopologyLayouts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktop_monitor: Option<[i32; 4]>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    app_slots: BTreeMap<String, Vec<SavedWindowPlacement>>,
    #[serde(default)]
    updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteLayouts {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    topologies: BTreeMap<String, TopologyLayouts>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedLayouts {
    #[serde(default)]
    version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    remotes: BTreeMap<String, RemoteLayouts>,
}

pub(crate) struct WindowLayoutStore {
    path: PathBuf,
    state: Mutex<PersistedLayouts>,
}

impl WindowLayoutStore {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        let path = config_dir.join(STORE_FILE);
        let state = load_file(&path);
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    pub(crate) fn desktop_monitor(&self, remote_id: &str, topology_key: &str) -> Option<[i32; 4]> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .remotes
            .get(remote_id)
            .and_then(|r| r.topologies.get(topology_key))
            .and_then(|t| t.desktop_monitor)
    }

    pub(crate) fn record_desktop_monitor(
        &self,
        remote_id: &str,
        topology_key: &str,
        monitor_bounds: [i32; 4],
    ) {
        if remote_id.is_empty() || topology_key.is_empty() {
            return;
        }
        let snapshot = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = unix_now_ms();
            let remote = guard.remotes.entry(remote_id.to_owned()).or_default();
            let topo = remote
                .topologies
                .entry(topology_key.to_owned())
                .or_default();
            if topo.desktop_monitor == Some(monitor_bounds) {
                return;
            }
            topo.desktop_monitor = Some(monitor_bounds);
            topo.updated_at_ms = now;
            prune_remote_topologies(remote);
            guard.version = 1;
            guard.clone()
        };
        save_file(&self.path, &snapshot);
    }

    /// Resolves a remembered placement and slot index for `app_group_id` under
    /// `topology_key`, avoiding slots already occupied by other open windows of
    /// the same app. When `topology_key` has never seen `app_group_id`, falls
    /// back to the most recent placement from another topology (keeping size
    /// and maximized state centered within `fallback_work_area`).
    pub(crate) fn resolve_app_placement(
        &self,
        remote_id: &str,
        topology_key: &str,
        app_group_id: &str,
        occupied_slots: &BTreeSet<usize>,
        fallback_work_area: Option<[i32; 4]>,
    ) -> Option<(usize, MappedWindowPlacement)> {
        if remote_id.is_empty() || topology_key.is_empty() || app_group_id.is_empty() {
            return None;
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let remote = guard.remotes.get(remote_id)?;

        if let Some(slots) = remote
            .topologies
            .get(topology_key)
            .and_then(|t| t.app_slots.get(app_group_id))
            && !slots.is_empty()
        {
            if let Some((idx, saved)) = slots
                .iter()
                .enumerate()
                .find(|(idx, _)| !occupied_slots.contains(idx))
            {
                return Some((
                    idx,
                    MappedWindowPlacement {
                        bounds: saved.bounds,
                        maximized: saved.maximized,
                        minimized: false,
                    },
                ));
            }
            // All saved slots for this app are currently open: cascade slightly
            // from the last slot so a new sibling window does not completely cover it.
            let last = slots.last()?;
            let next_idx = slots.len().min(MAX_SLOTS_PER_APP - 1);
            let step = CASCADE_STEP_PX * ((occupied_slots.len() as i32).clamp(1, 6));
            let [l, t, r, b] = last.bounds;
            return Some((
                next_idx,
                MappedWindowPlacement {
                    bounds: [
                        l.saturating_add(step),
                        t.saturating_add(step),
                        r.saturating_add(step),
                        b.saturating_add(step),
                    ],
                    maximized: last.maximized,
                    minimized: false,
                },
            ));
        }

        // Cross-topology fallback: borrow preferred size & maximized state from
        // the most recently used topology and center it in the active work area.
        let best = remote
            .topologies
            .values()
            .filter_map(|t| t.app_slots.get(app_group_id)?.first().copied())
            .max_by_key(|s| s.updated_at_ms)?;
        let work = fallback_work_area?;
        let bounds = center_size_in_work(best.bounds, work)?;
        Some((
            0,
            MappedWindowPlacement {
                bounds,
                maximized: best.maximized,
                minimized: false,
            },
        ))
    }

    /// Resolves the exact remembered placement for `(app_group_id, slot_idx)`
    /// under `topology_key` without falling back to any other display topology.
    /// Used when live monitors change (e.g. unplugging VR glasses -> built-in
    /// screen) so windows return to that topology's saved layout (including
    /// maximized state) without disturbing windows on unseen topologies.
    pub(crate) fn resolve_exact_slot_placement(
        &self,
        remote_id: &str,
        topology_key: &str,
        app_group_id: &str,
        slot_idx: usize,
    ) -> Option<MappedWindowPlacement> {
        if remote_id.is_empty() || topology_key.is_empty() || app_group_id.is_empty() {
            return None;
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let slots = guard
            .remotes
            .get(remote_id)?
            .topologies
            .get(topology_key)?
            .app_slots
            .get(app_group_id)?;
        let saved = slots.get(slot_idx).or_else(|| slots.first())?;
        Some(MappedWindowPlacement {
            bounds: saved.bounds,
            maximized: saved.maximized,
            minimized: false,
        })
    }

    pub(crate) fn record_app_placement(
        &self,
        remote_id: &str,
        topology_key: &str,
        app_group_id: &str,
        slot_idx: usize,
        placement: MappedWindowPlacement,
    ) {
        if remote_id.is_empty() || topology_key.is_empty() || app_group_id.is_empty() {
            return;
        }
        let [l, t, r, b] = placement.bounds;
        if r <= l || b <= t {
            return;
        }
        let slot_idx = slot_idx.min(MAX_SLOTS_PER_APP - 1);
        let snapshot = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = unix_now_ms();
            let remote = guard.remotes.entry(remote_id.to_owned()).or_default();
            let topo = remote
                .topologies
                .entry(topology_key.to_owned())
                .or_default();
            let slots = topo.app_slots.entry(app_group_id.to_owned()).or_default();
            if let Some(existing) = slots.get(slot_idx)
                && existing.bounds == placement.bounds
                && existing.maximized == placement.maximized
            {
                return;
            }
            let entry = SavedWindowPlacement {
                bounds: placement.bounds,
                maximized: placement.maximized,
                updated_at_ms: now,
            };
            if slot_idx < slots.len() {
                slots[slot_idx] = entry;
            } else {
                slots.push(entry);
            }
            if slots.len() > MAX_SLOTS_PER_APP {
                slots.truncate(MAX_SLOTS_PER_APP);
            }
            topo.updated_at_ms = now;
            prune_topology_apps(topo);
            prune_remote_topologies(remote);
            guard.version = 1;
            guard.clone()
        };
        save_file(&self.path, &snapshot);
    }

    pub(crate) fn remove_remote(&self, remote_id: &str) {
        let snapshot = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.remotes.remove(remote_id).is_none() {
                return;
            }
            guard.clone()
        };
        save_file(&self.path, &snapshot);
    }
}

fn center_size_in_work(saved: [i32; 4], work: [i32; 4]) -> Option<[i32; 4]> {
    let w = saved[2].checked_sub(saved[0]).filter(|v| *v > 0)?;
    let h = saved[3].checked_sub(saved[1]).filter(|v| *v > 0)?;
    let aw = work[2].checked_sub(work[0]).filter(|v| *v > 0)?;
    let ah = work[3].checked_sub(work[1]).filter(|v| *v > 0)?;
    let cw = w.min(aw);
    let ch = h.min(ah);
    let left = work[0] + (aw - cw) / 2;
    let top = work[1] + (ah - ch) / 2;
    Some([left, top, left + cw, top + ch])
}

fn prune_topology_apps(topo: &mut TopologyLayouts) {
    while topo.app_slots.len() > MAX_APPS_PER_TOPOLOGY {
        let oldest = topo
            .app_slots
            .iter()
            .min_by_key(|(_, slots)| {
                slots
                    .iter()
                    .map(|s| s.updated_at_ms)
                    .max()
                    .unwrap_or_default()
            })
            .map(|(k, _)| k.clone());
        if let Some(key) = oldest {
            topo.app_slots.remove(&key);
        } else {
            break;
        }
    }
}

fn prune_remote_topologies(remote: &mut RemoteLayouts) {
    while remote.topologies.len() > MAX_TOPOLOGIES_PER_REMOTE {
        let oldest = remote
            .topologies
            .iter()
            .min_by_key(|(_, t)| t.updated_at_ms)
            .map(|(k, _)| k.clone());
        if let Some(key) = oldest {
            remote.topologies.remove(&key);
        } else {
            break;
        }
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn load_file(path: &Path) -> PersistedLayouts {
    let Ok(bytes) = fs::read(path) else {
        return PersistedLayouts::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_file(path: &Path, data: &PersistedLayouts) {
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = fs::create_dir_all(parent);
    let Ok(bytes) = serde_json::to_vec_pretty(data) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Ok(mut file) = fs::File::create(&tmp)
        && file.write_all(&bytes).is_ok()
        && file.sync_all().is_ok()
    {
        drop(file);
        let _ = fs::rename(&tmp, path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

/// Extracts a stable, port-independent display hardware model token from a
/// Windows `DISPLAY_DEVICEW.DeviceID` (e.g. `MONITOR\MSN1234\{guid}` -> `MSN1234`
/// or `\\?\DISPLAY#XRL0001#...` -> `XRL0001`), falling back cleanly to device name.
pub(crate) fn normalize_monitor_identity(device_id: &str, fallback_name: &str) -> String {
    let trimmed = device_id.trim();
    if let Some(rest) = trimmed
        .strip_prefix("MONITOR\\")
        .or_else(|| trimmed.strip_prefix("monitor\\"))
        && let Some(model) = rest.split('\\').next().filter(|s| !s.is_empty())
    {
        return sanitize_id_token(model);
    }
    if let Some(idx) = trimmed.to_ascii_uppercase().find("DISPLAY#") {
        let rest = &trimmed[idx + "DISPLAY#".len()..];
        if let Some(model) = rest.split('#').next().filter(|s| !s.is_empty()) {
            return sanitize_id_token(model);
        }
    }
    let clean_fallback = fallback_name.trim().trim_start_matches(r"\\.\");
    if !clean_fallback.is_empty() {
        sanitize_id_token(clean_fallback)
    } else {
        "DISPLAY".to_owned()
    }
}

fn sanitize_id_token(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if cleaned.is_empty() {
        "DISPLAY".to_owned()
    } else {
        cleaned.to_ascii_uppercase()
    }
}

pub(crate) fn format_topology_key(mut entries: Vec<(String, [i32; 4], u32)>) -> String {
    entries.sort_by(|a, b| (a.1, a.2, &a.0).cmp(&(b.1, b.2, &b.0)));
    entries
        .into_iter()
        .map(|(id, [l, t, r, b], dpi)| format!("{id}:{l},{t},{r},{b}@{dpi}"))
        .collect::<Vec<_>>()
        .join(";")
}

/// Captures the active client monitor topology signature, incorporating each
/// attached display's hardware identity (so e.g. Surface built-in display,
/// VR glasses, and desktop monitors keep distinct layouts), physical bounds,
/// and DPI.
#[cfg(windows)]
pub(crate) fn current_topology_key() -> String {
    use windows::Win32::{
        Foundation::{LPARAM, POINT, RECT},
        Graphics::Gdi::{
            DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC,
            HMONITOR, MONITORINFOEXW,
        },
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    };
    use windows::core::{BOOL, PCWSTR};

    unsafe extern "system" fn collect_monitor(
        monitor: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` points to the stack-local Vec owned by `current_topology_key`.
        let list = unsafe { &mut *(data.0 as *mut Vec<(String, [i32; 4], u32)>) };
        let mut info = MONITORINFOEXW {
            monitorInfo: windows::Win32::Graphics::Gdi::MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: `info` has valid cbSize for `MONITORINFOEXW`.
        if !unsafe { GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast()) }.as_bool()
        {
            return BOOL(1);
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: read-only per-monitor DPI query for enumerated HMONITOR.
        let dpi = if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
            .is_ok()
            && dpi_x > 0
        {
            dpi_x
        } else {
            96
        };
        let sz_end = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let adapter_name = String::from_utf16_lossy(&info.szDevice[..sz_end]);
        let mut dev = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: query attached monitor hardware ID on the enumerated display adapter.
        let monitor_id =
            if unsafe { EnumDisplayDevicesW(PCWSTR(info.szDevice.as_ptr()), 0, &mut dev, 0) }
                .as_bool()
            {
                let id_end = dev
                    .DeviceID
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(dev.DeviceID.len());
                let raw_id = String::from_utf16_lossy(&dev.DeviceID[..id_end]);
                normalize_monitor_identity(&raw_id, &adapter_name)
            } else {
                normalize_monitor_identity("", &adapter_name)
            };
        let r = info.monitorInfo.rcMonitor;
        list.push((monitor_id, [r.left, r.top, r.right, r.bottom], dpi));
        let _ = POINT::default();
        BOOL(1)
    }

    let mut entries: Vec<(String, [i32; 4], u32)> = Vec::new();
    // SAFETY: synchronous read-only monitor enumeration with valid stack callback pointer.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&mut entries as *mut _ as isize),
        )
    };
    format_topology_key(entries)
}

#[cfg(not(windows))]
#[allow(dead_code)]
pub(crate) fn current_topology_key() -> String {
    "default".to_owned()
}

/// Returns the work area (`rcWork`) of the monitor currently under the cursor.
#[cfg(windows)]
pub(crate) fn cursor_monitor_work_area() -> Option<[i32; 4]> {
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        UI::WindowsAndMessaging::GetCursorPos,
    };

    let mut cursor = POINT::default();
    // SAFETY: read-only pointer and monitor work-area query.
    let monitor = unsafe {
        let _ = GetCursorPos(&mut cursor);
        MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is initialized with `cbSize`.
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let w = info.rcWork;
        Some([w.left, w.top, w.right, w.bottom])
    } else {
        None
    }
}

#[cfg(not(windows))]
#[allow(dead_code)]
pub(crate) fn cursor_monitor_work_area() -> Option<[i32; 4]> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_surface_and_vr_monitor_hardware_ids() {
        assert_eq!(
            normalize_monitor_identity(
                r"MONITOR\MSN1234\{4d36e96e-e325-11ce-bfc1}",
                r"\\.\DISPLAY1"
            ),
            "MSN1234"
        );
        assert_eq!(
            normalize_monitor_identity(
                r"\\?\DISPLAY#XRL0001#4&123456&0&UID256#{e6f07b5f}",
                r"\\.\DISPLAY2"
            ),
            "XRL0001"
        );
        assert_eq!(normalize_monitor_identity("", r"\\.\DISPLAY1"), "DISPLAY1");
    }

    #[test]
    fn isolates_layouts_by_monitor_topology_and_assigns_multi_window_slots() {
        let dir = tempfile::tempdir().unwrap();
        let store = WindowLayoutStore::new(dir.path().to_path_buf());
        let surface_only = format_topology_key(vec![("MSN1234".into(), [0, 0, 2880, 1920], 192)]);
        let surface_plus_vr = format_topology_key(vec![
            ("MSN1234".into(), [0, 0, 2880, 1920], 192),
            ("XRL0001".into(), [2880, 0, 4800, 1080], 96),
        ]);

        let p_surface = MappedWindowPlacement {
            bounds: [100, 100, 1500, 1100],
            maximized: false,
            minimized: false,
        };
        let p_vr = MappedWindowPlacement {
            bounds: [2920, 40, 4760, 1020],
            maximized: true,
            minimized: false,
        };
        store.record_app_placement("r1", &surface_only, "app-chrome", 0, p_surface);
        store.record_app_placement("r1", &surface_plus_vr, "app-chrome", 0, p_vr);
        store.record_desktop_monitor("r1", &surface_plus_vr, [2880, 0, 4800, 1080]);

        // Reload from disk to verify persistence.
        let reloaded = WindowLayoutStore::new(dir.path().to_path_buf());
        assert_eq!(
            reloaded.resolve_app_placement(
                "r1",
                &surface_only,
                "app-chrome",
                &BTreeSet::new(),
                None
            ),
            Some((0, p_surface))
        );
        assert_eq!(
            reloaded.resolve_app_placement(
                "r1",
                &surface_plus_vr,
                "app-chrome",
                &BTreeSet::new(),
                None
            ),
            Some((0, p_vr))
        );
        assert_eq!(
            reloaded.desktop_monitor("r1", &surface_plus_vr),
            Some([2880, 0, 4800, 1080])
        );

        // Opening a second window of the same app while slot 0 is occupied cascades cleanly.
        let mut occupied = BTreeSet::new();
        occupied.insert(0);
        let (slot1, cascaded) = reloaded
            .resolve_app_placement("r1", &surface_only, "app-chrome", &occupied, None)
            .unwrap();
        assert_eq!(slot1, 1);
        assert_eq!(cascaded.bounds, [132, 132, 1532, 1132]);

        // Unseen topology falls back to preferred size centered in active work area.
        let unseen = format_topology_key(vec![("DEL42A0".into(), [0, 0, 1920, 1080], 96)]);
        let (fallback_slot, fallback) = reloaded
            .resolve_app_placement(
                "r1",
                &unseen,
                "app-chrome",
                &BTreeSet::new(),
                Some([0, 0, 1920, 1040]),
            )
            .unwrap();
        assert_eq!(fallback_slot, 0);
        assert!(fallback.bounds[0] >= 0 && fallback.bounds[2] <= 1920);
        assert!(fallback.bounds[1] >= 0 && fallback.bounds[3] <= 1040);

        // Exact slot lookup restores topology-specific maximized vs tiled states
        // on live monitor switches and returns None for unseen topologies.
        assert_eq!(
            reloaded.resolve_exact_slot_placement("r1", &surface_only, "app-chrome", 0),
            Some(p_surface)
        );
        assert_eq!(
            reloaded.resolve_exact_slot_placement("r1", &surface_plus_vr, "app-chrome", 0),
            Some(p_vr)
        );
        assert_eq!(
            reloaded.resolve_exact_slot_placement("r1", &unseen, "app-chrome", 0),
            None
        );
    }
}
