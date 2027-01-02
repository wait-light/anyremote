//! macOS application launcher discovery, launching, icon rendering, and AX window controls.

use anyremote_session::{LauncherInfo, WindowBitmap};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const MAX_CATALOG_LAUNCHERS: usize = 64;
const MAX_SEARCH_RESULTS: usize = 32;
const LAUNCHER_ICON_SIZE: u32 = 48;
const WINDOW_ICON_SIZE: u32 = 48;

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::{CString, c_char};

    unsafe extern "C" {
        fn anyremote_macos_render_file_icon_rgba(
            path_utf8: *const c_char,
            size: u32,
            out_rgba: *mut u8,
        ) -> bool;
        fn anyremote_macos_render_pid_icon_rgba(pid: i32, size: u32, out_rgba: *mut u8) -> bool;
        fn anyremote_macos_ax_close_window(pid: i32, x: f64, y: f64, w: f64, h: f64) -> bool;
        fn anyremote_macos_ax_set_window_mode(
            pid: i32,
            x: f64,
            y: f64,
            w: f64,
            h: f64,
            mode: i32,
        ) -> bool;
        fn anyremote_macos_terminate_pid(pid: i32) -> bool;
        fn anyremote_macos_read_current_cursor(
            out_standard_code: *mut u32,
            out_w: *mut u32,
            out_h: *mut u32,
            out_hot_x: *mut u32,
            out_hot_y: *mut u32,
            out_bgra: *mut u8,
            max_bgra_bytes: usize,
            out_hash: *mut u64,
        ) -> bool;
    }

    pub(super) fn render_file_icon(path: &std::path::Path, size: u32) -> Option<Vec<u8>> {
        let c_path = CString::new(path.to_str()?).ok()?;
        let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
        // SAFETY: `c_path` is NUL-terminated and `rgba` holds exactly `size * size * 4` bytes.
        let ok = unsafe {
            anyremote_macos_render_file_icon_rgba(c_path.as_ptr(), size, rgba.as_mut_ptr())
        };
        ok.then_some(rgba)
    }

    pub(super) fn render_pid_icon(pid: u32, size: u32) -> Option<Vec<u8>> {
        let pid_i32 = i32::try_from(pid).ok()?;
        let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
        // SAFETY: `rgba` holds exactly `size * size * 4` bytes.
        let ok = unsafe { anyremote_macos_render_pid_icon_rgba(pid_i32, size, rgba.as_mut_ptr()) };
        ok.then_some(rgba)
    }

    pub(super) fn ax_close_window(pid: u32, bounds: [i32; 4]) -> bool {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        let x = f64::from(bounds[0]);
        let y = f64::from(bounds[1]);
        let w = f64::from((bounds[2] - bounds[0]).max(0));
        let h = f64::from((bounds[3] - bounds[1]).max(0));
        // SAFETY: Objective-C helper validates Accessibility trust and AX refs internally.
        unsafe { anyremote_macos_ax_close_window(pid_i32, x, y, w, h) }
    }

    pub(super) fn ax_set_window_mode(pid: u32, bounds: [i32; 4], mode: i32) -> bool {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        let x = f64::from(bounds[0]);
        let y = f64::from(bounds[1]);
        let w = f64::from((bounds[2] - bounds[0]).max(0));
        let h = f64::from((bounds[3] - bounds[1]).max(0));
        // SAFETY: Objective-C helper validates Accessibility trust and AX refs internally.
        unsafe { anyremote_macos_ax_set_window_mode(pid_i32, x, y, w, h, mode) }
    }

    pub(super) fn terminate_pid(pid: u32) -> bool {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: Objective-C helper sends a polite `NSRunningApplication.terminate`.
        unsafe { anyremote_macos_terminate_pid(pid_i32) }
    }

    pub(super) fn read_current_cursor() -> Option<(u64, anyremote_session::CursorShape)> {
        use anyremote_session::{CursorShape, StandardCursor};
        let mut std_code = 0u32;
        let mut w = 0u32;
        let mut h = 0u32;
        let mut hx = 0u32;
        let mut hy = 0u32;
        let mut hash = 0u64;
        let mut bgra = vec![0u8; 64 * 64 * 4];
        // SAFETY: All output pointers are valid and `bgra` has capacity `64 * 64 * 4`.
        let ok = unsafe {
            anyremote_macos_read_current_cursor(
                &mut std_code,
                &mut w,
                &mut h,
                &mut hx,
                &mut hy,
                bgra.as_mut_ptr(),
                bgra.len(),
                &mut hash,
            )
        };
        if !ok {
            return None;
        }
        let shape = match std_code {
            1 => CursorShape::Standard(StandardCursor::Arrow),
            2 => CursorShape::Standard(StandardCursor::IBeam),
            3 => CursorShape::Standard(StandardCursor::Cross),
            4 => CursorShape::Standard(StandardCursor::SizeWe),
            5 => CursorShape::Standard(StandardCursor::SizeNs),
            6 => CursorShape::Standard(StandardCursor::Hand),
            7 => CursorShape::Standard(StandardCursor::No),
            8 => CursorShape::Standard(StandardCursor::SizeAll),
            0 if (1..=64).contains(&w) && (1..=64).contains(&h) => {
                let len = (w as usize) * (h as usize) * 4;
                bgra.truncate(len);
                CursorShape::Custom {
                    size: [w, h],
                    hotspot: [hx.min(w - 1), hy.min(h - 1)],
                    masked: false,
                    color: bgra,
                    mask: Vec::new(),
                }
            }
            _ => CursorShape::Standard(StandardCursor::Arrow),
        };
        Some((hash, shape))
    }
}

