//! Per-Remote resident taskbar anchors and unmapped window preview tabs.
//!
//! Decoupled from the floating Launcher palette: each connected (online /
//! restricted) Remote gets its own resident minimized taskbar anchor HWND
//! carrying its custom color/icon, Jump List, progress aggregation, attention
//! flash state, and taskbar hover thumbnails for that Remote's unmapped
//! windows.
use super::windows::{Icon, remote_anchor_id, window_icon_edges};
use crate::{
    host::Host, icons, model::Directory, preview_bitmap::Bitmap, profiles::RemoteAppearance,
};
use anyremote_session::{
    TaskbarProgress, TaskbarState, TaskbarValue, WindowAsset, WindowAssetKind,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{AppHandle, Manager, WebviewWindow};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, E_FAIL, ERROR_CLASS_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, GetLastError,
            HWND, LPARAM, LRESULT, WPARAM,
        },
        Graphics::Dwm::{
            DWMNCRP_DISABLED, DWMWA_DISALLOW_PEEK, DWMWA_EXCLUDED_FROM_PEEK,
            DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP, DWMWA_NCRENDERING_POLICY,
            DWMWA_TRANSITIONS_FORCEDISABLED, DwmInvalidateIconicBitmaps, DwmSetIconicThumbnail,
            DwmSetWindowAttribute,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Shell::{
                DefSubclassProc, GetWindowSubclass, ITaskbarList3, RemoveWindowSubclass,
                SetWindowSubclass, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL,
                TBPF_PAUSED, TBPFLAG, TaskbarList,
            },
            WindowsAndMessaging::{
                CREATESTRUCTW, CS_NOCLOSE, CreateWindowExW, DefWindowProcW, DestroyWindow,
                FLASHW_STOP, FLASHW_TRAY, FLASHWINFO, FindWindowW, FlashWindowEx, GWLP_USERDATA,
                GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, LWA_ALPHA,
                RegisterClassW, RegisterWindowMessageW, SC_CLOSE, SC_MINIMIZE, SC_RESTORE,
                SMTO_ABORTIFHUNG, SMTO_NORMAL, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOZORDER, SendMessageTimeoutW, SetLayeredWindowAttributes, SetWindowLongPtrW,
                SetWindowPos, SetWindowTextW, ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE,
                WM_DPICHANGED, WM_DWMSENDICONICLIVEPREVIEWBITMAP, WM_DWMSENDICONICTHUMBNAIL,
                WM_GETICON, WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_QUERYOPEN, WM_SETTINGCHANGE,
                WM_SYSCOMMAND, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT,
                WS_POPUP, WS_SYSMENU,
            },
        },
    },
    core::{BOOL, Error, HRESULT, PCWSTR, Result, w},
};

const SUBCLASS_ID: usize = 0x4154;
const SHELL_WATCH_ID: usize = 0x4155;
const CLASS_NAME: PCWSTR = w!("AnyRemote.LauncherPreview");
const ANCHOR_CLASS_NAME: PCWSTR = w!("AnyRemote.TaskbarAnchor");
const ANCHOR_TITLE: PCWSTR = w!("AnyRemote");
type Activate = Rc<dyn Fn(String, Arc<AtomicBool>)>;
type ClosePreview = Rc<dyn Fn(String, Arc<AtomicBool>)>;

#[derive(Clone)]
struct PreviewCallbacks {
    activate: Activate,
    close: ClosePreview,
}

struct WatchContext {
    app: AppHandle,
    reader: Reader,
    callbacks: PreviewCallbacks,
}

struct RemoteAnchor {
    backend_id: String,
    aumid: String,
    hwnd: HWND,
    appearance: RefCell<RemoteAppearance>,
    taskbar: RefCell<Option<ITaskbarList3>>,
    flashing: Cell<bool>,
    attention_windows: RefCell<HashSet<String>>,
    unmapped_progress: RefCell<HashMap<String, TaskbarProgress>>,
}

fn create_taskbar_list() -> Result<ITaskbarList3> {
    // SAFETY: invoked on the anchor HWND's COM STA.
    unsafe {
        let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        list.HrInit()?;
        Ok(list)
    }
}

/// Extended window style for per-Remote resident taskbar anchor HWNDs:
/// - `WS_EX_NOACTIVATE` without `WS_EX_APPWINDOW` or `WS_EX_TOOLWINDOW` keeps
///   the anchor out of Alt-Tab while still allowing Windows 11's XAML taskbar
///   to mount its button via `ITaskbarList::AddTab`.
/// - `WS_EX_LAYERED | WS_EX_TRANSPARENT` paired with `LWA_ALPHA = 0` and
///   `WS_POPUP` + `DWMNCRP_DISABLED` ensures the anchor renders zero pixels,
///   zero drop shadow, and never produces a visible minimized titlebar stub on
///   the desktop or in Windows 11 Task View virtual desktop thumbnails.
fn remote_anchor_ex_style() -> windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE {
    WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT
}

impl RemoteAnchor {
    fn is_live(&self) -> bool {
        // SAFETY: read-only liveness check for our UI-thread-owned anchor HWND.
        !self.hwnd.is_invalid() && unsafe { IsWindow(Some(self.hwnd)).as_bool() }
    }

    fn taskbar_list(&self) -> Option<ITaskbarList3> {
        let mut slot = self.taskbar.borrow_mut();
        if slot.is_none()
            && let Ok(list) = create_taskbar_list()
        {
            *slot = Some(list);
        }
        slot.clone()
    }

    fn ensure_taskbar_button(&self) -> bool {
        if !self.is_live() {
            return false;
        }
        let Some(taskbar) = self.taskbar_list() else {
            return false;
        };
        // SAFETY: self.hwnd belongs to this STA and is confirmed live above.
        match unsafe { taskbar.AddTab(self.hwnd) } {
            Ok(()) => true,
            Err(error) => {
                diagnostic!(
                    "Cannot add taskbar button for remote {}: {error}",
                    self.backend_id
                );
                false
            }
        }
    }

    fn remove_taskbar_button(&self) {
        if !self.is_live() {
            return;
        }
        if let Some(taskbar) = self.taskbar_list() {
            // SAFETY: self.hwnd belongs to this STA and is confirmed live above.
            unsafe {
                let _ = taskbar.DeleteTab(self.hwnd);
            }
        }
    }

    fn clear_status_state(&self) {
        self.taskbar.take();
        self.attention_windows.borrow_mut().clear();
        self.unmapped_progress.borrow_mut().clear();
        self.flashing.set(false);
    }

