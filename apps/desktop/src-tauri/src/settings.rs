//! Persistent desktop application preferences (language, autostart & launcher
//! shortcut) with live propagation across the native Windows shell,
//! debug-client dialogs, and React UI.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::{AppHandle, Emitter, WebviewWindow};

const SETTINGS_FILE: &str = "settings.json";
pub const DEFAULT_LAUNCHER_SHORTCUT: &str = "Win+R";

pub const MOD_WIN: u8 = 1 << 0;
pub const MOD_CTRL: u8 = 1 << 1;
pub const MOD_ALT: u8 = 1 << 2;
pub const MOD_SHIFT: u8 = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedShortcut {
    pub modifiers: u8,
    pub vk: u16,
}

impl ParsedShortcut {
    pub const fn pack(self) -> u32 {
        ((self.modifiers as u32) << 16) | (self.vk as u32)
    }

    pub const fn unpack(packed: u32) -> Option<Self> {
        if packed == 0 {
            return None;
        }
        let modifiers = ((packed >> 16) & 0xff) as u8;
        let vk = (packed & 0xffff) as u16;
        if modifiers == 0 || vk == 0 {
            None
        } else {
            Some(Self { modifiers, vk })
        }
    }

    pub fn format(self) -> Option<String> {
        let key = vk_to_key_name(self.vk)?;
        let mut parts = Vec::with_capacity(5);
        if self.modifiers & MOD_WIN != 0 {
            parts.push("Win");
        }
        if self.modifiers & MOD_CTRL != 0 {
            parts.push("Ctrl");
        }
        if self.modifiers & MOD_ALT != 0 {
            parts.push("Alt");
        }
        if self.modifiers & MOD_SHIFT != 0 {
            parts.push("Shift");
        }
        if parts.is_empty() {
            return None;
        }
        parts.push(key);
        Some(parts.join("+"))
    }
}

pub fn key_name_to_vk(token: &str) -> Option<u16> {
    let upper = token.trim().to_ascii_uppercase();
    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(u16::from(b));
        }
    }
    match upper.as_str() {
        "SPACE" | "SPACEBAR" => Some(0x20),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        "`" | "BACKQUOTE" | "OEM_3" => Some(0xC0),
        "-" | "MINUS" | "OEM_MINUS" => Some(0xBD),
        "=" | "EQUAL" | "OEM_PLUS" => Some(0xBB),
        "[" | "BRACKETLEFT" | "OEM_4" => Some(0xDB),
        "]" | "BRACKETRIGHT" | "OEM_6" => Some(0xDD),
        "\\" | "BACKSLASH" | "OEM_5" => Some(0xDC),
        ";" | "SEMICOLON" | "OEM_1" => Some(0xBA),
        "'" | "QUOTE" | "OEM_7" => Some(0xDE),
        "," | "COMMA" | "OEM_COMMA" => Some(0xBC),
        "." | "PERIOD" | "OEM_PERIOD" => Some(0xBE),
        "/" | "SLASH" | "OEM_2" => Some(0xBF),
        _ => None,
    }
}

