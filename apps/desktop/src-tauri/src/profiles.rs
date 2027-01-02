//! Local connection profiles. The identity stays in the user's chosen file.

#[cfg(windows)]
mod picker;
#[cfg(test)]
mod tests;

#[cfg(windows)]
pub(crate) use picker::{pick_identity_file, save_pairing_bundle_file};

use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufReader, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use uuid::Uuid;

pub(crate) const PRESET_COLORS: &[(&str, &str)] = &[
    ("cobalt", "#3B8CE2"),
    ("emerald", "#34B36B"),
    ("amber", "#E5962E"),
    ("rose", "#E35969"),
    ("violet", "#7454EC"),
    ("teal", "#22B39B"),
    ("cyan", "#2CAAD6"),
    ("magenta", "#CE52B8"),
];

pub(crate) const DEFAULT_REMOTE_ICON: &str = "anyremote";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteAppearance {
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_icon_path: Option<PathBuf>,
}

impl Default for RemoteAppearance {
    fn default() -> Self {
        Self {
            color: PRESET_COLORS[0].0.to_owned(),
            icon: DEFAULT_REMOTE_ICON.to_owned(),
            custom_icon_path: None,
        }
    }
}

impl RemoteAppearance {
    pub(crate) fn for_slot(index: usize) -> Self {
        let (color, _) = PRESET_COLORS[index % PRESET_COLORS.len()];
        Self {
            color: color.to_owned(),
            icon: DEFAULT_REMOTE_ICON.to_owned(),
            custom_icon_path: None,
        }
    }

    pub(crate) fn color_hex(&self) -> String {
        resolve_color_hex(&self.color).unwrap_or_else(|| PRESET_COLORS[0].1.to_owned())
    }

    pub(crate) fn color_rgb(&self) -> [u8; 3] {
        parse_hex_rgb(&self.color_hex()).unwrap_or([0x3B, 0x8C, 0xE2])
    }

    pub(crate) fn to_view(&self) -> crate::model::RemoteAppearanceView {
        crate::model::RemoteAppearanceView {
            color: self.color.clone(),
            color_hex: self.color_hex(),
            icon: DEFAULT_REMOTE_ICON.to_owned(),
            custom_icon_path: None,
            icon_url: None,
        }
    }
}

pub(crate) fn resolve_color_hex(color: &str) -> Option<String> {
    let trimmed = color.trim();
    if let Some((_, hex)) = PRESET_COLORS
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(trimmed))
    {
        return Some((*hex).to_owned());
    }
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("#{}", hex.to_ascii_uppercase()));
    }
    None
}

pub(crate) fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let hex = hex.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn normalize_color_key(raw: &str, fallback_color: &str) -> String {
    let trimmed = raw.trim();
    if let Some((key, _)) = PRESET_COLORS
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(trimmed))
    {
        return (*key).to_owned();
    }
    if let Some(hex) = trimmed.strip_prefix('#')
        && hex.len() == 6
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let upper = format!("#{}", hex.to_ascii_uppercase());
        if let Some((key, _)) = PRESET_COLORS
            .iter()
            .find(|(_, preset_hex)| *preset_hex == upper)
        {
            return (*key).to_owned();
        }
        return upper;
    }
    fallback_color.to_owned()
}

fn normalize_appearance(
    raw: RemoteAppearance,
    fallback_color: &str,
    _strict_custom_path: bool,
) -> Result<RemoteAppearance, String> {
    let color = normalize_color_key(&raw.color, fallback_color);
    Ok(RemoteAppearance {
        color,
        icon: DEFAULT_REMOTE_ICON.to_owned(),
        custom_icon_path: None,
    })
}

fn next_unused_preset_color(existing: &[Profile]) -> &'static str {
    let used: HashSet<&str> = existing
        .iter()
        .map(|profile| profile.appearance.color.as_str())
        .collect();
    PRESET_COLORS
        .iter()
        .map(|(key, _)| *key)
        .find(|key| !used.contains(key))
        .unwrap_or_else(|| PRESET_COLORS[existing.len() % PRESET_COLORS.len()].0)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    pub id: String,
    pub name: String,
    pub address: SocketAddr,
    pub identity_path: PathBuf,
    pub auto_connect: bool,
    #[serde(default = "auto_connect_default")]
    pub allow_audio: bool,
    #[serde(default = "auto_connect_default")]
    pub allow_microphone: bool,
    #[serde(default)]
    pub appearance: RemoteAppearance,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mapped_tray_icons: Vec<String>,
}