    fn apply_native_progress(&self, hwnd: HWND, progress: Option<TaskbarProgress>) {
        // SAFETY: read-only liveness check for our own HWND on this STA thread.
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return;
        }
        let (flag, fraction) = anchor_progress_value(progress);
        let taskbar = if flag != TBPF_NOPROGRESS {
            self.taskbar_list()
        } else {
            self.taskbar.borrow().clone()
        };
        let Some(taskbar) = taskbar else {
            return;
        };
        // SAFETY: hwnd belongs to this STA and is confirmed live above.
        unsafe {
            if let Some((done, total)) = fraction {
                let _ = taskbar.SetProgressValue(hwnd, done, total);
            }
            let _ = taskbar.SetProgressState(hwnd, flag);
        }
    }

    fn sync_progress(&self) {
        if !self.is_live() {
            return;
        }
        let aggregated = aggregate_anchor_progress(&self.unmapped_progress.borrow());
        self.apply_native_progress(self.hwnd, aggregated);
    }

    fn sync_attention(&self, pulse: bool) {
        if !self.is_live() {
            self.flashing.set(false);
            return;
        }
        let any_active = !self.attention_windows.borrow().is_empty();
        if any_active {
            if pulse {
                self.flashing.set(true);
                // SAFETY: self.hwnd is owned by this UI thread and confirmed live above.
                unsafe {
                    let _ = FlashWindowEx(&FLASHWINFO {
                        cbSize: size_of::<FLASHWINFO>() as u32,
                        hwnd: self.hwnd,
                        dwFlags: FLASHW_TRAY,
                        uCount: 3,
                        dwTimeout: 0,
                    });
                }
            }
        } else if self.flashing.replace(false) {
            // SAFETY: self.hwnd is owned by this UI thread and confirmed live above.
            unsafe {
                let _ = FlashWindowEx(&FLASHWINFO {
                    cbSize: size_of::<FLASHWINFO>() as u32,
                    hwnd: self.hwnd,
                    dwFlags: FLASHW_STOP,
                    uCount: 0,
                    dwTimeout: 0,
                });
            }
        }
    }

    fn set_window_progress(
        &self,
        window_id: &str,
        proxy_hwnd: Option<HWND>,
        progress: Option<TaskbarProgress>,
    ) -> bool {
        let normalized = progress.filter(|p| p.state != TaskbarState::None);
        let changed = {
            let mut map = self.unmapped_progress.borrow_mut();
            match normalized {
                Some(value) => map.insert(window_id.to_owned(), value) != Some(value),
                None => map.remove(window_id).is_some(),
            }
        };
        if changed {
            self.sync_progress();
        }
        if let Some(hwnd) = proxy_hwnd {
            self.apply_native_progress(hwnd, normalized);
        }
        changed
    }

    fn prune_window_statuses(&self, entries: &[Entry]) {
        let live: HashSet<&str> = entries.iter().map(|e| e.window_id.as_str()).collect();
        let attention_changed = {
            let mut set = self.attention_windows.borrow_mut();
            let before = set.len();
            set.retain(|id| live.contains(id.as_str()));
            set.len() != before
        };
        let progress_changed = {
            let mut map = self.unmapped_progress.borrow_mut();
            let before = map.len();
            map.retain(|id, _| live.contains(id.as_str()));
            map.len() != before
        };
        if attention_changed {
            self.sync_attention(false);
        }
        if progress_changed {
            self.sync_progress();
        }
    }
}

thread_local! {
    static ANCHORS: RefCell<BTreeMap<String, Rc<RemoteAnchor>>> = const { RefCell::new(BTreeMap::new()) };
    static WATCH_CTX: RefCell<Option<Rc<WatchContext>>> = const { RefCell::new(None) };
}

fn flush_shell_tray_queue() {
    // SAFETY: `ITaskbarList` posts messages asynchronously to `Shell_TrayWnd`.
    // A bounded `WM_NULL` barrier ensures Explorer has dequeued `AddTab` /
    // `DeleteTab` (and updated `TaskGroup::m_thumbnails`) before we invalidate
    // DWM bitmaps or destroy retired proxy HWNDs.
    unsafe {
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
            && !tray.is_invalid()
        {
            let _ = SendMessageTimeoutW(
                tray,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_NORMAL,
                50,
                None,
            );
        }
    }
}

fn destroy_retired_hwnd(hwnd: HWND) {
    // SAFETY: proxy HWNDs are created and destroyed strictly on this UI thread.
    unsafe {
        if !hwnd.is_invalid() && IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn anchor_for_backend(backend_id: &str) -> Option<Rc<RemoteAnchor>> {
    ANCHORS.with_borrow(|map| map.get(backend_id).cloned())
}

fn anchor_for_hwnd(hwnd: HWND) -> Option<Rc<RemoteAnchor>> {
    ANCHORS.with_borrow(|map| map.values().find(|a| a.hwnd == hwnd).cloned())
}

pub(super) fn live_anchor_hwnds() -> Vec<(String, HWND)> {
    ANCHORS.with_borrow(|map| {
        map.iter()
            .filter(|(_, anchor)| anchor.is_live())
            .map(|(id, anchor)| (id.clone(), anchor.hwnd))
            .collect()
    })
}

#[cfg(test)]
fn is_window_attention(backend_id: &str, window_id: &str) -> bool {
    anchor_for_backend(backend_id)
        .is_some_and(|anchor| anchor.attention_windows.borrow().contains(window_id))
}

#[cfg(test)]
fn window_progress(backend_id: &str, window_id: &str) -> Option<TaskbarProgress> {
    anchor_for_backend(backend_id)
        .and_then(|anchor| anchor.unmapped_progress.borrow().get(window_id).copied())
}

pub(super) fn set_window_progress(
    backend_id: &str,
    window_id: &str,
    proxy_hwnd: Option<HWND>,
    progress: Option<TaskbarProgress>,
) -> bool {
    anchor_for_backend(backend_id)
        .is_some_and(|anchor| anchor.set_window_progress(window_id, proxy_hwnd, progress))
}

fn aggregate_anchor_progress(map: &HashMap<String, TaskbarProgress>) -> Option<TaskbarProgress> {
    let rank = |state: TaskbarState| -> u8 {
        match state {
            TaskbarState::Error => 4,
            TaskbarState::Paused => 3,
            TaskbarState::Normal => 2,
            TaskbarState::Indeterminate => 1,
            TaskbarState::None => 0,
        }
    };
    let top_rank = map.values().map(|p| rank(p.state)).max().unwrap_or(0);
    if top_rank == 0 {
        return None;
    }
    let state = match top_rank {
        4 => TaskbarState::Error,
        3 => TaskbarState::Paused,
        2 => TaskbarState::Normal,
        1 => TaskbarState::Indeterminate,
        _ => return None,
    };
    if state == TaskbarState::Indeterminate {
        return Some(TaskbarProgress { state, value: None });
    }
    let mut sum_ratio = 0.0f64;
    let mut count = 0u64;
    for progress in map.values().filter(|p| p.state == state) {
        if let Some(value) = progress
            .value
            .filter(|v| v.total > 0 && v.completed <= v.total)
        {
            sum_ratio += value.completed as f64 / value.total as f64;
            count += 1;
        }
    }
    if count > 0 {
        const SCALE: u64 = 10_000;
        let completed = ((sum_ratio / count as f64) * SCALE as f64)
            .round()
            .clamp(0.0, SCALE as f64) as u64;
        Some(TaskbarProgress {
            state,
            value: Some(TaskbarValue {
                completed,
                total: SCALE,
            }),
        })
    } else if matches!(state, TaskbarState::Error | TaskbarState::Paused) {
        Some(TaskbarProgress {
            state,
            value: Some(TaskbarValue {
                completed: 1,
                total: 1,
            }),
        })
    } else {
        None
    }
}

fn anchor_progress_value(progress: Option<TaskbarProgress>) -> (TBPFLAG, Option<(u64, u64)>) {
    let Some(progress) = progress else {
        return (TBPF_NOPROGRESS, None);
    };
    let state = match progress.state {
        TaskbarState::None => return (TBPF_NOPROGRESS, None),
        TaskbarState::Indeterminate => return (TBPF_INDETERMINATE, None),
        TaskbarState::Normal => TBPF_NORMAL,
        TaskbarState::Paused => TBPF_PAUSED,
        TaskbarState::Error => TBPF_ERROR,
    };
    match progress.value {
        Some(value) if value.total > 0 && value.completed <= value.total => {
            (state, Some((value.completed, value.total)))
        }
        _ => (TBPF_NOPROGRESS, None),
    }
}

pub(in crate::shell) fn attention(app: &AppHandle, key: String) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some((backend_id, proxy_hwnd, _target)) = artwork::lookup(&handle, &key) else {
            return;
        };
        if let Some(anchor) = anchor_for_backend(&backend_id) {
            anchor.attention_windows.borrow_mut().insert(key);
            anchor.sync_attention(true);
        }
        // SAFETY: proxy_hwnd belongs to the live UI-thread Group checked above.
        // Use Windows's native taskbar flash on both anchor and tab proxy without
        // painting custom borders over the thumbnail bitmap.
        unsafe {
            let _ = FlashWindowEx(&FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd: proxy_hwnd,
                dwFlags: FLASHW_TRAY,
                uCount: 3,
                dwTimeout: 0,
            });
        }
    });
}