pub fn vk_to_key_name(vk: u16) -> Option<&'static str> {
    match vk {
        0x20 => Some("Space"),
        0x30 => Some("0"),
        0x31 => Some("1"),
        0x32 => Some("2"),
        0x33 => Some("3"),
        0x34 => Some("4"),
        0x35 => Some("5"),
        0x36 => Some("6"),
        0x37 => Some("7"),
        0x38 => Some("8"),
        0x39 => Some("9"),
        0x41 => Some("A"),
        0x42 => Some("B"),
        0x43 => Some("C"),
        0x44 => Some("D"),
        0x45 => Some("E"),
        0x46 => Some("F"),
        0x47 => Some("G"),
        0x48 => Some("H"),
        0x49 => Some("I"),
        0x4A => Some("J"),
        0x4B => Some("K"),
        0x4C => Some("L"),
        0x4D => Some("M"),
        0x4E => Some("N"),
        0x4F => Some("O"),
        0x50 => Some("P"),
        0x51 => Some("Q"),
        0x52 => Some("R"),
        0x53 => Some("S"),
        0x54 => Some("T"),
        0x55 => Some("U"),
        0x56 => Some("V"),
        0x57 => Some("W"),
        0x58 => Some("X"),
        0x59 => Some("Y"),
        0x5A => Some("Z"),
        0x70 => Some("F1"),
        0x71 => Some("F2"),
        0x72 => Some("F3"),
        0x73 => Some("F4"),
        0x74 => Some("F5"),
        0x75 => Some("F6"),
        0x76 => Some("F7"),
        0x77 => Some("F8"),
        0x78 => Some("F9"),
        0x79 => Some("F10"),
        0x7A => Some("F11"),
        0x7B => Some("F12"),
        0xC0 => Some("`"),
        0xBD => Some("-"),
        0xBB => Some("="),
        0xDB => Some("["),
        0xDD => Some("]"),
        0xDC => Some("\\"),
        0xBA => Some(";"),
        0xDE => Some("'"),
        0xBC => Some(","),
        0xBE => Some("."),
        0xBF => Some("/"),
        _ => None,
    }
}

pub fn validate_shortcut_parts(modifiers: u8, vk: u16) -> Result<ParsedShortcut, String> {
    if vk_to_key_name(vk).is_none() {
        return Err("Unsupported shortcut key".into());
    }
    if modifiers & (MOD_WIN | MOD_CTRL | MOD_ALT) == 0 {
        return Err("Shortcut must include Win, Ctrl, or Alt".into());
    }
    if modifiers == MOD_ALT && vk == 0x73 {
        return Err("Alt+F4 is reserved by Windows".into());
    }
    if modifiers == MOD_WIN && vk == 0x4C {
        return Err("Win+L is reserved by Windows".into());
    }
    Ok(ParsedShortcut { modifiers, vk })
}

pub fn parse_launcher_shortcut(raw: &str) -> Result<(ParsedShortcut, String), String> {
    let mut modifiers = 0u8;
    let mut key_vk = None;
    for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "win" | "meta" | "super" | "cmd" => modifiers |= MOD_WIN,
            "ctrl" | "control" => modifiers |= MOD_CTRL,
            "alt" | "option" => modifiers |= MOD_ALT,
            "shift" => modifiers |= MOD_SHIFT,
            _ => {
                if key_vk.is_some() {
                    return Err(format!("Shortcut may only specify one key: {raw}"));
                }
                key_vk = Some(
                    key_name_to_vk(part)
                        .ok_or_else(|| format!("Unsupported shortcut key: {part}"))?,
                );
            }
        }
    }
    let vk = key_vk.ok_or_else(|| "Shortcut requires a non-modifier key".to_owned())?;
    let parsed = validate_shortcut_parts(modifiers, vk)?;
    let canonical = parsed
        .format()
        .ok_or_else(|| "Unsupported shortcut key".to_owned())?;
    Ok((parsed, canonical))
}

