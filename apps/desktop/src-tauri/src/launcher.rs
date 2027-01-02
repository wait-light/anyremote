//! The launcher stays resident; dismissing it never closes mapped windows.
use tauri::{AppHandle, Emitter, Manager, Theme, WebviewWindow, WindowEvent, window::Color};
#[cfg(not(windows))]
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

#[cfg(windows)]
static ACTIVATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
static MAIN_UI_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(windows)]
static MAIN_WINDOW: std::sync::OnceLock<std::sync::Mutex<Option<WebviewWindow>>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
static MONOTONIC_EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

#[cfg(windows)]
static LAST_PRESENT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
static LAST_TASKBAR_BLUR_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
static LAST_PRESENTED_REMOTE: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
const TRAY_OVERFLOW_FOCUS_GRACE_MS: u64 = 250;

#[cfg(windows)]
const TASKBAR_TOGGLE_DEBOUNCE_MS: u64 = 400;

#[cfg(windows)]
fn monotonic_ms() -> u64 {
    let epoch = MONOTONIC_EPOCH.get_or_init(std::time::Instant::now);
    epoch.elapsed().as_millis().max(1) as u64
}

#[cfg(windows)]
static BASE_STYLES: std::sync::OnceLock<(isize, isize)> = std::sync::OnceLock::new();

#[cfg(windows)]
static FLOATING_PALETTE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(windows)]
const PALETTE_SUBCLASS_ID: usize = 0x4159;

/// Configured logical dimensions of the main launcher window (`tauri.conf.json`).
#[cfg(windows)]
const LAUNCHER_LOGICAL_WIDTH: i32 = 800;
#[cfg(windows)]
const LAUNCHER_LOGICAL_HEIGHT: i32 = 508;

#[cfg(windows)]
pub(crate) fn activation() -> u64 {
    ACTIVATION.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub(crate) fn foreground() -> isize {
    // SAFETY: reads the current input desktop's foreground window without changing focus.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize }
}

#[cfg(windows)]
pub(crate) fn is_owned_by(hwnd: isize, owner: isize) -> bool {
    if hwnd == 0 || owner == 0 {
        return false;
    }
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor},
    };
    // SAFETY: read-only root-owner lookup on the supplied handles.
    unsafe { GetAncestor(HWND(hwnd as _), GA_ROOTOWNER).0 as isize == owner }
}

#[cfg(windows)]
#[path = "launcher_animation.rs"]
mod animation;
#[cfg(windows)]
#[path = "launcher_hotkey.rs"]
mod hotkey;
#[cfg(target_os = "macos")]
#[path = "macos_launcher_hotkey.rs"]
mod macos_hotkey;
#[cfg(windows)]
#[path = "launcher_mapped_keys.rs"]
mod mapped_keys;

#[cfg(windows)]
pub(crate) fn apply_launcher_shortcut(
    app: &AppHandle,
    shortcut: Option<crate::settings::ParsedShortcut>,
) {
    hotkey::set_active_shortcut(shortcut);
    if SHORTCUT_UNAVAILABLE.load(std::sync::atomic::Ordering::Acquire) {
        report_shortcut_unavailable(app);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn apply_launcher_shortcut(
    app: &AppHandle,
    shortcut: Option<crate::settings::ParsedShortcut>,
) {
    macos_hotkey::apply_shortcut(app, shortcut);
}

#[tauri::command]
pub fn set_shortcut_recording(view: WebviewWindow, active: bool) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    #[cfg(windows)]
    hotkey::set_recording(active);
    #[cfg(not(windows))]
    let _ = active;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn bind_mapped_shortcut(hwnd: windows::Win32::Foundation::HWND, desktop: bool) {
    if (desktop || hotkey::INSTALLED.load(std::sync::atomic::Ordering::Acquire))
        && let Err(error) = mapped_keys::install(hwnd, desktop)
    {
        diagnostic!("Cannot bind the launcher shortcut to the mapped window: {error}");
    }
}

#[cfg(windows)]
pub struct Shortcut(std::sync::Mutex<Option<hotkey::Shortcut>>);

static SHORTCUT_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "macos")]
fn install_macos_menu(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let open_launcher = MenuItem::with_id(app, "open-launcher", "打开启动器", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "open-settings", "设置…", true, Some("CmdOrCtrl+,"))?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let hide = PredefinedMenuItem::hide(app, Some("隐藏 AnyRemote"))?;
    let hide_others = PredefinedMenuItem::hide_others(app, Some("隐藏其他"))?;
    let show_all = PredefinedMenuItem::show_all(app, Some("全部显示"))?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "退出 AnyRemote", true, Some("CmdOrCtrl+Q"))?;

    let app_submenu = Submenu::with_items(
        app,
        "AnyRemote",
        true,
        &[
            &open_launcher,
            &settings,
            &sep1,
            &hide,
            &hide_others,
            &show_all,
            &sep2,
            &quit,
        ],
    )?;

    let undo = PredefinedMenuItem::undo(app, None)?;
    let redo = PredefinedMenuItem::redo(app, None)?;
    let edit_sep = PredefinedMenuItem::separator(app)?;
    let cut = PredefinedMenuItem::cut(app, None)?;
    let copy = PredefinedMenuItem::copy(app, None)?;
    let paste = PredefinedMenuItem::paste(app, None)?;
    let select_all = PredefinedMenuItem::select_all(app, None)?;
    let edit_submenu = Submenu::with_items(
        app,
        "编辑",
        true,
        &[&undo, &redo, &edit_sep, &cut, &copy, &paste, &select_all],
    )?;

    let menu = Menu::with_items(app, &[&app_submenu, &edit_submenu])?;
    app.set_menu(menu)?;
    app.on_menu_event(|app, event| match event.id.as_ref() {
        "open-launcher" => show_or_report(app),
        "open-settings" => show_settings_or_report(app, "general"),
        "quit" => app.exit(0),
        _ => {}
    });
    Ok(())
}