struct AnchorData {
    app: AppHandle,
    backend_id: String,
    appearance: RefCell<RemoteAppearance>,
    icon: RefCell<Icon>,
    last_click: Cell<Option<std::time::Instant>>,
}

pub(in crate::shell) fn refresh_locale() {
    let anchors: Vec<Rc<RemoteAnchor>> = ANCHORS.with_borrow(|map| map.values().cloned().collect());
    for anchor in anchors {
        if !anchor.is_live() {
            continue;
        }
        // SAFETY: anchor.hwnd belongs to this UI thread and is confirmed live above.
        unsafe {
            let _ = DwmInvalidateIconicBitmaps(anchor.hwnd);
        }
    }
}

const ANCHOR_CLICK_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);

fn dispatch_anchor_click(hwnd: HWND, data: &AnchorData) {
    let now = std::time::Instant::now();
    if data
        .last_click
        .get()
        .is_some_and(|prev| now.saturating_duration_since(prev) < ANCHOR_CLICK_DEBOUNCE)
    {
        return;
    }
    data.last_click.set(Some(now));
    crate::launcher::toggle_for_remote_or_report(&data.app, &data.backend_id, hwnd);
}

fn build_remote_icon_for_hwnd(hwnd: HWND, appearance: &RemoteAppearance) -> Result<Icon> {
    let (big_edge, small_edge) = window_icon_edges(hwnd);
    let big = icons::render_remote_mark(appearance, big_edge);
    let small = icons::render_remote_mark(appearance, small_edge);
    Icon::from_pair(&big, &small)
}

fn update_anchor_visual(hwnd: HWND, appearance: &RemoteAppearance) {
    // SAFETY: hwnd is our live UI-thread-owned anchor HWND holding AnchorData.
    unsafe {
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AnchorData;
        if data.is_null() {
            return;
        }
        (*data).appearance.replace(appearance.clone());
        if let Ok(icon) = build_remote_icon_for_hwnd(hwnd, appearance) {
            icon.set_on(hwnd);
            (*data).icon.replace(icon);
        }
        let _ = DwmInvalidateIconicBitmaps(hwnd);
    }
}

pub(in crate::shell) fn shutdown() {
    WATCH_CTX.take();
    artwork::clear_cache();
    let anchors: Vec<Rc<RemoteAnchor>> =
        ANCHORS.with_borrow_mut(|map| map.values().cloned().collect::<Vec<_>>());
    ANCHORS.with_borrow_mut(|map| map.clear());
    for anchor in anchors {
        anchor.remove_taskbar_button();
        anchor.clear_status_state();
        super::jumplist::unregister_remote_anchor(&anchor.aumid);
        if anchor.is_live() {
            // SAFETY: anchor.hwnd is owned by this UI thread and confirmed live above.
            unsafe {
                let _ = DestroyWindow(anchor.hwnd);
            }
        }
    }
}

fn create_remote_anchor(
    ctx: &WatchContext,
    backend_id: &str,
    appearance: RemoteAppearance,
    has_display: bool,
) -> Result<Rc<RemoteAnchor>> {
    let aumid = remote_anchor_id(backend_id);
    let initial_icon = Icon::from_pair(
        &icons::render_remote_mark(&appearance, 64),
        &icons::render_remote_mark(&appearance, 32),
    )?;
    // SAFETY: registers our private UI-thread class and creates a resident
    // minimized taskbar anchor HWND whose per-Remote AppUserModelID and iconic
    // thumbnail attributes are installed before showing it without activation.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_NOCLOSE,
            lpfnWndProc: Some(anchor_proc),
            hInstance: instance.into(),
            lpszClassName: ANCHOR_CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let data = Box::new(AnchorData {
            app: ctx.app.clone(),
            backend_id: backend_id.to_owned(),
            appearance: RefCell::new(appearance.clone()),
            icon: RefCell::new(initial_icon),
            last_click: Cell::new(None),
        });
        let raw = Box::into_raw(data);
        let (anchor_w, anchor_h) = fit_proxy_window_size(None);
        let hwnd = match CreateWindowExW(
            remote_anchor_ex_style(),
            ANCHOR_CLASS_NAME,
            ANCHOR_TITLE,
            WS_POPUP,
            0,
            0,
            anchor_w,
            anchor_h,
            None,
            None,
            Some(instance.into()),
            Some(raw.cast()),
        ) {
            Ok(hwnd) => hwnd,
            Err(error) => {
                drop(Box::from_raw(raw));
                return Err(error);
            }
        };
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        super::windows::install(hwnd, &aumid, false)?;
        update_anchor_visual(hwnd, &appearance);
        let ncrp = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            (&raw const ncrp).cast(),
            size_of_val(&ncrp) as u32,
        );
        let yes = BOOL(1);
        for attribute in [
            DWMWA_TRANSITIONS_FORCEDISABLED,
            DWMWA_FORCE_ICONIC_REPRESENTATION,
            DWMWA_HAS_ICONIC_BITMAP,
            DWMWA_DISALLOW_PEEK,
            DWMWA_EXCLUDED_FROM_PEEK,
        ] {
            let _ = DwmSetWindowAttribute(
                hwnd,
                attribute,
                (&yes as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            );
        }
        hwnd
    };

    let anchor = Rc::new(RemoteAnchor {
        backend_id: backend_id.to_owned(),
        aumid: aumid.clone(),
        hwnd,
        appearance: RefCell::new(appearance),
        taskbar: RefCell::new(None),
        flashing: Cell::new(false),
        attention_windows: RefCell::new(HashSet::new()),
        unmapped_progress: RefCell::new(HashMap::new()),
    });

    let app = ctx.app.clone();
    let reader = ctx.reader.clone();
    let callbacks = ctx.callbacks.clone();
    let target_backend = backend_id.to_owned();
    let target_aumid = aumid.clone();
    // SAFETY: installs STA-owned ShellWatch subclass on our newly created anchor HWND.
    unsafe {
        let created_message = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        let taskbar_recreated_message = RegisterWindowMessageW(w!("TaskbarCreated"));
        if created_message == 0 || taskbar_recreated_message == 0 {
            let _ = DestroyWindow(hwnd);
            return Err(Error::from_thread());
        }
        let watch = Rc::new(ShellWatch {
            created_message,
            taskbar_recreated_message,
            state: Cell::new(WatchState::WaitingForButton),
            project: Box::new(move |parent, replay| {
                let directory = app.state::<Host>().snapshot()?;
                let reader = (directory.mode == "remote").then(|| reader.clone());
                // Do not auto-create taskbar preview proxy HWNDs for unmapped remote windows:
                // only windows explicitly mapped by the user should appear on the Windows taskbar.
                install_group(
                    parent,
                    &target_backend,
                    &target_aumid,
                    Vec::new(),
                    callbacks.clone(),
                    replay,
                    reader,
                )
                .map_err(|e| e.to_string())
            }),
        });
        let data = Rc::into_raw(watch);
        if !SetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, data as usize).as_bool() {
            drop(Rc::from_raw(data));
            let _ = DestroyWindow(hwnd);
            return Err(Error::new(
                E_FAIL,
                "Cannot monitor the remote taskbar anchor button",
            ));
        }
    }

    ANCHORS.with_borrow_mut(|map| {
        map.insert(backend_id.to_owned(), anchor.clone());
    });
    super::jumplist::register_remote_anchor(aumid, backend_id.to_owned(), has_display);

    // SAFETY: reveals the fully-transparent (`LWA_ALPHA = 0`) frameless popup
    // anchor without activating or minimizing it onto the desktop, then mounts
    // its taskbar button via `ITaskbarList::AddTab`.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    if anchor.ensure_taskbar_button() {
        trigger_shell_watch(hwnd, true);
    }
    Ok(anchor)
}