fn default_launcher_shortcut() -> Option<String> {
    Some(DEFAULT_LAUNCHER_SHORTCUT.to_owned())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LanguagePreference {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en")]
    En,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSettings {
    #[serde(default)]
    language: LanguagePreference,
    #[serde(default = "default_launcher_shortcut")]
    launcher_shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    microphone_device_id: Option<String>,
}

impl Default for StoredSettings {
    fn default() -> Self {
        Self {
            language: LanguagePreference::default(),
            launcher_shortcut: default_launcher_shortcut(),
            microphone_device_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrophoneDeviceView {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettingsView {
    pub language: LanguagePreference,
    pub effective_language: &'static str,
    pub autostart: bool,
    pub launcher_shortcut: Option<String>,
    pub microphone_device_id: Option<String>,
    pub build_id: &'static str,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettingsUpdate {
    pub language: Option<LanguagePreference>,
    pub autostart: Option<bool>,
    /// `None` = unchanged, `Some("")` = disable shortcut, `Some("Alt+Space")` = set shortcut.
    pub launcher_shortcut: Option<String>,
    /// `None` = unchanged, `Some("")` = follow system default, `Some(id)` = select device.
    pub microphone_device_id: Option<String>,
}

pub struct SettingsChange {
    pub view: AppSettingsView,
    pub language_changed: bool,
    pub shortcut_changed: bool,
    pub microphone_device_changed: bool,
}

pub struct AppSettings {
    path: PathBuf,
    stored: Mutex<StoredSettings>,
}

#[cfg(windows)]
fn resolve_locale(pref: LanguagePreference) -> anyremote_debug_client::UiLocale {
    match pref {
        LanguagePreference::System => anyremote_debug_client::detect_system_ui_locale(),
        LanguagePreference::ZhCn => anyremote_debug_client::UiLocale::ZhCn,
        LanguagePreference::En => anyremote_debug_client::UiLocale::En,
    }
}

#[cfg(windows)]
fn locale_tag(locale: anyremote_debug_client::UiLocale) -> &'static str {
    match locale {
        anyremote_debug_client::UiLocale::ZhCn => "zh-CN",
        anyremote_debug_client::UiLocale::En => "en",
    }
}

#[cfg(not(windows))]
fn locale_tag_from_pref(pref: LanguagePreference) -> &'static str {
    match pref {
        LanguagePreference::En => "en",
        LanguagePreference::System | LanguagePreference::ZhCn => "zh-CN",
    }
}

fn read_stored(path: &Path) -> StoredSettings {
    let Ok(bytes) = fs::read(path) else {
        return StoredSettings::default();
    };
    let mut stored: StoredSettings = serde_json::from_slice(&bytes).unwrap_or_default();
    if let Some(raw) = stored.launcher_shortcut.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            stored.launcher_shortcut = None;
        } else if let Ok((_, canonical)) = parse_launcher_shortcut(trimmed) {
            stored.launcher_shortcut = Some(canonical);
        } else {
            stored.launcher_shortcut = default_launcher_shortcut();
        }
    }
    if let Some(raw) = stored.microphone_device_id.as_deref() {
        let trimmed = raw.trim();
        stored.microphone_device_id = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
    }
    stored
}

fn write_stored(path: &Path, stored: &StoredSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_vec_pretty(stored).map_err(|e| e.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, body).map_err(|e| e.to_string())?;
    if fs::rename(&temp, path).is_err() {
        fs::copy(&temp, path).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&temp);
    }
    Ok(())
}

impl AppSettings {
    pub fn load(config_dir: PathBuf) -> Self {
        let path = config_dir.join(SETTINGS_FILE);
        let stored = read_stored(&path);
        #[cfg(windows)]
        anyremote_debug_client::set_ui_locale(resolve_locale(stored.language));
        Self {
            path,
            stored: Mutex::new(stored),
        }
    }

    pub fn parsed_launcher_shortcut(&self) -> Option<ParsedShortcut> {
        let guard = self.stored.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .launcher_shortcut
            .as_deref()
            .and_then(|s| parse_launcher_shortcut(s).ok().map(|(parsed, _)| parsed))
    }

    pub fn microphone_device_id(&self) -> Option<String> {
        self.stored
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .microphone_device_id
            .clone()
    }

    pub fn view(&self) -> AppSettingsView {
        let guard = self.stored.lock().unwrap_or_else(|p| p.into_inner());
        let language = guard.language;
        let launcher_shortcut = guard.launcher_shortcut.clone();
        let microphone_device_id = guard.microphone_device_id.clone();
        drop(guard);
        #[cfg(windows)]
        let effective_language = locale_tag(resolve_locale(language));
        #[cfg(not(windows))]
        let effective_language = locale_tag_from_pref(language);
        #[cfg(windows)]
        let autostart = crate::local_server::query_user_autostart();
        #[cfg(target_os = "macos")]
        let autostart = crate::macos_local_server::query_user_autostart();
        #[cfg(not(any(windows, target_os = "macos")))]
        let autostart = false;
        AppSettingsView {
            language,
            effective_language,
            autostart,
            launcher_shortcut,
            microphone_device_id,
            build_id: env!("ANYREMOTE_BUILD_ID"),
        }
    }

    pub fn update(&self, patch: AppSettingsUpdate) -> Result<SettingsChange, String> {
        let mut language_changed = false;
        let mut shortcut_changed = false;
        let mut microphone_device_changed = false;
        let mut dirty = false;

        {
            let mut guard = self.stored.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(language) = patch.language {
                if guard.language != language {
                    guard.language = language;
                    language_changed = true;
                    dirty = true;
                }
                #[cfg(windows)]
                anyremote_debug_client::set_ui_locale(resolve_locale(language));
            }
            if let Some(raw_shortcut) = patch.launcher_shortcut {
                let trimmed = raw_shortcut.trim();
                let next = if trimmed.is_empty() {
                    None
                } else {
                    let (_, canonical) = parse_launcher_shortcut(trimmed)?;
                    Some(canonical)
                };
                if guard.launcher_shortcut != next {
                    guard.launcher_shortcut = next;
                    shortcut_changed = true;
                    dirty = true;
                }
            }
            if let Some(raw_device) = patch.microphone_device_id {
                let trimmed = raw_device.trim();
                let next = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
                if guard.microphone_device_id != next {
                    guard.microphone_device_id = next;
                    microphone_device_changed = true;
                    dirty = true;
                }
            }
            if dirty {
                write_stored(&self.path, &guard)?;
            }
        }
        #[cfg(windows)]
        if let Some(autostart) = patch.autostart {
            crate::local_server::set_user_autostart(autostart)?;
        }
        #[cfg(target_os = "macos")]
        if let Some(autostart) = patch.autostart {
            crate::macos_local_server::set_user_autostart(autostart)?;
        }
        Ok(SettingsChange {
            view: self.view(),
            language_changed,
            shortcut_changed,
            microphone_device_changed,
        })
    }
}

#[tauri::command]
pub fn list_local_microphones(view: WebviewWindow) -> Result<Vec<MicrophoneDeviceView>, String> {
    crate::host::authorize(&view, None)?;
    #[cfg(windows)]
    {
        let devices = anyremote_debug_client::list_microphones().map_err(|e| e.to_string())?;
        Ok(devices
            .into_iter()
            .map(|d| MicrophoneDeviceView {
                id: d.id,
                name: d.name,
                is_default: d.is_default,
            })
            .collect())
    }
    #[cfg(target_os = "macos")]
    {
        use anyremote_client_core::platform::AudioInputBackend as _;
        let devices = anyremote_client_macos::MacAudioInput::new()
            .list_input_devices()
            .map_err(|e| format!("{e:?}"))?;
        Ok(devices
            .into_iter()
            .map(|d| MicrophoneDeviceView {
                id: d.id,
                name: d.name,
                is_default: d.is_default,
            })
            .collect())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Ok(Vec::new())
    }
}

#[tauri::command]
pub fn get_app_settings(
    view: WebviewWindow,
    settings: tauri::State<'_, AppSettings>,
) -> Result<AppSettingsView, String> {
    crate::host::authorize(&view, None)?;
    Ok(settings.view())
}

#[tauri::command]
pub fn set_app_settings(
    app: AppHandle,
    view: WebviewWindow,
    settings: tauri::State<'_, AppSettings>,
    update: AppSettingsUpdate,
) -> Result<AppSettingsView, String> {
    crate::host::authorize(&view, None)?;
    let change = settings.update(update)?;
    if change.shortcut_changed {
        #[cfg(any(windows, target_os = "macos"))]
        crate::launcher::apply_launcher_shortcut(&app, settings.parsed_launcher_shortcut());
    }
    if change.microphone_device_changed {
        #[cfg(windows)]
        {
            use tauri::Manager as _;
            if let Some(host) = app.try_state::<crate::host::Host>() {
                host.sync_microphone_device(change.view.microphone_device_id.clone());
            }
        }
        #[cfg(target_os = "macos")]
        {
            use tauri::Manager as _;
            if let Some(remotes) = app.try_state::<crate::macos_remote::MacRemotes>() {
                remotes.sync_microphone_device(change.view.microphone_device_id.clone());
            }
        }
    }
    if change.language_changed {
        crate::launcher::refresh_tray_menu(&app);
        #[cfg(windows)]
        {
            crate::shell::refresh_jumplists();
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                crate::shell::refresh_remote_anchor_locale();
                crate::tray_bridge::reconcile(&handle);
            });
        }
    }
    let _ = app.emit("app-settings-changed", &change.view);
    Ok(change.view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_and_default_to_system_and_win_r() {
        let dir =
            std::env::temp_dir().join(format!("anyremote-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let settings = AppSettings::load(dir.clone());
        assert_eq!(settings.view().language, LanguagePreference::System);
        assert_eq!(
            settings.view().launcher_shortcut.as_deref(),
            Some(DEFAULT_LAUNCHER_SHORTCUT)
        );

        let change = settings
            .update(AppSettingsUpdate {
                language: Some(LanguagePreference::En),
                autostart: None,
                launcher_shortcut: Some("alt+space".into()),
                microphone_device_id: Some("{0.0.1.00000000}.{mic-1}".into()),
            })
            .unwrap();
        assert!(change.language_changed);
        assert!(change.shortcut_changed);
        assert!(change.microphone_device_changed);
        assert_eq!(change.view.language, LanguagePreference::En);
        assert_eq!(change.view.effective_language, "en");
        assert_eq!(change.view.launcher_shortcut.as_deref(), Some("Alt+Space"));
        assert_eq!(
            change.view.microphone_device_id.as_deref(),
            Some("{0.0.1.00000000}.{mic-1}")
        );

        let reloaded = AppSettings::load(dir.clone());
        assert_eq!(reloaded.view().language, LanguagePreference::En);
        assert_eq!(
            reloaded.view().launcher_shortcut.as_deref(),
            Some("Alt+Space")
        );
        assert_eq!(
            reloaded.microphone_device_id().as_deref(),
            Some("{0.0.1.00000000}.{mic-1}")
        );

        let disabled = reloaded
            .update(AppSettingsUpdate {
                language: None,
                autostart: None,
                launcher_shortcut: Some("".into()),
                microphone_device_id: Some("".into()),
            })
            .unwrap();
        assert!(disabled.shortcut_changed);
        assert!(disabled.microphone_device_changed);
        assert_eq!(disabled.view.launcher_shortcut, None);
        assert_eq!(disabled.view.microphone_device_id, None);
        assert_eq!(reloaded.parsed_launcher_shortcut(), None);

        let change_zh = reloaded
            .update(AppSettingsUpdate {
                language: Some(LanguagePreference::ZhCn),
                autostart: None,
                launcher_shortcut: None,
                microphone_device_id: None,
            })
            .unwrap();
        assert!(change_zh.language_changed);
        assert_eq!(change_zh.view.effective_language, "zh-CN");
        assert_eq!(change_zh.view.launcher_shortcut, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shortcut_parser_canonicalizes_and_rejects_unsafe_bindings() {
        let (parsed, canonical) = parse_launcher_shortcut("shift + ctrl + k").unwrap();
        assert_eq!(canonical, "Ctrl+Shift+K");
        assert_eq!(ParsedShortcut::unpack(parsed.pack()), Some(parsed));

        assert!(parse_launcher_shortcut("R").is_err());
        assert!(parse_launcher_shortcut("Shift+R").is_err());
        assert!(parse_launcher_shortcut("Alt+F4").is_err());
        assert!(parse_launcher_shortcut("Win+L").is_err());
    }
}