#[cfg(not(windows))]
fn build_tray_menu(app: &AppHandle) -> Result<Menu<tauri::Wry>, tauri::Error> {
    let settings = MenuItem::with_id(app, "open-settings", "设置...", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    Menu::with_items(app, &[&settings, &quit])
}

#[cfg(windows)]
pub(crate) fn dispatch_tray_command(app: &AppHandle, command: crate::tray_menu::TrayCommand) {
    match command {
        crate::tray_menu::TrayCommand::ConnectRemote(id) => {
            if let Some(host) = app.try_state::<crate::host::Host>()
                && let Err(error) = host.connect_remote(app, &id)
            {
                diagnostic!("Cannot connect remote {id} from tray menu: {error}");
            }
        }
        crate::tray_menu::TrayCommand::DisconnectRemote(id) => {
            if let Some(host) = app.try_state::<crate::host::Host>()
                && let Err(error) = host.disconnect_remote(app, &id)
            {
                diagnostic!("Cannot disconnect remote {id} from tray menu: {error}");
            }
        }
        crate::tray_menu::TrayCommand::ToggleRemoteAudio { id, enabled } => {
            if let Some(host) = app.try_state::<crate::host::Host>()
                && let Err(error) = host.set_remote_session_audio(app, &id, enabled)
            {
                diagnostic!("Cannot toggle audio for remote {id} from tray menu: {error}");
            }
        }
        crate::tray_menu::TrayCommand::ToggleRemoteMicrophone { id, enabled } => {
            if let Some(host) = app.try_state::<crate::host::Host>()
                && let Err(error) = host.set_remote_session_microphone(app, &id, enabled)
            {
                diagnostic!("Cannot toggle microphone for remote {id} from tray menu: {error}");
            }
        }
        crate::tray_menu::TrayCommand::DisconnectAllRemotes => {
            if let Some(host) = app.try_state::<crate::host::Host>()
                && let Err(error) = host.disconnect_all_remotes(app)
            {
                diagnostic!("Cannot disconnect remotes from tray menu: {error}");
            }
        }
        crate::tray_menu::TrayCommand::DisconnectLocalServer => {
            crate::local_server::disconnect_from_tray(app);
        }
        crate::tray_menu::TrayCommand::OpenSettings => show_settings_or_report(app, "general"),
        crate::tray_menu::TrayCommand::Quit => app.exit(0),
    }
}

pub(crate) fn refresh_tray_menu(app: &AppHandle) {
    #[cfg(not(windows))]
    {
        let Some(tray) = app.tray_by_id("anyremote") else {
            return;
        };
        if let Ok(menu) = build_tray_menu(app)
            && let Err(error) = tray.set_menu(Some(menu))
        {
            diagnostic!("Cannot refresh tray menu: {error}");
        }
    }
    #[cfg(windows)]
    refresh_tray_tooltip(app);
}

pub fn initialize(
    app: &AppHandle,
    window: &WebviewWindow,
) -> Result<(), Box<dyn std::error::Error>> {
    update_background(window, window.theme()?);
    #[cfg(target_os = "macos")]
    {
        use window_vibrancy::{NSVisualEffectMaterial, NSVisualEffectState, apply_vibrancy};
        if let Err(error) = apply_vibrancy(
            window,
            NSVisualEffectMaterial::HudWindow,
            Some(NSVisualEffectState::Active),
            Some(16.0),
        ) {
            diagnostic!("Cannot apply macOS vibrancy: {error}");
        }
        if let Err(error) = install_macos_menu(app) {
            diagnostic!("Cannot install macOS menu bar: {error}");
        }
    }
    #[cfg(windows)]
    {
        // SAFETY: read-only current thread ID query on the main UI thread.
        MAIN_UI_TID.store(
            unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
            std::sync::atomic::Ordering::Release,
        );
        if let Ok(mut guard) = MAIN_WINDOW
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
        {
            *guard = Some(window.clone());
        }
        install_palette_subclass(window)?;
        if let Ok(hwnd) = window.hwnd() {
            crate::shell::apply_brand_window_icon(hwnd);
            animation::initialize_hwnd(hwnd);
        }
        apply_window_mode(window, true)?;
        round_native_corners(window)?;
    }
    let owned = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if let Err(error) = hide(&owned) {
                diagnostic!("Cannot dismiss launcher: {error}");
            }
        }
        WindowEvent::Focused(false) => {
            #[cfg(windows)]
            hotkey::set_recording(false);
            if let Err(error) = dismiss_if_inactive(&owned) {
                diagnostic!("Cannot dismiss inactive launcher: {error}");
            }
        }
        WindowEvent::ThemeChanged(theme) => update_background(&owned, *theme),
        _ => {}
    });

    #[cfg(windows)]
    {
        crate::tray_menu::init(app.clone())?;
    }

    #[cfg(not(windows))]
    {
        let menu = build_tray_menu(app)?;
        TrayIconBuilder::with_id("anyremote")
            .icon(crate::icons::brand())
            .tooltip("AnyRemote")
            .menu(&menu)
            .show_menu_on_left_click(false)
            .on_menu_event(|app, event| match event.id.as_ref() {
                "open-settings" => show_settings_or_report(app, "general"),
                "quit" => app.exit(0),
                _ => {}
            })
            .on_tray_icon_event(|tray, event| {
                if matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                ) {
                    show_or_report(tray.app_handle());
                }
            })
            .build(app)?;
    }

    #[cfg(windows)]
    {
        let initial_shortcut = app
            .try_state::<crate::settings::AppSettings>()
            .and_then(|s| s.parsed_launcher_shortcut());
        hotkey::set_active_shortcut(initial_shortcut);
        let shortcut = match hotkey::Shortcut::start(app.clone()) {
            Ok(shortcut) => Some(shortcut),
            Err(error) => {
                diagnostic!("Launcher remains available without global shortcut: {error}");
                SHORTCUT_UNAVAILABLE.store(true, std::sync::atomic::Ordering::Release);
                report_shortcut_unavailable(app);
                None
            }
        };
        app.manage(Shortcut(std::sync::Mutex::new(shortcut)));
    }

    Ok(())
}