unsafe extern "system" fn anchor_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE stores our heap-allocated AnchorData in GWLP_USERDATA
    // and WM_NCDESTROY clears the slot before freeing it on this same UI thread.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(long.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AnchorData;
        match message {
            WM_QUERYOPEN => {
                if !data.is_null() {
                    dispatch_anchor_click(hwnd, &*data);
                }
                return LRESULT(0);
            }
            WM_SYSCOMMAND if matches!((word.0 & 0xfff0) as u32, SC_RESTORE | SC_MINIMIZE) => {
                if !data.is_null() {
                    dispatch_anchor_click(hwnd, &*data);
                }
                return LRESULT(0);
            }
            WM_ACTIVATE if word.0 & 0xffff != WA_INACTIVE as usize => {
                if !data.is_null() {
                    dispatch_anchor_click(hwnd, &*data);
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                if !data.is_null() {
                    let appearance = (*data).appearance.borrow().clone();
                    update_anchor_visual(hwnd, &appearance);
                    let mut sub_data = 0;
                    if GetWindowSubclass(hwnd, Some(parent_proc), SUBCLASS_ID, Some(&mut sub_data))
                        .as_bool()
                    {
                        let group = Rc::clone(&*(sub_data as *const Rc<Group>));
                        for proxy in group.proxies.borrow().clone() {
                            if let Some(remote) = &proxy.target.remote {
                                remote.refresh_icon_for_dpi(proxy.hwnd.get());
                            }
                        }
                    }
                }
            }
            WM_SETTINGCHANGE => {
                // Re-render icon placeholders when Windows switches between
                // dark and light taskbar themes.
                let _ = DwmInvalidateIconicBitmaps(hwnd);
                let mut sub_data = 0;
                if GetWindowSubclass(hwnd, Some(parent_proc), SUBCLASS_ID, Some(&mut sub_data))
                    .as_bool()
                {
                    let group = Rc::clone(&*(sub_data as *const Rc<Group>));
                    for proxy in group.proxies.borrow().clone() {
                        let has_real_thumb = proxy
                            .target
                            .remote
                            .as_ref()
                            .and_then(RemoteArtwork::thumbnail_aspect)
                            .is_some();
                        if !has_real_thumb && proxy.target.preview_requested.get() {
                            let _ = DwmInvalidateIconicBitmaps(proxy.hwnd.get());
                        }
                    }
                }
            }
            WM_CLOSE => return LRESULT(0),
            WM_SYSCOMMAND if word.0 & 0xfff0 == SC_CLOSE as usize => return LRESULT(0),
            WM_DWMSENDICONICTHUMBNAIL => {
                let width = ((long.0 >> 16) & 0xffff) as u32;
                let height = (long.0 & 0xffff) as u32;
                let locale = anyremote_debug_client::ui_locale();
                let rendered = if !data.is_null() {
                    let appearance = (*data).appearance.borrow().clone();
                    let image = icons::render_remote_mark(&appearance, 64);
                    Bitmap::from_launcher_card(
                        &image,
                        appearance.color_rgb(),
                        locale,
                        width,
                        height,
                    )
                } else {
                    Bitmap::from_icon(&icons::brand(), width, height)
                };
                if let Ok(bitmap) = rendered {
                    let _ = DwmSetIconicThumbnail(hwnd, bitmap.handle(), 0);
                }
                return LRESULT(0);
            }
            // Keep taskbar thumbnail previews only; suppress desktop Aero Peek
            // floating live-preview frames.
            WM_DWMSENDICONICLIVEPREVIEWBITMAP => return LRESULT(0),
            WM_NCDESTROY => {
                if let Some(anchor) = anchor_for_hwnd(hwnd) {
                    anchor.clear_status_state();
                    ANCHORS.with_borrow_mut(|map| {
                        map.remove(&anchor.backend_id);
                    });
                }
                if !data.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(data));
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    window_id: String,
    title: String,
    application_id: String,
    aspect_size: Option<(u32, u32)>,
}

/// Computes hidden proxy HWND bounds matching the remote window's aspect ratio
/// (within 640×480, falling back to 640×400) so Windows 11 DWM never stretches
/// an iconic thumbnail into a hardcoded 16:10 frame.
fn fit_proxy_window_size(aspect: Option<(u32, u32)>) -> (i32, i32) {
    let Some((aw, ah)) = aspect.filter(|&(w, h)| w > 0 && h > 0) else {
        return (640, 400);
    };
    const MAX_W: f64 = 640.0;
    const MAX_H: f64 = 480.0;
    let scale = (MAX_W / f64::from(aw)).min(MAX_H / f64::from(ah));
    let w = (f64::from(aw) * scale).round().clamp(160.0, MAX_W) as i32;
    let h = (f64::from(ah) * scale).round().clamp(120.0, MAX_H) as i32;
    (w, h)
}

pub(super) fn sync_proxy_aspect_size(hwnd: HWND, aspect: Option<(u32, u32)>) {
    if hwnd.is_invalid() {
        return;
    }
    let (target_w, target_h) = fit_proxy_window_size(aspect);
    let mut rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: hwnd is a live UI-thread-owned hidden proxy HWND.
    unsafe {
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            let cur_w = rect.right - rect.left;
            let cur_h = rect.bottom - rect.top;
            if (cur_w - target_w).abs() <= 2 && (cur_h - target_h).abs() <= 2 {
                return;
            }
        }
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

#[cfg(test)]
fn entries_for_backend(directory: &Directory, backend_id: &str) -> Vec<Entry> {
    let online = directory
        .backends
        .iter()
        .any(|backend| backend.id == backend_id && backend.status == "online");
    if !online {
        return Vec::new();
    }
    if directory
        .displays
        .iter()
        .any(|display| display.backend_id == backend_id && display.mapped)
    {
        return Vec::new();
    }
    let apps: HashMap<_, _> = directory
        .applications
        .iter()
        .filter(|app| app.backend_id == backend_id)
        .map(|app| (app.id.as_str(), app))
        .collect();
    let mapped: HashSet<_> = directory
        .mappings
        .iter()
        .map(|mapping| mapping.window_id.as_str())
        .collect();
    directory
        .windows
        .iter()
        .filter(|window| !mapped.contains(window.id.as_str()))
        .filter_map(|window| {
            let app = apps.get(window.application_id.as_str())?;
            Some(Entry {
                window_id: window.id.clone(),
                title: format!("{} · {}", app.name, window.title),
                application_id: app.id.clone(),
                aspect_size: window.aspect_size,
            })
        })
        .collect()
}

#[cfg(test)]
fn entries(directory: &Directory) -> Vec<Entry> {
    directory
        .backends
        .iter()
        .flat_map(|backend| entries_for_backend(directory, &backend.id))
        .collect()
}

struct Target {
    backend_id: String,
    preview_requested: Cell<bool>,
    window_id: String,
    application_id: String,
    title: RefCell<String>,
    aspect_size: Cell<Option<(u32, u32)>>,
    icon: Icon,
    remote: Option<RemoteArtwork>,
    alive: Arc<AtomicBool>,
    activate: Activate,
    close: ClosePreview,
    last_activate: Cell<Option<std::time::Instant>>,
    last_close: Cell<Option<std::time::Instant>>,
}

struct Proxy {
    hwnd: Cell<HWND>,
    target: Rc<Target>,
    registered: Cell<bool>,
    tabs: Rc<dyn Tabs>,
}

/// Top-level taskbar grouping abstraction (`ITaskbarList::AddTab` / `DeleteTab`).
///
/// Windows 11's XAML taskbar only removes preview cards live from
/// `TaskGroup::m_thumbnails` for top-level taskbar items (`IsTaskTopLevelUI`),
/// whereas `ITaskbarList3::RegisterTab` / `UnregisterTab` tabs leave blank ghost
/// cards in open flyouts. Mounting each unmapped preview proxy via `AddTab`
/// under the Remote anchor's `PKEY_AppUserModel_ID` keeps the Launcher card
/// permanently mounted as item #0 (preserving the Remote's taskbar slot and
/// colored icon) while letting individual remote window cards add and close
/// cleanly right inside an open flyout.
trait Tabs {
    fn add(&self, hwnd: HWND) -> Result<()>;
    fn remove(&self, hwnd: HWND);
    fn flush_shell(&self) {}
}

impl Tabs for ITaskbarList3 {
    fn add(&self, hwnd: HWND) -> Result<()> {
        // SAFETY: reveals the transparent click-through proxy without
        // activating it, then mounts it into the Remote anchor's taskbar group
        // via their shared `PKEY_AppUserModel_ID`.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            self.AddTab(hwnd)
        }
    }
    fn remove(&self, hwnd: HWND) {
        // SAFETY: the HWND is still owned and live during DeleteTab.
        if let Err(error) = unsafe { self.DeleteTab(hwnd) } {
            diagnostic!("Cannot remove launcher preview tab: {error}");
        }
    }
    fn flush_shell(&self) {
        flush_shell_tray_queue();
    }
}

#[path = "launcher_artwork.rs"]
mod artwork;
use artwork::{Reader, RemoteArtwork};
pub(super) use artwork::{invalidate, seed_asset};

impl Proxy {
    fn unregister(&self) {
        self.target.alive.store(false, Ordering::Release);
        let hwnd = self.hwnd.get();
        if !hwnd.is_invalid() && self.registered.replace(false) {
            self.tabs.remove(hwnd);
        }
    }

    fn destroy_now(&self) {
        self.unregister();
        let hwnd = self.hwnd.replace(HWND::default());
        destroy_retired_hwnd(hwnd);
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.destroy_now();
    }
}

struct Group {
    backend_id: String,
    aumid: String,
    entries: RefCell<Vec<Entry>>,
    parent: HWND,
    proxies: RefCell<Vec<Rc<Proxy>>>,
    tabs: RefCell<Option<Rc<dyn Tabs>>>,
    alive: Arc<AtomicBool>,
    activate: Activate,
    close: ClosePreview,
    reader: Option<Reader>,
}

impl Group {
    fn refresh_titles(&self, entries: &[Entry]) -> Result<bool> {
        {
            let current = self.entries.borrow();
            if current.as_slice() == entries {
                return Ok(true);
            }
            if current.len() != entries.len()
                || !current.iter().zip(entries).all(|(a, b)| {
                    a.window_id == b.window_id && a.application_id == b.application_id
                })
            {
                return Ok(false);
            }
        }
        let entry_by_key: HashMap<(&str, &str), &Entry> = entries
            .iter()
            .map(|e| ((e.window_id.as_str(), e.application_id.as_str()), e))
            .collect();
        let proxies = self.proxies.borrow().clone();
        for proxy in proxies {
            if !self.alive.load(Ordering::Acquire) {
                break;
            }
            let key = (
                proxy.target.window_id.as_str(),
                proxy.target.application_id.as_str(),
            );
            let Some(entry) = entry_by_key.get(&key) else {
                continue;
            };
            let title_changed = *proxy.target.title.borrow() != entry.title;
            if title_changed {
                proxy.target.title.replace(entry.title.clone());
                let title: Vec<_> = entry.title.encode_utf16().chain(Some(0)).collect();
                // SAFETY: this STA owns the HWND. No borrow spans native calls.
                unsafe {
                    SetWindowTextW(proxy.hwnd.get(), PCWSTR(title.as_ptr()))?;
                }
            }
            if let Some(aspect) = entry.aspect_size {
                artwork::remember_aspect(&entry.window_id, aspect);
                if proxy.target.aspect_size.replace(Some(aspect)) != Some(aspect) {
                    sync_proxy_aspect_size(proxy.hwnd.get(), Some(aspect));
                }
            } else {
                proxy.target.aspect_size.set(None);
            }
        }
        self.entries.replace(entries.to_vec());
        Ok(true)
    }

    fn can_register(&self) -> bool {
        // SAFETY: a live group owns its parent until WM_NCDESTROY.
        self.alive.load(Ordering::Acquire) && unsafe { IsWindowVisible(self.parent).as_bool() }
    }

    fn ensure_tabs(&self) -> Result<Rc<dyn Tabs>> {
        if let Some(tabs) = self.tabs.borrow().clone() {
            return Ok(tabs);
        }
        // SAFETY: this is the parent window's initialized COM STA.
        let list: ITaskbarList3 =
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)? };
        // SAFETY: a fresh taskbar interface is initialized before registration.
        unsafe { list.HrInit()? };
        let tabs: Rc<dyn Tabs> = Rc::new(list);
        self.tabs.replace(Some(tabs.clone()));
        Ok(tabs)
    }

    fn register(&self) -> Result<()> {
        if !self.can_register() {
            return Ok(());
        }
        let entries = self.entries.borrow().clone();
        if entries.is_empty() {
            diagnostic!(
                "Remote taskbar previews ready ({}): 0 of 0",
                self.backend_id
            );
            return Ok(());
        }
        let tabs = self.ensure_tabs()?;
        self.reconcile_with(|| self.can_register(), tabs, &entries);
        Ok(())
    }

    fn reconcile_entries(&self, entries: &[Entry]) -> Result<()> {
        if !self.can_register() {
            return Ok(());
        }
        let unchanged = *self.entries.borrow() == entries
            && (entries.is_empty() || self.tabs.borrow().is_some());
        if unchanged {
            return Ok(());
        }
        if entries.is_empty() && self.proxies.borrow().is_empty() {
            self.entries.replace(Vec::new());
            return Ok(());
        }
        let tabs = self.ensure_tabs()?;
        self.reconcile_with(|| self.can_register(), tabs, entries);
        Ok(())
    }

    /// Populates a newly created group in catalog order using the supplied
    /// `Tabs` implementation.
    #[cfg(test)]
    fn populate(&self, available: impl Fn() -> bool, tabs: Rc<dyn Tabs>) {
        let entries = self.entries.borrow().clone();
        self.reconcile_with(available, tabs, &entries);
    }

    /// Incrementally reconciles the live grouped taskbar preview proxies
    /// against `next_entries` without tearing down surviving HWNDs (so open
    /// taskbar preview flyouts keep their DWM thumbnails intact while closed
    /// cards disappear cleanly and newly unmapped windows append smoothly).
    fn reconcile_with(
        &self,
        available: impl Fn() -> bool,
        tabs: Rc<dyn Tabs>,
        next_entries: &[Entry],
    ) {
        let current = || self.alive.load(Ordering::Acquire) && available();
        if !current() {
            return;
        }
        let was_empty = self.proxies.borrow().is_empty();
        self.tabs.replace(Some(tabs.clone()));

        let mut desired_keys: HashSet<(&str, &str)> = HashSet::with_capacity(next_entries.len());
        let mut desired_entries: Vec<&Entry> = Vec::with_capacity(next_entries.len());
        for entry in next_entries {
            let key = (entry.window_id.as_str(), entry.application_id.as_str());
            if desired_keys.insert(key) {
                desired_entries.push(entry);
            }
        }
        let count = desired_entries.len();

        // 1. Delete ONLY proxies whose remote window left the unmapped catalog,
        //    flush Shell_TrayWnd while their HWNDs and AppUserModelIDs are
        //    still live so Explorer removes them cleanly from TaskGroup, then
        //    destroy the retired HWNDs immediately.
        let mut removed = Vec::new();
        {
            let mut proxies = self.proxies.borrow_mut();
            let mut kept = Vec::with_capacity(proxies.len());
            for proxy in proxies.drain(..) {
                let key = (
                    proxy.target.window_id.as_str(),
                    proxy.target.application_id.as_str(),
                );
                if desired_keys.contains(&key) {
                    kept.push(proxy);
                } else {
                    proxy.target.alive.store(false, Ordering::Release);
                    removed.push(proxy);
                }
            }
            *proxies = kept;
        }
        let removed_count = removed.len();
        if removed_count > 0 {
            for proxy in &removed {
                proxy.unregister();
            }
            tabs.flush_shell();
            for proxy in removed {
                proxy.destroy_now();
            }
        }
        if !current() {
            return;
        }

        // 2. Update title and aspect ratio in-place on surviving proxies.
        let entry_by_key: HashMap<(&str, &str), &Entry> = desired_entries
            .iter()
            .map(|e| ((e.window_id.as_str(), e.application_id.as_str()), *e))
            .collect();
        let surviving_snapshot = self.proxies.borrow().clone();
        let mut surviving_keys: HashSet<(String, String)> =
            HashSet::with_capacity(surviving_snapshot.len());
        for proxy in &surviving_snapshot {
            surviving_keys.insert((
                proxy.target.window_id.clone(),
                proxy.target.application_id.clone(),
            ));
            if !current() {
                return;
            }
            let key = (
                proxy.target.window_id.as_str(),
                proxy.target.application_id.as_str(),
            );
            let Some(entry) = entry_by_key.get(&key) else {
                continue;
            };
            let title_changed = *proxy.target.title.borrow() != entry.title;
            if title_changed {
                proxy.target.title.replace(entry.title.clone());
                let title: Vec<_> = entry.title.encode_utf16().chain(Some(0)).collect();
                // SAFETY: this STA owns the live proxy HWND. No borrow spans native calls.
                let _ = unsafe { SetWindowTextW(proxy.hwnd.get(), PCWSTR(title.as_ptr())) };
            }
            if !current() {
                return;
            }
            if let Some(aspect) = entry.aspect_size {
                artwork::remember_aspect(&entry.window_id, aspect);
                if proxy.target.aspect_size.replace(Some(aspect)) != Some(aspect) {
                    sync_proxy_aspect_size(proxy.hwnd.get(), Some(aspect));
                }
            } else {
                proxy.target.aspect_size.set(None);
            }
        }
        if !current() {
            return;
        }

        // 3. Create and mount newly added unmapped entries into the Remote's
        //    taskbar group (`anchor` remains permanently mounted as item #0).
        let mut added_count = 0usize;
        let mut cached_added_hwnds = Vec::new();
        for (index, entry) in desired_entries.iter().enumerate() {
            if surviving_keys.contains(&(entry.window_id.clone(), entry.application_id.clone())) {
                continue;
            }
            if !current() {
                return;
            }
            let proxy = match self.create_proxy((*entry).clone(), tabs.clone()) {
                Ok(proxy) => Rc::new(proxy),
                Err(error) => {
                    diagnostic!(
                        "Cannot create launcher preview {} of {count}: {error}",
                        index + 1
                    );
                    if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) {
                        break;
                    }
                    continue;
                }
            };
            if !current() {
                return;
            }
            let proxy_hwnd = proxy.hwnd.get();
            if let Err(error) = tabs.add(proxy_hwnd) {
                diagnostic!(
                    "Cannot mount launcher preview {} of {count}: {error}",
                    index + 1
                );
                if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) {
                    break;
                }
                continue;
            }
            proxy.registered.set(true);
            if !current() {
                return;
            }
            let target = proxy.target.clone();
            self.proxies.borrow_mut().push(proxy);
            added_count += 1;
            target.alive.store(true, Ordering::Release);
            if let Some(remote) = &target.remote {
                remote.admitted(&target);
                if remote.has_thumbnail() {
                    cached_added_hwnds.push(proxy_hwnd);
                }
            }
        }
        if !current() {
            return;
        }
        if !cached_added_hwnds.is_empty() {
            tabs.flush_shell();
            for proxy_hwnd in cached_added_hwnds {
                // SAFETY: proxy_hwnd was mounted above and is still live on this STA.
                let _ = unsafe { DwmInvalidateIconicBitmaps(proxy_hwnd) };
            }
        }
        self.entries.replace(next_entries.to_vec());
        if was_empty || removed_count > 0 || added_count > 0 {
            diagnostic!(
                "Remote taskbar previews ready ({}): {} of {count}",
                self.backend_id,
                self.proxies.borrow().len()
            );
        }
    }

    fn stop(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        let proxies = self.proxies.take();
        for proxy in &proxies {
            proxy.unregister();
        }
        if !proxies.is_empty()
            && let Some(tabs) = self.tabs.borrow().clone()
        {
            tabs.flush_shell();
        }
        for proxy in proxies {
            proxy.destroy_now();
        }
        self.tabs.take();
    }

    fn create_proxy(&self, entry: Entry, tabs: Rc<dyn Tabs>) -> Result<Proxy> {
        let title: Vec<_> = entry.title.encode_utf16().chain(Some(0)).collect();
        if let Some(aspect) = entry.aspect_size {
            artwork::remember_aspect(&entry.window_id, aspect);
        }
        let initial_aspect =
            artwork::cached_thumbnail_aspect(&entry.window_id).or(entry.aspect_size);
        let (proxy_w, proxy_h) = fit_proxy_window_size(initial_aspect);
        let target = Rc::new(Target {
            backend_id: self.backend_id.clone(),
            preview_requested: Cell::new(false),
            icon: Icon::from_image(&icons::application(&entry.application_id))?,
            remote: self.reader.clone().map(RemoteArtwork::new),
            window_id: entry.window_id,
            application_id: entry.application_id,
            title: RefCell::new(entry.title),
            aspect_size: Cell::new(entry.aspect_size),
            alive: Arc::new(AtomicBool::new(false)),
            activate: self.activate.clone(),
            close: self.close.clone(),
            last_activate: Cell::new(None),
            last_close: Cell::new(None),
        });
        // SAFETY: the registered window class is STA-owned. WM_NCCREATE
        // retains its own Rc. The proxy owns the HWND before any fallible setup.
        // Uses the same invisible, click-through, Alt-Tab-excluded extended
        // style as the Remote anchor (`WS_EX_NOACTIVATE | WS_EX_LAYERED |
        // WS_EX_TRANSPARENT` + `LWA_ALPHA = 0` + `DWMNCRP_DISABLED`), while
        // keeping `WS_SYSMENU` so the taskbar preview card shows its `×` button.
        unsafe {
            let hwnd = CreateWindowExW(
                remote_anchor_ex_style(),
                CLASS_NAME,
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_SYSMENU,
                0,
                0,
                proxy_w,
                proxy_h,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                Some((&target as *const Rc<Target>).cast()),
            )?;
            let proxy = Proxy {
                hwnd: Cell::new(hwnd),
                target: target.clone(),
                registered: Cell::new(false),
                tabs,
            };
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            super::windows::install(hwnd, &self.aumid, false)?;
            target.icon.set_on(hwnd);
            if let Some(remote) = &target.remote {
                remote.seed_from_cache(hwnd, &target.window_id);
            }
            let ncrp = DWMNCRP_DISABLED;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_NCRENDERING_POLICY,
                (&raw const ncrp).cast(),
                size_of_val(&ncrp) as u32,
            );
            let yes = BOOL(1);
            for attribute in [DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP] {
                DwmSetWindowAttribute(
                    hwnd,
                    attribute,
                    (&yes as *const BOOL).cast(),
                    size_of::<BOOL>() as u32,
                )?;
            }
            // Disable desktop Aero Peek floating frames and transition animations
            // while preserving the taskbar thumbnail strip.
            for attribute in [
                DWMWA_TRANSITIONS_FORCEDISABLED,
                DWMWA_DISALLOW_PEEK,
                DWMWA_EXCLUDED_FROM_PEEK,
            ] {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    attribute,
                    (&yes as *const BOOL).cast(),
                    size_of::<BOOL>() as u32,
                );
            }
            Ok(proxy)
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum WatchState {
    WaitingForButton,
    Ready,
    Refreshing { pending_replay: Option<bool> },
    Retired,
}

