//! Scriptable diagnostics and physical pixel mapping for the debug client.
pub use anyremote_client_core::{commands, mapping, platform};

/// Effective UI language shared across native viewer menus, dialogs, and shell
/// integration. Defaults to the current Windows user UI language until
/// overridden by the desktop application's language setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiLocale {
    ZhCn,
    En,
}

impl UiLocale {
    pub const fn is_zh(self) -> bool {
        matches!(self, Self::ZhCn)
    }

    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }
}

static UI_LOCALE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Detects the current user's OS UI language (`zh-CN` for Chinese, `en` otherwise).
pub fn detect_system_ui_locale() -> UiLocale {
    #[cfg(windows)]
    {
        // SAFETY: read-only Win32 query of the current user's preferred UI language ID.
        let lang_id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
        // Primary language ID `0x04` is `LANG_CHINESE`.
        if (lang_id & 0x03ff) == 0x04 {
            UiLocale::ZhCn
        } else {
            UiLocale::En
        }
    }
    #[cfg(not(windows))]
    {
        UiLocale::En
    }
}

/// Sets the effective UI locale for all native dialogs, menus, and shell items.
pub fn set_ui_locale(locale: UiLocale) {
    let raw = match locale {
        UiLocale::ZhCn => 1,
        UiLocale::En => 2,
    };
    UI_LOCALE.store(raw, std::sync::atomic::Ordering::Release);
}

/// Returns the active UI locale (auto-detecting the OS UI language on first use).
pub fn ui_locale() -> UiLocale {
    match UI_LOCALE.load(std::sync::atomic::Ordering::Acquire) {
        1 => UiLocale::ZhCn,
        2 => UiLocale::En,
        _ => {
            let detected = detect_system_ui_locale();
            set_ui_locale(detected);
            detected
        }
    }
}

/// Lock-free bitmask tracking physical keys currently consumed by an
/// in-process `WH_KEYBOARD_LL` hook (for example `VK_LWIN` / `VK_SPACE` /
/// `VK_TAB` / `VK_SNAPSHOT` forwarded to a Full Desktop viewer). Because
/// returning `1` from `WH_KEYBOARD_LL` suppresses Win32's `GetKeyState` /
/// `GetAsyncKeyState` updates, key reconciliation consults both live held keys
/// and in-flight posted key-ups alongside OS state so fast chords (e.g. rapid
/// `Win+Space` taps) stay intact until the viewer actually dequeues the UP.
#[cfg(windows)]
static HOOK_HELD_KEYS: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

#[cfg(windows)]
static HOOK_PENDING_UPS: [std::sync::atomic::AtomicU32; 256] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 256];

/// Records whether `vk` is currently physically held inside a `WH_KEYBOARD_LL`
/// desktop grab.
#[cfg(windows)]
pub fn set_hook_held_key(vk: u16, down: bool) {
    if vk >= 256 {
        return;
    }
    let word = usize::from(vk >> 6);
    let bit = 1u64 << (vk & 63);
    if down {
        HOOK_HELD_KEYS[word].fetch_or(bit, std::sync::atomic::Ordering::Release);
    } else {
        HOOK_HELD_KEYS[word].fetch_and(!bit, std::sync::atomic::Ordering::Release);
    }
}