/// Discovered macOS `.app` bundle entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacLauncherEntry {
    pub id: String,
    pub label: String,
    pub bundle_path: PathBuf,
}

impl MacLauncherEntry {
    pub fn to_info(&self) -> LauncherInfo {
        LauncherInfo {
            id: self.id.clone(),
            label: self.label.clone(),
        }
    }
}

/// Local catalog of installed macOS `.app` bundles.
#[derive(Clone, Debug, Default)]
pub struct MacLauncherCatalog {
    entries: Vec<MacLauncherEntry>,
}

impl MacLauncherCatalog {
    /// Scans standard macOS application directories (`/Applications`, `/System/Applications`,
    /// `~/Applications`) for `.app` bundles.
    pub fn discover_default() -> Self {
        let mut roots = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        Self::discover_in_roots(&roots)
    }

    /// Scans the given root directories (up to depth 2) for `.app` bundles.
    pub fn discover_in_roots(roots: &[PathBuf]) -> Self {
        let mut entries = Vec::new();
        let mut seen_ids = HashSet::new();
        for root in roots {
            scan_dir(root, 0, &mut seen_ids, &mut entries);
        }
        entries.sort_by_key(|a| a.label.to_lowercase());
        Self { entries }
    }

    /// Returns up to 64 launchers for `ServerEvent::Launchers`.
    pub fn list_infos(&self) -> Vec<LauncherInfo> {
        self.entries
            .iter()
            .take(MAX_CATALOG_LAUNCHERS)
            .map(MacLauncherEntry::to_info)
            .collect()
    }

    /// Searches all discovered applications case-insensitively.
    pub fn search(&self, query: &str) -> (Vec<LauncherInfo>, bool) {
        let needle = query.trim().to_lowercase();
        let mut matches = Vec::new();
        let mut truncated = false;
        for entry in &self.entries {
            if entry.label.to_lowercase().contains(&needle)
                || entry.id.to_lowercase().contains(&needle)
            {
                if matches.len() >= MAX_SEARCH_RESULTS {
                    truncated = true;
                    break;
                }
                matches.push(entry.to_info());
            }
        }
        (matches, truncated)
    }

    /// Looks up an entry by `launcher_id`.
    pub fn find(&self, launcher_id: &str) -> Option<&MacLauncherEntry> {
        self.entries.iter().find(|e| e.id == launcher_id)
    }

    /// Renders a 48×48 straight-alpha RGBA icon for `launcher_id`.
    pub fn render_icon(&self, launcher_id: &str) -> Option<WindowBitmap> {
        let entry = self.find(launcher_id)?;
        render_file_icon_bitmap(&entry.bundle_path, LAUNCHER_ICON_SIZE)
    }