struct ShellWatch {
    created_message: u32,
    taskbar_recreated_message: u32,
    state: Cell<WatchState>,
    project: Box<dyn Fn(HWND, bool) -> std::result::Result<(), String>>,
}

impl ShellWatch {
    fn update(&self, parent: HWND, mut button_created: bool) {
        match self.state.get() {
            WatchState::WaitingForButton if !button_created => return,
            WatchState::Retired => return,
            WatchState::Refreshing { pending_replay } => {
                // COM may dispatch a new directory or button notification while
                // admitting tabs. Re-read the latest directory once it returns.
                self.state.set(WatchState::Refreshing {
                    pending_replay: Some(button_created || pending_replay == Some(true)),
                });
                return;
            }
            _ => {}
        }
        loop {
            self.state.set(WatchState::Refreshing {
                pending_replay: None,
            });
            let result = (self.project)(parent, button_created);
            let ready = result.is_ok();
            if let Err(error) = result {
                diagnostic!("Remote taskbar previews unavailable: {error}");
            }
            match self.state.get() {
                WatchState::Retired => return,
                WatchState::Refreshing {
                    pending_replay: Some(replay),
                } if ready || replay => {
                    button_created = replay;
                }
                _ => {
                    self.state.set(if ready {
                        WatchState::Ready
                    } else {
                        WatchState::WaitingForButton
                    });
                    return;
                }
            }
        }
    }
}

