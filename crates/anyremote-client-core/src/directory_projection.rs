//! Cross-platform directory projection converting raw `ClientCore` catalog
//! snapshots (`AppInfo`, `WindowInfo`, `DisplayInfo`) into canonical UI-safe
//! identifiers and records shared across Windows and macOS clients.
//!
//! Enforces the desktop UI's strict identifier contract (`/^[a-z0-9-]+$/`),
//! automatically synthesizes missing `Application` records for windows whose
//! `app_id` is absent from `ListApps`, and clamps display dimensions to positive
//! integers so schema validation can never reject a live directory snapshot.

use anyremote_session::{AppInfo, DisplayInfo, WindowInfo, WindowRole};
use std::collections::HashMap;

/// Returns `true` if `value` conforms to the desktop UI's strict ID contract (`/^[a-z0-9-]+$/`).
pub fn is_valid_ui_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Formats a canonical application UI ID (`<backend_id>-app-<app_id>`).
pub fn format_app_ui_id(backend_id: &str, app_id: u64) -> String {
    format!("{backend_id}-app-{app_id}")
}

/// Formats a canonical window UI ID (`<backend_id>-win-<window_id>`).
pub fn format_window_ui_id(backend_id: &str, window_id: u64) -> String {
    format!("{backend_id}-win-{window_id}")
}

/// Formats a canonical display UI ID (`<backend_id>-disp-<display_id>`).
pub fn format_display_ui_id(backend_id: &str, display_id: u64) -> String {
    format!("{backend_id}-disp-{display_id}")
}

/// Parses a window UI ID formatted by [`format_window_ui_id`] into `(backend_id, window_id)`.
pub fn parse_window_ui_id(ui_id: &str) -> Option<(&str, u64)> {
    let (backend_id, raw) = ui_id.rsplit_once("-win-")?;
    Some((backend_id, raw.parse().ok()?))
}

/// Parses a display UI ID formatted by [`format_display_ui_id`] into `(backend_id, display_id)`.
pub fn parse_display_ui_id(ui_id: &str) -> Option<(&str, u64)> {
    let (backend_id, raw) = ui_id.rsplit_once("-disp-")?;
    Some((backend_id, raw.parse().ok()?))
}

/// Projected application entry guaranteed to match every projected window's `application_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedApplication {
    pub id: String,
    pub backend_id: String,
    pub name: String,
    pub kind: &'static str,
}

/// Projected remote window entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedWindow {
    pub id: String,
    pub application_id: String,
    pub title: String,
    pub subtitle: String,
    pub mapped: bool,
}

/// Projected remote display entry with guaranteed positive dimensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedDisplay {
    pub id: String,
    pub backend_id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub mapped: bool,
}

/// Full projected catalog for a single remote backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectedDirectory {
    pub applications: Vec<ProjectedApplication>,
    pub windows: Vec<ProjectedWindow>,
    pub displays: Vec<ProjectedDisplay>,
}