    /// Launches the `.app` bundle via `/usr/bin/open -a <bundle_path>`.
    pub fn launch(&self, launcher_id: &str) -> anyhow::Result<MacLauncherEntry> {
        let entry = self
            .find(launcher_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown launcher_id '{launcher_id}'"))?;
        #[cfg(target_os = "macos")]
        {
            let status = Command::new("/usr/bin/open")
                .arg("-a")
                .arg(&entry.bundle_path)
                .status()?;
            if !status.success() {
                anyhow::bail!(
                    "failed to launch '{}' (exit {:?})",
                    entry.label,
                    status.code()
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = Command::new;
        }
        Ok(entry)
    }
}

fn scan_dir(
    dir: &Path,
    depth: usize,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<MacLauncherEntry>,
) {
    if depth > 2 {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            let label = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(file_name)
                .trim()
                .to_owned();
            if label.is_empty() {
                continue;
            }
            let base_id = make_launcher_id(&label);
            let mut id = base_id.clone();
            let mut suffix = 2u32;
            while !seen_ids.insert(id.clone()) {
                id = format!("{base_id}-{suffix}");
                suffix += 1;
            }
            out.push(MacLauncherEntry {
                id,
                label,
                bundle_path: path,
            });
        } else if path.is_dir() && depth < 2 {
            scan_dir(&path, depth + 1, seen_ids, out);
        }
    }
}

fn make_launcher_id(label: &str) -> String {
    let mut slug = String::from("macos-");
    let mut prev_dash = true;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && slug.len() < 56 {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 56 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug == "macos" || slug.is_empty() {
        slug = "macos-app".to_owned();
    }
    slug
}

/// Renders a file/bundle icon as a straight-alpha RGBA8 `WindowBitmap`.
pub fn render_file_icon_bitmap(path: &Path, size: u32) -> Option<WindowBitmap> {
    #[cfg(target_os = "macos")]
    {
        let rgba = native::render_file_icon(path, size)?;
        Some(WindowBitmap {
            width: size,
            height: size,
            rgba,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (path, size);
        None
    }
}

/// Renders a running process's icon as a straight-alpha RGBA8 `WindowBitmap`.
pub fn render_pid_icon_bitmap(pid: u32) -> Option<WindowBitmap> {
    #[cfg(target_os = "macos")]
    {
        let rgba = native::render_pid_icon(pid, WINDOW_ICON_SIZE)?;
        Some(WindowBitmap {
            width: WINDOW_ICON_SIZE,
            height: WINDOW_ICON_SIZE,
            rgba,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pid, WINDOW_ICON_SIZE);
        None
    }
}

/// Requests normal close on a macOS window via `AXCloseButton` press.
pub fn ax_close_window(pid: u32, bounds: [i32; 4]) -> bool {
    #[cfg(target_os = "macos")]
    {
        native::ax_close_window(pid, bounds)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pid, bounds);
        false
    }
}

/// Sets a macOS window's mode via AX: `0 = Restore/Normal`, `1 = Minimize`, `2 = Maximize/Zoom`.
pub fn ax_set_window_mode(pid: u32, bounds: [i32; 4], mode: i32) -> bool {
    #[cfg(target_os = "macos")]
    {
        native::ax_set_window_mode(pid, bounds, mode)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pid, bounds, mode);
        false
    }
}

/// Requests polite termination of a running macOS application by PID.
pub fn terminate_app_pid(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        native::terminate_pid(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        false
    }
}

/// Samples the current macOS system cursor along with a stable change hash.
pub fn read_current_cursor() -> Option<(u64, anyremote_session::CursorShape)> {
    #[cfg(target_os = "macos")]
    {
        native::read_current_cursor()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_in_roots_finds_app_bundles_and_searches_case_insensitively() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-macos-launchers-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Safari.app")).unwrap();
        fs::create_dir_all(dir.join("Utilities/Terminal.app")).unwrap();
        fs::create_dir_all(dir.join("Notes.app/Contents/Helper.app")).unwrap();

        let catalog = MacLauncherCatalog::discover_in_roots(std::slice::from_ref(&dir));
        let ids: Vec<&str> = catalog.entries.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"macos-safari"));
        assert!(ids.contains(&"macos-terminal"));
        assert!(ids.contains(&"macos-notes"));
        assert!(!ids.contains(&"macos-helper"));

        let (found, truncated) = catalog.search("term");
        assert!(!truncated);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "Terminal");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn make_launcher_id_produces_stable_ascii_slug() {
        assert_eq!(
            make_launcher_id("Visual Studio Code"),
            "macos-visual-studio-code"
        );
        assert_eq!(make_launcher_id("微信"), "macos-app");
    }
}