/// Initializes per-Remote taskbar anchor reconciliation without tying any
/// taskbar button to the floating Launcher window itself.
pub(super) fn watch(window: &WebviewWindow) -> std::result::Result<(), String> {
    let app = window.app_handle().clone();
    WATCH_CTX.with_borrow_mut(|slot| {
        if slot.is_some() {
            return;
        }
        let activation_app = app.clone();
        let close_app = app.clone();
        let reader = Reader::new(app.clone());
        let activate: Activate = Rc::new(move |window_id, alive| {
            let app = activation_app.clone();
            let origin = crate::launcher::foreground();
            tauri::async_runtime::spawn(async move {
                if let Err(error) =
                    crate::host::open_taskbar_window(app, window_id, alive, origin).await
                {
                    diagnostic!("Cannot open taskbar target: {error}");
                }
            });
        });
        let close: ClosePreview = Rc::new(move |window_id, alive| {
            let app = close_app.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) = crate::host::close_taskbar_window(app, window_id, alive).await {
                    diagnostic!("Cannot close taskbar preview target: {error}");
                }
            });
        });
        *slot = Some(Rc::new(WatchContext {
            app: app.clone(),
            reader,
            callbacks: PreviewCallbacks { activate, close },
        }));
    });
    reconcile(&app)
}