#[cfg(windows)]
fn is_taskbar_or_tray_overflow(hwnd: windows::Win32::Foundation::HWND) -> bool {
    if hwnd.0.is_null() {
        return true;
    }
    let mut buf = [0u16; 96];
    // SAFETY: read-only class name query into stack buffer.
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        class.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "TopLevelWindowForOverflowXamlIsland"
            | "NotifyIconOverflowWindow"
            | "XamlExplorerHostIslandWindow"
            | "AnyRemote.TaskbarAnchor"
    )
}

#[cfg(windows)]
fn claim_foreground(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::{
        System::Threading::{AttachThreadInput, GetCurrentThreadId},
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow,
            GetWindowThreadProcessId, SetForegroundWindow,
        },
    };
    // SAFETY: claims foreground on our own visible launcher HWND on the UI thread,
    // using a bounded AttachThreadInput bracket only when SetForegroundWindow alone
    // is blocked by Explorer's transient taskbar/overflow focus lock.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = BringWindowToTop(hwnd);
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == hwnd {
            return;
        }
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let cur_tid = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != cur_tid {
            let attached = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
        }
    }
}

#[cfg(windows)]
fn on_main_ui_thread() -> bool {
    let ui_tid = MAIN_UI_TID.load(std::sync::atomic::Ordering::Acquire);
    // SAFETY: read-only current thread ID query.
    ui_tid != 0 && unsafe { windows::Win32::System::Threading::GetCurrentThreadId() } == ui_tid
}

fn dismiss_if_inactive(window: &WebviewWindow) -> Result<(), tauri::Error> {
    // Record when focus shifts from the visible launcher directly to the
    // taskbar, tray overflow, or a Remote taskbar anchor so the mouse-up click
    // that triggered this blur toggles the launcher closed instead of bouncing
    // it back open.
    #[cfg(windows)]
    let blurred_to_taskbar = {
        // SAFETY: read-only foreground window query.
        let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        is_taskbar_or_tray_overflow(fg)
    };
    // The search surface is topmost. Configuration uses an ordinary window
    // so another app can cover it while the user copies an address or path.
    if !window.is_always_on_top()? {
        #[cfg(windows)]
        if blurred_to_taskbar {
            LAST_TASKBAR_BLUR_MS.store(monotonic_ms(), std::sync::atomic::Ordering::Release);
        }
        return Ok(());
    }
    // WebView focus events can be queued behind a native activation (for
    // example the single-instance WM_COPYDATA callback) or emitted briefly as
    // Windows 11's `^` tray overflow flyout closes after a left-click.
    #[cfg(windows)]
    let focused = {
        let hwnd = window.hwnd()?;
        use windows::Win32::UI::WindowsAndMessaging::{
            GA_ROOTOWNER, GetAncestor, GetForegroundWindow,
        };
        // SAFETY: read the foreground and its owner on this desktop. A modal
        // file picker or in-process remote UAC viewer belongs to the active
        // launcher interaction for the duration of that prompt.
        unsafe {
            let foreground = GetForegroundWindow();
            if foreground == hwnd
                || GetAncestor(foreground, GA_ROOTOWNER) == hwnd
                || anyremote_debug_client::is_uac_viewer_window(foreground.0 as isize)
            {
                true
            } else {
                let last_present = LAST_PRESENT_MS.load(std::sync::atomic::Ordering::Acquire);
                let elapsed = monotonic_ms().saturating_sub(last_present);
                if last_present != 0
                    && elapsed < TRAY_OVERFLOW_FOCUS_GRACE_MS
                    && is_taskbar_or_tray_overflow(foreground)
                {
                    claim_foreground(hwnd);
                    true
                } else {
                    false
                }
            }
        }
    };
    #[cfg(not(windows))]
    let focused = window.is_focused()?;
    if !focused {
        #[cfg(windows)]
        LAST_TASKBAR_BLUR_MS.store(
            if blurred_to_taskbar {
                monotonic_ms()
            } else {
                0
            },
            std::sync::atomic::Ordering::Release,
        );
        hide(window)?;
    }
    Ok(())
}