/// Projects raw remote host `apps`, `windows`, and `displays` into UI-safe records.
pub fn project_remote_directory(
    backend_id: &str,
    apps: &[AppInfo],
    windows: &[WindowInfo],
    displays: &[DisplayInfo],
    mapped_window: Option<u64>,
    mapped_display: Option<u64>,
) -> ProjectedDirectory {
    let mut app_map: HashMap<u64, ProjectedApplication> = HashMap::new();
    for app_info in apps {
        app_map.insert(
            app_info.app_id,
            ProjectedApplication {
                id: format_app_ui_id(backend_id, app_info.app_id),
                backend_id: backend_id.to_owned(),
                name: app_info.label.clone(),
                kind: "generic",
            },
        );
    }

    let mut projected_windows = Vec::new();
    for win in windows.iter().filter(|info| {
        info.role == WindowRole::Independent
            && !info.transient_popup
            && !info.floating_overlay
            && (info.visible || info.minimized)
    }) {
        let app = app_map.entry(win.app_id).or_insert_with(|| {
            let name = win
                .app_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("进程 {}", win.process_id));
            ProjectedApplication {
                id: format_app_ui_id(backend_id, win.app_id),
                backend_id: backend_id.to_owned(),
                name,
                kind: "generic",
            }
        });
        projected_windows.push(ProjectedWindow {
            id: format_window_ui_id(backend_id, win.window_id),
            application_id: app.id.clone(),
            title: if win.title.trim().is_empty() {
                app.name.clone()
            } else {
                win.title.clone()
            },
            subtitle: win.app_name.clone().unwrap_or_default(),
            mapped: mapped_window == Some(win.window_id),
        });
    }

    let mut projected_apps: Vec<ProjectedApplication> = app_map.into_values().collect();
    projected_apps.sort_by(|a, b| a.id.cmp(&b.id));

    let projected_displays = displays
        .iter()
        .map(|disp| {
            let width = disp.bounds[2].saturating_sub(disp.bounds[0]).max(1) as u32;
            let height = disp.bounds[3].saturating_sub(disp.bounds[1]).max(1) as u32;
            ProjectedDisplay {
                id: format_display_ui_id(backend_id, disp.display_id),
                backend_id: backend_id.to_owned(),
                name: disp.name.clone(),
                width,
                height,
                primary: disp.primary,
                mapped: mapped_display == Some(disp.display_id),
            }
        })
        .collect();

    ProjectedDirectory {
        applications: projected_apps,
        windows: projected_windows,
        displays: projected_displays,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::Geometry;

    fn sample_window(
        window_id: u64,
        app_id: u64,
        title: &str,
        app_name: Option<&str>,
    ) -> WindowInfo {
        WindowInfo {
            window_id,
            app_id,
            role: WindowRole::Independent,
            parent_window_id: None,
            title: title.to_owned(),
            app_name: app_name.map(str::to_owned),
            app_group_id: None,
            process_id: 4242,
            process_start_time: None,
            dpi: 96,
            monitor_dpi: 96,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 800, 600],
                client: [0, 0, 800, 600],
                capture_origin: [0, 0],
            },
            visible: true,
            enabled: true,
            minimized: false,
            foreground: true,
            frame: None,
            mode: None,
            transient_popup: false,
            floating_overlay: false,
            no_activate: false,
            fullscreen: false,
        }
    }

    #[test]
    fn synthesizes_applications_and_emits_schema_valid_ids_when_apps_list_is_empty() {
        let backend_id = "d2df608a-d9e2-4b0e-83fa-c64d5cc4530f";
        let windows = vec![sample_window(1001, 77, "Notepad", Some("notepad.exe"))];
        let displays = vec![DisplayInfo {
            display_id: 1,
            revision: 1,
            name: "\\\\.\\DISPLAY1".into(),
            bounds: [0, 0, 0, 0], // degenerate bounds must clamp to >= 1
            dpi: 96,
            primary: true,
        }];

        let projected =
            project_remote_directory(backend_id, &[], &windows, &displays, Some(1001), Some(1));
        assert_eq!(projected.applications.len(), 1);
        assert_eq!(projected.windows.len(), 1);
        assert_eq!(projected.displays.len(), 1);

        let app = &projected.applications[0];
        let win = &projected.windows[0];
        let disp = &projected.displays[0];
        assert!(is_valid_ui_id(&app.id));
        assert!(is_valid_ui_id(&win.id));
        assert!(is_valid_ui_id(&win.application_id));
        assert!(is_valid_ui_id(&disp.id));
        assert_eq!(app.kind, "generic");
        assert_eq!(win.application_id, app.id);
        assert!(win.mapped);
        assert_eq!(disp.width, 1);
        assert_eq!(disp.height, 1);
        assert!(disp.mapped);
        assert_eq!(parse_window_ui_id(&win.id), Some((backend_id, 1001)));
        assert_eq!(parse_display_ui_id(&disp.id), Some((backend_id, 1)));
    }
}