pub(super) fn refresh(window: &WebviewWindow) -> std::result::Result<(), String> {
    reconcile(window.app_handle())
}

fn should_show_remote_anchor(status: &str) -> bool {
    matches!(status, "online" | "restricted")
}

fn reconcile(app: &AppHandle) -> std::result::Result<(), String> {
    let Some(ctx) = WATCH_CTX.with_borrow(|slot| slot.clone()) else {
        return Ok(());
    };
    let directory = app.state::<Host>().snapshot()?;
    let live_window_ids: HashSet<&str> = directory.windows.iter().map(|w| w.id.as_str()).collect();
    artwork::prune_cache(&live_window_ids);
    let active_backends: Vec<_> = directory
        .backends
        .iter()
        .filter(|backend| should_show_remote_anchor(&backend.status))
        .collect();
    let active_ids: HashSet<&str> = active_backends.iter().map(|b| b.id.as_str()).collect();

    // Tear down taskbar anchors for remotes that disconnected or were removed.
    let stale: Vec<Rc<RemoteAnchor>> = ANCHORS.with_borrow(|map| {
        map.iter()
            .filter(|(id, anchor)| !active_ids.contains(id.as_str()) || !anchor.is_live())
            .map(|(_, anchor)| anchor.clone())
            .collect()
    });
    for anchor in stale {
        ANCHORS.with_borrow_mut(|map| {
            map.remove(&anchor.backend_id);
        });
        anchor.remove_taskbar_button();
        anchor.clear_status_state();
        super::jumplist::unregister_remote_anchor(&anchor.aumid);
        if anchor.is_live() {
            // SAFETY: anchor.hwnd is owned by this UI thread and confirmed live above.
            unsafe {
                let _ = DestroyWindow(anchor.hwnd);
            }
        }
    }

    for backend in active_backends {
        let appearance = icons::remote_appearance(&backend.id);
        let has_display = directory
            .displays
            .iter()
            .any(|display| display.backend_id == backend.id);
        if let Some(existing) = anchor_for_backend(&backend.id) {
            if *existing.appearance.borrow() != appearance {
                existing.appearance.replace(appearance.clone());
                update_anchor_visual(existing.hwnd, &appearance);
            }
            trigger_shell_watch(existing.hwnd, false);
        } else if let Err(error) = create_remote_anchor(&ctx, &backend.id, appearance, has_display)
        {
            diagnostic!(
                "Cannot create taskbar anchor for remote {}: {error}",
                backend.id
            );
        }
    }
    Ok(())
}

fn trigger_shell_watch(hwnd: HWND, button_created: bool) {
    let mut data = 0;
    // SAFETY: the subclass owns a strong count. Retain another across COM calls
    // that can synchronously reenter User32 and destroy the parent window.
    unsafe {
        if GetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, Some(&mut data)).as_bool() {
            let ptr = data as *const ShellWatch;
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, button_created);
        }
    }
}

unsafe extern "system" fn shell_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: watch installs one strong count on this HWND. Borrow a separate
    // count while updating, since the Shell can pump messages during COM calls.
    unsafe {
        let ptr = data as *const ShellWatch;
        if message == WM_NCDESTROY {
            (*ptr).state.set(WatchState::Retired);
            let _ = RemoveWindowSubclass(hwnd, Some(shell_proc), id);
            drop(Rc::from_raw(ptr));
        } else if message == (*ptr).taskbar_recreated_message {
            if let Some(anchor) = anchor_for_hwnd(hwnd) {
                anchor.taskbar.take();
                let _ = anchor.ensure_taskbar_button();
            }
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, true);
            if let Some(anchor) = anchor_for_hwnd(hwnd) {
                anchor.sync_progress();
                if !anchor.attention_windows.borrow().is_empty() {
                    anchor.sync_attention(true);
                }
            }
        } else if message == (*ptr).created_message {
            if let Some(anchor) = anchor_for_hwnd(hwnd) {
                anchor.taskbar.take();
            }
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, true);
            if let Some(anchor) = anchor_for_hwnd(hwnd) {
                anchor.sync_progress();
                if !anchor.attention_windows.borrow().is_empty() {
                    anchor.sync_attention(true);
                }
            }
        }
        DefSubclassProc(hwnd, message, word, long)
    }
}

fn install_group(
    parent: HWND,
    backend_id: &str,
    aumid: &str,
    entries: Vec<Entry>,
    callbacks: PreviewCallbacks,
    replay: bool,
    reader: Option<Reader>,
) -> Result<()> {
    if let Some(anchor) = anchor_for_backend(backend_id) {
        anchor.prune_window_statuses(&entries);
    }
    // SAFETY: this function runs on the parent HWND's COM/UI thread. Every raw
    // reference is owned by its HWND/subclass and removed at WM_NCDESTROY.
    unsafe {
        // Compare the current projection on the owning UI thread. Lifetime
        // tokens cancel pending clicks before retiring the previous proxies.
        let mut data = 0;
        if GetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, Some(&mut data)).as_bool() {
            let old = Rc::clone(&*(data as *const Rc<Group>));
            let same_reader = old.reader.is_some() == reader.is_some();
            // A hidden parent's late Shell message has no new button to bind.
            if same_reader {
                if !replay && old.can_register() {
                    old.reconcile_entries(&entries)?;
                    return Ok(());
                }
                if (!replay || !old.can_register()) && old.refresh_titles(&entries)? {
                    return Ok(());
                }
            }
            if !RemoveWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID).as_bool() {
                return Err(Error::new(E_FAIL, "Cannot replace launcher previews"));
            }
            let old = Box::from_raw(data as *mut Rc<Group>);
            old.stop();
        }
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(proxy_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let group = Rc::new(Group {
            backend_id: backend_id.to_owned(),
            aumid: aumid.to_owned(),
            entries: RefCell::new(entries),
            parent,
            proxies: RefCell::default(),
            tabs: RefCell::default(),
            alive: Arc::new(AtomicBool::new(true)),
            activate: callbacks.activate,
            close: callbacks.close,
            reader,
        });
        let data = Box::into_raw(Box::new(group.clone()));
        if !SetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, data as usize).as_bool() {
            drop(Box::from_raw(data));
            return Err(Error::new(
                E_FAIL,
                "Cannot install launcher taskbar previews",
            ));
        }
        // The taskbar button may already exist when discovery changes.
        group.register()
    }
}