#[cfg(windows)]
fn sync_tao_hidden() {
    let window = MAIN_WINDOW
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|guard| guard.clone()));
    if let Some(window) = window {
        let _ = window.hide();
        let _ = window.emit("launcher-visibility", false);
    }
}

pub(crate) fn hide(window: &WebviewWindow) -> Result<(), tauri::Error> {
    let _ = window.emit("launcher-visibility", false);
    #[cfg(windows)]
    {
        if on_main_ui_thread() {
            if let Ok(hwnd) = window.hwnd()
                && animation::start_exit(hwnd)
            {
                let _ = window.hide();
            }
            return Ok(());
        }
        let owned = window.clone();
        window.run_on_main_thread(move || {
            if let Ok(hwnd) = owned.hwnd()
                && animation::start_exit(hwnd)
            {
                let _ = owned.hide();
            }
        })
    }
    #[cfg(not(windows))]
    {
        window.hide()
    }
}

fn update_background(window: &WebviewWindow, theme: Theme) {
    #[cfg(target_os = "macos")]
    let color = {
        let _ = theme;
        Color(0, 0, 0, 0)
    };
    #[cfg(not(target_os = "macos"))]
    let color = match theme {
        Theme::Dark => Color(38, 38, 38, 255),
        _ => Color(255, 255, 255, 255),
    };
    if let Err(error) = window.set_background_color(Some(color)) {
        diagnostic!("Cannot update launcher background: {error}");
    }
}

#[cfg(windows)]
fn install_palette_subclass(window: &WebviewWindow) -> Result<(), Box<dyn std::error::Error>> {
    use windows::Win32::UI::Shell::SetWindowSubclass;
    let hwnd = window.hwnd()?;
    // SAFETY: installs static-lifetime subclass on the owned launcher HWND on its UI thread.
    if !unsafe { SetWindowSubclass(hwnd, Some(palette_window_proc), PALETTE_SUBCLASS_ID, 0) }
        .as_bool()
    {
        return Err("Cannot install launcher palette style guard".into());
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn palette_window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
    _id: usize,
    _data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use std::sync::atomic::Ordering;
    use windows::Win32::UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowRect, IsIconic, STYLESTRUCT, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOZORDER, SetWindowPos, WM_DPICHANGED, WM_NCDESTROY, WM_STYLECHANGING,
        },
    };
    if message == animation::WM_APP_ANIM_STEP {
        if animation::handle_tick(hwnd, wparam.0) {
            // Keep tao's cached WindowFlags::VISIBLE in sync with raw SW_HIDE so
            // subsequent window.show() calls actually re-apply WS_VISIBLE.
            sync_tao_hidden();
        }
        return windows::Win32::Foundation::LRESULT(0);
    } else if message == WM_STYLECHANGING && lparam.0 != 0 {
        // Intercept tao's WindowFlags::apply_diff SetWindowLongW(GWL_EXSTYLE) calls before Windows
        // commits them so PowerToys FancyZones always sees WS_EX_TOOLWINDOW (never WS_EX_APPWINDOW)
        // in palette mode and animation styles (`WS_EX_LAYERED` / click-through `WS_EX_TRANSPARENT`)
        // are never stripped, while keeping GWL_STYLE intact so tao's DWM shadow insets stay seamless.
        // SAFETY: lparam points to a valid STYLESTRUCT supplied by User32 for WM_STYLECHANGING.
        let styles = unsafe { &mut *(lparam.0 as *mut STYLESTRUCT) };
        let which = wparam.0 as i32;
        if which == GWL_EXSTYLE.0 {
            let mut next = styles.styleNew as isize;
            if FLOATING_PALETTE.load(Ordering::Acquire) {
                next = palette_ex_style(next);
            }
            styles.styleNew = animation::apply_animation_ex_style(next) as u32;
        }
    } else if message == WM_DPICHANGED {
        // Let tao update its internal scale factor and WebView2 controller first,
        // then re-assert the exact logical launcher dimensions at the new DPI so
        // cross-DPI switches (e.g. 100% VR Glasses <-> 200% Surface display) never
        // leave the non-resizable launcher narrowed or clipped.
        // SAFETY: forwards WM_DPICHANGED through the remaining subclass chain.
        let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
        crate::shell::apply_brand_window_icon(hwnd);
        let new_dpi = u32::from((wparam.0 & 0xFFFF) as u16).max(96);
        // SAFETY: queries and resizes only this owned launcher HWND on its UI thread.
        unsafe {
            if !IsIconic(hwnd).as_bool() {
                let mut rect = windows::Win32::Foundation::RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_ok() {
                    let (target_w, target_h) = compute_launcher_size(new_dpi, None);
                    if (rect.right - rect.left) != target_w || (rect.bottom - rect.top) != target_h
                    {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            0,
                            0,
                            target_w,
                            target_h,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            }
        }
        return result;
    } else if message == WM_NCDESTROY {
        animation::shutdown();
        crate::shell::clear_brand_window_icon();
        if let Some(slot) = MAIN_WINDOW.get()
            && let Ok(mut guard) = slot.lock()
        {
            guard.take();
        }
        // SAFETY: removes this live subclass before HWND destruction completes.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(palette_window_proc), PALETTE_SUBCLASS_ID);
        }
    }
    // SAFETY: forwards message to remaining subclass chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(windows)]
fn palette_ex_style(base_ex: isize) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};
    (base_ex & !(WS_EX_APPWINDOW.0 as isize)) | (WS_EX_TOOLWINDOW.0 as isize)
}

