use crate::attachment_switch::SelectionTarget;
use crate::hit_test::GestureOutcome;
use crate::viewport::{self, Crop, LocalViewport, Popup};
use anyhow::{Result, ensure};
use anyremote_input::{Button, RawKey};
use anyremote_session::{DisplayInfo, WindowHit, WindowInfo, WindowMode, media::VideoHeader};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::*,
        },
        System::Threading::{AttachThreadInput, GetCurrentThreadId},
        UI::{
            HiDpi::*,
            Input::{KeyboardAndMouse::*, Pointer::*},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

static POINTER_INPUT_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_pointer_input_enabled(enabled: bool) {
    POINTER_INPUT_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
}

#[derive(Clone, Copy)]
pub struct PointerSample {
    pub device: anyremote_session::PointerDevice,
    pub id: u32,
    pub phase: anyremote_session::PointerPhase,
    pub surface: SurfacePoint,
    pub contact_size: Option<[u32; 2]>,
    pub pressure: Option<u32>,
    pub tilt: Option<[i32; 2]>,
    pub rotation: Option<u32>,
    pub pen_flags: u32,
}

#[path = "viewer_cursor.rs"]
mod cursor;
#[path = "viewer_drag_feedback.rs"]
mod feedback;
#[path = "viewer_frame.rs"]
mod frame;
#[path = "viewer_fullscreen.rs"]
mod fullscreen;
#[path = "viewer_menu.rs"]
mod menu;
#[path = "viewer_mode.rs"]
mod mode;
#[path = "viewer_popup.rs"]
mod popup;
#[path = "viewer_resize.rs"]
mod resize;
#[path = "viewer_selection_press.rs"]
mod selection_press;
pub(crate) use selection_press::SelectionPress;
#[path = "viewer_thumbnail.rs"]
mod thumbnail;
#[path = "viewer_transient_dismiss.rs"]
mod transient_dismiss;
#[path = "viewer_ui.rs"]
mod ui;
pub use ui::Action;

pub const WAKE: u32 = WM_APP + 31;
const START_FRAME_GESTURE: u32 = WM_APP + 32;
const OPEN_SYSTEM_MENU: u32 = WM_APP + 33;
const DISMISS_TRANSIENT_POPUP: u32 = WM_APP + 34;
const MAX_EVENTS: usize = 256;
const MODAL_DEADLINE: usize = 1;
type Service = Box<dyn Fn() -> Option<u32>>;

#[derive(Clone, Copy)]
struct FrameGesture {
    press: u64,
    attachment: u64,
    hit: WindowHit,
    deadline: std::time::Instant,
    click: Option<([i32; 2], std::time::Instant)>,
    double_click: bool,
}

const UNMAP_COMMAND: usize = 0x1e10;

static TRAY_POPUP_ANCHOR: std::sync::Mutex<Option<([i32; 2], std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// Records the local physical screen position of a mirrored notification-area
/// context click so the incoming remote tray context menu anchors right beside
/// the clicked tray icon.
pub fn record_tray_popup_anchor(point: [i32; 2]) {
    let mut guard = TRAY_POPUP_ANCHOR.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((point, std::time::Instant::now()));
}

fn take_tray_popup_anchor() -> Option<[i32; 2]> {
    let mut guard = TRAY_POPUP_ANCHOR.lock().unwrap_or_else(|e| e.into_inner());
    let (point, recorded_at) = guard.take()?;
    (recorded_at.elapsed() <= std::time::Duration::from_secs(3)).then_some(point)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlayKind {
    None,
    TransientPopup,
    FloatingOverlay { frameless: bool, no_activate: bool },
}

impl OverlayKind {
    pub(crate) fn for_window(window: &WindowInfo) -> Self {
        if window.transient_popup {
            Self::TransientPopup
        } else if window.floating_overlay {
            let frameless = window
                .frame
                .is_none_or(|frame| !frame.system_caption && !frame.can_resize);
            Self::FloatingOverlay {
                frameless,
                no_activate: window.no_activate,
            }
        } else {
            Self::None
        }
    }
}

fn compute_transient_popup_rect(anchor: [i32; 2], size: [u32; 2], monitor: [i32; 4]) -> [i32; 4] {
    let [ml, mt, mr, mb] = monitor;
    let mw = (mr - ml).max(1);
    let mh = (mb - mt).max(1);
    let w = (i32::try_from(size[0]).unwrap_or(mw)).clamp(1, mw);
    let h = (i32::try_from(size[1]).unwrap_or(mh)).clamp(1, mh);
    let x = if anchor[0].saturating_add(w) <= mr {
        anchor[0]
    } else {
        anchor[0].saturating_sub(w)
    }
    .clamp(ml, (mr - w).max(ml));
    let y = if anchor[1].saturating_sub(h) >= mt {
        anchor[1].saturating_sub(h)
    } else {
        anchor[1]
    }
    .clamp(mt, (mb - h).max(mt));
    [x, y, w, h]
}

pub enum Event {
    ImeUnavailable,
    Ime(crate::ime::Editor, crate::ime::Edit),
    Key(RawKey),
    Move(SurfacePoint),
    Button(SurfacePoint, Button, bool),
    Wheel(SurfacePoint, i16, bool),
    Pointer(PointerSample),
    Focus(bool),
    CaptureLost,
    FrameGesture(u64, GestureOutcome),
    Overflow,
    Unmap,
    DismissPopup,
    DisplayTopologyChanged,
    Close,
    WindowMode {
        attachment: u64,
        previous: WindowMode,
        current: WindowMode,
    },
    Viewport {
        attachment: u64,
        current: LocalViewport,
    },
    Command(String),
    Action(Action),
}

#[path = "viewer_state.rs"]
mod state;
use state::{NativeState, current};
pub(crate) use state::{current as surface_context, enter_window};

thread_local! {
    static EVENTS: RefCell<VecDeque<(u64, Event)>> = const { RefCell::new(VecDeque::new()) };
    static MODAL_SERVICE: RefCell<Option<Service>> = const { RefCell::new(None) };
    static SERVICING_MODAL: Cell<bool> = const { Cell::new(false) };
    static MODAL_WINDOW: Cell<HWND> = Cell::new(HWND::default());
}

/// During SC_MOVE / SC_SIZE User32 runs its own event loop. Network and
/// capture wakes target the HWND so that the same bounded session pump still
/// runs there. A timer is armed only for an existing protocol deadline.
pub(crate) struct ModalService;
impl ModalService {
    pub fn install(service: impl Fn() -> Option<u32> + 'static) -> Self {
        MODAL_SERVICE.set(Some(Box::new(service)));
        Self
    }
}
impl Drop for ModalService {
    fn drop(&mut self) {
        MODAL_SERVICE.set(None);
    }
}

fn service_modal(hwnd: HWND) {
    if SERVICING_MODAL.replace(true) {
        return;
    }
    let wait = MODAL_SERVICE.with_borrow(|service| service.as_ref().and_then(|s| s()));
    SERVICING_MODAL.set(false);
    // A disconnect can destroy the active viewer inside the session pump.
    if MODAL_WINDOW.get() != hwnd {
        return;
    }
    // SAFETY: timer and posted messages belong to the current live native
    // move loop; no application data or external handles cross this boundary.
    unsafe {
        let _ = KillTimer(Some(hwnd), MODAL_DEADLINE);
        match wait {
            None => {
                let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            Some(0) => {
                let _ = PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0));
            }
            Some(u32::MAX) => {}
            Some(delay) if current().modal_depth.get() != 0 => {
                SetTimer(Some(hwnd), MODAL_DEADLINE, delay, None);
            }
            Some(_) => {}
        }
    }
}

#[derive(Clone, Copy)]
struct MappedView {
    attachment: u64,
    dpi: u32,
    last_viewport: Option<LocalViewport>,
}

struct Picture {
    attachment: u64,
    mapping: u64,
    size: [u32; 2],
    scene: anyremote_session::media::ViewMapping,
    crop: Crop,
}

#[path = "viewer_pointer.rs"]
mod pointer;
pub(crate) use pointer::SurfacePoint;

/// Resolves a physical screen coordinate on a viewer-owned HWND to the
/// currently presented remote APP attachment and its physical client offset.
pub fn mapped_window_client_point(hwnd: isize, screen: [i32; 2]) -> Option<(u64, [i32; 2])> {
    pointer::window_client_point(
        POINT {
            x: screen[0],
            y: screen[1],
        },
        HWND(hwnd as *mut _),
    )
}
#[path = "viewer_layout.rs"]
pub(crate) mod layout;
#[path = "viewer_occlusion.rs"]
pub(crate) mod occlusion;

fn client_extent(hwnd: HWND) -> Result<[u32; 2]> {
    let mut rect = RECT::default();
    // SAFETY: the caller supplies its own live window on the viewer thread.
    unsafe { GetClientRect(hwnd, &mut rect)? };
    Ok([rect.right.max(0) as u32, rect.bottom.max(0) as u32])
}

fn layout_picture(hwnd: HWND) {
    // SAFETY: mapped windows have one owned video child. During creation it
    // may not exist yet. User32 clips the child to the parent client area.
    unsafe {
        if let Ok(surface) = GetWindow(hwnd, GW_CHILD)
            && let Ok(client) = client_extent(hwnd)
        {
            if client.contains(&0) {
                return;
            }
            let mapped_window = current().mapped_only.get()
                && !current().desktop.get().is_fullscreen()
                && !current().is_app_fullscreen()
                && !IsZoomed(hwnd).as_bool()
                && current()
                    .presented
                    .borrow()
                    .as_ref()
                    .is_some_and(|picture| picture.scene.window().is_some());
            let (left, top, size) = if mapped_window {
                // Mapped application windows never stretch or scale video;
                // keep strict 1:1 native remote pixels anchored at (0, 0).
                let size = current()
                    .presented
                    .borrow()
                    .as_ref()
                    .map_or(client, |picture| picture.crop.size);
                (0, 0, size)
            } else {
                let size = current()
                    .presented
                    .borrow()
                    .as_ref()
                    .map_or(client, |picture| viewport::fit(picture.crop.size, client));
                let left = ((client[0] - size[0]) / 2) as i32;
                let top = ((client[1] - size[1]) / 2) as i32;
                (left, top, size)
            };
            let _ = MoveWindow(surface, left, top, size[0] as i32, size[1] as i32, true);
            if current().mapped_only.get() {
                thumbnail::sync(hwnd, client, size);
            }
        }
    }
}

fn viewport_changed(hwnd: HWND) {
    if current().exact_video_resize.get() {
        return;
    }
    let Some(mut view) = current().mapped_view.get() else {
        return;
    };
    let Ok(size) = client_extent(hwnd) else {
        return;
    };
    if size.contains(&0) {
        return;
    }
    let current = LocalViewport {
        size,
        dpi: view.dpi,
    };
    if view.last_viewport != Some(current) {
        view.last_viewport = Some(current);
        state::current().mapped_view.set(Some(view));
        enqueue(Event::Viewport {
            attachment: view.attachment,
            current,
        });
    }
}

pub(crate) fn enqueue(event: Event) {
    let owner = current().id;
    EVENTS.with_borrow_mut(|events| {
        if let Event::Viewport {
            attachment,
            current,
            ..
        } = &event
            && let Some((
                _,
                Event::Viewport {
                    current: latest, ..
                },
            )) = events.iter_mut().rev().find(|(existing_owner, existing)| {
                *existing_owner == owner
                    && matches!(
                        existing,
                        Event::Viewport {
                            attachment: last,
                            ..
                        } if last == attachment
                    )
            })
        {
            *latest = *current;
            return;
        }
        if let Event::Move(next) = &event
            && let Some((id, Event::Move(previous))) = events.back()
            && *id == owner
            && previous.can_replace_hover(next)
        {
            events.pop_back();
        }
        if let Event::Pointer(next) = &event
            && matches!(
                next.phase,
                anyremote_session::PointerPhase::Update | anyremote_session::PointerPhase::Hover
            )
            && let Some((id, Event::Pointer(prev))) = events.back_mut()
            && *id == owner
            && prev.device == next.device
            && prev.id == next.id
            && prev.phase == next.phase
        {
            *prev = *next;
            return;
        }
        if let Event::Wheel(next_p, next_delta, next_h) = &event
            && let Some((id, Event::Wheel(prev_p, prev_delta, prev_h))) = events.back_mut()
            && *id == owner
            && *prev_h == *next_h
            && prev_p.point == next_p.point
            && prev_p.route == next_p.route
            && prev_p.contact == next_p.contact
            && prev_p.landing == next_p.landing
            && let Some(sum) = prev_delta.checked_add(*next_delta)
        {
            *prev_delta = sum;
            return;
        }
        if events.len() >= MAX_EVENTS {
            // A dropped key-up must release held input on its owning view.
            let mut owners: Vec<_> = events.drain(..).map(|(id, _)| id).collect();
            owners.sort_unstable();
            owners.dedup();
            events.extend(owners.into_iter().map(|id| (id, Event::Overflow)));
        }
        events.push_back((owner, event));
    });
}

#[cfg(test)]
pub fn drain() -> Vec<Event> {
    drain_routed().into_iter().map(|(_, event)| event).collect()
}

pub fn drain_routed() -> Vec<(u64, Event)> {
    EVENTS.with_borrow_mut(|events| events.drain(..).collect())
}

pub fn has_pending_events() -> bool {
    EVENTS.with_borrow(|events| !events.is_empty())
}

fn point(value: LPARAM) -> [i32; 2] {
    [i32::from(value.0 as i16), i32::from((value.0 >> 16) as i16)]
}

fn release_surface_capture(hwnd: HWND) {
    // SAFETY: Release only the current thread's capture of this surface.
    if unsafe { GetCapture() } == hwnd {
        current().releasing_capture.set(true);
        // SAFETY: The checked capture belongs to this surface on this thread.
        let _ = unsafe { ReleaseCapture() };
        current().releasing_capture.set(false);
    }
}

/// Hardware volume (`VK_VOLUME_MUTE/DOWN/UP`, `0xAD..=0xAF`) and media
/// transport (`VK_MEDIA_NEXT/PREV/STOP/PLAY_PAUSE`, `0xB0..=0xB3`) keys always
/// belong to the client OS regardless of mapped-window or full-desktop mode:
/// volume controls the client's speakers, and media keys flow through the
/// client's native Windows SMTC arbiter (targeting local or mirrored remote
/// media sessions automatically).
fn is_local_media_or_volume_key(vk: u16) -> bool {
    matches!(vk, 0xAD..=0xB3)
}

/// In independent mapped-window mode (not full remote desktop), the Windows
/// keys (`VK_LWIN`/`VK_RWIN`) and any key chorded with them (`Win+Space` local
/// IME switch, `Win+Arrows` snap, `Win+Tab`, `Win+V`, `Win+.`, etc.) belong to
/// the local OS shell and must never leak to the remote host.
fn is_local_shell_key(mapped_window: bool, vk: u16, win_down: bool) -> bool {
    mapped_window && (matches!(vk, 0x5B | 0x5C) || win_down)
}

fn capture_wm_pointer(
    hwnd: HWND,
    message: u32,
    pointer_id: u32,
    kind: POINTER_INPUT_TYPE,
) -> Option<PointerSample> {
    if kind == PT_TOUCH {
        if message == WM_POINTERLEAVE {
            return None;
        }
        let mut touch = POINTER_TOUCH_INFO::default();
        // SAFETY: read-only Win32 query for live PT_TOUCH pointer message.
        unsafe { GetPointerTouchInfo(pointer_id, &mut touch) }.ok()?;
        let phase = match message {
            WM_POINTERDOWN => anyremote_session::PointerPhase::Down,
            WM_POINTERUPDATE => anyremote_session::PointerPhase::Update,
            WM_POINTERUP => anyremote_session::PointerPhase::Up,
            WM_POINTERCAPTURECHANGED => anyremote_session::PointerPhase::Cancel,
            _ => return None,
        };
        let mut local = touch.pointerInfo.ptPixelLocation;
        // SAFETY: Windows delivers PMv2 physical screen coordinates; convert to surface client space.
        if !unsafe { ScreenToClient(hwnd, &mut local) }.as_bool() {
            return None;
        }
        let surface = SurfacePoint::capture(
            hwnd,
            [local.x, local.y],
            WPARAM(0),
            phase == anyremote_session::PointerPhase::Down,
        );
        let contact_size = if (touch.touchMask & TOUCH_MASK_CONTACTAREA) != 0 {
            let w = touch
                .rcContact
                .right
                .saturating_sub(touch.rcContact.left)
                .clamp(1, 512) as u32;
            let h = touch
                .rcContact
                .bottom
                .saturating_sub(touch.rcContact.top)
                .clamp(1, 512) as u32;
            Some([w, h])
        } else {
            None
        };
        let pressure =
            ((touch.touchMask & TOUCH_MASK_PRESSURE) != 0).then_some(touch.pressure.min(1024));
        return Some(PointerSample {
            device: anyremote_session::PointerDevice::Touch,
            id: pointer_id,
            phase,
            surface,
            contact_size,
            pressure,
            tilt: None,
            rotation: None,
            pen_flags: 0,
        });
    }

    if kind == PT_PEN {
        let mut pen = POINTER_PEN_INFO::default();
        // SAFETY: read-only Win32 query for live PT_PEN pointer message.
        unsafe { GetPointerPenInfo(pointer_id, &mut pen) }.ok()?;
        let flags = pen.pointerInfo.pointerFlags;
        let phase = match message {
            WM_POINTERDOWN => anyremote_session::PointerPhase::Down,
            WM_POINTERUPDATE => {
                if flags.contains(POINTER_FLAG_INCONTACT) {
                    anyremote_session::PointerPhase::Update
                } else {
                    anyremote_session::PointerPhase::Hover
                }
            }
            WM_POINTERUP => {
                if flags.contains(POINTER_FLAG_INRANGE) {
                    anyremote_session::PointerPhase::Hover
                } else {
                    anyremote_session::PointerPhase::Up
                }
            }
            WM_POINTERLEAVE => anyremote_session::PointerPhase::Up,
            WM_POINTERCAPTURECHANGED => anyremote_session::PointerPhase::Cancel,
            _ => return None,
        };
        let mut local = pen.pointerInfo.ptPixelLocation;
        // SAFETY: Windows delivers PMv2 physical screen coordinates; convert to surface client space.
        if !unsafe { ScreenToClient(hwnd, &mut local) }.as_bool() {
            return None;
        }
        let surface = SurfacePoint::capture(
            hwnd,
            [local.x, local.y],
            WPARAM(0),
            phase == anyremote_session::PointerPhase::Down,
        );
        let pressure = ((pen.penMask & PEN_MASK_PRESSURE) != 0).then_some(pen.pressure.min(1024));
        let tilt = ((pen.penMask & (PEN_MASK_TILT_X | PEN_MASK_TILT_Y)) != 0)
            .then_some([pen.tiltX.clamp(-90, 90), pen.tiltY.clamp(-90, 90)]);
        let rotation = ((pen.penMask & PEN_MASK_ROTATION) != 0).then_some(pen.rotation % 360);
        return Some(PointerSample {
            device: anyremote_session::PointerDevice::Pen,
            id: pointer_id,
            phase,
            surface,
            contact_size: None,
            pressure,
            tilt,
            rotation,
            pen_flags: pen.penFlags & 0x7,
        });
    }

    None
}

unsafe extern "system" fn surface_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let _scope = state::dispatch_scope(hwnd, message);

    if message == WM_LBUTTONUP
        || matches!(
            message,
            WM_CANCELMODE | WM_KILLFOCUS | WM_CAPTURECHANGED | WM_DESTROY
        )
        || matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) && wparam.0 == usize::from(VK_ESCAPE.0)
    {
        let state = current();
        state.cancelled_feedback_contact.set(state.contact.get());
        state.feedback.borrow_mut().end();
    }
    if message == WM_SETCURSOR {
        if current()
            .feedback
            .try_borrow()
            .is_ok_and(|f| f.sync_cursor())
        {
            return LRESULT(1);
        }
        if cursor::handle_set_cursor(lparam) {
            return LRESULT(1);
        }
    }
    if let Some(result) = popup::message(hwnd, message, wparam, lparam) {
        return result;
    }
    if current().mapped_only.get() {
        if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN)
            && crate::hit_test::modifier(wparam.0 as u16)
        {
            current().chorded_press.set(true);
            let vk = wparam.0 as u16;
            if message == WM_SYSKEYDOWN || !matches!(vk, 0x10 | 0x11 | 0xa0..=0xa3) {
                current().non_drag_chord.set(true);
            }
        }
        // SAFETY: these are the unmodified arguments of this surface's window procedure.
        if let Some(result) = unsafe { crate::native_ime::message(hwnd, message, wparam, lparam) } {
            return result;
        }
    }
    match message {
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let vk = wparam.0 as u16;
            if is_local_media_or_volume_key(vk) {
                // SAFETY: pass unmodified hardware volume/media keys to DefWindowProcW
                // so Windows generates WM_APPCOMMAND -> HSHELL_APPCOMMAND locally.
                return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
            }
            let mapped_window = current().mapped_only.get()
                && matches!(current().desktop.get(), fullscreen::DesktopMode::Inactive);
            if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) {
                frame::clear_click();
                // SAFETY: read-only live physical key query; GetKeyState can stay
                // stale after an OS shell hotkey (such as Win+Space or Win+Tab)
                // intercepts VK_LWIN/VK_RWIN key-up on another desktop overlay.
                let win_down = unsafe {
                    GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0
                        || GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0
                };
                if is_local_shell_key(mapped_window, vk, win_down) {
                    if !matches!(vk, 0x5B | 0x5C) {
                        let state = current();
                        let mut keys = state.swallowed_win_keys.borrow_mut();
                        if !keys.contains(&vk) {
                            keys.push(vk);
                        }
                        state.forwarded_down_keys.borrow_mut().retain(|&k| k != vk);
                    }
                    // SAFETY: forward unmodified local shell key message to DefWindowProcW.
                    return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
                }
                if mapped_window {
                    let state = current();
                    state.swallowed_win_keys.borrow_mut().retain(|&k| k != vk);
                    let mut forwarded = state.forwarded_down_keys.borrow_mut();
                    if !forwarded.contains(&vk) {
                        forwarded.push(vk);
                    }
                }
            } else if mapped_window {
                // SAFETY: read-only live physical key query so key-ups from an
                // OS shell chord (e.g. Win+Arrow snap where the shell consumed
                // WM_KEYDOWN) never leak as stray remote WM_KEYUP events, while
                // any key whose WM_KEYDOWN was already forwarded (e.g. Shift
                // pressed before Win+Shift+S) still forwards its WM_KEYUP.
                let win_down = unsafe {
                    GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0
                        || GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0
                };
                let (was_swallowed, was_forwarded) = {
                    let state = current();
                    let mut swallowed = state.swallowed_win_keys.borrow_mut();
                    let was_swallowed = if let Some(pos) = swallowed.iter().position(|k| *k == vk) {
                        swallowed.remove(pos);
                        true
                    } else {
                        false
                    };
                    let mut forwarded = state.forwarded_down_keys.borrow_mut();
                    let was_forwarded = if let Some(pos) = forwarded.iter().position(|k| *k == vk) {
                        forwarded.remove(pos);
                        true
                    } else {
                        false
                    };
                    (was_swallowed, was_forwarded)
                };
                if matches!(vk, 0x5B | 0x5C) || was_swallowed || (win_down && !was_forwarded) {
                    // SAFETY: forward unmodified local shell key-up to DefWindowProcW.
                    return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
                }
            }
            if current().remote_resize.get().is_some() {
                if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN)
                    && wparam.0 == usize::from(VK_ESCAPE.0)
                    // SAFETY: surface is a live child of our owned root HWND.
                    && let Ok(root) = unsafe { GetParent(hwnd) }
                {
                    resize::finish(root, true);
                }
                return LRESULT(0);
            }
            if message == WM_SYSKEYDOWN
                && wparam.0 == usize::from(VK_SPACE.0)
                && (lparam.0 & (1 << 29)) != 0
                && current().mapped_only.get()
                && !current().desktop.get().is_fullscreen()
                && current()
                    .presented
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| p.scene.window().is_some())
                // SAFETY: read-only modifier check + post to our owned root HWND.
                && unsafe {
                    [VK_CONTROL, VK_SHIFT, VK_LWIN, VK_RWIN]
                        .iter()
                        .all(|k| GetKeyState(i32::from(k.0)) >= 0)
                }
            {
                if (lparam.0 & (1 << 30)) == 0 {
                    current().swallow_sys_space_up.set(true);
                    // SAFETY: surface is a live child of our owned root HWND.
                    unsafe {
                        if let Ok(root) = GetParent(hwnd) {
                            let _ =
                                PostMessageW(Some(root), OPEN_SYSTEM_MENU, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                return LRESULT(0);
            }
            if message == WM_SYSKEYUP
                && wparam.0 == usize::from(VK_SPACE.0)
                && current().swallow_sys_space_up.replace(false)
            {
                return LRESULT(0);
            }
            if let Ok(raw) = RawKey::from_win32_message(message, wparam.0 as u16, lparam.0) {
                enqueue(Event::Key(raw));
            }
            return LRESULT(0);
        }
        WM_POINTERACTIVATE if POINTER_INPUT_ENABLED.load(std::sync::atomic::Ordering::Acquire) => {
            let pointer_id = (wparam.0 & 0xffff) as u32;
            let mut kind = POINTER_INPUT_TYPE::default();
            // SAFETY: read-only Win32 pointer type query for active WM_POINTERACTIVATE.
            if unsafe { GetPointerType(pointer_id, &mut kind) }.is_ok()
                && (kind == PT_TOUCH || kind == PT_PEN)
            {
                return LRESULT(PA_ACTIVATE as isize);
            }
        }
        WM_POINTERDOWN
        | WM_POINTERUPDATE
        | WM_POINTERUP
        | WM_POINTERCAPTURECHANGED
        | WM_POINTERLEAVE
            if POINTER_INPUT_ENABLED.load(std::sync::atomic::Ordering::Acquire) =>
        {
            let pointer_id = (wparam.0 & 0xffff) as u32;
            let mut kind = POINTER_INPUT_TYPE::default();
            // SAFETY: read-only Win32 pointer type query; mouse/touchpad keep WM_MOUSE* path.
            if unsafe { GetPointerType(pointer_id, &mut kind) }.is_ok()
                && (kind == PT_TOUCH || kind == PT_PEN)
            {
                if let Some(sample) = capture_wm_pointer(hwnd, message, pointer_id, kind) {
                    if sample.phase == anyremote_session::PointerPhase::Down {
                        // SAFETY: focus our own viewer surface window on direct touch/pen tap.
                        unsafe {
                            let _ = SetFocus(Some(hwnd));
                        }
                    }
                    enqueue(Event::Pointer(sample));
                }
                // Returning 0 suppresses legacy Windows mouse promotion so touch/pen
                // never synthesize duplicate WM_LBUTTONDOWN / WM_MOUSEMOVE events.
                return LRESULT(0);
            }
        }
        WM_MOUSEMOVE => {
            let sample = SurfacePoint::capture(hwnd, point(lparam), wparam, false);
            if let Ok(feedback) = current().feedback.try_borrow() {
                feedback.follow_pointer();
            }
            enqueue(Event::Move(sample));
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let down = matches!(
                message,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Button::Left,
                WM_RBUTTONDOWN | WM_RBUTTONUP => Button::Right,
                WM_MBUTTONDOWN | WM_MBUTTONUP => Button::Middle,
                _ if (wparam.0 >> 16) as u16 == XBUTTON1 => Button::X1,
                _ => Button::X2,
            };
            // SAFETY: capture and focus apply only to this application's window.
            unsafe {
                if down {
                    if button != Button::Left {
                        frame::clear_click();
                    }
                    let _ = SetFocus(Some(hwnd));
                    SetCapture(hwnd);
                    if button == Button::Left {
                        current().last_click.set(Some(point(lparam)));
                        crate::native_ime::reposition_if_composing(hwnd);
                    }
                    if current().contact.get() == 0 {
                        let id = current().next_press.get().wrapping_add(1).max(1);
                        current().next_press.set(id);
                        current().contact.set(id);
                    }
                    if button == Button::Left
                        && crate::hit_test::solo_left(
                            wparam.0 & !0x0c, // Ctrl/Shift still belong to the physical press.
                            [VK_MENU, VK_LWIN, VK_RWIN]
                                .iter()
                                .any(|key| GetKeyState(i32::from(key.0)) < 0),
                        )
                    {
                        current().chorded_press.set(wparam.0 & 0x0c != 0);
                        current().non_drag_chord.set(false);
                        let [x, y] = point(lparam);
                        let mut screen = POINT { x, y };
                        let press = current().contact.get();
                        current().left_press.set(
                            ClientToScreen(hwnd, &mut screen)
                                .as_bool()
                                .then_some((press, [screen.x, screen.y])),
                        );
                    } else {
                        // Chords stay on the input path and cannot initiate a native window drag.
                        if button == Button::Left {
                            current().left_press.set(None);
                        }
                        current().chorded_press.set(true);
                        current().non_drag_chord.set(true);
                    }
                }
            }
            enqueue(Event::Button(
                SurfacePoint::capture(hwnd, point(lparam), wparam, down),
                button,
                down,
            ));
            // Releasing native capture can synchronously dispatch window
            // messages. Preserve the physical UP and its visible destination
            // before that work can change the stack or enqueue later input.
            if !down && wparam.0 & 0x73 == 0 {
                release_surface_capture(hwnd);
            }
            if !down && button == Button::Left {
                current().left_press.set(None);
            }
            if !down && wparam.0 & 0x73 == 0 {
                current().contact.set(0);
            }
            return LRESULT(1);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let xy = point(lparam);
            let mut local = POINT { x: xy[0], y: xy[1] };
            // SAFETY: Windows supplies physical screen coordinates; the thread is PMv2.
            if unsafe { ScreenToClient(hwnd, &mut local) }.as_bool() {
                enqueue(Event::Wheel(
                    SurfacePoint::capture(hwnd, [local.x, local.y], wparam, false),
                    (wparam.0 >> 16) as i16,
                    message == WM_MOUSEHWHEEL,
                ));
            }
        }
        WM_SETFOCUS => enqueue(Event::Focus(true)),
        WM_KILLFOCUS => {
            frame::clear_click();
            current().swallow_sys_space_up.set(false);
            current().swallowed_win_keys.borrow_mut().clear();
            current().forwarded_down_keys.borrow_mut().clear();
            current().contact.set(0);
            current().left_press.set(None);
            // A global hotkey can transfer focus without changing capture.
            release_surface_capture(hwnd);
            enqueue(Event::Focus(false));
        }
        WM_CANCELMODE | WM_CAPTURECHANGED if !current().releasing_capture.get() => {
            current().contact.set(0);
            current().left_press.set(None);
            if message == WM_CANCELMODE {
                release_surface_capture(hwnd);
            }
            enqueue(Event::CaptureLost);
        }
        WM_CLOSE => {
            enqueue(Event::Close);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            // SAFETY: paint validation is paired. DXGI owns live video pixels;
            // without an attached image the owned surface paints its empty state.
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                if current().surface_empty.get() {
                    FillRect(dc, &paint.rcPaint, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                }
                let _ = EndPaint(hwnd, &paint);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: all unhandled arguments are passed unchanged to Windows.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let _scope = state::dispatch_scope(hwnd, message);

    if current().mapped_only.get() && message == WM_MOVE {
        // SAFETY: the sole child of the mapped window is its owned video HWND.
        if let Ok(surface) = unsafe { GetWindow(hwnd, GW_CHILD) } {
            crate::native_ime::reposition(surface);
        }
    }
    if thumbnail::handle_message(hwnd, message, lparam) {
        return LRESULT(0);
    }
    match message {
        WM_NCCALCSIZE
            if current().transient_popup.get()
                || current().floating_frameless.get()
                || current().is_app_fullscreen() =>
        {
            return LRESULT(0);
        }
        WM_NCHITTEST
            if current().transient_popup.get()
                || current().floating_frameless.get()
                || current().is_app_fullscreen() =>
        {
            return LRESULT(HTCLIENT as isize);
        }
        WM_NCCALCSIZE if frame::hidden_caption() => {
            // SAFETY: these are the original arguments supplied by User32.
            return unsafe { frame::nonclient(hwnd, wparam, lparam) };
        }
        WM_NCHITTEST if frame::hidden_caption() => {
            if let Some(hit) = frame::hit_test(hwnd, point(lparam)) {
                return hit;
            }
        }
        WM_NCLBUTTONDOWN
            if current().mapped_only.get()
                && !current().desktop.get().is_fullscreen()
                && !current().is_app_fullscreen()
                && !current().floating_frameless.get()
                && resize::is_resize_hit(wparam.0 as u32)
                && resize::start(hwnd, wparam.0 as u32, point(lparam)) =>
        {
            return LRESULT(0);
        }
        WM_MOUSEMOVE if current().remote_resize.get().is_some() => {
            resize::on_move(hwnd, point(lparam));
            return LRESULT(0);
        }
        WM_SETCURSOR if current().remote_resize.get().is_some() => {
            if let Some(r) = current().remote_resize.get() {
                resize::apply_resize_cursor(r.anchor.edge);
            }
            return LRESULT(1);
        }
        WM_LBUTTONUP if current().remote_resize.get().is_some() => {
            resize::finish(hwnd, false);
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN
            if current().remote_resize.get().is_some() && wparam.0 == usize::from(VK_ESCAPE.0) =>
        {
            resize::finish(hwnd, true);
            return LRESULT(0);
        }
        WM_CAPTURECHANGED | WM_CANCELMODE | WM_KILLFOCUS
            if !current().releasing_capture.get() && current().remote_resize.get().is_some() =>
        {
            resize::finish(hwnd, false);
        }
        WM_SYSCOMMAND if wparam.0 & 0xfff0 == UNMAP_COMMAND => {
            enqueue(Event::Unmap);
            return LRESULT(0);
        }
        OPEN_SYSTEM_MENU => {
            let pos = (wparam.0 != 0).then(|| point(lparam));
            menu::show(hwnd, pos);
            return LRESULT(0);
        }
        DISMISS_TRANSIENT_POPUP => {
            if current().transient_popup.get() {
                enqueue(Event::DismissPopup);
            }
            return LRESULT(0);
        }
        WM_WINDOWPOSCHANGED if current().mapped_only.get() => {
            // SAFETY: let Windows deliver the implied move/size messages first
            // so the child letterbox and owner visibility have already settled.
            let result = unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
            layout::changed();
            let _ = popup::reposition(hwnd);
            return result;
        }
        START_FRAME_GESTURE => {
            let Some(FrameGesture {
                press,
                attachment,
                hit,
                deadline,
                click,
                double_click,
            }) = current().frame_gesture.take()
            else {
                return LRESULT(0);
            };
            let mut outcome = GestureOutcome::Cancelled;
            // SAFETY: recheck only our own active mapping and this physical button.
            // A changed focus/attachment is never translated back into a remote DOWN.
            unsafe {
                if std::time::Instant::now() < deadline
                    && current()
                        .mapped_view
                        .get()
                        .is_some_and(|v| v.attachment == attachment)
                    && let Ok(surface) = GetWindow(hwnd, GW_CHILD)
                    && GetFocus() == surface
                    && GetForegroundWindow() == hwnd
                {
                    if double_click {
                        if frame::can_handle(hit, current().frame.get())
                            && let Some(ht) = native_hit(hit)
                            && !(resize::is_resize_hit(ht) && IsZoomed(hwnd).as_bool())
                            && let Some((screen, _)) = click
                            && let (Ok(x), Ok(y)) =
                                (i16::try_from(screen[0]), i16::try_from(screen[1]))
                        {
                            frame::clear_click();
                            enqueue(Event::FrameGesture(press, GestureOutcome::Started));
                            current().left_press.set(None);
                            current().contact.set(0);
                            if GetCapture() == surface {
                                current().releasing_capture.set(true);
                                let _ = ReleaseCapture();
                                current().releasing_capture.set(false);
                            }
                            let packed = u32::from(x as u16) | (u32::from(y as u16) << 16);
                            return DefWindowProcW(
                                hwnd,
                                WM_NCLBUTTONDBLCLK,
                                WPARAM(ht as usize),
                                LPARAM(packed as i32 as isize),
                            );
                        }
                        frame::clear_click();
                        enqueue(Event::FrameGesture(press, GestureOutcome::Cancelled));
                        return LRESULT(0);
                    }
                    outcome = GestureOutcome::Released;
                    if let Some((held, screen)) = current().left_press.get()
                        && held == press
                        && GetCapture() == surface
                        && GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                    {
                        // Standard Win32 DefWindowProc(WM_NCLBUTTONDOWN, HTCAPTION) starts a
                        // window move even when Shift or Ctrl is held (e.g., Shift+Drag zone
                        // snapping). Only secondary mouse buttons or system keys cancel it.
                        let chord = if hit == anyremote_session::WindowHit::Caption {
                            current().non_drag_chord.get()
                                || [
                                    VK_RBUTTON,
                                    VK_MBUTTON,
                                    VK_XBUTTON1,
                                    VK_XBUTTON2,
                                    VK_MENU,
                                    VK_LWIN,
                                    VK_RWIN,
                                ]
                                .iter()
                                .any(|key| GetAsyncKeyState(i32::from(key.0)) < 0)
                        } else {
                            current().chorded_press.get()
                                || [
                                    VK_RBUTTON,
                                    VK_MBUTTON,
                                    VK_XBUTTON1,
                                    VK_XBUTTON2,
                                    VK_SHIFT,
                                    VK_CONTROL,
                                    VK_MENU,
                                    VK_LWIN,
                                    VK_RWIN,
                                ]
                                .iter()
                                .any(|key| GetAsyncKeyState(i32::from(key.0)) < 0)
                        };
                        if chord || !frame::can_handle(hit, current().frame.get()) {
                            outcome = GestureOutcome::Forward;
                        } else if let Some(ht) = native_hit(hit) {
                            let anchor = if resize::is_resize_hit(ht) {
                                screen
                            } else {
                                let mut cursor = POINT::default();
                                if GetCursorPos(&mut cursor).is_ok() {
                                    [cursor.x, cursor.y]
                                } else {
                                    screen
                                }
                            };
                            if let (Ok(x), Ok(y)) =
                                (i16::try_from(anchor[0]), i16::try_from(anchor[1]))
                            {
                                enqueue(Event::FrameGesture(press, GestureOutcome::Started));
                                current().left_press.set(None);
                                current().contact.set(0);
                                current().releasing_capture.set(true);
                                let _ = ReleaseCapture();
                                current().releasing_capture.set(false);
                                if resize::is_resize_hit(ht) {
                                    if resize::start_with_click(
                                        hwnd,
                                        ht,
                                        screen,
                                        click.map(|(_, at)| (hit, at)),
                                    ) {
                                        return LRESULT(0);
                                    }
                                } else {
                                    let before = frame::snapshot(hwnd);
                                    let packed = u32::from(x as u16) | (u32::from(y as u16) << 16);
                                    let result = DefWindowProcW(
                                        hwnd,
                                        WM_NCLBUTTONDOWN,
                                        WPARAM(ht as usize),
                                        LPARAM(packed as i32 as isize),
                                    );
                                    let after = frame::snapshot(hwnd);
                                    if !current().chorded_press.get()
                                        && before.is_some()
                                        && before == after
                                        && let Some((click_screen, pressed_at)) = click
                                    {
                                        frame::record_click(
                                            hwnd,
                                            attachment,
                                            hit,
                                            click_screen,
                                            pressed_at,
                                        );
                                    } else {
                                        frame::clear_click();
                                    }
                                    return result;
                                }
                            }
                        }
                    }
                }
            }
            if matches!(outcome, GestureOutcome::Released)
                && !current().chorded_press.get()
                && let Some((click_screen, pressed_at)) = click
            {
                frame::record_click(hwnd, attachment, hit, click_screen, pressed_at);
            } else {
                frame::clear_click();
            }
            enqueue(Event::FrameGesture(press, outcome));
            if !matches!(outcome, GestureOutcome::Started) {
                viewport_changed(hwnd);
            }
            return LRESULT(0);
        }
        WM_ENTERSIZEMOVE | WM_ENTERMENULOOP if current().mapped_only.get() => {
            let depth = current().modal_depth.get();
            current().modal_depth.set(depth + 1);
            if depth == 0 {
                MODAL_WINDOW.set(hwnd);
                enqueue(Event::Focus(false));
                if message == WM_ENTERSIZEMOVE {
                    viewport_changed(hwnd);
                }
                service_modal(hwnd);
            }
            return LRESULT(0);
        }
        WAKE if !MODAL_WINDOW.get().0.is_null() => {
            let modal = MODAL_WINDOW.get();
            let _scope = enter_window(modal);
            service_modal(modal);
            return LRESULT(0);
        }
        WM_TIMER if current().modal_depth.get() != 0 && wparam.0 == MODAL_DEADLINE => {
            service_modal(hwnd);
            return LRESULT(0);
        }
        WM_EXITSIZEMOVE | WM_EXITMENULOOP if current().mapped_only.get() => {
            let depth = current().modal_depth.get().saturating_sub(1);
            current().modal_depth.set(depth);
            if depth != 0 {
                return LRESULT(0);
            }
            MODAL_WINDOW.set(HWND::default());
            if let Ok(live) = client_extent(hwnd)
                && current()
                    .presented
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| p.scene.window().is_some() && p.crop.size != live)
                && let Some(mut view) = current().mapped_view.get()
            {
                // Force one final reconciliation after exiting a resize drag if
                // the remote window clamped to a minimum size or has not yet
                // presented the final frame.
                view.last_viewport = None;
                current().mapped_view.set(Some(view));
            }
            viewport_changed(hwnd);
            // SAFETY: release this window's private deadline timer. Resume
            // native input only if the video child still owns keyboard focus.
            unsafe {
                let _ = KillTimer(Some(hwnd), MODAL_DEADLINE);
                if current().mapped_view.get().is_some()
                    && GetWindow(hwnd, GW_CHILD).is_ok_and(|w| GetFocus() == w)
                {
                    enqueue(Event::Focus(true));
                }
            }
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            transient_dismiss::disarm(hwnd);
            frame::clear_click();
            current().remote_resize.set(None);
            current().resize_anchor.set(None);
            if MODAL_WINDOW.get() == hwnd {
                // User32 can destroy a window inside SC_MOVE or SC_SIZE without
                // first delivering the matching exit message.
                MODAL_WINDOW.set(HWND::default());
            }
        }
        WM_SETFOCUS if current().mapped_only.get() => {
            // SAFETY: the video child is the mapped window's sole content.
            unsafe {
                if let Ok(surface) = GetWindow(hwnd, GW_CHILD) {
                    let _ = SetFocus(Some(surface));
                }
            }
        }
        WM_SIZE if current().mapped_only.get() => {
            let was_minimized = current().window_mode.get() == Some(WindowMode::Minimized);
            mode::observe(hwnd);
            if was_minimized
                && wparam.0 != SIZE_MINIMIZED as usize
                && let Some(mut view) = current().mapped_view.get()
            {
                // Display DPI can change while a window is minimized without
                // delivering WM_DPICHANGED until restore.
                // SAFETY: query live DPI of this thread's owned PMv2 root HWND.
                let live_dpi = unsafe { GetDpiForWindow(hwnd) };
                if live_dpi != 0 && live_dpi != view.dpi {
                    view.dpi = live_dpi;
                    view.last_viewport = None;
                    current().mapped_view.set(Some(view));
                }
            }
            if !current().exact_video_resize.get() && current().remote_resize.get().is_none() {
                current().resize_anchor.set(None);
            }
            if wparam.0 != SIZE_MINIMIZED as usize && current().desktop.get().is_fullscreen() {
                let _ = fullscreen::refit(hwnd, false);
            } else if wparam.0 != SIZE_MINIMIZED as usize && current().is_app_fullscreen() {
                let _ = fullscreen::refit_app_fullscreen(hwnd, false);
            }
            layout_picture(hwnd);
            if wparam.0 != SIZE_MINIMIZED as usize {
                viewport_changed(hwnd);
                if current().modal_depth.get() != 0 {
                    // Wake the active modal move/resize loop so the client can
                    // stream the updated viewport to the remote host live.
                    // SAFETY: posts our private wake message to this live HWND.
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        WM_SIZE => ui::layout(hwnd),
        WM_GETMINMAXINFO if !current().mapped_only.get() && !current().exact_video_resize.get() => {
            if let Ok(work) = work_area(hwnd) {
                // SAFETY: this message supplies a writable MINMAXINFO for this callback.
                let minimum = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                // SAFETY: query the live owning top-level window's monitor DPI.
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
                minimum.ptMinTrackSize.x =
                    ((800 * u64::from(dpi) / 96) as i32).min(work.right - work.left);
                minimum.ptMinTrackSize.y =
                    ((440 * u64::from(dpi) / 96) as i32).min(work.bottom - work.top);
            }
            return LRESULT(0);
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE if current().desktop.get().is_fullscreen() => {
            let _ = fullscreen::refit(hwnd, false);
            return LRESULT(0);
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE if current().is_app_fullscreen() => {
            let _ = fullscreen::refit_app_fullscreen(hwnd, false);
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE if current().mapped_only.get() => {
            frame::clear_click();
            resize::finish(hwnd, false);
            current().resize_anchor.set(None);
            layout::changed();
            // SAFETY: queries and clamps only this thread's owned mapped HWND.
            unsafe {
                if current().modal_depth.get() == 0
                    && IsWindowVisible(hwnd).as_bool()
                    && !IsIconic(hwnd).as_bool()
                    && !IsZoomed(hwnd).as_bool()
                    && let Ok(work) = work_area(hwnd)
                {
                    let mut outer = RECT::default();
                    if GetWindowRect(hwnd, &mut outer).is_ok()
                        && let Some([l, t, r, b]) = clamp_rect_to_work(
                            [outer.left, outer.top, outer.right, outer.bottom],
                            [work.left, work.top, work.right, work.bottom],
                        )
                    {
                        let previous = current().exact_video_resize.replace(true);
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            l,
                            t,
                            r - l,
                            b - t,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                        current().exact_video_resize.set(previous);
                    }
                }
                if let Some(mut view) = current().mapped_view.get() {
                    let live_dpi = GetDpiForWindow(hwnd);
                    if live_dpi != 0 {
                        view.dpi = live_dpi;
                    }
                    // Force workspace + viewport re-sync even if client size and
                    // DPI stayed identical across a monitor topology change.
                    view.last_viewport = None;
                    current().mapped_view.set(Some(view));
                }
            }
            layout_picture(hwnd);
            viewport_changed(hwnd);
            enqueue(Event::DisplayTopologyChanged);
        }
        WM_SETTINGCHANGE if current().mapped_only.get() => {
            layout::changed();
        }
        WM_DPICHANGED => {
            frame::clear_click();
            resize::finish(hwnd, false);
            current().resize_anchor.set(None);
            // SAFETY: WM_DPICHANGED provides a live RECT for the duration of this callback.
            let suggested = unsafe { *(lparam.0 as *const RECT) };
            // SAFETY: skip SetWindowPos on maximized/iconic windows or during
            // explicit placement restoration so Windows keeps the exact target
            // bounds and native maximized/iconic state across DPI switches.
            let should_apply = !current().applying_mode.get()
                && unsafe { !IsZoomed(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
            if should_apply {
                let target = if let Ok(monitor) =
                    // SAFETY: read-only nearest monitor lookup for suggested bounds.
                    monitor_details(unsafe {
                        MonitorFromRect(&suggested, MONITOR_DEFAULTTONEAREST)
                    }) {
                    let work = monitor.rcWork;
                    clamp_rect_to_work(
                        [
                            suggested.left,
                            suggested.top,
                            suggested.right,
                            suggested.bottom,
                        ],
                        [work.left, work.top, work.right, work.bottom],
                    )
                    .unwrap_or([
                        suggested.left,
                        suggested.top,
                        suggested.right,
                        suggested.bottom,
                    ])
                } else {
                    [
                        suggested.left,
                        suggested.top,
                        suggested.right,
                        suggested.bottom,
                    ]
                };
                let previous = current().exact_video_resize.replace(true);
                // SAFETY: resize only this owned top-level window to the target bounds.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        target[0],
                        target[1],
                        target[2] - target[0],
                        target[3] - target[1],
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                current().exact_video_resize.set(previous);
            }
            if current().mapped_only.get() {
                if let Some(mut view) = current().mapped_view.get() {
                    view.dpi = u32::from(wparam.0 as u16).max(1);
                    current().mapped_view.set(Some(view));
                }
                layout::changed();
                layout_picture(hwnd);
                viewport_changed(hwnd);
            } else {
                ui::update_font(hwnd);
                ui::layout(hwnd);
            }
        }
        WM_COMMAND if !current().mapped_only.get() => {
            ui::command(wparam);
            return LRESULT(0);
        }
        WM_CLOSE => {
            enqueue(Event::Close);
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: unhandled parent messages retain their original native arguments.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn native_hit(hit: WindowHit) -> Option<u32> {
    use WindowHit::*;
    Some(match hit {
        Caption => HTCAPTION,
        Left => HTLEFT,
        Right => HTRIGHT,
        Top => HTTOP,
        Bottom => HTBOTTOM,
        TopLeft => HTTOPLEFT,
        TopRight => HTTOPRIGHT,
        BottomLeft => HTBOTTOMLEFT,
        BottomRight => HTBOTTOMRIGHT,
        Client | Other => return None,
    })
}

fn monitor_info(hwnd: HWND) -> Result<MONITORINFO> {
    // SAFETY: read the monitor for the caller's live HWND on the PMv2 thread.
    monitor_details(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

fn monitor_details(monitor: HMONITOR) -> Result<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: monitor lookup and correctly sized output are read-only, on a PMv2 thread.
    unsafe {
        ensure!(
            GetMonitorInfoW(monitor, &mut info).as_bool(),
            "cannot query monitor work area"
        );
    }
    Ok(info)
}

fn work_area(hwnd: HWND) -> Result<RECT> {
    Ok(monitor_info(hwnd)?.rcWork)
}

fn clamp_rect_to_work(rect: [i32; 4], work: [i32; 4]) -> Option<[i32; 4]> {
    let [l, t, r, b] = rect;
    let [wl, wt, wr, wb] = work;
    let w = r.checked_sub(l)?;
    let h = b.checked_sub(t)?;
    let ww = wr.checked_sub(wl)?;
    let wh = wb.checked_sub(wt)?;
    if w <= 0 || h <= 0 || ww <= 0 || wh <= 0 {
        return None;
    }
    // Preserve normal snapped windows with invisible DWM border overhang.
    let overhang = 24;
    let offscreen = r <= wl + 48 || l >= wr - 48 || b <= wt + 48 || t >= wb - 48;
    let titlebar_unreachable = t < wt - overhang || t > wb - 48;
    let oversized = w > ww + overhang * 2 || h > wh + overhang * 2;
    if !offscreen && !titlebar_unreachable && !oversized {
        return None;
    }
    let new_w = w.min(ww);
    let new_h = h.min(wh);
    let new_l = l.clamp(wl, wr - new_w);
    let new_t = t.clamp(wt, wb - new_h);
    Some([new_l, new_t, new_l + new_w, new_t + new_h])
}

/// Maximizes a still-hidden top-level viewer HWND onto `work` while preserving
/// its normal bounds in `WINDOWPLACEMENT::rcNormalPosition` and overhanging
/// all four edges by the DPI-scaled frame thickness so `WM_NCCALCSIZE` lands
/// the client rectangle cleanly on `work` with zero top/side gap.
///
/// SAFETY: `hwnd` must be a live, hidden top-level viewer HWND owned by the
/// current GUI thread and entered in its `NativeState` scope.
unsafe fn maximize_hidden_in_place(hwnd: HWND, work: RECT, dpi: u32) -> Result<()> {
    let mut border = RECT::default();
    frame::outer_rect(hwnd, &mut border, dpi)?;
    // When hidden, DWMWA_EXTENDED_FRAME_BOUNDS is not yet valid; the sizing-
    // frame border width `(-border.left)` matches what DefWindowProc's
    // WM_NCCALCSIZE trims from each edge when WS_MAXIMIZE is set.
    let inset = (-border.left).max(0);
    // SAFETY: caller guarantees `hwnd` is this thread's live hidden viewer HWND.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        SetWindowLongW(hwnd, GWL_STYLE, (style | WS_MAXIMIZE.0) as i32);
        let mx = work.left - inset;
        let my = work.top - inset;
        let mw = (work.right - work.left + inset * 2).max(1);
        let mh = (work.bottom - work.top + inset * 2).max(1);
        SetWindowPos(
            hwnd,
            None,
            mx,
            my,
            mw,
            mh,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )?;
    }
    Ok(())
}

fn outer_for_client(
    hwnd: HWND,
    work: RECT,
    dpi: u32,
    extent: [u32; 2],
    preserve_within_work: bool,
) -> Result<[i32; 2]> {
    let mut frame = RECT::default();
    frame::outer_rect(hwnd, &mut frame, dpi)?;
    let inv = frame::invisible_insets(hwnd, &frame);
    let visible_w = if preserve_within_work {
        0
    } else {
        (frame.right - frame.left - inv[0] - inv[2]).max(0)
    };
    let visible_h = if preserve_within_work {
        if frame::hidden_caption() {
            0
        } else {
            (-frame.top - inv[1]).max(0)
        }
    } else {
        (frame.bottom - frame.top - inv[1] - inv[3]).max(0)
    };
    let usable = [
        (work.right - work.left - visible_w).max(1) as u32,
        (work.bottom - work.top - visible_h).max(1) as u32,
    ];
    let fitted = if extent[0] > usable[0] || extent[1] > usable[1] {
        viewport::fit(extent, usable)
    } else {
        extent
    };
    Ok([
        fitted[0] as i32 + frame.right - frame.left,
        fitted[1] as i32 + frame.bottom - frame.top,
    ])
}

#[path = "source_drag.rs"]
mod source_drag;
pub(crate) use source_drag::SourceDrag;

pub struct Viewer {
    hwnd: HWND,
    surface: HWND,
    state: Rc<NativeState>,
    source_frame: Cell<Option<(anyremote_session::WindowFrame, [u32; 2])>>,
    last_title: RefCell<String>,
    _classes: state::Classes,
    _dpi: Rc<state::Dpi>,
}

impl Viewer {
    pub fn new(no_activate: bool, mapped_only: bool) -> Result<Self> {
        Self::create(no_activate, mapped_only, None, OverlayKind::None)
    }

    fn create(
        no_activate: bool,
        mapped_only: bool,
        position: Option<crate::desktop_resume::WindowPosition>,
        overlay: OverlayKind,
    ) -> Result<Self> {
        let dpi = state::Dpi::acquire()?;
        let state = NativeState::new(mapped_only);
        let transient_popup = matches!(overlay, OverlayKind::TransientPopup);
        let floating_overlay = matches!(overlay, OverlayKind::FloatingOverlay { .. });
        let floating_frameless = matches!(
            overlay,
            OverlayKind::FloatingOverlay {
                frameless: true,
                ..
            }
        );
        let no_activate_overlay = matches!(
            overlay,
            OverlayKind::FloatingOverlay {
                no_activate: true,
                ..
            }
        );
        let frameless_overlay = transient_popup || floating_frameless;
        state.transient_popup.set(transient_popup);
        state.floating_overlay.set(floating_overlay);
        state.floating_frameless.set(floating_frameless);
        state.alpha_composed.set(frameless_overlay);
        state.no_activate_overlay.set(no_activate_overlay);
        let _scope = state.enter();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("AnyRemoteDebugViewer"),
            // SAFETY: system arrow resource lives for the process lifetime.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            hbrBackground: if mapped_only {
                // SAFETY: the system owns the stock letterbox brush.
                unsafe { HBRUSH(GetStockObject(BLACK_BRUSH).0) }
            } else {
                HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _)
            },
            ..Default::default()
        };
        let surface_class = WNDCLASSW {
            lpfnWndProc: Some(surface_proc),
            lpszClassName: w!("AnyRemoteDebugVideoSurface"),
            hCursor: class.hCursor,
            // SAFETY: stock brush lifetime is managed by Windows.
            hbrBackground: unsafe { HBRUSH(GetStockObject(BLACK_BRUSH).0) },
            ..Default::default()
        };
        let classes = state::Classes::acquire(&class, &surface_class)?;
        let [left, top, width, height] = if frameless_overlay {
            [0, 0, 1, 1]
        } else {
            position.map_or([CW_USEDEFAULT, CW_USEDEFAULT, 1280, 820], |p| {
                let [left, top, right, bottom] = p.bounds;
                [left, top, right - left, bottom - top]
            })
        };
        let mut style = if frameless_overlay {
            WS_POPUP | WS_CLIPCHILDREN
        } else {
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN
        };
        if !frameless_overlay {
            if let Some(saved) = position.and_then(|p| p.frame) {
                state.frame.set(Some(saved));
                style = frame::style_for(style, saved);
            } else if position.is_some() {
                // Created at saved outer bounds before the source's real
                // WindowFrame arrived; preserve the outer rect when the first
                // custom-frame hint drops the temporary system caption bar.
                state.preserve_outer_on_first_frame.set(true);
            }
            if position.is_some_and(|p| p.maximized) {
                style |= WS_MAXIMIZE;
            }
        }
        let mut ex_style = if no_activate {
            WS_EX_NOACTIVATE
        } else {
            WINDOW_EX_STYLE::default()
        };
        if frameless_overlay {
            ex_style |= WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        } else if floating_overlay {
            ex_style |= WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        }

        // SAFETY: create one owned window; no raw user data or callbacks escape the thread.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                class.lpszClassName,
                w!("AnyRemote protocol debug viewer"),
                style,
                left,
                top,
                width,
                height,
                None,
                None,
                None,
                None,
            )?
        };
        let mut viewer = Self {
            hwnd,
            surface: HWND::default(),
            state,
            source_frame: Cell::new(None),
            last_title: RefCell::new("AnyRemote protocol debug viewer".into()),
            _classes: classes,
            _dpi: dpi,
        };
        if position.is_none() && !frameless_overlay {
            let work = if mapped_only {
                let mut cursor = POINT::default();
                // SAFETY: read-only monitor lookup under cursor so brand-new mapped
                // windows open on the user's active monitor instead of CW_USEDEFAULT's primary.
                let monitor = unsafe {
                    if GetCursorPos(&mut cursor).is_ok() {
                        MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
                    } else {
                        MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
                    }
                };
                monitor_details(monitor)
                    .map(|info| info.rcWork)
                    .or_else(|_| work_area(hwnd))?
            } else {
                work_area(hwnd)?
            };
            if mapped_only {
                // SAFETY: place the hidden owned window on the target monitor first
                // so GetDpiForWindow reads that monitor's DPI before sizing.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        work.left,
                        work.top,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            // SAFETY: the native window now has its actual monitor DPI, before being shown.
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let width = ((1100 * u64::from(dpi) / 96) as i32).min(work.right - work.left);
            let height = ((760 * u64::from(dpi) / 96) as i32).min(work.bottom - work.top);
            // SAFETY: size/center only the new owned window, fitting the current work area.
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    work.left + (work.right - work.left - width) / 2,
                    work.top + (work.bottom - work.top - height) / 2,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
        } else if let Some(saved_pos) = position
            && !frameless_overlay
            && saved_pos.maximized
        {
            viewer.state.window_mode.set(Some(WindowMode::Maximized));
        }
        // SAFETY: this video child belongs to our top-level window and owning thread.
        viewer.surface = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                surface_class.lpszClassName,
                w!("Remote video — click to control"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                0,
                0,
                1,
                1,
                Some(hwnd),
                None,
                None,
                None,
            )?
        };
        viewer.state.primary.set(viewer.surface);
        if mapped_only {
            if !frameless_overlay {
                // SAFETY: this newly-created mapped window owns its system menu.
                unsafe {
                    let menu = GetSystemMenu(hwnd, false);
                    if !menu.is_invalid() {
                        let label = if crate::ui_locale().is_zh() {
                            w!("取消映射")
                        } else {
                            w!("Unmap")
                        };
                        AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
                        AppendMenuW(menu, MF_STRING, UNMAP_COMMAND, label)?;
                    }
                }
            }
            // A parked or newly created mapping has no remote text lease yet.
            crate::native_ime::sync(viewer.surface, None, None, None);
            // SAFETY: the hidden video child and its parent are on this thread.
            unsafe {
                SendMessageW(hwnd, WM_SIZE, None, None);
            }
            return Ok(viewer);
        }
        ui::create(hwnd, viewer.surface)?;
        ui::layout(hwnd);
        // SAFETY: explicit show prevents inherited hidden startup state from suppressing the viewer.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(viewer)
    }

    pub(crate) fn id(&self) -> u64 {
        self.state.id
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn in_modal_loop(&self) -> bool {
        self.state.modal_depth.get() != 0
    }

    pub fn in_remote_resize(&self) -> bool {
        self.state.remote_resize.get().is_some()
    }

    pub fn has_resize_anchor(&self) -> bool {
        self.state.resize_anchor.get().is_some()
    }

    pub fn clear_resize_anchor(&self) {
        if self.state.remote_resize.get().is_none() {
            self.state.resize_anchor.set(None);
        }
    }

    pub fn remote_resize_target(&self, attachment: u64) -> Option<LocalViewport> {
        let _scope = self.state.enter();
        resize::target_viewport(attachment)
    }

    pub fn in_live_resize(&self) -> bool {
        self.in_modal_loop() || self.in_remote_resize()
    }

    pub fn has_hidden_caption(&self) -> bool {
        self.state
            .frame
            .get()
            .is_some_and(|frame| !frame.system_caption)
    }

    pub fn open_system_menu(&self, screen: Option<[i32; 2]>) {
        // SAFETY: posts our private message to this thread's live owned root HWND.
        unsafe {
            match screen {
                Some([x, y]) => {
                    if let (Ok(px), Ok(py)) = (i16::try_from(x), i16::try_from(y)) {
                        let packed = u32::from(px as u16) | (u32::from(py as u16) << 16);
                        let _ = PostMessageW(
                            Some(self.hwnd),
                            OPEN_SYSTEM_MENU,
                            WPARAM(1),
                            LPARAM(packed as i32 as isize),
                        );
                    }
                }
                None => {
                    let _ = PostMessageW(Some(self.hwnd), OPEN_SYSTEM_MENU, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    pub fn sync_remote_driven_frame(&self, header: &VideoHeader, crop: Crop) {
        let _scope = self.state.enter();
        if (self.state.transient_popup.get() || self.state.floating_frameless.get())
            && !crop.size.contains(&0)
        {
            if let Ok(live) = client_extent(self.hwnd)
                && live != crop.size
            {
                // Keep frameless DirectComposition transient popups and overlays
                // sized 1:1 to arriving remote pixels so neither shadow margins
                // nor dynamic cards get clipped or padded.
                // SAFETY: updates only this GUI thread's owned popup/overlay HWND.
                unsafe {
                    let mut rect = RECT::default();
                    if GetWindowRect(self.hwnd, &mut rect).is_ok() {
                        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
                        let mut info = MONITORINFO {
                            cbSize: size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        let bounds = if GetMonitorInfoW(monitor, &mut info).as_bool() {
                            [
                                info.rcMonitor.left,
                                info.rcMonitor.top,
                                info.rcMonitor.right,
                                info.rcMonitor.bottom,
                            ]
                        } else {
                            [rect.left, rect.top, rect.right, rect.bottom]
                        };
                        let w = i32::try_from(crop.size[0]).unwrap_or(1).max(1);
                        let h = i32::try_from(crop.size[1]).unwrap_or(1).max(1);
                        let x = rect.left.clamp(bounds[0], (bounds[2] - w).max(bounds[0]));
                        let y = rect.top.clamp(bounds[1], (bounds[3] - h).max(bounds[1]));
                        let previous = self.state.exact_video_resize.replace(true);
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            x,
                            y,
                            w,
                            h,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                        self.state.exact_video_resize.set(previous);
                        let _ = MoveWindow(self.surface, 0, 0, w, h, false);
                    }
                }
            }
            return;
        }
        if self.state.mapped_only.get()
            && !self.state.desktop.get().is_fullscreen()
            && !self.state.is_app_fullscreen()
            && header.mapping.window().is_some()
        {
            resize::sync_container_to_frame(self.hwnd, self.surface, header.attachment, crop.size);
        }
    }

    pub fn set_remote_cursor(&self, shape: &anyremote_session::CursorShape) {
        let _scope = self.state.enter();
        let next = cursor::from_shape(shape);
        // Replace old cursor only after applying the new one if currently hovered
        // so Windows never sees a destroyed HCURSOR.
        let old = self.state.remote_cursor.replace(next);
        cursor::apply_if_hovered(self.surface);
        drop(old);
    }

    pub fn reset_remote_cursor(&self) {
        let _scope = self.state.enter();
        let old = self
            .state
            .remote_cursor
            .replace(cursor::RemoteCursor::Default);
        drop(old);
    }

    pub fn source_crop(&self, header: &VideoHeader) -> Crop {
        Crop::for_frame(header, self.state.mapped_only.get())
    }

    pub fn ime_placement(
        &self,
        header: &VideoHeader,
        image: crate::ime::ImePlacement,
    ) -> Option<crate::ime::ImePlacement> {
        let _scope = self.state.enter();
        let root = self.source_crop(header);
        let extent = self.size().ok()?;
        let project = |rect| {
            root.local_rect(rect, extent)
                .or_else(|| popup::caret(rect, root, extent))
        };
        Some(crate::ime::ImePlacement {
            caret: project(image.caret)?,
            document: project(image.document)?,
        })
    }

    pub fn popup_window(&self, header: &VideoHeader, crop: Crop) -> Result<Option<(HWND, Popup)>> {
        let _scope = self.state.enter();
        let Some(layer) = self
            .state
            .mapped_only
            .get()
            .then(|| Popup::for_frame(header, crop))
            .flatten()
        else {
            return Ok(None);
        };
        Ok(Some((popup::window(self.hwnd)?, layer)))
    }

    pub fn set_picture(
        &self,
        header: &VideoHeader,
        crop: Crop,
        popup: Option<Popup>,
    ) -> Result<()> {
        let _scope = self.state.enter();
        let old_size = {
            let mut current = self.state.presented.borrow_mut();
            let old_size = current.as_ref().map(|p| p.crop.size);
            if let Some(p) = current.as_mut()
                && (p.attachment, p.mapping) == (header.attachment, header.mapping_id)
            {
                p.crop = crop;
            } else {
                if current.as_ref().is_none_or(|p| {
                    p.attachment != header.attachment
                        || p.crop != crop
                        || p.scene.window().is_some() != header.mapping.window().is_some()
                }) {
                    layout::changed();
                }
                *current = Some(Picture {
                    attachment: header.attachment,
                    mapping: header.mapping_id,
                    size: header.size,
                    scene: header.mapping.clone(),
                    crop,
                });
            }
            old_size
        };
        if self.state.mapped_only.get() {
            if old_size != Some(crop.size) {
                layout_picture(self.hwnd);
            } else if old_size.is_none() {
                thumbnail::invalidate_if_iconic(self.hwnd);
            }
        }
        popup::update(self.hwnd, self.surface, crop, popup)
    }

    pub(crate) fn is_transient_popup(&self) -> bool {
        self.state.transient_popup.get()
    }

    pub(crate) fn is_alpha_composed(&self) -> bool {
        self.state.alpha_composed.get()
    }

    pub(crate) fn is_floating_overlay(&self) -> bool {
        self.state.floating_overlay.get()
    }

    pub(crate) fn is_no_activate_overlay(&self) -> bool {
        self.state.no_activate_overlay.get()
    }

    pub(crate) fn is_desktop_fullscreen(&self) -> bool {
        self.state.desktop.get().is_fullscreen()
    }

    pub(crate) fn work_area_rect(&self) -> Option<[i32; 4]> {
        let work = work_area(self.hwnd).ok()?;
        Some([work.left, work.top, work.right, work.bottom])
    }

    pub(crate) fn window_dpi(&self) -> u32 {
        // SAFETY: read-only DPI query on this thread's own PMv2 root HWND.
        unsafe { GetDpiForWindow(self.hwnd) }.max(96)
    }

    pub fn configure_mapping(&self, attachment: u64, window: &WindowInfo) -> Result<()> {
        self.configure_mapping_at(attachment, window, None)
    }

    pub(crate) fn configure_mapping_at(
        &self,
        attachment: u64,
        window: &WindowInfo,
        origin: Option<[i32; 2]>,
    ) -> Result<()> {
        self.leave_desktop_for_app()?;
        if window.transient_popup {
            return self.configure_transient_popup(attachment, window);
        }
        if window.floating_overlay {
            return self.configure_floating_overlay(attachment, window, origin);
        }
        if let Some([x, y]) = origin {
            // Select the destination monitor before measuring its DPI and decorations.
            // SAFETY: this newly created hidden viewer belongs to the current thread.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
            }
        }
        self.sync_source_frame(window)?;
        // SAFETY: top-level HWND belongs to this viewer thread and is PMv2.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(1);
        let extent = viewport::local_client_extent(window, dpi);
        self.configure_extent(
            extent,
            dpi,
            Some(MappedView {
                attachment,
                dpi,
                last_viewport: None,
            }),
            origin,
            window.mode == Some(WindowMode::Maximized) && !window.fullscreen,
        )?;
        if window.fullscreen {
            self.sync_app_fullscreen(window)?;
        }
        Ok(())
    }

    fn configure_floating_overlay(
        &self,
        attachment: u64,
        window: &WindowInfo,
        origin: Option<[i32; 2]>,
    ) -> Result<()> {
        let _scope = self.state.enter();
        popup::clear();
        let frameless = window
            .frame
            .is_none_or(|frame| !frame.system_caption && !frame.can_resize);
        self.state.floating_overlay.set(true);
        self.state.floating_frameless.set(frameless);
        self.state.no_activate_overlay.set(window.no_activate);
        self.state.frame.set(window.frame);
        // SAFETY: updates styles and bounds of this thread's own hidden overlay HWND.
        unsafe {
            if frameless {
                let style = (WS_POPUP | WS_CLIPCHILDREN).0 as i32;
                SetWindowLongW(self.hwnd, GWL_STYLE, style);
            }
            let cur_ex = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
            let next_ex = (cur_ex & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0;
            SetWindowLongW(self.hwnd, GWL_EXSTYLE, next_ex as i32);
            let monitor = match origin {
                Some([x, y]) => MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST),
                None => MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
            };
            let info = monitor_details(monitor)?;
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                .is_ok()
                && dpi_x >= 96
            {
                dpi_x
            } else {
                GetDpiForWindow(self.hwnd).max(96)
            };
            let extent = viewport::local_client_extent(window, dpi);
            let work = info.rcWork;
            let (w, h, x, y) = if frameless {
                let mw = (info.rcMonitor.right - info.rcMonitor.left).max(1);
                let mh = (info.rcMonitor.bottom - info.rcMonitor.top).max(1);
                let w = i32::try_from(extent[0]).unwrap_or(mw).clamp(1, mw);
                let h = i32::try_from(extent[1]).unwrap_or(mh).clamp(1, mh);
                let [ox, oy] = origin.unwrap_or([
                    work.left + (work.right - work.left - w) / 2,
                    work.top + (work.bottom - work.top - h) / 2,
                ]);
                let x = ox.clamp(
                    info.rcMonitor.left,
                    (info.rcMonitor.right - w).max(info.rcMonitor.left),
                );
                let y = oy.clamp(
                    info.rcMonitor.top,
                    (info.rcMonitor.bottom - h).max(info.rcMonitor.top),
                );
                (w, h, x, y)
            } else {
                let [w, h] = outer_for_client(self.hwnd, work, dpi, extent, false)?;
                let mut frame_rect = RECT::default();
                frame::outer_rect(self.hwnd, &mut frame_rect, dpi)?;
                let [x, y] = if let Some([ox, oy]) = origin {
                    [
                        ox.saturating_add(frame_rect.left)
                            .clamp(work.left, (work.right - w).max(work.left)),
                        oy.saturating_add(frame_rect.top)
                            .clamp(work.top, (work.bottom - h).max(work.top)),
                    ]
                } else {
                    [
                        work.left + (work.right - work.left - w) / 2,
                        work.top + (work.bottom - work.top - h) / 2,
                    ]
                };
                (w, h, x, y)
            };
            self.state.mapped_view.set(Some(MappedView {
                attachment,
                dpi,
                last_viewport: None,
            }));
            self.state.last_frame_click.set(None);
            self.state.remote_resize.set(None);
            self.state.resize_anchor.set(None);
            self.state.presented.take();
            self.state.exact_video_resize.set(true);
            let res = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
            self.state.exact_video_resize.set(false);
            res?;
        }
        viewport_changed(self.hwnd);
        Ok(())
    }

    fn configure_transient_popup(&self, attachment: u64, window: &WindowInfo) -> Result<()> {
        let _scope = self.state.enter();
        popup::clear();
        self.state.transient_popup.set(true);
        self.state.frame.set(window.frame);
        let anchor = take_tray_popup_anchor().unwrap_or_else(|| {
            let mut pt = POINT::default();
            // SAFETY: read-only cursor position query fallback on local desktop.
            if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                [pt.x, pt.y]
            } else {
                [0, 0]
            }
        });
        // SAFETY: updates styles and bounds of this thread's own hidden popup HWND.
        unsafe {
            let style = (WS_POPUP | WS_CLIPCHILDREN).0 as i32;
            SetWindowLongW(self.hwnd, GWL_STYLE, style);
            let cur_ex = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
            let next_ex = (cur_ex & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0;
            SetWindowLongW(self.hwnd, GWL_EXSTYLE, next_ex as i32);
            let monitor = MonitorFromPoint(
                POINT {
                    x: anchor[0],
                    y: anchor[1],
                },
                MONITOR_DEFAULTTONEAREST,
            );
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(monitor, &mut info).as_bool(),
                "cannot query monitor bounds for tray popup"
            );
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                .is_ok()
                && dpi_x >= 96
            {
                dpi_x
            } else {
                GetDpiForWindow(self.hwnd).max(96)
            };
            let extent = viewport::local_client_extent(window, dpi);
            let [x, y, w, h] = compute_transient_popup_rect(
                anchor,
                extent,
                [
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right,
                    info.rcMonitor.bottom,
                ],
            );
            self.state.mapped_view.set(Some(MappedView {
                attachment,
                dpi,
                last_viewport: None,
            }));
            self.state.last_frame_click.set(None);
            self.state.remote_resize.set(None);
            self.state.resize_anchor.set(None);
            self.state.presented.take();
            self.state.exact_video_resize.set(true);
            let res = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
            self.state.exact_video_resize.set(false);
            res?;
        }
        viewport_changed(self.hwnd);
        Ok(())
    }

    pub fn configure_desktop(&self, display: &DisplayInfo) -> Result<()> {
        let _scope = self.state.enter();
        // Full Desktop mode uses the remote desktop's own native IMEs; detach
        // local IMM immediately so no local IME intercepts keys as VK_PROCESSKEY.
        crate::native_ime::sync_with_policy(self.surface, None, None, None, false);
        self.source_frame.set(None);
        if self.state.desktop.get().is_fullscreen() {
            self.clear_surface();
            return fullscreen::refit(self.hwnd, false);
        }
        self.update_frame(Some(frame::STANDARD))?;
        // SAFETY: this PMv2 top-level HWND belongs to the viewer thread.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(1);
        let [left, top, right, bottom] = display.bounds;
        let size = [right.abs_diff(left), bottom.abs_diff(top)];
        self.configure_extent(
            viewport::scale(size, dpi, display.dpi),
            dpi,
            None,
            None,
            false,
        )?;
        self.state.desktop.set(fullscreen::DesktopMode::Windowed);
        Ok(())
    }

    fn configure_extent(
        &self,
        extent: [u32; 2],
        dpi: u32,
        mapping: Option<MappedView>,
        origin: Option<[i32; 2]>,
        maximize_hidden: bool,
    ) -> Result<()> {
        let _scope = self.state.enter();
        popup::clear();
        let work = work_area(self.hwnd)?;
        let [w, h] = outer_for_client(self.hwnd, work, dpi, extent, false)?;
        let [x, y] = if let Some([x, y]) = origin {
            let mut frame = RECT::default();
            frame::outer_rect(self.hwnd, &mut frame, dpi)?;
            [
                x.saturating_add(frame.left)
                    .clamp(work.left, (work.right - w).max(work.left)),
                y.saturating_add(frame.top)
                    .clamp(work.top, (work.bottom - h).max(work.top)),
            ]
        } else {
            [
                work.left + (work.right - work.left - w) / 2,
                work.top + (work.bottom - work.top - h) / 2,
            ]
        };
        self.state.preserve_outer_on_first_frame.set(false);
        self.state.mapped_view.set(mapping);
        self.state.last_frame_click.set(None);
        self.state.remote_resize.set(None);
        self.state.resize_anchor.set(None);
        self.state.presented.take();
        self.state.exact_video_resize.set(true);
        let prev_applying = self.state.applying_mode.replace(true);
        let result = (|| -> Result<()> {
            // SAFETY: position only the new mapping within its chosen monitor's work area.
            unsafe {
                SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
                // Pre-apply WS_MAXIMIZE while the window is still hidden so the
                // initial viewport negotiates the exact maximized size and DWM
                // plays a single open transition instead of nesting a Normal
                // open zoom into a subsequent SW_SHOWMAXIMIZED zoom.
                if maximize_hidden
                    && !IsWindowVisible(self.hwnd).as_bool()
                    && !IsZoomed(self.hwnd).as_bool()
                {
                    maximize_hidden_in_place(self.hwnd, work, dpi)?;
                    self.state.window_mode.set(Some(WindowMode::Maximized));
                }
            }
            Ok(())
        })();
        self.state.applying_mode.set(prev_applying);
        self.state.exact_video_resize.set(false);
        if result.is_ok() && mapping.is_some() {
            viewport_changed(self.hwnd);
        }
        result
    }

    /// Sample the live HWND on reselect. Windows can move or scale it while
    /// another mapped window owns the session input.
    pub fn local_viewport(&self, attachment: u64) -> Option<LocalViewport> {
        self.state
            .mapped_view
            .get()
            .filter(|v| v.attachment == attachment)?;
        // SAFETY: the current viewer owns this PMv2 window on its GUI thread.
        let dpi = unsafe {
            if IsIconic(self.hwnd).as_bool() {
                return None;
            }
            GetDpiForWindow(self.hwnd)
        };
        let size = client_extent(self.hwnd).ok()?;
        (dpi != 0 && !size.contains(&0)).then_some(LocalViewport { size, dpi })
    }

    /// Reopening a failed mapping retries its current viewport at the same
    /// screen location. Ordinary refocus leaves the source untouched.
    pub fn retry_viewport(&self, attachment: u64) {
        let _scope = self.state.enter();
        if let Some(mut view) = self
            .state
            .mapped_view
            .get()
            .filter(|v| v.attachment == attachment)
        {
            if let Some(target) = resize::target_viewport(attachment) {
                view.last_viewport = Some(target);
                self.state.mapped_view.set(Some(view));
                enqueue(Event::Viewport {
                    attachment,
                    current: target,
                });
            } else {
                view.last_viewport = None;
                self.state.mapped_view.set(Some(view));
                viewport_changed(self.hwnd);
            }
        }
    }

    /// A remote APP may round or constrain its client extent. Adopt the
    /// actual physical size only for the still-current local viewport.
    pub fn accept_native_size(
        &self,
        attachment: u64,
        requested: LocalViewport,
        actual: [u32; 2],
    ) -> Result<()> {
        let _scope = self.state.enter();
        let Some(view) = self
            .state
            .mapped_view
            .get()
            .filter(|v| v.attachment == attachment && v.last_viewport == Some(requested))
        else {
            return Ok(());
        };
        self.resize_native_client(view, requested.size, actual)
    }

    fn resize_native_client(
        &self,
        mut view: MappedView,
        current: [u32; 2],
        actual: [u32; 2],
    ) -> Result<()> {
        let _scope = self.state.enter();
        if actual == current
            || actual.contains(&0)
            || self.state.is_app_fullscreen()
            || self.state.modal_depth.get() != 0
            || self.state.remote_resize.get().is_some()
        {
            return Ok(());
        }
        // SAFETY: the current monitor and native frame belong to our own HWND.
        unsafe {
            // Never programmatically resize the local HWND while a Windows key
            // is physically held: calling SetWindowPos right after a Win+Arrow
            // snap breaks continuous Win+Arrow cycling in Windows Snap and
            // PowerToys FancyZones.
            if IsZoomed(self.hwnd).as_bool()
                || IsIconic(self.hwnd).as_bool()
                || GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0
                || GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0
            {
                return Ok(());
            }
            let work = work_area(self.hwnd)?;
            let [w, h] = outer_for_client(self.hwnd, work, view.dpi, actual, true)?;
            let previous = self.state.exact_video_resize.replace(true);
            let result = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            self.state.exact_video_resize.set(previous);
            result?;
            view.last_viewport = Some(LocalViewport {
                dpi: view.dpi,
                size: client_extent(self.hwnd)?,
            });
            self.state.mapped_view.set(Some(view));
        }
        Ok(())
    }

    pub fn title(&self, value: &str) -> Result<()> {
        if self.last_title.borrow().as_str() == value {
            return Ok(());
        }
        let text: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        // SAFETY: SetWindowText copies this string during the synchronous call.
        unsafe {
            SetWindowTextW(self.hwnd, windows::core::PCWSTR(text.as_ptr()))?;
        }
        self.last_title.replace(value.to_owned());
        Ok(())
    }

    pub(crate) fn position(&self) -> Option<crate::desktop_resume::WindowPosition> {
        if let Some(saved) = self.state.app_fullscreen.get() {
            // SAFETY: read-only iconic query on this GUI thread's live HWND.
            let minimized = unsafe { IsIconic(self.hwnd).as_bool() };
            return Some(crate::desktop_resume::WindowPosition {
                frame: self.state.frame.get(),
                bounds: [
                    saved.saved_rect.left,
                    saved.saved_rect.top,
                    saved.saved_rect.right,
                    saved.saved_rect.bottom,
                ],
                maximized: saved.was_maximized,
                minimized,
            });
        }
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: read-only placement and geometry queries on this GUI thread's live HWND.
        unsafe {
            GetWindowPlacement(self.hwnd, &mut placement).ok()?;
            let maximized = placement.showCmd == SW_SHOWMAXIMIZED.0 as u32
                || placement.flags.contains(WPF_RESTORETOMAXIMIZED);
            let minimized = placement.showCmd == SW_SHOWMINIMIZED.0 as u32;
            let bounds = if !maximized && !minimized {
                // For normal and snapped windows (Windows Snap / FancyZones),
                // GetWindowRect reflects the true live screen bounds rather
                // than GetWindowPlacement's stale pre-snap floating rect.
                let mut live = RECT::default();
                GetWindowRect(self.hwnd, &mut live).ok()?;
                [live.left, live.top, live.right, live.bottom]
            } else {
                let rect = placement.rcNormalPosition;
                let monitor = monitor_info(self.hwnd).ok()?;
                let dx = monitor.rcWork.left - monitor.rcMonitor.left;
                let dy = monitor.rcWork.top - monitor.rcMonitor.top;
                [
                    rect.left + dx,
                    rect.top + dy,
                    rect.right + dx,
                    rect.bottom + dy,
                ]
            };
            Some(crate::desktop_resume::WindowPosition {
                frame: self.state.frame.get(),
                bounds,
                maximized,
                minimized,
            })
        }
    }

    /// Applies a remembered per-topology placement (bounds + maximized state)
    /// to a live mapped window after a display topology switch without stealing
    /// local foreground focus. Returns `Some((old_mode, new_mode))` when the
    /// window's visible Normal/Maximized state changed.
    pub(crate) fn apply_saved_placement(
        &self,
        bounds: [i32; 4],
        maximized: bool,
    ) -> Result<Option<(WindowMode, WindowMode)>> {
        let _scope = self.state.enter();
        if self.state.is_app_fullscreen()
            || self.state.desktop.get().is_fullscreen()
            || self.state.floating_overlay.get()
            || self.state.transient_popup.get()
            || self.state.modal_depth.get() != 0
        {
            return Ok(None);
        }
        let Some(clamped) = mode::restore_position(crate::desktop_resume::WindowPosition {
            frame: self.state.frame.get(),
            bounds,
            maximized,
            minimized: false,
        }) else {
            return Ok(None);
        };
        let [l, t, r, b] = clamped.bounds;
        // SAFETY: updates only this GUI thread's owned top-level viewer HWND.
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() {
                return Ok(None);
            }
            let target_rect = RECT {
                left: l,
                top: t,
                right: r,
                bottom: b,
            };
            let target_monitor = MonitorFromRect(&target_rect, MONITOR_DEFAULTTONEAREST);
            let target_info = monitor_details(target_monitor)?;
            let dx = target_info.rcWork.left - target_info.rcMonitor.left;
            let dy = target_info.rcWork.top - target_info.rcMonitor.top;
            let workspace_normal = RECT {
                left: l - dx,
                top: t - dy,
                right: r - dx,
                bottom: b - dy,
            };
            let can_maximize =
                (GetWindowLongW(self.hwnd, GWL_STYLE) as u32 & WS_MAXIMIZEBOX.0) != 0;
            let effective_max = maximized && can_maximize;

            if IsIconic(self.hwnd).as_bool() {
                let mut wp = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(self.hwnd, &mut wp).is_ok() {
                    wp.rcNormalPosition = workspace_normal;
                    wp.showCmd = SW_SHOWMINIMIZED.0 as u32;
                    if effective_max {
                        wp.flags |= WPF_RESTORETOMAXIMIZED;
                    } else {
                        wp.flags.0 &= !WPF_RESTORETOMAXIMIZED.0;
                    }
                    let _ = SetWindowPlacement(self.hwnd, &wp);
                }
                return Ok(None);
            }

            let was_zoomed = IsZoomed(self.hwnd).as_bool();
            let old_mode = if was_zoomed {
                WindowMode::Maximized
            } else {
                WindowMode::Normal
            };

            let prev_exact = self.state.exact_video_resize.replace(true);
            let prev_applying = self.state.applying_mode.replace(true);
            let res = (|| -> Result<()> {
                if effective_max {
                    let current_monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                    if was_zoomed && current_monitor != target_monitor {
                        // Restore first so SetWindowPlacement(SW_SHOWMAXIMIZED)
                        // relocates the maximized frame onto `target_monitor`.
                        self.show_without_mode_intent(SW_SHOWNOACTIVATE);
                    }
                    let mut wp = WINDOWPLACEMENT {
                        length: size_of::<WINDOWPLACEMENT>() as u32,
                        ..Default::default()
                    };
                    GetWindowPlacement(self.hwnd, &mut wp)?;
                    wp.rcNormalPosition = workspace_normal;
                    wp.showCmd = SW_SHOWMAXIMIZED.0 as u32;
                    wp.flags.0 &= !WPF_RESTORETOMAXIMIZED.0;
                    SetWindowPlacement(self.hwnd, &wp)?;
                } else {
                    if was_zoomed {
                        self.show_without_mode_intent(SW_SHOWNOACTIVATE);
                    }
                    SetWindowPos(
                        self.hwnd,
                        None,
                        l,
                        t,
                        r - l,
                        b - t,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
                Ok(())
            })();
            let actual_mode = if IsZoomed(self.hwnd).as_bool() {
                WindowMode::Maximized
            } else {
                WindowMode::Normal
            };
            self.state.window_mode.set(Some(actual_mode));
            self.state.applying_mode.set(prev_applying);
            self.state.exact_video_resize.set(prev_exact);
            res?;

            if let Some(mut view) = self.state.mapped_view.get() {
                let live_dpi = GetDpiForWindow(self.hwnd);
                if live_dpi != 0 {
                    view.dpi = live_dpi;
                }
                view.last_viewport = None;
                self.state.mapped_view.set(Some(view));
            }
            layout::changed();
            layout_picture(self.hwnd);
            viewport_changed(self.hwnd);
            Ok((old_mode != actual_mode).then_some((old_mode, actual_mode)))
        }
    }

    #[cfg(test)]
    pub(crate) fn for_mapping(
        saved: Option<crate::desktop_resume::WindowPosition>,
        app: Option<u64>,
    ) -> Result<(Self, bool)> {
        Self::for_mapping_with_overlay(saved, app, OverlayKind::None)
    }

    pub(crate) fn for_mapping_with_overlay(
        saved: Option<crate::desktop_resume::WindowPosition>,
        app: Option<u64>,
        overlay: OverlayKind,
    ) -> Result<(Self, bool)> {
        let saved = if overlay != OverlayKind::None {
            None
        } else {
            saved.and_then(mode::restore_position)
        };
        let viewer = Self::create(false, true, saved, overlay)?;
        if app.is_none() {
            viewer.state.desktop.set(fullscreen::DesktopMode::Windowed);
        }
        if let Some(position) = saved {
            // SAFETY: use the DPI of the newly created HWND on its actual monitor.
            let dpi = unsafe { GetDpiForWindow(viewer.hwnd) }.max(1);
            viewer
                .state
                .mapped_view
                .set(app.map(|attachment| MappedView {
                    attachment,
                    dpi,
                    last_viewport: None,
                }));
            viewer.state.resume_minimized.set(position.minimized);
        }
        Ok((viewer, saved.is_some()))
    }

    pub(crate) fn set_drag_passthrough(&self, enabled: bool) {
        if self.state.drag_passthrough.replace(enabled) != enabled {
            layout::changed();
        }
    }

    /// Turns a retiring drag-origin viewer HWND into an invisible, click-through
    /// capture carrier so local `SetCapture` and `GetFocus` remain alive through
    /// physical `WM_LBUTTONUP` while revealing the surviving sibling window
    /// underneath.
    pub(crate) fn enter_capture_carrier_mode(&self) {
        self.end_feedback();
        self.clear_surface();
        self.set_drag_passthrough(true);
        if self.state.capture_carrier.replace(true) {
            return;
        }
        // SAFETY: updates only this GUI thread's owned top-level viewer HWND.
        // On success SetWindowRgn takes ownership of the GDI region handle.
        unsafe {
            let rgn = CreateRectRgn(0, 0, 0, 0);
            if !rgn.is_invalid() && SetWindowRgn(self.hwnd, Some(rgn), true) == 0 {
                let _ = DeleteObject(rgn.into());
            }
        }
    }

    pub(crate) fn exit_capture_carrier_mode(&self) {
        if self.state.capture_carrier.replace(false) {
            // SAFETY: restores normal region ownership on this GUI thread's HWND.
            unsafe {
                let _ = SetWindowRgn(self.hwnd, None, true);
            }
        }
        self.set_drag_passthrough(false);
    }

    pub(crate) fn reposition_related_client(&self, client: [i32; 4], raise_above: bool) {
        let _scope = self.state.enter();
        // SAFETY: repositions only this thread's own passive viewer HWND without activating it.
        unsafe {
            if IsIconic(self.hwnd).as_bool() || IsZoomed(self.hwnd).as_bool() {
                return;
            }
            let dpi = GetDpiForWindow(self.hwnd).max(1);
            let mut frame = RECT::default();
            if frame::outer_rect(self.hwnd, &mut frame, dpi).is_err() {
                return;
            }
            let outer_x = client[0].saturating_add(frame.left);
            let outer_y = client[1].saturating_add(frame.top);
            let client_w = client[2].saturating_sub(client[0]);
            let client_h = client[3].saturating_sub(client[1]);
            let mut flags = SWP_NOACTIVATE;
            let insert_after = if raise_above {
                Some(HWND_TOP)
            } else {
                flags |= SWP_NOZORDER;
                None
            };
            let (outer_w, outer_h) = if client_w > 0 && client_h > 0 {
                let extra_w = frame.right - frame.left;
                let extra_h = frame.bottom - frame.top;
                (
                    client_w.saturating_add(extra_w),
                    client_h.saturating_add(extra_h),
                )
            } else {
                flags |= SWP_NOSIZE;
                (0, 0)
            };
            let mut cur = RECT::default();
            if !raise_above
                && GetWindowRect(self.hwnd, &mut cur).is_ok()
                && cur.left == outer_x
                && cur.top == outer_y
                && (flags.contains(SWP_NOSIZE)
                    || (cur.right - cur.left == outer_w && cur.bottom - cur.top == outer_h))
            {
                return;
            }
            let previous = self.state.exact_video_resize.replace(true);
            let _ = SetWindowPos(
                self.hwnd,
                insert_after,
                outer_x,
                outer_y,
                outer_w,
                outer_h,
                flags,
            );
            self.state.exact_video_resize.set(previous);
        }
    }

    pub(crate) fn show_above_noactivate(&self, client: Option<[i32; 4]>) {
        if let Some(rect) = client {
            self.reposition_related_client(rect, true);
        }
        // SAFETY: shows and raises only this thread's owned viewer without activating.
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() {
                self.show_without_mode_intent(SW_SHOWNA);
            }
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub(crate) fn show_background_topmost(&self) {
        self.show_without_mode_intent(SW_SHOWNA);
        // SAFETY: raises only this thread's owned floating overlay without stealing focus.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        if self.state.transient_popup.get() {
            transient_dismiss::arm(self.hwnd, self.state.popup.hwnd());
        }
    }

    pub(crate) fn show_background(&self) {
        let command = if self.state.resume_minimized.replace(false) {
            SW_SHOWMINNOACTIVE
        } else {
            SW_SHOWNA
        };
        self.show_without_mode_intent(command);
        if self.state.transient_popup.get() && command != SW_SHOWMINNOACTIVE {
            transient_dismiss::arm(self.hwnd, self.state.popup.hwnd());
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        // SAFETY: the viewer owns this root HWND on the calling thread.
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    pub(crate) fn show_background_if_hidden(&self) {
        // SAFETY: the viewer owns this root HWND on the calling thread.
        if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            self.show_background();
        }
    }

    pub(crate) fn show_background_below_if_hidden(&self, above: HWND) {
        // SAFETY: the viewer owns this root HWND on the calling thread.
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() {
                self.show_background();
                if !above.0.is_null()
                    && above != self.hwnd
                    && IsWindow(Some(above)).as_bool()
                    && IsWindowVisible(above).as_bool()
                    && !IsIconic(self.hwnd).as_bool()
                {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(above),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }

    pub fn show_mapping(&self) {
        // SAFETY: restore/show and request foreground for this process's own
        // window. Any thread-input attachment is strictly limited to another UI
        // thread of this same process (e.g. launcher -> viewer handoff) and is
        // detached immediately after the foreground request.
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let visible = IsWindowVisible(self.hwnd).as_bool();
            let iconic = IsIconic(self.hwnd).as_bool();
            let z_order = if self.state.transient_popup.get() || self.state.floating_overlay.get() {
                HWND_TOPMOST
            } else {
                HWND_TOP
            };
            if iconic {
                self.show_without_mode_intent(SW_RESTORE);
            } else if !visible {
                let show = if IsZoomed(self.hwnd).as_bool() {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOW
                };
                self.show_without_mode_intent(show);
            }
            let _ = SetWindowPos(
                self.hwnd,
                Some(z_order),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = BringWindowToTop(self.hwnd);
            let _ = SetForegroundWindow(self.hwnd);

            if GetForegroundWindow() != self.hwnd {
                let fg = GetForegroundWindow();
                let fg_tid = if !fg.0.is_null() {
                    GetWindowThreadProcessId(fg, None)
                } else {
                    0
                };
                let cur_tid = GetCurrentThreadId();
                // Also bridge across processes (e.g. ShellExperienceHost after a
                // Toast click or Explorer after a tray/taskbar click) so the
                // raised viewer actually receives local keyboard focus instead
                // of sitting visibly on top in an unfocused state. AttachThreadInput
                // returns FALSE cleanly if UIPI blocks cross-integrity attachment.
                if fg_tid != 0 && fg_tid != cur_tid {
                    let attached = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
                    if attached {
                        let _ = SetWindowPos(
                            self.hwnd,
                            Some(z_order),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE,
                        );
                        let _ = BringWindowToTop(self.hwnd);
                        let _ = SetForegroundWindow(self.hwnd);
                        let _ = AttachThreadInput(cur_tid, fg_tid, false);
                    }
                }
            }

            // If Windows foreground lock or UIPI (e.g. after returning from a
            // virtual desktop switch or dismissing a Toast banner over an
            // elevated app) still blocked SetForegroundWindow, briefly lift
            // and drop HWND_TOPMOST so the window always rises to the visible
            // top of the normal Z-order instead of staying buried behind apps.
            if GetForegroundWindow() != self.hwnd && z_order != HWND_TOPMOST {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE,
                );
                let _ = BringWindowToTop(self.hwnd);
                let _ = SetForegroundWindow(self.hwnd);
            }

            if GetForegroundWindow() == self.hwnd {
                let _ = SetFocus(Some(self.surface));
            }
        }
        if self.state.transient_popup.get() {
            transient_dismiss::arm(self.hwnd, self.state.popup.hwnd());
        }
    }

    pub fn hide_mapping(&self) {
        transient_dismiss::disarm(self.hwnd);
        self.end_feedback();
        self.exit_capture_carrier_mode();
        let _ = self.leave_app_fullscreen(None);
        let _scope = self.state.enter();
        popup::clear();
        self.state.left_press.set(None);
        self.state.contact.set(0);
        self.state.frame_gesture.set(None);
        self.state.last_frame_click.set(None);
        self.state.remote_resize.set(None);
        self.state.resize_anchor.set(None);
        self.state.mapped_view.set(None);
        self.state.presented.take();
        // SAFETY: the viewer owns its top-level window on this GUI thread.
        unsafe {
            if self.state.modal_depth.get() != 0 {
                let _ = PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            let capture = GetCapture();
            if capture == self.surface || capture == self.hwnd {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    pub fn surface_hwnd(&self) -> HWND {
        self.surface
    }

    pub fn is_foreground(&self) -> bool {
        // SAFETY: compare the current foreground handle without dereferencing it.
        // Focus can be temporarily unset during the transfer between our surfaces.
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    pub fn has_input_focus(&self) -> bool {
        // SAFETY: this is the owning GUI thread for both HWNDs.
        unsafe { GetFocus() == self.surface && GetForegroundWindow() == self.hwnd }
    }

    pub fn swallows_local_shell_keys(&self) -> bool {
        self.state.mapped_only.get()
            && matches!(self.state.desktop.get(), fullscreen::DesktopMode::Inactive)
    }

    pub fn cancel_frame_gesture(&self) {
        self.state.frame_gesture.set(None);
        self.state.left_press.set(None);
        self.state.contact.set(0);
        // SAFETY: release only capture held by our own video surface. This is
        // an intentional cancellation, including at a viewport transition.
        unsafe {
            if GetCapture() == self.surface {
                let previous = self.state.releasing_capture.replace(true);
                let _ = ReleaseCapture();
                self.state.releasing_capture.set(previous);
            }
        }
    }

    pub fn frame_gesture(
        &self,
        press: u64,
        attachment: u64,
        hit: WindowHit,
        deadline: std::time::Instant,
    ) -> Result<()> {
        self.frame_gesture_with_click(press, attachment, hit, None, deadline)
    }

    pub fn frame_gesture_with_click(
        &self,
        press: u64,
        attachment: u64,
        hit: WindowHit,
        click: Option<([i32; 2], std::time::Instant)>,
        deadline: std::time::Instant,
    ) -> Result<()> {
        self.state.frame_gesture.set(Some(FrameGesture {
            press,
            attachment,
            hit,
            deadline,
            click,
            double_click: false,
        }));
        // SAFETY: User32 must enter its modal loop after returning to the outer
        // message pump, where the client state is available to native callbacks.
        unsafe {
            PostMessageW(Some(self.hwnd), START_FRAME_GESTURE, WPARAM(0), LPARAM(0))?;
        }
        Ok(())
    }

    pub fn frame_double_click(
        &self,
        press: u64,
        attachment: u64,
        hit: WindowHit,
        screen: [i32; 2],
        deadline: std::time::Instant,
    ) -> Result<()> {
        self.state.frame_gesture.set(Some(FrameGesture {
            press,
            attachment,
            hit,
            deadline,
            click: Some((screen, std::time::Instant::now())),
            double_click: true,
        }));
        // SAFETY: dispatch WM_NCLBUTTONDBLCLK from the outer message pump so
        // synchronous WM_SIZE/WindowMode events queue cleanly in FIFO order.
        unsafe {
            PostMessageW(Some(self.hwnd), START_FRAME_GESTURE, WPARAM(0), LPARAM(0))?;
        }
        Ok(())
    }

    /// Suspends a mapped HWND across a temporary UAC / secure-desktop
    /// interruption: drops capture, modal loops, and stale hit-test metadata
    /// while keeping the top-level HWND, taskbar entry, and last DXGI frame
    /// visibly frozen on screen.
    pub(crate) fn suspend_mapping(&self) {
        transient_dismiss::disarm(self.hwnd);
        self.end_feedback();
        let _scope = self.state.enter();
        popup::clear();
        self.state.last_frame_click.set(None);
        self.state.resize_anchor.set(None);
        self.state.mapped_view.set(None);
        self.state.presented.take();
        layout::changed();
        // SAFETY: cancels capture/modal state only on this GUI thread's owned HWND.
        unsafe {
            if self.state.modal_depth.get() != 0 {
                let _ = PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            let capture = GetCapture();
            if capture == self.surface || capture == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
    }

    /// Re-binds a suspended mapped HWND in-place to its resumed host attachment
    /// without destroying or recreating the local window or flickering the taskbar.
    pub(crate) fn rebind_mapping(&self, attachment: u64, is_window: bool) {
        let _scope = self.state.enter();
        // SAFETY: query live DPI of this GUI thread's owned top-level HWND.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(1);
        self.state.mapped_view.set(is_window.then_some(MappedView {
            attachment,
            dpi,
            last_viewport: None,
        }));
    }

    pub fn clear_surface(&self) {
        self.end_feedback();
        let _scope = self.state.enter();
        popup::clear();
        self.state.last_frame_click.set(None);
        self.state.presented.take();
        layout::changed();
        self.state.surface_empty.set(true);
        // SAFETY: the old swapchain has been dropped; redraw only our child window.
        unsafe {
            let _ = InvalidateRect(Some(self.surface), None, false);
            let _ = UpdateWindow(self.surface);
        }
    }

    pub fn surface_presented(&self) {
        if self.state.surface_empty.replace(false) {
            layout::changed();
        }
    }

    pub fn set_views(&self, windows: Vec<(SelectionTarget, String)>) {
        ui::set_views(windows);
    }

    pub fn selected_view(&self) -> Option<SelectionTarget> {
        ui::selected_view()
    }

    pub fn select_view(&self, target: SelectionTarget) {
        ui::select_view(target);
    }

    pub fn set_status(&self, status: &str) {
        ui::set_status(status);
    }

    pub fn focus_surface(&self) -> Result<()> {
        // SAFETY: focus only this application's video surface; no local input is synthesized.
        unsafe {
            let _ = SetFocus(Some(self.surface));
            ensure!(
                GetFocus() == self.surface,
                "video surface did not acquire focus"
            );
        }
        Ok(())
    }

    /// Handle Tab navigation only in local controls. The video surface keeps raw Tab.
    pub fn local_message(&self, message: &MSG) -> bool {
        if self.state.mapped_only.get() {
            return false;
        }
        // SAFETY: inspect focus and let Windows navigate only our local child controls.
        let handled =
            unsafe { GetFocus() != self.surface && IsDialogMessageW(self.hwnd, message).as_bool() };
        if handled {
            ui::reveal_focus();
        }
        handled
    }

    pub fn size(&self) -> Result<[u32; 2]> {
        let mut rect = RECT::default();
        // SAFETY: HWND is owned and remains live through this method.
        unsafe {
            GetClientRect(self.surface, &mut rect)?;
        }
        Ok([
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ])
    }

    pub fn resize(&self, size: [u32; 2]) -> Result<()> {
        let _scope = self.state.enter();
        ensure!(
            size.into_iter().all(|n| n > 0 && n <= 16384),
            "invalid viewer size"
        );
        // SAFETY: query DPI of our live top-level window.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let client = if self.state.mapped_only.get() {
            size.map(|value| value as i32)
        } else {
            ui::client_extent_for_video(size, dpi)
        };
        let mut rect = RECT {
            right: client[0],
            bottom: client[1],
            ..Default::default()
        };
        // SAFETY: calculate the current DPI non-client inset and resize only our window.
        unsafe {
            frame::outer_rect(self.hwnd, &mut rect, dpi)?;
            self.state.exact_video_resize.set(true);
            let result = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            self.state.exact_video_resize.set(false);
            result?;
        }
        Ok(())
    }

    pub fn capture_client_origin(&self) -> Result<[i32; 2]> {
        let mut bounds = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: both outputs are correctly sized native values for the owned window.
        unsafe {
            DwmGetWindowAttribute(
                self.hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut bounds as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )?;
            ensure!(
                ClientToScreen(self.surface, &mut origin).as_bool(),
                "ClientToScreen failed"
            );
        }
        Ok([origin.x - bounds.left, origin.y - bounds.top])
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        transient_dismiss::disarm(self.hwnd);
        let _scope = self.state.enter();
        popup::destroy();
        // SAFETY: the owner thread destroys only its window and restores its prior DPI context.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            if !self.state.mapped_only.get() {
                ui::destroy();
            }
            EVENTS.with_borrow_mut(|events| events.retain(|(id, _)| *id != self.state.id));
        }
    }
}

/// Append a protocol event to the bounded local console without moving focus.
pub fn log(line: &str) {
    ui::log(line);
}

pub fn wake(thread_id: u32) {
    // SAFETY: wake has no pointer payload; a late wake after shutdown is harmless.
    unsafe {
        let _ = PostThreadMessageW(thread_id, WAKE, WPARAM(0), LPARAM(0));
    }
}

pub fn wake_window(window: isize, owner_thread: u32) {
    let hwnd = HWND(window as *mut _);
    // SAFETY: this message has no payload. The ownership check prevents a
    // late worker wake from targeting a recycled HWND on another GUI thread.
    unsafe {
        if GetWindowThreadProcessId(hwnd, None) == owner_thread {
            let _ = PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
static VIEWER_CLASS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[path = "viewer_popup_test.rs"]
mod popup_test;

#[cfg(test)]
#[path = "viewer_capture_tests.rs"]
mod capture_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use std::rc::Rc;

    #[test]
    fn two_hwnds_keep_input_geometry_and_close_events_separate() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let first = Viewer::new(true, true).unwrap();
        let second = Viewer::new(true, true).unwrap();
        let first_id = first.id();
        let second_id = second.id();
        assert_ne!(first.hwnd(), second.hwnd());
        first
            .configure_mapping(10, &test_support::window(false, 1))
            .unwrap();
        second
            .configure_mapping(20, &test_support::window(false, 1))
            .unwrap();
        drain_routed();
        // SAFETY: both messages go only to this test's own hidden window.
        unsafe {
            SendMessageW(first.hwnd(), WM_CLOSE, None, None);
            SendMessageW(second.surface_hwnd(), WM_MOUSEMOVE, None, Some(LPARAM(1)));
        }
        let routed = drain_routed();
        assert!(
            routed
                .iter()
                .any(|(id, e)| *id == first_id && matches!(e, Event::Close))
        );
        assert!(
            routed
                .iter()
                .any(|(id, e)| *id == second_id && matches!(e, Event::Move(_)))
        );
        drop(first);
        second.retry_viewport(20);
        assert!(
            drain_routed()
                .iter()
                .any(|(id, e)| *id == second_id
                    && matches!(e, Event::Viewport { attachment: 20, .. }))
        );
    }

    #[test]
    fn hidden_monitor_switch_sizes_each_display_without_sending_an_app_viewport() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        // SAFETY: query only the hidden test window owned by this thread.
        let dpi = unsafe { GetDpiForWindow(viewer.hwnd) };
        for (id, bounds, expected) in [
            (20, [-320, 0, 0, 200], [320, 200]),
            (21, [0, -256, 144, 0], [144, 256]),
        ] {
            let display = DisplayInfo {
                display_id: id,
                name: format!("monitor {id}"),
                revision: 1,
                bounds,
                dpi,
                primary: false,
            };
            viewer.configure_desktop(&display).unwrap();
            // A narrow portrait display can be smaller than the minimum
            // caption width Windows enforces. Verify the actual video child.
            let client = client_extent(viewer.hwnd).unwrap();
            let mut frame = test_support::header(1, 1);
            frame.size = expected;
            frame.mapping = anyremote_session::media::ViewMapping::Desktop {
                display_id: id,
                revision: display.revision,
                bounds,
                dpi,
            };
            viewer
                .set_picture(&frame, viewer.source_crop(&frame), None)
                .unwrap();
            assert_eq!(viewer.size().unwrap(), viewport::fit(expected, client));
            viewer.retry_viewport(10);
            assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
        }
        let mut app = test_support::window(true, 1);
        app.geometry.client = [10, 20, 510, 180];
        app.monitor_dpi = dpi;
        viewer.configure_mapping(12, &app).unwrap();
        assert_eq!(client_extent(viewer.hwnd).unwrap(), [500, 160]);
        assert!(drain().iter().any(|e| matches!(e, Event::Viewport { attachment:12, current } if current.size == [500, 160])));
        viewer.hide_mapping();
    }

    #[test]
    fn hidden_mapped_window_services_move_loop_and_commits_one_resize() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let mut source = test_support::window(true, 1);
        source.geometry.client = [11, 43, 511, 343];
        // SAFETY: the hidden test HWND belongs to this thread.
        source.monitor_dpi = unsafe { GetDpiForWindow(viewer.hwnd) };
        viewer.configure_mapping(10, &source).unwrap();
        assert!(drain().iter().any(|e| matches!(
            e,
            Event::Viewport {
                attachment: 10,
                current: LocalViewport {
                    size: [500, 300],
                    ..
                },
                ..
            }
        )));
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let _handler = ModalService::install(move || {
            count.set(count.get() + 1);
            Some(u32::MAX)
        });
        // SAFETY: messages and resize affect only this hidden, never-activated
        // test HWND. No desktop cursor, keyboard or other process is touched.
        unsafe {
            assert!(!IsWindowVisible(viewer.hwnd).as_bool());
            SendMessageW(viewer.hwnd, WM_ENTERSIZEMOVE, None, None);
            SendMessageW(viewer.hwnd, WAKE, None, None);
            SetWindowPos(
                viewer.hwnd,
                None,
                0,
                0,
                683,
                441,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
            SetWindowPos(
                viewer.hwnd,
                None,
                0,
                0,
                700,
                480,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
            let expected_modal = client_extent(viewer.hwnd).unwrap();
            let modal_sizes = drain()
                .into_iter()
                .filter_map(|e| match e {
                    Event::Viewport {
                        attachment: 10,
                        current: LocalViewport { size, .. },
                        ..
                    } => Some(size),
                    _ => None,
                })
                .collect::<Vec<_>>();
            // Live remote-driven resize coalesces intermediate sizes and emits
            // the latest target viewport while still inside WM_ENTERSIZEMOVE.
            assert_eq!(modal_sizes, [expected_modal]);
            SendMessageW(viewer.hwnd, WM_EXITSIZEMOVE, None, None);
        }
        assert_eq!(calls.get(), 2);
        let expected = client_extent(viewer.hwnd).unwrap();
        assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
        let view = LocalViewport {
            size: expected,
            dpi: source.monitor_dpi,
        };
        viewer.accept_native_size(11, view, [500, 300]).unwrap();
        assert_eq!(client_extent(viewer.hwnd).unwrap(), expected);
        viewer.accept_native_size(10, view, [500, 300]).unwrap();
        assert_eq!(client_extent(viewer.hwnd).unwrap(), [500, 300]);
        assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
        let mut outside = RECT::default();
        let dpi = source.monitor_dpi + 24;
        // SAFETY: synthetic DPI change affects this hidden owned HWND only.
        unsafe {
            GetWindowRect(viewer.hwnd, &mut outside).unwrap();
            SendMessageW(
                viewer.hwnd,
                WM_DPICHANGED,
                Some(WPARAM(((dpi << 16) | dpi) as usize)),
                Some(LPARAM(&outside as *const RECT as isize)),
            );
        }
        assert!(
            drain()
                .iter()
                .any(|e| matches!(e,Event::Viewport { current, .. }
            if current.dpi==dpi && current.size==[500,300]))
        );
        viewer.retry_viewport(11);
        assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
        viewer.retry_viewport(10);
        assert!(drain().iter().any(|e|matches!(e,Event::Viewport{attachment:10,current} if current.dpi==dpi && current.size==[500,300])));
        viewer.hide_mapping();
    }

    #[test]
    fn mapped_window_never_scales_video_and_anchors_top_left() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let mut source = test_support::window(true, 1);
        source.geometry.client = [10, 20, 510, 320];
        // SAFETY: hidden test HWND owned by this thread.
        source.monitor_dpi = unsafe { GetDpiForWindow(viewer.hwnd) };
        viewer.configure_mapping(14, &source).unwrap();
        let mut frame = test_support::header(14, 1);
        frame.size = [500, 300];
        let g = test_support::geometry(&mut frame);
        g.window = [0, 0, 500, 300];
        g.client = [0, 0, 500, 300];
        g.capture_origin = [0, 0];
        viewer
            .set_picture(&frame, viewer.source_crop(&frame), None)
            .unwrap();
        // Resize parent larger AND smaller than the 500x300 remote frame:
        // video surface must remain strictly 500x300 anchored at (0, 0).
        for (w, h) in [(900, 600), (320, 200)] {
            // SAFETY: hidden test HWND owned by this thread.
            unsafe {
                SetWindowPos(
                    viewer.hwnd,
                    None,
                    0,
                    0,
                    w,
                    h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                )
                .unwrap();
                let mut parent = POINT::default();
                let mut child = POINT::default();
                ClientToScreen(viewer.hwnd, &mut parent).ok().unwrap();
                ClientToScreen(viewer.surface, &mut child).ok().unwrap();
                assert_eq!([child.x - parent.x, child.y - parent.y], [0, 0]);
                assert_eq!(client_extent(viewer.surface).unwrap(), [500, 300]);
            }
        }
        viewer.hide_mapping();
    }

    #[test]
    fn native_size_adoption_keeps_full_work_height_for_custom_frame_windows() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let _scope = viewer.state.enter();
        viewer
            .update_frame(Some(anyremote_session::WindowFrame {
                system_caption: false,
                can_minimize: true,
                can_maximize: true,
                can_resize: true,
            }))
            .unwrap();
        // Simulate a 4K @ 200% (192 DPI) monitor work area where a snapped
        // custom-frame window reaches full work height (2062px client + 16px
        // invisible DWM bottom border). Adopting a 1px width rounding from the
        // remote app must never shrink height by the invisible border.
        let work = RECT {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2064,
        };
        let mut frame = RECT::default();
        frame::outer_rect(viewer.hwnd, &mut frame, 192).unwrap();
        let [w, h] = outer_for_client(viewer.hwnd, work, 192, [1918, 2062], true).unwrap();
        assert_eq!(w, 1918 + frame.right - frame.left);
        assert_eq!(h, 2062 + frame.bottom - frame.top);
        viewer.hide_mapping();
    }

    #[test]
    fn clamp_rect_to_work_recovers_offscreen_and_oversized_windows_without_nudging_snapped() {
        let work_4k = [0, 0, 3840, 2064];
        // Snapped FancyZones window with 14px invisible DWM borders is left untouched.
        assert_eq!(clamp_rect_to_work([-14, 0, 1934, 2078], work_4k), None);
        // Stranded on unplugged second monitor -> brought back onto single 1080p work area.
        let work_vr = [0, 0, 1920, 1040];
        assert_eq!(
            clamp_rect_to_work([4000, 500, 5600, 1500], work_vr),
            Some([320, 40, 1920, 1040])
        );
        // Oversized 4K window on 1080p VR Glasses -> fitted into work area.
        assert_eq!(
            clamp_rect_to_work([100, 50, 2500, 1650], work_vr),
            Some([0, 0, 1920, 1040])
        );
    }

    #[test]
    fn volume_and_media_transport_keys_stay_strictly_local() {
        for vk in 0xADu16..=0xB3 {
            assert!(
                is_local_media_or_volume_key(vk),
                "expected VK 0x{vk:02X} to stay local"
            );
        }
        for vk in [0x20u16, 0xA6, 0xA7, 0xAC, 0xB4, 0xB5, b'A' as u16] {
            assert!(
                !is_local_media_or_volume_key(vk),
                "expected VK 0x{vk:02X} not to be treated as local volume/media key"
            );
        }
    }

    #[test]
    fn mapped_windows_keep_win_key_and_win_space_strictly_local() {
        // Mapped app window: LWin/RWin and any chorded key (e.g. Win+Space) stay local.
        assert!(is_local_shell_key(true, VK_LWIN.0, false));
        assert!(is_local_shell_key(true, VK_RWIN.0, false));
        assert!(is_local_shell_key(true, VK_SPACE.0, true));
        assert!(is_local_shell_key(true, b'D' as u16, true));
        // Plain Space or normal keys without Win still forward to remote.
        assert!(!is_local_shell_key(true, VK_SPACE.0, false));
        assert!(!is_local_shell_key(true, b'A' as u16, false));
        // Fullscreen remote desktop still forwards Win shortcuts to the remote desktop.
        assert!(!is_local_shell_key(false, VK_LWIN.0, false));
        assert!(!is_local_shell_key(false, VK_SPACE.0, true));
    }

    #[test]
    fn transient_popup_rect_anchors_above_bottom_right_tray_and_clamps_to_monitor() {
        let monitor = [0, 0, 2880, 1920];
        // Bottom-right Surface tray click: opens upward and left-aligned so it never clips right/bottom.
        assert_eq!(
            compute_transient_popup_rect([2750, 1880], [320, 400], monitor),
            [2430, 1480, 320, 400]
        );
        // Top-left click: opens downward and right-aligned inside monitor.
        assert_eq!(
            compute_transient_popup_rect([80, 40], [320, 400], monitor),
            [80, 40, 320, 400]
        );
        // Oversized popup clamps cleanly to monitor dimensions.
        assert_eq!(
            compute_transient_popup_rect([100, 100], [5000, 3000], monitor),
            [0, 0, 2880, 1920]
        );
    }
}