unsafe extern "system" fn parent_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: this subclass owns the Rc until WM_NCDESTROY. Clone to survive
    // synchronous reentry while registering or unregistering taskbar entries.
    let group = unsafe { Rc::clone(&*(data as *const Rc<Group>)) };
    if message == WM_NCDESTROY {
        group.stop();
        // SAFETY: remove the exact subclass before releasing its owning Rc.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(parent_proc), SUBCLASS_ID);
            drop(Box::from_raw(data as *mut Rc<Group>));
        }
    }
    // SAFETY: continue the original parent's message chain unchanged.
    unsafe { DefSubclassProc(hwnd, message, word, long) }
}

const PREVIEW_ACTIVATE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);
const PREVIEW_CLOSE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

fn dispatch_preview_activate(hwnd: HWND, target: &Target) {
    if !target.alive.load(Ordering::Acquire) {
        return;
    }
    let now = std::time::Instant::now();
    if target
        .last_activate
        .get()
        .is_some_and(|prev| now.saturating_duration_since(prev) < PREVIEW_ACTIVATE_DEBOUNCE)
    {
        return;
    }
    target.last_activate.set(Some(now));
    if let Some(anchor) = anchor_for_backend(&target.backend_id) {
        let cleared = anchor
            .attention_windows
            .borrow_mut()
            .remove(&target.window_id);
        if cleared {
            anchor.sync_attention(false);
            // SAFETY: hwnd is a live UI-thread-owned proxy HWND.
            unsafe {
                let _ = FlashWindowEx(&FLASHWINFO {
                    cbSize: size_of::<FLASHWINFO>() as u32,
                    hwnd,
                    dwFlags: FLASHW_STOP,
                    uCount: 0,
                    dwTimeout: 0,
                });
            }
        }
    }
    (target.activate)(target.window_id.clone(), target.alive.clone());
}

fn dispatch_preview_close(target: &Target) {
    if !target.alive.load(Ordering::Acquire) {
        return;
    }
    let now = std::time::Instant::now();
    if target
        .last_close
        .get()
        .is_some_and(|prev| now.saturating_duration_since(prev) < PREVIEW_CLOSE_DEBOUNCE)
    {
        return;
    }
    target.last_close.set(Some(now));
    (target.close)(target.window_id.clone(), target.alive.clone());
}

unsafe extern "system" fn proxy_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    // SAFETY: creation passes a live Rc<Target>; subsequent messages retrieve
    // the window-owned clone. WM_NCDESTROY clears the slot before releasing it.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(long.0 as *const CREATESTRUCTW);
            let target = Rc::clone(&*(create.lpCreateParams as *const Rc<Target>));
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                Box::into_raw(Box::new(target)) as isize,
            );
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Rc<Target>;
        if data.is_null() {
            return DefWindowProcW(hwnd, message, word, long);
        }
        let target = Rc::clone(&*data);
        match message {
            WM_GETICON => {
                if let Some(remote) = &target.remote {
                    remote.request(&target, WindowAssetKind::Icon);
                }
            }
            WM_QUERYOPEN => {
                dispatch_preview_activate(hwnd, &target);
                return LRESULT(0);
            }
            WM_SYSCOMMAND if matches!((word.0 & 0xfff0) as u32, SC_RESTORE | SC_MINIMIZE) => {
                dispatch_preview_activate(hwnd, &target);
                return LRESULT(0);
            }
            WM_ACTIVATE if word.0 & 0xffff != WA_INACTIVE as usize => {
                dispatch_preview_activate(hwnd, &target);
                return LRESULT(0);
            }
            WM_SETTINGCHANGE => {
                // Re-render icon placeholders when Windows switches between
                // dark and light taskbar themes, without invalidating real
                // thumbnails or proxies that have not been hovered yet.
                let has_real_thumb = target
                    .remote
                    .as_ref()
                    .and_then(RemoteArtwork::thumbnail_aspect)
                    .is_some();
                if !has_real_thumb && target.preview_requested.get() {
                    let _ = DwmInvalidateIconicBitmaps(hwnd);
                }
            }
            // Forward thumbnail close (`×`) as a normal `WM_CLOSE` request to
            // the remote window without prematurely destroying the proxy HWND;
            // the proxy retires naturally once the remote catalog observes the
            // window close (so "Save changes?" prompts remain reachable).
            WM_CLOSE => {
                dispatch_preview_close(&target);
                return LRESULT(0);
            }
            WM_SYSCOMMAND if word.0 & 0xfff0 == SC_CLOSE as usize => {
                dispatch_preview_close(&target);
                return LRESULT(0);
            }
            WM_DWMSENDICONICTHUMBNAIL => {
                if target.alive.load(Ordering::Acquire)
                    && let Some(remote) = &target.remote
                {
                    remote.request(&target, WindowAssetKind::Icon);
                    remote.request_thumbnail_for_hover(&target);
                    remote.request(&target, WindowAssetKind::TaskbarProgress);
                }
                if !target.preview_requested.replace(true) {
                    diagnostic!("Launcher preview requested: {}", target.window_id);
                }
                let width = ((long.0 >> 16) & 0xffff) as u32;
                let height = (long.0 & 0xffff) as u32;
                let aspect = target
                    .remote
                    .as_ref()
                    .and_then(RemoteArtwork::thumbnail_aspect)
                    .or_else(|| artwork::cached_thumbnail_aspect(&target.window_id))
                    .or(target.aspect_size.get());
                let mut is_real_thumbnail = false;
                let result = (|| {
                    if let Some(remote) = &target.remote {
                        if let Some(bitmap) = remote.thumbnail(width, height)? {
                            is_real_thumbnail = true;
                            return Ok(bitmap);
                        }
                        if let Some(image) = remote.icon_image() {
                            return Ok(Rc::new(Bitmap::from_icon_with_aspect(
                                &image, width, height, aspect,
                            )?));
                        }
                    }
                    Ok(Rc::new(Bitmap::from_icon_with_aspect(
                        &icons::application(&target.application_id),
                        width,
                        height,
                        aspect,
                    )?))
                })()
                .and_then(|bitmap| DwmSetIconicThumbnail(hwnd, bitmap.handle(), 0));
                match result {
                    Ok(()) => {
                        if let Some(remote) = &target.remote {
                            if is_real_thumbnail {
                                remote.mark_thumbnail_delivered();
                            } else {
                                remote.clear_thumbnail_delivered();
                            }
                        }
                    }
                    Err(error) => {
                        if let Some(remote) = &target.remote {
                            remote.clear_thumbnail_delivered();
                        }
                        diagnostic!("Cannot render launcher preview: {error}");
                    }
                }
                return LRESULT(0);
            }
            // Keep taskbar thumbnails only; suppress desktop Aero Peek live preview.
            WM_DWMSENDICONICLIVEPREVIEWBITMAP => return LRESULT(0),
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(data));
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

#[cfg(test)]
#[path = "launcher_previews_tests.rs"]
mod tests;