#[cfg(windows)]
fn compute_launcher_size(dpi: u32, work_extent: Option<(i32, i32)>) -> (i32, i32) {
    let dpi = i64::from(dpi.max(96));
    let mut width = ((i64::from(LAUNCHER_LOGICAL_WIDTH) * dpi + 48) / 96) as i32;
    let mut height = ((i64::from(LAUNCHER_LOGICAL_HEIGHT) * dpi + 48) / 96) as i32;
    if let Some((work_w, work_h)) = work_extent {
        if work_w > 0 {
            width = width.min(work_w);
        }
        if work_h > 0 {
            height = height.min(work_h);
        }
    }
    (width.max(1), height.max(1))
}

#[cfg(windows)]
fn compute_launcher_rect(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    dpi: u32,
) -> (i32, i32, i32, i32) {
    let work_w = (work_right - work_left).max(0);
    let work_h = (work_bottom - work_top).max(0);
    let (width, height) = compute_launcher_size(dpi, Some((work_w, work_h)));
    let (x, y) =
        compute_centered_origin(work_left, work_top, work_right, work_bottom, width, height);
    (x, y, width, height)
}

#[cfg(windows)]
fn compute_centered_origin(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let work_w = (work_right - work_left).max(0);
    let work_h = (work_bottom - work_top).max(0);
    let x = work_left + ((work_w - width) / 2).max(0);
    let y = work_top + ((work_h - height) / 2).max(0);
    (x, y)
}

#[cfg(windows)]
fn apply_window_mode_on_ui_thread(window: &WebviewWindow, floating_palette: bool) {
    use std::sync::atomic::Ordering;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_EX_TOPMOST,
    };

    FLOATING_PALETTE.store(floating_palette, Ordering::Release);
    let _ = window.set_skip_taskbar(floating_palette);
    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    // SAFETY: reads/updates GWL_EXSTYLE on the owned launcher HWND on its UI thread.
    let (_, base_ex) =
        *BASE_STYLES.get_or_init(|| unsafe { (0, GetWindowLongPtrW(hwnd, GWL_EXSTYLE)) });
    let target_ex = if floating_palette {
        palette_ex_style(base_ex)
    } else {
        base_ex
    };
    // SAFETY: updates extended style bits while preserving runtime topmost and animation state.
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let target_ex = animation::apply_animation_ex_style(
            (target_ex & !(WS_EX_TOPMOST.0 as isize)) | (cur_ex & (WS_EX_TOPMOST.0 as isize)),
        );
        if cur_ex != target_ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, target_ex);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
    if let Err(error) = round_native_corners(window) {
        diagnostic!("Cannot refresh launcher corner preference: {error}");
    }
}

#[cfg(windows)]
fn apply_window_mode(window: &WebviewWindow, floating_palette: bool) -> Result<(), String> {
    let owned = window.clone();
    window
        .run_on_main_thread(move || {
            apply_window_mode_on_ui_thread(&owned, floating_palette);
        })
        .map_err(|e| e.to_string())
}