fn normalize_tray_icons(icons: Vec<String>) -> Vec<String> {
    let mut unique = std::collections::BTreeSet::new();
    for icon in icons {
        let trimmed = icon.trim();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            unique.insert(trimmed.to_owned());
        }
    }
    unique.into_iter().collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfileDraft {
    pub name: String,
    pub address: String,
    pub identity_path: PathBuf,
    #[serde(default = "auto_connect_default")]
    pub auto_connect: bool,
    #[serde(default = "auto_connect_default")]
    pub allow_microphone: bool,
    #[serde(default)]
    pub appearance: Option<RemoteAppearance>,
}

fn auto_connect_default() -> bool {
    true
}

fn validate_identity_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    {
        return Err("请选择本机的 JSON 身份文件。".into());
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

impl ProfileDraft {
    fn normalize(
        self,
        id: String,
        fallback_appearance: RemoteAppearance,
    ) -> Result<Profile, String> {
        let name = self.name.trim().to_owned();
        if !valid_name(&name) {
            return Err("请填写有效的连接名称。".into());
        }
        let address: SocketAddr = self
            .address
            .trim()
            .parse()
            .ok()
            .filter(|address: &SocketAddr| address.port() != 0)
            .ok_or("请输入 IP 地址和非零端口，例如 192.168.1.10:4433。")?;
        validate_identity_path(&self.identity_path)?;
        let appearance = match self.appearance {
            Some(raw) => normalize_appearance(raw, &fallback_appearance.color, true)?,
            None => fallback_appearance,
        };
        Ok(Profile {
            id,
            name,
            address,
            identity_path: self.identity_path,
            auto_connect: self.auto_connect,
            allow_audio: true,
            allow_microphone: self.allow_microphone,
            appearance,
            mapped_tray_icons: Vec::new(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SavedProfiles {
    profiles: Vec<Profile>,
}

pub(crate) struct ProfileStore {
    config_dir: PathBuf,
    // The single desktop instance shares this store across all Tauri commands.
    // Hold the lock from loading the current file through its atomic replacement.
    transaction: Mutex<()>,
}

impl ProfileStore {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            transaction: Mutex::new(()),
        }
    }

    pub(crate) fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// A missing config represents an empty directory. An unreadable or malformed
    /// file must be reported so a later edit cannot erase existing connections.
    fn read(&self) -> Result<Vec<Profile>, String> {
        let file = match File::open(self.config_dir.join("profiles.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("无法读取连接配置：{error}")),
        };
        let mut saved: SavedProfiles = serde_json::from_reader(BufReader::new(file))
            .map_err(|_| "连接配置格式无效，请检查 profiles.json。")?;
        let mut ids = HashSet::new();
        for (index, profile) in saved.profiles.iter_mut().enumerate() {
            let id = Uuid::try_parse(&profile.id)
                .map_err(|_| "连接配置包含无效的标识，请检查 profiles.json。")?;
            if !ids.insert(id)
                || !valid_name(&profile.name)
                || profile.address.port() == 0
                || validate_identity_path(&profile.identity_path).is_err()
            {
                return Err("连接配置包含无效的数据，请检查 profiles.json。".into());
            }
            profile.id = id.to_string();
            let slot_color = PRESET_COLORS[index % PRESET_COLORS.len()].0;
            profile.appearance =
                normalize_appearance(std::mem::take(&mut profile.appearance), slot_color, false)
                    .unwrap_or_else(|_| RemoteAppearance::for_slot(index));
            profile.mapped_tray_icons =
                normalize_tray_icons(std::mem::take(&mut profile.mapped_tray_icons));
        }
        Ok(saved.profiles)
    }

    fn write(&self, profiles: Vec<Profile>) -> Result<(), String> {
        fn persist(dir: &Path, profiles: Vec<Profile>) -> io::Result<()> {
            fs::create_dir_all(dir)?;
            let target = dir.join("profiles.json");
            let temp = dir.join(format!(".profiles-{}.tmp", Uuid::new_v4()));
            let written = (|| -> io::Result<()> {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp)?;
                serde_json::to_writer_pretty(&mut file, &SavedProfiles { profiles })?;
                file.write_all(b"\n")?;
                file.sync_all()?;
                Ok(())
            })();
            if let Err(error) = written {
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
            let mut last_error = None;
            for attempt in 0..16u32 {
                match fs::rename(&temp, &target) {
                    Ok(()) => return Ok(()),
                    Err(error)
                        if error.kind() == io::ErrorKind::PermissionDenied
                            || matches!(error.raw_os_error(), Some(5 | 32)) =>
                    {
                        last_error = Some(error);
                        if attempt < 15 {
                            std::thread::sleep(Duration::from_millis(
                                10 + u64::from(attempt).min(4) * 5,
                            ));
                        }
                    }
                    Err(error) => {
                        let _ = fs::remove_file(&temp);
                        return Err(error);
                    }
                }
            }
            let _ = fs::remove_file(&temp);
            Err(last_error.unwrap_or_else(|| io::Error::other("rename failed")))
        }
        persist(&self.config_dir, profiles).map_err(|error| format!("无法保存连接配置：{error}"))
    }

    pub(crate) fn list(&self) -> Result<Vec<Profile>, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        self.read()
    }

    pub(crate) fn save(
        &self,
        id: Option<&str>,
        draft: ProfileDraft,
        validate: impl FnOnce(&Profile) -> Result<(), String>,
    ) -> Result<Profile, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let index = id
            .map(|id| {
                profiles
                    .iter()
                    .position(|p| p.id == id)
                    .ok_or("此连接已被移除。")
            })
            .transpose()?;
        let fallback_appearance = match index {
            Some(i) => profiles[i].appearance.clone(),
            None => RemoteAppearance {
                color: next_unused_preset_color(&profiles).to_owned(),
                icon: DEFAULT_REMOTE_ICON.to_owned(),
                custom_icon_path: None,
            },
        };
        let mut profile = draft.normalize(
            id.map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            fallback_appearance,
        )?;
        if let Some(i) = index {
            profile.allow_audio = profiles[i].allow_audio;
            profile.allow_microphone = profiles[i].allow_microphone;
            profile
                .mapped_tray_icons
                .clone_from(&profiles[i].mapped_tray_icons);
        }
        // An unavailable credential can still be renamed or have auto-connect
        // switched off. A newly selected credential must be a real file.
        let same_identity =
            index.is_some_and(|i| profiles[i].identity_path == profile.identity_path);
        if !same_identity && !fs::metadata(&profile.identity_path).is_ok_and(|file| file.is_file())
        {
            return Err("身份文件不可用，请重新选择。".into());
        }
        if profiles.iter().any(|other| {
            other.id != profile.id
                && other.address == profile.address
                && (other.identity_path == profile.identity_path
                    || same_file::is_same_file(&other.identity_path, &profile.identity_path)
                        .unwrap_or(false))
        }) {
            return Err("该地址和身份文件已存在于连接列表中。".into());
        }
        validate(&profile)?;
        match index {
            Some(index) => profiles[index] = profile.clone(),
            None => profiles.push(profile.clone()),
        }
        self.write(profiles)?;
        Ok(profile)
    }

    pub(crate) fn set_allow_audio(&self, id: &str, allow_audio: bool) -> Result<bool, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let Some(profile) = profiles.iter_mut().find(|p| p.id == id) else {
            return Ok(false);
        };
        if profile.allow_audio == allow_audio {
            return Ok(true);
        }
        profile.allow_audio = allow_audio;
        self.write(profiles)?;
        Ok(true)
    }

    pub(crate) fn set_allow_microphone(
        &self,
        id: &str,
        allow_microphone: bool,
    ) -> Result<bool, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let Some(profile) = profiles.iter_mut().find(|p| p.id == id) else {
            return Ok(false);
        };
        if profile.allow_microphone == allow_microphone {
            return Ok(true);
        }
        profile.allow_microphone = allow_microphone;
        self.write(profiles)?;
        Ok(true)
    }

    pub(crate) fn set_mapped_tray_icons(
        &self,
        id: &str,
        icon_ids: Vec<String>,
    ) -> Result<bool, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let Some(profile) = profiles.iter_mut().find(|p| p.id == id) else {
            return Ok(false);
        };
        let normalized = normalize_tray_icons(icon_ids);
        if profile.mapped_tray_icons == normalized {
            return Ok(true);
        }
        profile.mapped_tray_icons = normalized;
        self.write(profiles)?;
        Ok(true)
    }

    pub(crate) fn remove(&self, id: &str) -> Result<(), String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let index = profiles
            .iter()
            .position(|p| p.id == id)
            .ok_or("此连接已被移除。")?;
        profiles.remove(index);
        self.write(profiles)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairProfileDraft {
    #[serde(default)]
    pub name: String,
    pub pairing_input: String,
    #[serde(default)]
    pub pairing_code: String,
    #[serde(default = "auto_connect_default")]
    pub auto_connect: bool,
    #[serde(default = "auto_connect_default")]
    pub allow_microphone: bool,
    #[serde(default)]
    pub appearance: Option<RemoteAppearance>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectedCredential {
    pub path: PathBuf,
    pub is_bundle: bool,
    pub suggested_name: Option<String>,
    pub suggested_address: Option<String>,
}

pub(crate) fn inspect_credential_file(path: PathBuf) -> Result<InspectedCredential, String> {
    match anyremote_session::ImportedCredential::load(&path) {
        Ok(anyremote_session::ImportedCredential::Bundle(bundle)) => Ok(InspectedCredential {
            path,
            is_bundle: true,
            suggested_name: Some(bundle.name),
            suggested_address: bundle.addresses.into_iter().next(),
        }),
        Ok(anyremote_session::ImportedCredential::Identity(_)) => Ok(InspectedCredential {
            path,
            is_bundle: false,
            suggested_name: None,
            suggested_address: None,
        }),
        Err(error) => Err(format!("无法读取该文件：{error}")),
    }
}

pub(crate) fn apply_bundle_defaults(
    draft: &mut ProfileDraft,
    store_identity: impl FnOnce(&anyremote_session::Identity) -> Result<PathBuf, String>,
) -> Result<(), String> {
    if let Ok(anyremote_session::ImportedCredential::Bundle(bundle)) =
        anyremote_session::ImportedCredential::load(&draft.identity_path)
    {
        if draft.name.trim().is_empty() {
            draft.name = bundle.name;
        }
        if draft.address.trim().is_empty()
            && let Some(first_addr) = bundle.addresses.first()
        {
            draft.address = first_addr.clone();
        }
        draft.identity_path = store_identity(&bundle.identity)?;
    }
    Ok(())
}

pub(crate) struct ResolvedPairingTarget {
    pub address: SocketAddr,
    pub expected_fingerprint: Option<String>,
    pub code: String,
    pub uri_name: Option<String>,
}

pub(crate) fn parse_pairing_target(
    draft: &PairProfileDraft,
) -> Result<ResolvedPairingTarget, String> {
    let input = draft.pairing_input.trim();
    if input.to_ascii_lowercase().starts_with("anyremote://pair?") {
        let parsed = anyremote_session::parse_pairing_uri(input).map_err(|e| e.to_string())?;
        Ok(ResolvedPairingTarget {
            address: parsed.address,
            expected_fingerprint: parsed.server_fingerprint,
            code: parsed.code,
            uri_name: parsed.name,
        })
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
        Ok(ResolvedPairingTarget {
            address,
            expected_fingerprint: None,
            code,
            uri_name: None,
        })
    }
}

pub(crate) fn format_pairing_error(error: impl std::fmt::Display) -> String {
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
}

pub(crate) fn choose_paired_profile_name(
    draft_name: &str,
    uri_name: Option<String>,
    server_name: String,
    address: SocketAddr,
) -> String {
    if !draft_name.trim().is_empty() {
        draft_name.trim().to_owned()
    } else if let Some(name) = uri_name.filter(|s| !s.trim().is_empty()) {
        name
    } else if !server_name.trim().is_empty() {
        server_name
    } else {
        address.to_string()
    }
}

/// Parses the trailing numeric wire ID (`display_id` or `window_id`) from a
/// Windows launcher token (`r{attempt}-{d|w}-{session}-{connection}-{id}`) or
/// a shared projection ID (`{backend}-{disp|win}-{id}`).
fn parse_remote_target_numeric_id(ui_id: &str, kind: char) -> Option<u64> {
    if let Some((scope, rest)) = ui_id.strip_prefix('r').and_then(|s| s.split_once('-'))
        && scope.parse::<u64>().is_ok_and(|attempt| attempt > 0)
        && !scope.starts_with('0')
        && let Some((tag, ids)) = rest.split_once('-')
        && tag.len() == 1
        && tag.starts_with(kind)
    {
        let mut parts = ids.split('-');
        let _session: u64 = parts.next()?.parse().ok()?;
        let _connection: u64 = parts.next()?.parse().ok()?;
        let raw_id: u64 = parts.next()?.parse().ok()?;
        if parts.next().is_none() {
            return Some(raw_id);
        }
    }
    match kind {
        'd' => anyremote_client_core::directory_projection::parse_display_ui_id(ui_id)
            .map(|(_, id)| id),
        'w' => {
            anyremote_client_core::directory_projection::parse_window_ui_id(ui_id).map(|(_, id)| id)
        }
        _ => None,
    }
}

/// Resolves a backend's live display UI token from `snapshot` for
/// `switch_remote_view_mode`, matching Windows `r{attempt}-d-{session}-{conn}-{id}`
/// tokens (and shared projection tokens) instead of guessing synthetic strings.
pub(crate) fn resolve_remote_display_id(
    snapshot: &crate::model::Directory,
    backend_id: &str,
    target_id: Option<u64>,
) -> Result<String, String> {
    let mut backend_displays = snapshot
        .displays
        .iter()
        .filter(|d| d.backend_id == backend_id);
    if let Some(raw) = target_id {
        backend_displays
            .find(|d| parse_remote_target_numeric_id(&d.id, 'd') == Some(raw))
            .map(|d| d.id.clone())
            .ok_or_else(|| format!("当前远端未找到目标显示器 #{raw}。"))
    } else {
        snapshot
            .displays
            .iter()
            .filter(|d| d.backend_id == backend_id)
            .find(|d| d.primary)
            .or_else(|| {
                snapshot
                    .displays
                    .iter()
                    .find(|d| d.backend_id == backend_id)
            })
            .map(|d| d.id.clone())
            .ok_or_else(|| "当前远端没有可用的显示器。".to_owned())
    }
}

/// Resolves a backend's live window UI token from `snapshot` for
/// `switch_remote_view_mode`, matching windows owned by `backend_id`'s
/// applications rather than assuming a `{backend_id}:` prefix.
pub(crate) fn resolve_remote_window_id(
    snapshot: &crate::model::Directory,
    backend_id: &str,
    target_id: Option<u64>,
) -> Result<String, String> {
    let app_ids: HashSet<&str> = snapshot
        .applications
        .iter()
        .filter(|app| app.backend_id == backend_id)
        .map(|app| app.id.as_str())
        .collect();
    let mut backend_windows = snapshot
        .windows
        .iter()
        .filter(|w| app_ids.contains(w.application_id.as_str()));
    if let Some(raw) = target_id {
        backend_windows
            .find(|w| parse_remote_target_numeric_id(&w.id, 'w') == Some(raw))
            .map(|w| w.id.clone())
            .ok_or_else(|| format!("当前远端未找到目标窗口 #{raw}。"))
    } else {
        backend_windows
            .next()
            .map(|w| w.id.clone())
            .ok_or_else(|| "当前远端没有可见窗口。".to_owned())
    }
}