/// Records that `WH_KEYBOARD_LL` is posting a synthetic `WM_KEYUP`/`WM_SYSKEYUP`
/// for `vk` to the viewer surface. Call BEFORE `set_hook_held_key(vk, false)` so
/// key reconciliation never treats `vk` as prematurely released while earlier
/// chord messages (e.g. `Space DOWN` in a fast `Win+Space` tap) are still queued.
#[cfg(windows)]
pub fn note_hook_posted_key_up(vk: u16) {
    if vk >= 256 {
        return;
    }
    HOOK_PENDING_UPS[usize::from(vk)].fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

#[cfg(windows)]
pub(crate) fn consume_hook_posted_key_up(vk: u16) {
    if vk >= 256 {
        return;
    }
    let _ = HOOK_PENDING_UPS[usize::from(vk)].fetch_update(
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
        |count| count.checked_sub(1),
    );
}

/// Clears all keys previously marked as physically held or queued by `WH_KEYBOARD_LL`.
#[cfg(windows)]
pub fn clear_hook_held_keys() {
    for word in &HOOK_HELD_KEYS {
        word.store(0, std::sync::atomic::Ordering::Release);
    }
    for count in &HOOK_PENDING_UPS {
        count.store(0, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(windows)]
pub(crate) fn is_hook_held_key(vk: u16) -> bool {
    if vk >= 256 {
        return false;
    }
    let word = usize::from(vk >> 6);
    let bit = 1u64 << (vk & 63);
    (HOOK_HELD_KEYS[word].load(std::sync::atomic::Ordering::Acquire) & bit) != 0
        || HOOK_PENDING_UPS[usize::from(vk)].load(std::sync::atomic::Ordering::Acquire) > 0
}

#[cfg(windows)]
pub(crate) use anyremote_client_core::{
    attachment_switch, core, desktop_resume, drag, frame_queue, gesture, hit_test, ime, input_gate,
    input_state, related_windows, viewport, viewport_state, window_catalog,
};

#[cfg(windows)]
mod client;
#[cfg(windows)]
mod decode_worker;
#[cfg(windows)]
mod microphone;
#[cfg(windows)]
mod native_ime;
#[cfg(windows)]
mod network;
#[cfg(windows)]
pub mod passkey;
#[cfg(windows)]
mod playback;
#[cfg(windows)]
mod presenter;
#[cfg(windows)]
mod uac_view;
#[cfg(windows)]
mod viewer;

#[cfg(windows)]
pub use anyremote_windows_audio::{MicrophoneDevice, list_microphones};
#[cfg(windows)]
pub use anyremote_windows_exchange::Action as EmbeddedExchange;
#[cfg(windows)]
pub use client::run;
#[cfg(windows)]
pub use core::DesktopAction;

#[cfg(windows)]
mod embedded;
#[cfg(windows)]
pub use embedded::{
    DisplayFocus, EmbeddedClient, EmbeddedDirectory, EmbeddedEvent, EmbeddedIntent,
    MappedWindowPlacement, WindowPresentation,
};
#[cfg(windows)]
pub use uac_view::{focus_live_uac_viewer_window, is_uac_viewer_window};
#[cfg(windows)]
pub use viewer::{mapped_window_client_point, record_tray_popup_anchor};

#[cfg(windows)]
mod video_view;

#[cfg(all(test, windows))]
mod test_support;
#[cfg(all(test, windows))]
mod windows_core_tests;

#[cfg(windows)]
type DiagnosticSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

#[cfg(windows)]
static DIAGNOSTIC_SINK: std::sync::OnceLock<DiagnosticSink> = std::sync::OnceLock::new();

#[cfg(windows)]
struct DiagnosticRing {
    next_seq: u64,
    entries: std::collections::VecDeque<(u64, String, bool)>,
}

#[cfg(windows)]
static DIAGNOSTIC_RING: std::sync::OnceLock<std::sync::Mutex<DiagnosticRing>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
const MAX_DIAGNOSTIC_RING_ENTRIES: usize = 128;
#[cfg(windows)]
const MAX_DIAGNOSTIC_WIRE_BYTES: usize = 1024;

#[cfg(windows)]
fn diagnostic_ring() -> &'static std::sync::Mutex<DiagnosticRing> {
    DIAGNOSTIC_RING.get_or_init(|| {
        std::sync::Mutex::new(DiagnosticRing {
            next_seq: 1,
            entries: std::collections::VecDeque::with_capacity(MAX_DIAGNOSTIC_RING_ENTRIES),
        })
    })
}

#[cfg(windows)]
fn sanitize_diagnostic_line(message: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(message.len().min(MAX_DIAGNOSTIC_WIRE_BYTES));
    for ch in message.chars() {
        let out = match ch {
            '\r' | '\n' | '\0' => ' ',
            other => other,
        };
        if cleaned.len() + out.len_utf8() > MAX_DIAGNOSTIC_WIRE_BYTES {
            break;
        }
        cleaned.push(out);
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == cleaned.len() {
        Some(cleaned)
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(windows)]
fn is_urgent_diagnostic(line: &str) -> bool {
    line.starts_with("client_pipeline_snapshot ")
        || line.starts_with("video decoder active:")
        || line.starts_with("video decoder worker started:")
        || line.starts_with("client HEVC D3D11 decoder probe:")
        || line.starts_with("Mapped video uses software")
        || line.starts_with("video decode error:")
        || line.starts_with("HEVC runtime decode failed")
        || line.starts_with("Mapped viewport ")
        || line.starts_with("dedicated D3D11 device ")
        || line.starts_with("viewer pump fatal error:")
}

#[cfg(windows)]
pub(crate) fn diagnostic_head_seq() -> u64 {
    diagnostic_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .next_seq
}

#[cfg(windows)]
pub(crate) fn peek_diagnostics_since(cursor: u64) -> (usize, bool) {
    let ring = diagnostic_ring().lock().unwrap_or_else(|e| e.into_inner());
    let mut count = 0usize;
    let mut urgent = false;
    for (seq, _, is_urgent) in &ring.entries {
        if *seq >= cursor {
            count += 1;
            urgent |= *is_urgent;
        }
    }
    (count, urgent)
}

#[cfg(windows)]
pub(crate) fn drain_diagnostics_since(cursor: &mut u64, max_lines: usize) -> Vec<String> {
    let ring = diagnostic_ring().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (seq, line, _) in &ring.entries {
        if *seq >= *cursor {
            out.push(line.clone());
            *cursor = seq.saturating_add(1);
            if out.len() >= max_lines {
                break;
            }
        }
    }
    out
}

/// Registers an optional sink receiving diagnostic lines (decoder fallbacks,
/// mapped viewer errors, video anomalies) when embedded in a GUI application
/// whose `stderr` is detached.
#[cfg(windows)]
pub fn set_diagnostic_sink(sink: DiagnosticSink) {
    let _ = DIAGNOSTIC_SINK.set(sink);
}

#[cfg(windows)]
pub(crate) fn log_diagnostic(message: &str) {
    if let Some(clean) = sanitize_diagnostic_line(message) {
        let urgent = is_urgent_diagnostic(&clean);
        let mut ring = diagnostic_ring().lock().unwrap_or_else(|e| e.into_inner());
        let seq = ring.next_seq;
        ring.next_seq = ring.next_seq.saturating_add(1);
        if ring.entries.len() >= MAX_DIAGNOSTIC_RING_ENTRIES {
            ring.entries.pop_front();
        }
        ring.entries.push_back((seq, clean, urgent));
    }
    if let Some(sink) = DIAGNOSTIC_SINK.get() {
        sink(message);
    } else {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), "{message}");
    }
}

#[cfg(all(test, windows))]
mod diagnostic_ring_tests {
    use super::*;

    #[test]
    fn diagnostic_sanitization_strips_newlines_and_truncates_utf8_cleanly() {
        assert_eq!(sanitize_diagnostic_line("  \r\n\0  "), None);
        assert_eq!(
            sanitize_diagnostic_line("line1\r\nline2\0end").as_deref(),
            Some("line1  line2 end")
        );
        let long_utf8 = "中".repeat(500);
        let sanitized = sanitize_diagnostic_line(&long_utf8).unwrap();
        assert!(sanitized.len() <= MAX_DIAGNOSTIC_WIRE_BYTES);
        assert!(sanitized.chars().all(|c| c == '中'));
    }

    #[test]
    fn diagnostic_ring_tracks_cursor_and_urgency() {
        let mut cursor = diagnostic_head_seq();
        log_diagnostic("client_stream_stats att=6 fps=30.0");
        log_diagnostic("video decoder active: attachment=6 backend=d3d11(H.264) size=1920x1080");
        let (count, urgent) = peek_diagnostics_since(cursor);
        assert!(count >= 2);
        assert!(urgent);
        let drained = drain_diagnostics_since(&mut cursor, 32);
        assert!(
            drained
                .iter()
                .any(|l| l.contains("video decoder active: attachment=6"))
        );
        assert_eq!(peek_diagnostics_since(cursor).0, 0);
    }

    #[test]
    fn hook_held_keys_bitmask_tracks_individual_vks_and_clears_cleanly() {
        clear_hook_held_keys();
        assert!(!is_hook_held_key(0x5b));
        set_hook_held_key(0x5b, true); // VK_LWIN
        set_hook_held_key(0x20, true); // VK_SPACE
        set_hook_held_key(0x09, true); // VK_TAB
        assert!(is_hook_held_key(0x5b));
        assert!(is_hook_held_key(0x20));
        assert!(is_hook_held_key(0x09));
        assert!(!is_hook_held_key(0x5c));
        set_hook_held_key(0x20, false);
        assert!(!is_hook_held_key(0x20));
        assert!(is_hook_held_key(0x5b));
        clear_hook_held_keys();
        assert!(!is_hook_held_key(0x5b));
        assert!(!is_hook_held_key(0x09));
    }
}