#[cfg(windows)]
fn active_monitor_launcher_rect(
    hwnd: windows::Win32::Foundation::HWND,
) -> Option<(i32, i32, i32, i32, u32)> {
    use windows::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        UI::{
            HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{
                GetCursorPos, GetWindowRect, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
            },
        },
    };

    // SAFETY: queries cursor monitor work area & DPI and sizes/centers owned launcher HWND.
    unsafe {
        let mut cursor = POINT::default();
        if GetCursorPos(&mut cursor).is_err() {
            return None;
        }
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let monitor_dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
            .is_ok()
            && dpi_x >= 96
        {
            dpi_x
        } else {
            GetDpiForWindow(hwnd).max(96)
        };
        let (x, y, width, height) = compute_launcher_rect(
            info.rcWork.left,
            info.rcWork.top,
            info.rcWork.right,
            info.rcWork.bottom,
            monitor_dpi,
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        // Moving across monitors with different DPIs (e.g. VR Glasses 100% <->
        // Surface display 200%) triggers WM_DPICHANGED synchronously inside
        // SetWindowPos, where tao may apply a stale suggested rect scaled from
        // the prior display. Re-assert the exact DPI-scaled rect before animating.
        let mut after = RECT::default();
        if GetWindowRect(hwnd, &mut after).is_ok() {
            let (nx, ny, nw, nh) = compute_launcher_rect(
                info.rcWork.left,
                info.rcWork.top,
                info.rcWork.right,
                info.rcWork.bottom,
                monitor_dpi,
            );
            if after.left != nx
                || after.top != ny
                || (after.right - after.left) != nw
                || (after.bottom - after.top) != nh
            {
                let _ = SetWindowPos(hwnd, None, nx, ny, nw, nh, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            return Some((nx, ny, nw, nh, monitor_dpi));
        }
        Some((x, y, width, height, monitor_dpi))
    }
}

#[cfg(windows)]
fn round_native_corners(window: &WebviewWindow) -> Result<(), Box<dyn std::error::Error>> {
    use windows::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DwmSetWindowAttribute,
    };

    let hwnd = window.hwnd()?;
    // SAFETY: the setup callback owns this live window on the UI thread and
    // supplies a correctly sized DWM_WINDOW_CORNER_PREFERENCE value.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&DWMWCP_ROUND as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of_val(&DWMWCP_ROUND) as u32,
        )?;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn refresh_tray_tooltip(app: &AppHandle) {
    let locale = anyremote_debug_client::ui_locale();
    let mut parts = vec!["AnyRemote".to_owned()];
    if SHORTCUT_UNAVAILABLE.load(std::sync::atomic::Ordering::Acquire)
        && let Some(label) = hotkey::active_shortcut_label()
    {
        parts.push(match locale {
            anyremote_debug_client::UiLocale::ZhCn => format!("{label} 不可用"),
            anyremote_debug_client::UiLocale::En => format!("{label} unavailable"),
        });
    }
    let tip = parts.join(" · ");
    crate::tray_menu::set_tooltip(app, &tip);
}

#[cfg(windows)]
fn report_shortcut_unavailable(app: &AppHandle) {
    refresh_tray_tooltip(app);
}

#[tauri::command]
pub fn is_launcher_visible(view: WebviewWindow) -> bool {
    #[cfg(windows)]
    {
        // Treat the entrance animation (`Phase::Entering`) as visible so a
        // startup IPC check that completes during the 150 ms fade-in never
        // overwrites `launcherVisible` to `false` and stalls initial icons.
        view.hwnd().is_ok_and(animation::is_visible_or_entering)
    }
    #[cfg(not(windows))]
    {
        view.is_visible().unwrap_or(false)
    }
}

#[cfg(windows)]
#[tauri::command]
pub fn is_uac_prompt_active() -> bool {
    anyremote_debug_client::is_uac_viewer_window(foreground())
}

#[cfg(windows)]
fn present_on_ui_thread(
    app: &AppHandle,
    owned: &WebviewWindow,
    floating_palette: bool,
    event_name: &'static str,
    event_payload: Option<String>,
    follow_up_event: Option<(&'static str, String)>,
) {
    let Ok(hwnd) = owned.hwnd() else {
        return;
    };
    if let Some(task_view) = app.try_state::<std::sync::Arc<crate::task_view::TaskView>>() {
        task_view.place_on_current_desktop(hwnd);
    }
    if !animation::is_visible_and_settled(hwnd) {
        animation::capture_previous_foreground(hwnd);
    }
    apply_window_mode_on_ui_thread(owned, floating_palette);
    let _ = owned.set_always_on_top(floating_palette);

    let anim_gen = active_monitor_launcher_rect(hwnd)
        .and_then(|(x, y, w, h, dpi)| animation::prepare_enter(hwnd, x, y, w, h, dpi));
    crate::shell::apply_brand_window_icon(hwnd);

    LAST_TASKBAR_BLUR_MS.store(0, std::sync::atomic::Ordering::Release);
    LAST_PRESENT_MS.store(monotonic_ms(), std::sync::atomic::Ordering::Release);
    let _ = owned.unminimize();
    let _ = owned.show();
    // SAFETY: belt-and-suspenders guard ensuring Win32 WS_VISIBLE is actually set
    // even if tao's internal WindowFlags::VISIBLE cache ever drifted from the HWND.
    unsafe {
        if !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd).as_bool() {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOW,
            );
        }
    }
    claim_foreground(hwnd);
    let _ = owned.set_focus();

    if let Some(generation) = anim_gen {
        animation::begin_enter_pacing(hwnd, generation);
    }

    let _ = owned.emit("launcher-visibility", true);
    if let Some(payload) = event_payload {
        let _ = owned.emit(event_name, payload);
    } else {
        let _ = owned.emit(event_name, ());
    }
    if let Some((extra_name, extra_payload)) = follow_up_event {
        let _ = owned.emit(extra_name, extra_payload);
    }
}

#[cfg(windows)]
fn present_animated(
    app: &AppHandle,
    window: &WebviewWindow,
    floating_palette: bool,
    event_name: &'static str,
    event_payload: Option<String>,
    follow_up_event: Option<(&'static str, String)>,
) -> Result<(), String> {
    if on_main_ui_thread() {
        present_on_ui_thread(
            app,
            window,
            floating_palette,
            event_name,
            event_payload,
            follow_up_event,
        );
        return Ok(());
    }
    let app_handle = app.clone();
    let owned = window.clone();
    window
        .run_on_main_thread(move || {
            present_on_ui_thread(
                &app_handle,
                &owned,
                floating_palette,
                event_name,
                event_payload,
                follow_up_event,
            );
        })
        .map_err(|error| error.to_string())
}

#[cfg(windows)]
fn set_last_presented_remote(remote: Option<&str>) {
    if let Ok(mut guard) = LAST_PRESENTED_REMOTE
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
    {
        *guard = remote.map(str::to_owned);
    }
}

#[cfg(windows)]
fn last_presented_remote_matches(backend_id: Option<&str>) -> bool {
    let Some(target) = backend_id else {
        return true;
    };
    let Ok(guard) = LAST_PRESENTED_REMOTE
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
    else {
        return true;
    };
    guard.as_deref().is_none_or(|prev| prev == target)
}

#[cfg(windows)]
fn toggle_launcher(
    app: &AppHandle,
    backend_id: Option<&str>,
    anchor_hwnd: windows::Win32::Foundation::HWND,
) -> Result<(), String> {
    if anyremote_debug_client::focus_live_uac_viewer_window() {
        return Ok(());
    }
    let window = app.get_webview_window("main").ok_or("入口窗口已关闭。")?;
    let hwnd = window.hwnd().map_err(|error| error.to_string())?;
    let blur_ms = LAST_TASKBAR_BLUR_MS.swap(0, std::sync::atomic::Ordering::AcqRel);
    let blurred_recently =
        blur_ms != 0 && monotonic_ms().saturating_sub(blur_ms) < TASKBAR_TOGGLE_DEBOUNCE_MS;
    let visible = animation::is_visible_or_entering(hwnd);
    let exiting = animation::is_exiting(hwnd);
    let same_target = last_presented_remote_matches(backend_id);

    if (exiting || (!visible && blurred_recently)) && same_target {
        // Mouse-down on the taskbar/tray already dismissed the floating
        // launcher; do not bounce it back open on mouse-up.
        animation::restore_previous_foreground(anchor_hwnd);
        return Ok(());
    }

    if visible && same_target {
        let always_on_top = window.is_always_on_top().unwrap_or(true);
        // SAFETY: read-only foreground window query.
        let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        let was_active = always_on_top || fg == hwnd || blurred_recently;
        if was_active {
            hide(&window).map_err(|error| error.to_string())?;
            animation::restore_previous_foreground(anchor_hwnd);
            return Ok(());
        }
    }

    match backend_id {
        Some(id) => show_for_remote(app, id),
        None => show(app),
    }
}

pub fn show(app: &AppHandle) -> Result<(), String> {
    #[cfg(windows)]
    set_last_presented_remote(None);
    show_with_follow_up(app, None)
}

fn show_with_follow_up(
    app: &AppHandle,
    follow_up: Option<(&'static str, String)>,
) -> Result<(), String> {
    #[cfg(windows)]
    if anyremote_debug_client::focus_live_uac_viewer_window() {
        return Ok(());
    }
    let window = app.get_webview_window("main").ok_or("入口窗口已关闭。")?;
    #[cfg(windows)]
    {
        ACTIVATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(host) = app.try_state::<crate::host::Host>() {
            host.retry_pending_reconnects(app);
        }
        present_animated(app, &window, true, "launcher-activated", None, follow_up)
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        {
            let _ = app.show();
            let _ = app.run_on_main_thread(activate_macos_app);
        }
        window
            .set_always_on_top(true)
            .map_err(|error| error.to_string())?;
        window.unminimize().map_err(|error| error.to_string())?;
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
        window
            .emit("launcher-activated", ())
            .map_err(|error| error.to_string())?;
        if let Some((extra_name, extra_payload)) = follow_up {
            let _ = window.emit(extra_name, extra_payload);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn activate_macos_app() {
    use std::ffi::{c_char, c_void};

    type Id = *mut c_void;
    type Class = *const c_void;
    type Sel = *const c_void;

    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    // SAFETY: Standard AppKit `[NSApplication sharedApplication]` unhide + activate
    // invoked on the macOS UI thread when showing the launcher window.
    unsafe {
        let cls = objc_getClass(c"NSApplication".as_ptr()) as Id;
        if cls.is_null() {
            return;
        }
        let shared_sel = sel_registerName(c"sharedApplication".as_ptr());
        let msg_0: unsafe extern "C" fn(Id, Sel) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let ns_app = msg_0(cls, shared_sel);
        if ns_app.is_null() {
            return;
        }
        let unhide_sel = sel_registerName(c"unhide:".as_ptr());
        let msg_1_id: unsafe extern "C" fn(Id, Sel, Id) =
            std::mem::transmute(objc_msgSend as *const ());
        msg_1_id(ns_app, unhide_sel, std::ptr::null_mut());

        let activate_sel = sel_registerName(c"activateIgnoringOtherApps:".as_ptr());
        let msg_1_bool: unsafe extern "C" fn(Id, Sel, u8) =
            std::mem::transmute(objc_msgSend as *const ());
        msg_1_bool(ns_app, activate_sel, 1);
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LauncherPage {
    Search,
    Remotes,
}

#[tauri::command]
pub(crate) fn set_launcher_page(view: WebviewWindow, page: LauncherPage) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    let search = matches!(page, LauncherPage::Search);
    #[cfg(windows)]
    apply_window_mode(&view, search)?;
    view.set_always_on_top(search)
        .map_err(|error| error.to_string())?;
    if search {
        // A connection can finish in the background and return its form to
        // search without producing another focus event.
        dismiss_if_inactive(&view).map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn show_or_report(app: &AppHandle) {
    if let Err(error) = show(app) {
        diagnostic!("Cannot activate launcher: {error}");
    }
}

#[cfg(windows)]
pub fn show_for_remote(app: &AppHandle, backend_id: &str) -> Result<(), String> {
    set_last_presented_remote(Some(backend_id));
    show_with_follow_up(app, Some(("focus-remote", backend_id.to_owned())))
}

#[cfg(windows)]
pub fn show_for_remote_or_report(app: &AppHandle, backend_id: &str) {
    if let Err(error) = show_for_remote(app, backend_id) {
        diagnostic!("Cannot activate launcher for remote {backend_id}: {error}");
    }
}

#[cfg(windows)]
pub fn toggle_or_report(app: &AppHandle) {
    if let Err(error) = toggle_launcher(app, None, windows::Win32::Foundation::HWND::default()) {
        diagnostic!("Cannot toggle launcher: {error}");
    }
}

#[cfg(windows)]
pub fn toggle_for_remote_or_report(
    app: &AppHandle,
    backend_id: &str,
    anchor_hwnd: windows::Win32::Foundation::HWND,
) {
    if let Err(error) = toggle_launcher(app, Some(backend_id), anchor_hwnd) {
        diagnostic!("Cannot toggle launcher for remote {backend_id}: {error}");
    }
}

pub fn show_settings(app: &AppHandle, tab: &str) -> Result<(), String> {
    #[cfg(windows)]
    set_last_presented_remote(None);
    let window = app.get_webview_window("main").ok_or("入口窗口已关闭。")?;
    #[cfg(windows)]
    {
        ACTIVATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        present_animated(
            app,
            &window,
            false,
            "open-settings",
            Some(tab.to_owned()),
            None,
        )
    }
    #[cfg(not(windows))]
    {
        window
            .set_always_on_top(false)
            .map_err(|error| error.to_string())?;
        window.unminimize().map_err(|error| error.to_string())?;
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
        window
            .emit("open-settings", tab)
            .map_err(|error| error.to_string())
    }
}

pub fn show_settings_or_report(app: &AppHandle, tab: &str) {
    if let Err(error) = show_settings(app, tab) {
        diagnostic!("Cannot activate settings ({tab}): {error}");
    }
}

pub fn shutdown(app: &AppHandle) {
    #[cfg(windows)]
    {
        if let Some(slot) = MAIN_WINDOW.get()
            && let Ok(mut guard) = slot.lock()
        {
            guard.take();
        }
        animation::shutdown();
        crate::tray_menu::shutdown();
        if let Some(shortcut) = app.try_state::<Shortcut>() {
            // Drop joins only the independent message thread. The hook never waits
            // for this UI thread, so shutdown cannot deadlock behind an activation.
            if let Ok(mut guard) = shortcut.0.lock() {
                guard.take();
            }
        }
    }
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};

    #[test]
    fn palette_ex_style_excludes_fancyzones_standard_window_flag() {
        let base_ex = WS_EX_APPWINDOW.0 as isize;
        let ex = palette_ex_style(base_ex);
        assert_ne!(ex & (WS_EX_TOOLWINDOW.0 as isize), 0);
        assert_eq!(ex & (WS_EX_APPWINDOW.0 as isize), 0);
    }

    #[test]
    fn centered_origin_places_launcher_in_monitor_work_area() {
        assert_eq!(
            compute_centered_origin(1920, 0, 3840, 1040, 800, 508),
            (2480, 266)
        );
        // Oversized window clamps to work area origin rather than escaping off-screen.
        assert_eq!(compute_centered_origin(0, 40, 640, 480, 800, 508), (0, 40));
    }

    #[test]
    fn launcher_rect_scales_logical_size_by_monitor_dpi_and_clamps_to_work_area() {
        // 100% DPI (e.g. VR Glasses 1920x1040 work area): 800x508 physical px.
        assert_eq!(
            compute_launcher_rect(0, 0, 1920, 1040, 96),
            (560, 266, 800, 508)
        );
        // 200% DPI (e.g. Surface Pro 11 2880x1824 work area): 1600x1016 physical px.
        assert_eq!(
            compute_launcher_rect(0, 0, 2880, 1824, 192),
            (640, 404, 1600, 1016)
        );
        // 150% DPI: 1200x762 physical px.
        assert_eq!(compute_launcher_size(144, None), (1200, 762));
        // Small work area clamps cleanly without overflowing off-screen.
        assert_eq!(
            compute_launcher_rect(0, 0, 1280, 720, 192),
            (0, 0, 1280, 720)
        );
    }
}
