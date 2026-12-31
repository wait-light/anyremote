//! A selected window owns input authority. Every retained window keeps its own
//! HWND, decoder, compressed picture queue, popup and native taskbar identity.
use super::*;
use crate::{core::ViewAction, frame_queue::FrameRoutes, viewport_state::Presentation};
use anyremote_session::Attachment;
use std::collections::BTreeMap;
use windows::Win32::Foundation::HWND;
#[path = "client_window_layout.rs"]
mod window_layout;
#[path = "client_window_mode.rs"]
mod window_mode;

pub(super) struct ViewSlot {
    pub video: VideoView,
    pub frames: Arc<Mutex<FrameQueue>>,
    // Drop GPU presenters before destroying their HWND.
    pub viewer: Viewer,
    pub attachment: Option<u64>,
    pub window_id: Option<u64>,
    pub last_reported_placement: Option<crate::embedded::MappedWindowPlacement>,
    pub restored_hint_maximized: Option<bool>,
    pub gesture_carrier: Option<u64>,
    pub layout: Option<viewport_state::ConfirmedLayout>,
    pub parked_presentation: Presentation,
    pub(super) picture: presentation::Picture,
    pub selection_press: Option<viewer::SelectionPress>,
    pub configured: bool,
    pub background_once: bool,
    pub reopening_background: bool,
    pub related_foreground_once: bool,
    pub related_born_foreground: bool,
    pub related_dragging: bool,
    pub focus_after_drag: bool,
    pub modes: window_mode::Modes,
}

#[derive(Clone, Copy)]
pub(super) struct DeferredViewRequest {
    pub id: u64,
    pub connection_id: u64,
    pub action: ViewAction,
    pub background_restore: bool,
}

#[derive(Default)]
pub(super) struct WindowOcclusion {
    pub sent: Vec<u64>,
    pub wire: Option<u64>,
    pub last_layout_rev: Option<u64>,
    pub last_foreign_rev: Option<u64>,
    pub last_members: Vec<u64>,
    pub last_sample: Option<Instant>,
    pub deferred_until: Option<Instant>,
}

impl WindowOcclusion {
    pub fn reply(&mut self, event: &ServerEvent) {
        if self.wire.is_none() || event.request_id().map(|id| id.get()) != self.wire {
            return;
        }
        if matches!(
            event,
            ServerEvent::WindowOcclusionSet { .. } | ServerEvent::Error { .. }
        ) {
            self.wire = None;
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deferred_until
    }
}

pub(super) struct Views {
    pub(super) layout: window_layout::WindowLayout,
    pub(super) occlusion: WindowOcclusion,
    pub(super) parked: BTreeMap<u64, ViewSlot>,
    /// Mapped viewer HWNDs preserved frozen in-place across a temporary
    /// secure-desktop interruption (such as UAC) and rebound as `DesktopResume`
    /// reattaches each source, avoiding destroy/recreate and taskbar flicker.
    pub(super) suspended: std::collections::HashMap<SelectionTarget, ViewSlot>,
    // The original hidden HWND remains the network/decoder wake target even
    // if the user closes the first mapped window during a native resize loop.
    idle: Option<ViewSlot>,
    pub(super) close_requests: std::collections::BTreeSet<u64>,
    pub(super) background_restores: std::collections::BTreeSet<u64>,
    pub(super) placement_hints:
        std::collections::HashMap<u64, crate::embedded::MappedWindowPlacement>,
    pub(super) deferred_api_view: Option<DeferredViewRequest>,
    pub(super) focus_request: Option<u64>,
    pub(super) native_selection: Option<u64>,
    pub(super) native_selection_retries: u8,
    pub(super) carrier_origin_app_id: Option<u64>,
    pub(super) last_drag_landing: Option<u64>,
    follow: ForegroundFollow,
    drop_focus: Option<DropFocus>,
    pub(super) related: crate::related_windows::RelatedWindows,
    pub routes: FrameRoutes,
    pub resume: crate::desktop_resume::DesktopResume,
    device: Arc<Device>,
    decoder: DecoderOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
    remote_cursor: Option<anyremote_session::CursorShape>,
}

impl Views {
    pub(super) fn parked_has_input_focus(&self, id: u64) -> bool {
        self.parked
            .get(&id)
            .is_some_and(|view| view.viewer.has_input_focus())
    }

    pub(super) fn parked_mapping_id(&self, id: u64) -> Option<u64> {
        self.parked
            .get(&id)
            .and_then(|view| view.video.header())
            .map(|header| header.mapping_id)
    }

    #[cfg(test)]
    pub(super) fn set_test_parked_header(
        &mut self,
        id: u64,
        header: anyremote_session::media::VideoHeader,
    ) {
        self.parked
            .get_mut(&id)
            .expect("parked slot exists")
            .video
            .set_test_header(header);
    }

    pub fn new(
        device: Arc<Device>,
        decoder: DecoderOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            parked: BTreeMap::new(),
            suspended: std::collections::HashMap::new(),
            layout: Default::default(),
            occlusion: Default::default(),
            idle: None,
            close_requests: Default::default(),
            background_restores: Default::default(),
            placement_hints: Default::default(),
            deferred_api_view: None,
            focus_request: None,
            native_selection: None,
            native_selection_retries: 0,
            carrier_origin_app_id: None,
            last_drag_landing: None,
            follow: ForegroundFollow::default(),
            drop_focus: None,
            related: Default::default(),
            resume: Default::default(),
            routes: FrameRoutes::default(),
            device,
            decoder,
            wake,
            remote_cursor: None,
        }
    }

    pub(super) fn landing_view<'a>(
        &'a self,
        current: &'a ViewSlot,
        attachment: u64,
    ) -> Option<&'a ViewSlot> {
        if self.close_requests.contains(&attachment) {
            return None;
        }
        if current.attachment == Some(attachment) {
            Some(current)
        } else {
            self.parked.get(&attachment)
        }
    }

    pub(super) fn has_focus_transition(&self) -> bool {
        self.focus_request.is_some() || self.native_selection.is_some()
    }

    pub fn is_surface(&self, hwnd: HWND) -> bool {
        self.parked
            .values()
            .any(|view| view.viewer.surface_hwnd() == hwnd)
    }

    pub fn video_deadline(&self) -> Option<Instant> {
        self.parked
            .values()
            .filter_map(|view| view.video.deadline())
            .min()
    }

    pub fn waitable_present_handles(&self, out: &mut Vec<windows::Win32::Foundation::HANDLE>) {
        for view in self.parked.values() {
            view.video.waitable_present_handles(out);
        }
    }

    pub fn mark_present_waitable_signaled(
        &mut self,
        handle: windows::Win32::Foundation::HANDLE,
    ) -> bool {
        let mut matched = false;
        for view in self.parked.values_mut() {
            if view.video.mark_present_waitable_signaled(handle) {
                matched = true;
            }
        }
        matched
    }

    pub fn max_decode_busy_ms(&self) -> Option<u64> {
        self.parked
            .values()
            .filter_map(|view| view.video.decode_busy_ms())
            .max()
    }

    pub fn parked_summaries(&self) -> String {
        self.parked
            .iter()
            .map(|(att, view)| {
                format!(
                    "{} pres={}",
                    view.video.summary(Some(*att)),
                    view.parked_presentation.label()
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn parked_viewport_reply(&mut self, event: &ServerEvent) {
        for view in self.parked.values_mut() {
            view.parked_presentation.parked_reply(event);
        }
    }

    pub fn set_remote_cursor(&mut self, shape: &anyremote_session::CursorShape) {
        self.remote_cursor = Some(shape.clone());
        for view in self.parked.values() {
            view.viewer.set_remote_cursor(shape);
        }
    }

    pub fn reset_remote_cursor(&mut self) {
        self.remote_cursor = None;
        for view in self.parked.values() {
            view.viewer.reset_remote_cursor();
        }
    }

    fn create(
        &mut self,
        attachment: &Attachment,
        picture: presentation::Picture,
        overlay: viewer::OverlayKind,
        window: Option<&anyremote_session::WindowInfo>,
    ) -> Result<ViewSlot> {
        let resume_pos = self.resume.placement(attachment.target);
        let mut restored_hint_maximized = None;
        let saved = if resume_pos.is_some() {
            resume_pos
        } else if overlay == viewer::OverlayKind::None {
            attachment
                .target
                .window_id()
                .and_then(|wid| self.placement_hints.remove(&wid))
                .map(|hint| {
                    let can_max = window
                        .is_none_or(|w| !w.fullscreen && w.frame.is_none_or(|f| f.can_maximize));
                    let maximized = hint.maximized && can_max;
                    restored_hint_maximized = Some(maximized);
                    crate::desktop_resume::WindowPosition {
                        frame: window.and_then(|w| w.frame),
                        bounds: hint.bounds,
                        maximized,
                        minimized: hint.minimized,
                    }
                })
        } else {
            None
        };
        let (viewer, configured) = Viewer::for_mapping_with_overlay(
            saved,
            attachment.target.window_id().map(|_| attachment.id),
            overlay,
        )?;
        if !configured {
            restored_hint_maximized = None;
        }
        if let Some(shape) = &self.remote_cursor {
            viewer.set_remote_cursor(shape);
        }
        let frames = Arc::new(Mutex::new(FrameQueue::new()));
        // Give each independent mapped window its own hardware D3D11 device so
        // concurrent visible windows (e.g. side-by-side ultrawide/VR tiling)
        // never contend on a single ID3D10Multithread lock, IMFDXGIDeviceManager,
        // or device-wide DXGI frame-latency queue. Short-lived popups/overlays
        // reuse the shared device for instant creation.
        let view_device = if matches!(overlay, viewer::OverlayKind::None)
            && self.device.kind() == DeviceKind::Hardware
        {
            match Device::new(DevicePolicy::Hardware) {
                Ok(dedicated) => dedicated,
                Err(error) => {
                    crate::log_diagnostic(&format!(
                        "dedicated D3D11 device for attachment {} unavailable ({error}); sharing base device",
                        attachment.id
                    ));
                    self.device.clone()
                }
            }
        } else {
            self.device.clone()
        };
        let video = VideoView::new(
            view_device,
            self.decoder.clone(),
            frames.clone(),
            self.wake.clone(),
        )?;
        video.bind_route(attachment.id, attachment.target);
        self.routes.bind_with_trigger(
            attachment.id,
            attachment.target,
            frames.clone(),
            Some(video.decode_trigger()),
        );
        Ok(ViewSlot {
            video,
            frames,
            viewer,
            attachment: Some(attachment.id),
            window_id: attachment.target.window_id(),
            last_reported_placement: None,
            restored_hint_maximized,
            gesture_carrier: None,
            layout: None,
            // Before its first selection a passive view follows the source
            // without ever requesting a local viewport.
            parked_presentation: Presentation::Unrestricted,
            picture,
            selection_press: None,
            configured,
            background_once: false,
            reopening_background: false,
            related_foreground_once: false,
            related_born_foreground: false,
            related_dragging: false,
            focus_after_drag: false,
            modes: Default::default(),
        })
    }
}

struct DropFocus {
    source: u64,
    target: u64,
    up: anyremote_session::RequestId,
    accepted: bool,
    chosen: bool,
    target_input: bool,
    catalog: Option<u64>,
    confirmed_source: bool,
    expires: Instant,
    first_keys: Option<viewer::SelectionPress>,
}

#[derive(Default)]
struct ForegroundFollow {
    // The local selection has already received input authority in its source
    // family. The host releases that authority when the source loses focus.
    settled: Option<u64>,
    changed: bool,
}

impl ForegroundFollow {
    fn update(&mut self, local: Option<u64>, settled: bool) {
        if self.settled != local {
            *self = Self::default();
        }
        if settled {
            self.settled = local;
        }
    }

    fn observe(&mut self, local: Option<u64>) {
        self.changed |= local.is_some() && self.settled == local;
    }
}

impl Client {
    pub(super) fn observe_window_pictures(&mut self, event: &ServerEvent) {
        self.view.picture.observe(event);
        for slot in self.views.parked.values_mut() {
            slot.picture.observe(event);
        }
    }

    pub(super) fn remember_related_anchor(&mut self, event: &ServerEvent) {
        if !matches!(
            event,
            ServerEvent::WindowOpened { .. }
                | ServerEvent::WindowChanged { .. }
                | ServerEvent::WindowClosed { .. }
                | ServerEvent::Windows { .. }
                | ServerEvent::AttachmentRetired { .. }
        ) {
            return;
        }
        if let Some(a) = self
            .view
            .attachment
            .and_then(|id| self.core.retained.get(&id))
            && let Some(source) = self
                .core
                .windows
                .iter()
                .find(|w| Some(w.window_id) == a.target.window_id())
            && let Some(anchor) = self.view.viewer.presented_anchor(a.id)
        {
            self.views.related.remember_anchor(source, anchor);
        }
    }

    pub(super) fn observe_foreground(&mut self, event: &ServerEvent) {
        let window = match event {
            ServerEvent::WindowChanged { window, .. } | ServerEvent::WindowOpened { window } => {
                window
            }
            _ => return,
        };
        let previous = self
            .core
            .windows
            .iter()
            .find(|w| w.window_id == window.window_id);
        if previous.is_some_and(|w| w.foreground) != window.foreground {
            let local = self.focused_mapping();
            let active_local = local.filter(|_| {
                self.views.follow.settled == local
                    || (self.core.input.synchronized()
                        && !self.core.input.arming()
                        && self.core.foreground())
            });
            if active_local.is_some() {
                self.views.follow.update(local, true);
            }
            if window.foreground && active_local.is_some() {
                self.views
                    .related
                    .queue_activated(&self.core, window, Instant::now());
            }
            let tracked_target = self.views.related.expects(window.window_id)
                || self.core.retained.values().any(|a| {
                    Some(a.connection_id) == self.core.connection_id
                        && a.target.window_id() == Some(window.window_id)
                });
            if window.foreground && tracked_target && local.is_some() {
                self.views.follow.update(local, true);
            }
            if window.foreground
                && tracked_target
                && (self.view.gesture_carrier.is_some() || self.view.attachment.is_none())
            {
                self.views.follow.changed = true;
            }
            self.views.follow.observe(local);
        }
    }

    fn focused_mapping(&self) -> Option<u64> {
        self.view.attachment.filter(|_| {
            self.core.remote_allowed()
                && !self.core.is_desktop()
                && !self.core.view_transition()
                && !self.core.switching.busy()
                && self.views.focus_request.is_none()
                && self.views.native_selection.is_none()
                && self.views.close_requests.is_empty()
                && self.core.input.focused()
                && self.view.viewer.has_input_focus()
        })
    }

    /// Remember the user's mapped landing without disturbing the source's
    /// capture or selecting a receiver while Windows is still processing UP.
    pub(super) fn remember_drop_target(
        &mut self,
        up: anyremote_session::RequestId,
        source: u64,
        landing: Option<anyremote_session::PointerGestureSample>,
    ) {
        self.views.drop_focus = None;
        let Some(sample) = landing else { return };
        let Some(over) = sample.over else { return };
        if over.attachment != source
            && self.view.attachment == Some(source)
            && (self.view.viewer.is_foreground()
                || self
                    .views
                    .parked
                    .get(&over.attachment)
                    .is_some_and(|v| v.viewer.is_foreground()))
            && self.view.viewer.presented_drag(source, sample.press.get())
            && self
                .views
                .landing_view(&self.view, over.attachment)
                .is_some_and(|v| {
                    v.video.header().is_some_and(|f| {
                        f.mapping_id >= over.mapping_id && self.core.accepts_view_frame(f)
                    })
                })
        {
            self.views.drop_focus = Some(DropFocus {
                source,
                target: over.attachment,
                up,
                accepted: false,
                chosen: false,
                target_input: false,
                catalog: None,
                confirmed_source: false,
                expires: Instant::now() + std::time::Duration::from_secs(2),
                first_keys: None,
            });
        }
    }

    pub(super) fn observe_drop_release(&mut self, event: &ServerEvent) -> Result<()> {
        if let ServerEvent::Windows {
            request_id,
            windows,
        } = event
            && let Some(d) = &mut self.views.drop_focus
            && d.catalog == Some(request_id.get())
        {
            let source = self
                .core
                .retained
                .get(&d.source)
                .and_then(|a| a.target.window_id());
            d.confirmed_source =
                source.is_some() && crate::window_catalog::foreground_root(windows) == source;
        }
        if let ServerEvent::InputResult {
            request_id,
            attachment,
            outcome,
            cleanup,
            state,
            ..
        } = event
            && let Some(d) = &mut self.views.drop_focus
            && (d.up, d.source) == (*request_id, *attachment)
        {
            if matches!(outcome, anyremote_session::InputOutcome::Accepted)
                && cleanup.is_none()
                && state
                    .as_ref()
                    .is_some_and(|s| !s.buttons.contains(&anyremote_session::Button::Left))
            {
                d.accepted = true;
                // WindowChanged is edge-triggered. The first post-UP catalog
                // can already contain the receiver before local capture ends.
                self.core.control(0, Control::ListWindows, Instant::now())?;
            } else {
                self.views.drop_focus = None;
            }
        }
        Ok(())
    }

    fn finish_drop_focus(&mut self) -> Result<()> {
        let Some(d) = &mut self.views.drop_focus else {
            return Ok(());
        };
        if !self.core.remote_allowed()
            || Instant::now() >= d.expires
            || !self.core.retained.contains_key(&d.target)
        {
            self.views.drop_focus = None;
            return Ok(());
        }
        if !d.accepted || self.core.view_transition() || self.core.switching.busy() {
            return Ok(());
        }
        let target_window = self
            .core
            .retained
            .get(&d.target)
            .and_then(|a| a.target.window_id());
        if target_window.is_some()
            && crate::window_catalog::foreground_root(&self.core.windows) == target_window
        {
            d.chosen = true;
        }
        if !d.chosen {
            // For a passive drop, typing still belongs to the source. Require
            // a catalog sampled after UP and after that key, not the old
            // foreground bit cached when the source held mouse capture.
            if d.first_keys.is_some() && d.catalog.is_none() {
                d.catalog = Some(self.core.control(0, Control::ListWindows, Instant::now())?);
            } else if d.confirmed_source
                && self.view.attachment == Some(d.source)
                && self.view.viewer.has_input_focus()
                && self.core.foreground()
                && let Some(frame) = self.view.video.header()
                && let Some(early) = d.first_keys.take()
            {
                self.view.selection_press = early.on_original_source(frame, Instant::now());
                self.views.drop_focus = None;
            }
            return Ok(());
        }
        // A native app can briefly restore its old foreground while moving
        // the tab. Complete this selection before following another edge.
        if self.view.attachment == Some(d.target) && self.view.viewer.has_input_focus() {
            if self.view.selection_press.is_none() {
                self.view.selection_press = d.first_keys.take();
            }
            if d.target_input
                && self.core.input.synchronized()
                && !self.core.input.arming()
                && self.core.foreground()
            {
                self.views.drop_focus = None;
            }
        } else if self.view.attachment == Some(d.source)
            && let Some(slot) = self.views.parked.get_mut(&d.target)
        {
            if self.view.viewer.has_input_focus() && !slot.viewer.has_input_focus() {
                slot.viewer.show_mapping();
            }
            if slot.viewer.has_input_focus() {
                self.views.focus_request = Some(d.target);
                if slot.selection_press.is_none() {
                    slot.selection_press = d.first_keys.take();
                }
            }
        }
        Ok(())
    }

    // Keys can arrive on the old capture HWND before the remote foreground
    // notification. Only the confirmed mapped landing can consume them.
    fn capture_drop_key(&mut self, owner: u64, event: &viewer::Event) -> bool {
        let Some(d) = &mut self.views.drop_focus else {
            return false;
        };
        let now = Instant::now();
        let target = if self.view.attachment == Some(d.target) {
            Some(self.view.viewer.id())
        } else {
            self.views.parked.get(&d.target).map(|v| v.viewer.id())
        };
        if now >= d.expires
            || !self.core.remote_allowed()
            || matches!(event, viewer::Event::Button(_, _, true)) && target != Some(owner)
            || matches!(event, viewer::Event::Focus(false))
                && !self.view.viewer.is_foreground()
                && !self
                    .views
                    .parked
                    .get(&d.target)
                    .is_some_and(|v| v.viewer.is_foreground())
        {
            self.views.drop_focus = None;
            return false;
        }
        if d.chosen
            && target == Some(owner)
            && matches!(
                event,
                viewer::Event::Key(_) | viewer::Event::Button(_, _, true)
            )
        {
            d.target_input = true;
        }
        let viewer::Event::Key(key) = event else {
            return false;
        };
        if owner != self.view.viewer.id()
            || self.view.attachment != Some(d.source)
            || !self.view.viewer.has_input_focus()
        {
            return false;
        }
        let Some(frame) = self
            .views
            .parked
            .get(&d.target)
            .and_then(|s| s.video.header())
        else {
            return false;
        };
        if let Some(press) = &mut d.first_keys {
            if !press.observe(event, frame, now) {
                self.views.drop_focus = None;
            }
            return true;
        }
        if key.down && !key.repeat {
            d.first_keys = viewer::SelectionPress::from_key(
                *key,
                self.core.mapped_pointer_gestures,
                frame,
                now,
            );
            return d.first_keys.is_some();
        }
        false
    }

    pub(super) fn is_pointer_drag_active(&self) -> bool {
        self.views.drop_focus.is_some()
            || self.pointer_route.holds_pointer_focus()
            || self.released_input.is_some()
            || self.core.input.has_pressed_buttons()
            || self.core.retained_gesture().is_some()
            || self.view.gesture_carrier.is_some()
    }

    /// Activates the surviving remote foreground mapped view before tearing
    /// down a capture-carrier HWND so Windows grants unconditional
    /// `SetForegroundWindow` and immediately routes subsequent input there.
    fn promote_post_drag_focus(&mut self) {
        let foreground_root = crate::window_catalog::foreground_root(&self.core.windows);
        let origin_app_id = self.views.carrier_origin_app_id;
        let last_landing = self.views.last_drag_landing;
        let best = self
            .views
            .parked
            .iter()
            .filter_map(|(id, view)| {
                let presented = view
                    .video
                    .header()
                    .is_some_and(|h| self.core.accepts_view_frame(h));
                if !presented {
                    return None;
                }
                let wid = self
                    .core
                    .retained
                    .get(id)
                    .and_then(|a| a.target.window_id());
                let is_fg = wid.is_some_and(|w| foreground_root == Some(w));
                let is_landing = last_landing == Some(*id);
                let same_app = origin_app_id.is_some_and(|app| {
                    wid.and_then(|w| self.core.windows.iter().find(|info| info.window_id == w))
                        .is_some_and(|info| info.app_id == app)
                });
                let qualifies = is_fg || view.focus_after_drag || is_landing || same_app;
                qualifies.then_some((
                    (is_fg, view.focus_after_drag, is_landing, same_app, *id),
                    *id,
                    is_fg,
                ))
            })
            .max_by_key(|(rank, _, _)| *rank);
        if let Some((_, target_id, matched_fg)) = best {
            if let Some(view) = self.views.parked.get_mut(&target_id) {
                view.focus_after_drag = false;
            }
            if let Some(view) = self.views.parked.get(&target_id) {
                // Keep foreground-follow armed if `WindowChanged(fg=true)` has
                // not arrived on the control stream yet (e.g. fast UP or
                // re-tear-out into a 3rd sibling), so late control state still
                // converges focus cleanly.
                self.views.follow.changed = !matched_fg;
                view.viewer.show_mapping();
                self.views.focus_request = Some(target_id);
            }
        } else {
            self.views.follow.changed = true;
        }
    }

    fn finish_related_drags(&mut self) {
        if self.is_pointer_drag_active() || self.core.view_transition() {
            return;
        }
        if self.view.gesture_carrier.is_none() {
            self.view.viewer.set_drag_passthrough(false);
        }
        let mut finished = false;
        for (id, view) in &mut self.views.parked {
            if !view.related_dragging {
                continue;
            }
            if let Some(attachment) = self.core.retained.get(id)
                && let Some(window) = self
                    .core
                    .windows
                    .iter()
                    .find(|w| Some(w.window_id) == attachment.target.window_id())
                && let Some(rect) = self
                    .views
                    .related
                    .project_client_rect(window.window_id, window.geometry.client)
            {
                view.viewer.reposition_related_client(rect, false);
            }
            view.related_dragging = false;
            view.viewer.set_drag_passthrough(false);
            finished = true;
        }
        if finished {
            if let Some(local) = self.focused_mapping() {
                self.views.follow.settled = Some(local);
            }
            self.views.follow.changed = true;
        }
        let local_viewer_foreground = self.view.viewer.is_foreground()
            || self.views.parked.values().any(|v| v.viewer.is_foreground());
        if !local_viewer_foreground {
            return;
        }
        let foreground_root = crate::window_catalog::foreground_root(&self.core.windows);
        let focus_target = self
            .views
            .parked
            .iter()
            .filter(|(_, view)| {
                view.focus_after_drag
                    && view
                        .video
                        .header()
                        .is_some_and(|h| self.core.accepts_view_frame(h))
            })
            .max_by_key(|(id, _)| {
                let is_fg = self
                    .core
                    .retained
                    .get(id)
                    .and_then(|a| a.target.window_id())
                    .is_some_and(|wid| foreground_root == Some(wid));
                (is_fg, **id)
            })
            .map(|(id, _)| *id);
        if let Some(target_id) = focus_target {
            for view in self.views.parked.values_mut() {
                view.focus_after_drag = false;
            }
            if let Some(view) = self.views.parked.get(&target_id) {
                self.views.follow.changed = false;
                view.viewer.show_mapping();
            }
        }
    }

    fn follow_foreground(&mut self) {
        // A target may take foreground while handling a native drag. Local
        // focus must remain with the capture owner until its physical UP.
        if self.is_pointer_drag_active() || self.core.view_transition() {
            return;
        }
        let local = self.focused_mapping();
        let settled = local.is_some()
            && self.core.input.synchronized()
            && !self.core.input.arming()
            && self.core.foreground();
        self.views.follow.update(local, settled);
        if !self.views.follow.changed || local.is_none() {
            return;
        }
        let Some(root) = crate::window_catalog::foreground_root(&self.core.windows) else {
            return;
        };
        let target = self.core.retained.values().find(|a| {
            Some(a.connection_id) == self.core.connection_id && a.target.window_id() == Some(root)
        });
        if let Some(view) = target.and_then(|a| self.views.parked.get(&a.id)) {
            if !view
                .video
                .header()
                .is_some_and(|h| self.core.accepts_view_frame(h))
            {
                return;
            }
            self.views.follow.changed = false;
            // User32 decides activation. Only actual WM_SETFOCUS on the new
            // surface can trigger the normal SelectView and input handshake.
            view.viewer.show_mapping();
        } else if !self.views.related.expects(root) {
            self.views.follow.changed = false;
        }
    }

    pub(super) fn observe_interruption(&mut self, event: &ServerEvent) {
        let parked = &self.views.parked;
        self.views.resume.observe(&self.core, event, |id| {
            let slot = if self.view.attachment == Some(id) {
                Some(&self.view)
            } else {
                parked.get(&id)
            };
            slot.and_then(|s| s.viewer.position())
        });
    }

    pub(super) fn show_selected(&mut self) {
        if self.defer_window_focus && !(self.core.is_desktop() && self.view.background_once) {
            // The launcher transfers focus explicitly after the first frame, provided
            // its initiating click is still current. An automatic desktop restore
            // keeps its previous passive behavior and never asks for launcher focus.
            return;
        }
        if std::mem::take(&mut self.view.background_once)
            || self
                .views
                .native_selection
                .is_some_and(|id| Some(id) == self.view.attachment)
        {
            if self.view.viewer.is_floating_overlay() {
                self.view.viewer.show_background_topmost();
            } else {
                self.view.viewer.show_background();
            }
        } else if self.view.viewer.is_no_activate_overlay() {
            self.view.viewer.show_background_topmost();
        } else {
            self.view.viewer.show_mapping();
        }
    }

    pub(super) fn reconcile_views(&mut self, catalog_changed: bool) -> Result<bool> {
        let allowed = self.core.remote_allowed();
        let selected = self
            .core
            .attachment
            .as_ref()
            .filter(|a| allowed && self.core.retained.contains_key(&a.id));
        let next = selected.map(|a| a.id);
        let retained_carrier_id =
            self.core
                .retained_gesture()
                .map(|g| g.attachment)
                .filter(|&id| {
                    self.view.attachment == Some(id) || self.view.gesture_carrier == Some(id)
                });
        let changed = self.view.attachment != next
            || (self.view.gesture_carrier.is_some() && retained_carrier_id.is_none());
        if self.observer.is_none() {
            if changed {
                self.views.routes.retain(|_| false);
                self.view
                    .frames
                    .lock()
                    .expect("frame queue poisoned")
                    .clear();
                if let Some(a) = selected {
                    self.view.video.bind_route(a.id, a.target);
                    self.views.routes.bind_with_trigger(
                        a.id,
                        a.target,
                        self.view.frames.clone(),
                        Some(self.view.video.decode_trigger()),
                    );
                }
                self.view.attachment = next;
            }
            return Ok(changed);
        }

        if !changed && !catalog_changed {
            return Ok(false);
        }
        let live = |id: u64| allowed && self.core.retained.contains_key(&id);
        let uac_suspending = !allowed
            && self.views.resume.has_pending()
            && self.core.connected()
            && self
                .core
                .windows_session()
                .is_some_and(|s| s.state == anyremote_session::WindowsSessionState::RemoteAllowed);
        self.views.routes.retain(live);
        if uac_suspending {
            let dead: Vec<u64> = self
                .views
                .parked
                .keys()
                .copied()
                .filter(|id| !live(*id))
                .collect();
            for id in dead {
                if let Some(mut slot) = self.views.parked.remove(&id)
                    && let Some(target) = self.views.resume.target_for_old_attachment(id)
                {
                    slot.attachment = None;
                    slot.selection_press = None;
                    slot.layout = None;
                    slot.parked_presentation = viewport_state::Presentation::Unrestricted;
                    let _ = slot.video.suspend();
                    slot.viewer.suspend_mapping();
                    self.views.suspended.insert(target, slot);
                }
            }
        } else {
            if let Some(observer) = &self.observer
                && let Some(conn) = self.core.connection_id
            {
                for (&id, slot) in &mut self.views.parked {
                    if !live(id) {
                        Self::report_slot_position(observer.as_ref(), conn, slot);
                    }
                }
            }
            self.views.parked.retain(|id, _| live(*id));
            if !self.views.resume.has_pending() {
                self.views.suspended.clear();
            }
        }
        for attachment in self.core.retained.values().filter(|a| live(a.id)) {
            if self.view.attachment == Some(attachment.id) {
                continue;
            }
            if let Some(view) = self.views.parked.get_mut(&attachment.id) {
                if let Some(window) = self
                    .core
                    .windows
                    .iter()
                    .find(|window| Some(window.window_id) == attachment.target.window_id())
                {
                    view.viewer.sync_source_frame(window)?;
                    if view.related_dragging
                        && let Some(rect) = self
                            .views
                            .related
                            .project_client_rect(window.window_id, window.geometry.client)
                    {
                        view.viewer.reposition_related_client(rect, false);
                    }
                    if self.core.window_mode_control
                        && !window.transient_popup
                        && !window.floating_overlay
                    {
                        if window.fullscreen {
                            view.modes.accept_remote_normal();
                        } else {
                            view.modes.observe(window.mode, Some(attachment.id) == next);
                        }
                    }
                    if Some(attachment.id) != next
                        && view.background_once
                        && view.viewer.restore_minimized_background(window.minimized)
                    {
                        view.background_once = false;
                    }
                    view.viewer.title(&window.title)?;
                }
                continue;
            }
            let mut picture = presentation::Picture::new(
                self.core
                    .session
                    .context("mapped window session has ended")?,
                attachment,
                self.observer.clone().expect("embedded viewer"),
            );
            if let Some(display) = SelectionTarget::from(attachment.target)
                .display()
                .and_then(|id| self.core.displays.iter().find(|d| d.display_id == id))
            {
                picture.display(display, None, false);
            }
            let window_info = self
                .core
                .windows
                .iter()
                .find(|w| Some(w.window_id) == attachment.target.window_id())
                .cloned();
            let overlay = window_info
                .as_ref()
                .map_or(viewer::OverlayKind::None, viewer::OverlayKind::for_window);
            let mut reused_suspended = false;
            let mut view = if let Some(mut suspended) = self
                .views
                .suspended
                .remove(&SelectionTarget::from(attachment.target))
            {
                reused_suspended = true;
                suspended.attachment = Some(attachment.id);
                suspended.window_id = attachment.target.window_id();
                suspended.picture = picture;
                suspended.selection_press = None;
                suspended.layout = None;
                suspended.parked_presentation = viewport_state::Presentation::Unrestricted;
                suspended
                    .viewer
                    .rebind_mapping(attachment.id, attachment.target.window_id().is_some());
                if let Some(shape) = &self.views.remote_cursor {
                    suspended.viewer.set_remote_cursor(shape);
                }
                suspended.video.bind_route(attachment.id, attachment.target);
                self.views.routes.bind_with_trigger(
                    attachment.id,
                    attachment.target,
                    suspended.frames.clone(),
                    Some(suspended.video.decode_trigger()),
                );
                suspended.configured = true;
                suspended
            } else {
                self.views
                    .create(attachment, picture, overlay, window_info.as_ref())?
            };
            let reopening = self.views.resume.is_reopening(attachment.target)
                || attachment
                    .target
                    .window_id()
                    .is_some_and(|id| self.views.background_restores.remove(&id));
            let related_opening = self.views.related.is_opening(attachment.target.window_id());
            let related_born_fg = self
                .views
                .related
                .take_opening_foreground(attachment.target.window_id());
            if let Some(window) = self
                .core
                .windows
                .iter()
                .find(|w| attachment.target.window_id() == Some(w.window_id))
            {
                if !view.configured {
                    if window.floating_overlay {
                        let work = view.viewer.work_area_rect().unwrap_or([0, 0, 1920, 1080]);
                        let extent =
                            crate::viewport::local_client_extent(window, view.viewer.window_dpi());
                        let origin = self
                            .views
                            .related
                            .overlay_origin(window, &self.core, work, extent);
                        view.viewer
                            .configure_mapping_at(attachment.id, window, Some(origin))?;
                        view.configured = true;
                    } else if let Some(origin) = self.views.related.opening_origin(window) {
                        view.viewer
                            .configure_mapping_at(attachment.id, window, Some(origin))?;
                        view.configured = true;
                    }
                }
                self.views
                    .related
                    .attached_with_resume(&self.core, window, reopening);
            }
            view.background_once = (reopening && !reused_suspended) || related_opening;
            view.reopening_background =
                reopening && !reused_suspended && Some(attachment.id) != next;
            view.related_foreground_once = related_opening;
            view.related_born_foreground = related_born_fg;
            if related_opening
                && !view.viewer.is_floating_overlay()
                && Some(attachment.id) != next
                && self.is_pointer_drag_active()
            {
                view.related_dragging = true;
                view.focus_after_drag = true;
                view.viewer.set_drag_passthrough(true);
            }
            if Some(attachment.id) != next
                && let Some(window) = self
                    .core
                    .windows
                    .iter()
                    .find(|w| Some(w.window_id) == attachment.target.window_id())
            {
                if !view.configured {
                    view.viewer.configure_mapping(attachment.id, window)?;
                    view.configured = true;
                } else if window.fullscreen {
                    view.viewer.sync_app_fullscreen(window)?;
                }
                view.viewer.title(&window.title)?;
                if self.core.window_mode_control
                    && !window.transient_popup
                    && !window.floating_overlay
                {
                    if window.fullscreen {
                        view.restored_hint_maximized = None;
                        view.modes.accept_remote_normal();
                    } else {
                        view.modes.observe(window.mode, false);
                        if let Some(desired_max) = view.restored_hint_maximized.take()
                            && !desired_max
                            && window.mode == Some(anyremote_session::WindowMode::Maximized)
                        {
                            view.modes.local(
                                anyremote_session::WindowMode::Maximized,
                                anyremote_session::WindowMode::Normal,
                            );
                        }
                    }
                }
                if let Some(observer) = &self.observer
                    && !window.transient_popup
                    && !window.floating_overlay
                {
                    observer(EmbeddedEvent::Presenting {
                        app_id: window.app_id,
                        app_group_id: window.app_group_id.clone(),
                        window_id: window.window_id,
                        hwnd: view.viewer.hwnd().0 as isize,
                    });
                }
                // Selection is confirmed separately. Showing a second window
                // must never start sending it input before the selection ACK.
                if !self.defer_window_focus {
                    if view.viewer.is_floating_overlay() {
                        view.viewer.show_background_topmost();
                    } else {
                        view.viewer.show_background();
                    }
                    view.background_once = false;
                } else if view.background_once
                    && view.viewer.restore_minimized_background(window.minimized)
                {
                    // An iconic source need not produce a video frame.
                    view.background_once = false;
                }
            }
            self.views.parked.insert(attachment.id, view);
        }
        if let Some(carrier_id) = retained_carrier_id {
            if self.view.gesture_carrier.is_none() {
                if self.views.carrier_origin_app_id.is_none() {
                    self.views.carrier_origin_app_id = self
                        .pointer_route
                        .source_header()
                        .and_then(|h| h.mapping.window())
                        .and_then(|(wid, _, _)| {
                            self.core.windows.iter().find(|w| w.window_id == wid)
                        })
                        .map(|w| w.app_id);
                }
                if let Some(landing) = self.pointer_route.last_landing_attachment() {
                    self.views.last_drag_landing = Some(landing);
                }
                self.view.gesture_carrier = self.view.attachment.take();
                self.views.routes.retain(|id| id != carrier_id && live(id));
                self.view
                    .frames
                    .lock()
                    .expect("frame queue poisoned")
                    .clear();
                let _ = self.view.video.clear(true);
                self.ime = Default::default();
                crate::native_ime::sync(self.view.viewer.surface_hwnd(), None, None, None);
                self.view.viewer.enter_capture_carrier_mode();
            }
            return Ok(false);
        }
        if !changed {
            return Ok(false);
        }

        let was_carrier = self.view.gesture_carrier.take().is_some();
        if was_carrier {
            self.promote_post_drag_focus();
            self.views.carrier_origin_app_id = None;
            self.views.last_drag_landing = None;
        }
        self.cancel_pointer_gesture();
        crate::native_ime::sync(self.view.viewer.surface_hwnd(), None, None, None);
        let mut next_view = match next {
            Some(id) => self
                .views
                .parked
                .remove(&id)
                .context("selected view is missing")?,
            None => self.views.idle.take().context("idle viewer is missing")?,
        };
        next_view.related_dragging = false;
        next_view.focus_after_drag = false;
        next_view.viewer.set_drag_passthrough(false);
        next_view.viewer.exit_capture_carrier_mode();
        let mut previous = std::mem::replace(&mut self.view, next_view);
        if !was_carrier {
            // Never restore a normal GDI region on a dying capture carrier
            // right before Drop/DestroyWindow, or DWM flashes a black frame
            // over the surviving sibling window underneath.
            previous.viewer.exit_capture_carrier_mode();
        }
        self.views.native_selection_retries = 0;
        match previous.attachment {
            Some(id) if allowed && self.core.retained.contains_key(&id) => {
                if previous.viewer.is_transient_popup() {
                    self.views.close_requests.insert(id);
                }
                self.views.parked.insert(id, previous);
            }
            Some(id) if uac_suspending => {
                if let Some(target) = self.views.resume.target_for_old_attachment(id) {
                    previous.attachment = None;
                    previous.selection_press = None;
                    previous.layout = None;
                    previous.parked_presentation = viewport_state::Presentation::Unrestricted;
                    let _ = previous.video.suspend();
                    previous.viewer.suspend_mapping();
                    self.views.suspended.insert(target, previous);
                }
            }
            Some(_) => {
                if let Some(observer) = &self.observer
                    && let Some(conn) = self.core.connection_id
                {
                    Self::report_slot_position(observer.as_ref(), conn, &mut previous);
                }
            }
            None if was_carrier => {}
            None => self.views.idle = Some(previous),
        }
        self.ime = Default::default();
        self.shown = None;
        self.reported_attachment = None;
        self.viewport = Default::default();
        self.restoration = None;
        self.desktop_picture = None;
        self.caption_menu = None;
        let focused = self.view.viewer.has_input_focus();
        self.transient_popup_focused = self.view.viewer.is_transient_popup() && focused;
        self.core.input.focus(focused);
        if focused {
            self.reconcile_keyboard_blockers("view_switch");
        }
        Ok(true)
    }

    pub(super) fn native_for_view(&mut self, owner: u64, event: viewer::Event) -> Result<()> {
        if matches!(
            event,
            viewer::Event::Focus(_)
                | viewer::Event::Button(_, _, true)
                | viewer::Event::Pointer(viewer::PointerSample {
                    phase: anyremote_session::PointerPhase::Down,
                    ..
                })
        ) {
            self.finish_drop_focus()?;
        }
        if self.capture_drop_key(owner, &event) {
            return Ok(());
        }
        if matches!(event, viewer::Event::DisplayTopologyChanged) {
            if self.observer.is_some() {
                // Debounce WM_DISPLAYCHANGE across all mapped windows so
                // monitor handles, work areas, and DPIs settle before the
                // launcher resolves and reapplies per-topology placements.
                self.pending_topology_notify_at =
                    Some(Instant::now() + std::time::Duration::from_millis(300));
            }
            return Ok(());
        }
        if self.observer.is_some() && matches!(event, viewer::Event::DismissPopup) {
            let slot = std::iter::once(&self.view)
                .chain(self.views.parked.values())
                .find(|slot| slot.viewer.id() == owner && slot.viewer.is_transient_popup());
            if let Some(id) = slot.and_then(|s| s.attachment) {
                if owner == self.view.viewer.id() {
                    self.transient_popup_focused = false;
                }
                self.views.close_requests.insert(id);
            }
            return Ok(());
        }
        if self.observer.is_some() && matches!(event, viewer::Event::Close) {
            if let Some(target) = self
                .views
                .suspended
                .iter()
                .find_map(|(&target, slot)| (slot.viewer.id() == owner).then_some(target))
            {
                self.views.suspended.remove(&target);
                self.views.resume.drop_target(target);
                return Ok(());
            }
            let slot = std::iter::once(&self.view)
                .chain(self.views.parked.values())
                .find(|slot| slot.viewer.id() == owner);
            if let Some(id) = slot.and_then(|s| s.attachment) {
                if slot.is_some_and(|s| s.viewer.is_transient_popup()) {
                    if owner == self.view.viewer.id() {
                        self.transient_popup_focused = false;
                    }
                    self.views.close_requests.insert(id);
                } else if self
                    .core
                    .retained
                    .get(&id)
                    .is_some_and(|a| a.target.window_id().is_some())
                {
                    // Clicking the local viewer's close button (`×`) unmaps/detaches the
                    // local view without closing the remote application window.
                    self.views.close_requests.insert(id);
                    self.views.related.closing(&self.core, id);
                } else {
                    self.views.close_requests.insert(id);
                }
            }
            return Ok(());
        }
        if owner == self.view.viewer.id() {
            if matches!(event, viewer::Event::Focus(false)) {
                // A user can leave and reenter the same HWND before the next
                // catalog drain. The new focus must earn its own baseline.
                self.views.follow = ForegroundFollow::default();
                self.view.modes.lost_focus();
            }
            if matches!(event, viewer::Event::Pointer(_)) {
                return self.native(event);
            }
            let arranging = self.views.layout.pending() && self.core.remote_allowed();
            let awaiting_input = self.core.input.focused()
                && (!self.core.input.synchronized() || self.core.input.arming())
                && !self.core.is_desktop()
                && !self.core.input.click_in_progress()
                && self.core.remote_allowed()
                && !self.pointer_route.holds_pointer_focus();
            if self.view.capture_selection_press(
                &event,
                arranging || awaiting_input,
                self.core.mapped_pointer_gestures,
            ) {
                if arranging && let Some(press) = &mut self.view.selection_press {
                    press.waiting_for_layout = true;
                }
                // `SelectionPress::observe` consumes idle moves without storing
                // them while `held` is empty (e.g., after click UP or key press
                // while activation is still completing). Buffer the latest
                // coordinate so `flush_focused_move` delivers it right after
                // `SelectionPress` replays.
                match &event {
                    viewer::Event::Move(sample) if sample.buttons == 0 && sample.contact == 0 => {
                        if let Some(header) = self.view.video.header()
                            && let Some(point) = sample
                                .in_frame(header)
                                .filter(|p| in_view(*p, header.size, &header.mapping))
                        {
                            self.pending_hover = None;
                            self.pending_focused_move = Some(point);
                        }
                    }
                    viewer::Event::Button(_, _, true) => {
                        self.pending_hover = None;
                        self.pending_focused_move = None;
                    }
                    _ => {}
                }
                return Ok(());
            }
            if self.observer.is_some() && matches!(event, viewer::Event::Unmap) {
                if let Some(id) = self.view.attachment {
                    self.views.close_requests.insert(id);
                    self.views.related.closing(&self.core, id);
                }
                return Ok(());
            }
            return self.native(event);
        }
        let Some((&id, view)) = self
            .views
            .parked
            .iter_mut()
            .find(|(_, v)| v.viewer.id() == owner)
        else {
            return Ok(());
        };
        // Windows may already have focused this parked HWND while a prior
        // selection was busy. A new physical press needs no second focus edge.
        if self.core.remote_allowed()
            && view.viewer.has_input_focus()
            && (matches!(event, viewer::Event::Button(_, _, true))
                || matches!(
                    event,
                    viewer::Event::Pointer(viewer::PointerSample {
                        phase: anyremote_session::PointerPhase::Down,
                        ..
                    })
                )
                || matches!(event, viewer::Event::Key(key) if key.down && !key.repeat))
            && self.views.native_selection != Some(id)
        {
            self.views.focus_request = Some(id);
        }
        let selecting =
            self.views.focus_request == Some(id) || self.views.native_selection == Some(id);
        if view.capture_selection_press(
            &event,
            selecting && self.core.remote_allowed(),
            self.core.mapped_pointer_gestures,
        ) {
            if self.views.layout.pending()
                && let Some(press) = &mut view.selection_press
            {
                press.waiting_for_layout = true;
            }
            return Ok(());
        }
        match event {
            viewer::Event::WindowMode {
                attachment,
                previous,
                current,
            } if self.core.window_mode_control && id == attachment => {
                view.modes.local(previous, current);
                if (view.viewer.has_input_focus()
                    || (current == anyremote_session::WindowMode::Normal
                        && view.viewer.is_foreground()))
                    && !selecting
                {
                    self.views.focus_request = Some(id);
                }
            }
            viewer::Event::Viewport { attachment, .. }
                if id == attachment && view.viewer.in_remote_resize() && !selecting =>
            {
                self.views.focus_request = Some(id);
            }
            viewer::Event::Focus(true) if view.viewer.has_input_focus() => {
                self.views.focus_request = Some(id);
                self.views.native_selection_retries = 0;
                for slot in self.views.parked.values_mut() {
                    slot.focus_after_drag = false;
                }
            }
            viewer::Event::Focus(false) => {
                view.modes.lost_focus();
                if view.viewer.is_transient_popup() {
                    self.views.close_requests.insert(id);
                }
            }
            viewer::Event::Unmap => {
                self.views.close_requests.insert(id);
                self.views.related.closing(&self.core, id);
            }
            viewer::Event::Move(sample) => {
                if let Some(header) = view.video.header().cloned() {
                    return self.queue_unfocused_hover(id, &header, sample);
                }
            }
            viewer::Event::Wheel(sample, delta, horizontal) => {
                if let Some(header) = view.video.header().cloned() {
                    return self.send_unfocused_wheel(id, &header, sample, delta, horizontal);
                }
            }
            viewer::Event::Pointer(sample)
                if self.core.pointer_input && self.core.remote_allowed() =>
            {
                if sample.phase == anyremote_session::PointerPhase::Down {
                    self.views.focus_request = Some(id);
                    self.pending_touch_replay.retain(|(att, _, _)| *att == id);
                }
                if sample.phase == anyremote_session::PointerPhase::Down
                    || self
                        .pending_touch_replay
                        .iter()
                        .any(|(att, _, _)| *att == id)
                {
                    if self.pending_touch_replay.len() >= 32 {
                        self.pending_touch_replay.pop_front();
                    }
                    self.pending_touch_replay
                        .push_back((id, sample, Instant::now()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn flush_selection_press(&mut self) -> Result<()> {
        if self.view.selection_press.is_some() {
            self.sync_mapped_layout()?;
            if self.views.layout.pending()
                && let Some(press) = &mut self.view.selection_press
            {
                press.waiting_for_layout = true;
            }
        }
        if self.views.layout.pending() || !self.input_geometry_ready() {
            return Ok(());
        }
        let Some(press) = self.view.selection_press.as_mut() else {
            return Ok(());
        };
        let now = Instant::now();
        let Some(frame) = self.view.video.header().filter(|f| {
            self.view.viewer.has_input_focus()
                && self.core.input.focused()
                && self.core.accepts_view_frame(f)
                && press.matches(f, now)
        }) else {
            self.view.selection_press = None;
            return Ok(());
        };
        if !self.core.input.synchronized() && !self.core.input.arming() && !press.requested_focus {
            // Selection can finish without another WM_SETFOCUS or viewport
            // change. Arm once for the user's pending input on this HWND.
            press.requested_focus = true;
            return self.activate(0);
        }
        if press.starts_with_key() && self.core.input.arming() {
            if !self.core.input.needs_activation_click() {
                return Ok(());
            }
            // A denied activation describes an earlier sample. During a
            // drop the application can acquire foreground just after it.
            // Ask the Host once to verify the now-foreground window and
            // establish a fresh keyboard epoch before consuming these keys.
            if self.core.foreground() && !press.rechecked_foreground {
                press.rechecked_foreground = true;
                return self.activate(0);
            }
            // While the OS has not granted input, keep waiting for the
            // foreground event or a real activation click until expiry.
            if !press.discard_before_click() {
                return Ok(());
            }
        }
        if !self
            .core
            .input
            .selection_hit_ready(frame, &self.core.windows)
        {
            return Ok(());
        }
        let press = self
            .view
            .selection_press
            .take()
            .expect("checked pending selection");
        if let Some(events) = press.events(frame, now) {
            self.replay_selection_events(events)?;
        }
        Ok(())
    }

    pub(super) fn replay_selection_events(
        &mut self,
        events: impl IntoIterator<Item = viewer::Event>,
    ) -> Result<()> {
        // Hold any post-click trailing move across the replay loop so a
        // replayed Button DOWN cannot flush it out-of-order ahead of the click
        // or wipe it before Button UP finishes.
        let trailing_move = self.pending_focused_move.take();
        for event in events {
            self.native(event)?;
        }
        if let Some(point) = trailing_move
            && self.pending_focused_move.is_none()
        {
            if matches!(self.pointer_route, PointerRoute::Hit { .. })
                || self.released_input.is_some()
            {
                self.physical_input(PhysicalInput::Pointer(Pointer::Move(point), 0, None))?;
            } else if self.core.input.arming() && self.core.input.click_in_progress() {
                if let Some(live) = self.view.video.header().cloned() {
                    self.forward_pointer(&live, Pointer::Move(point))?;
                }
            } else if self.mapped_input.has_pending()
                || (!self.drag.held() && !self.core.input.has_pressed_buttons())
            {
                self.pending_hover = None;
                self.pending_focused_move = Some(point);
                self.flush_focused_move()?;
            }
        }
        Ok(())
    }

    pub(super) fn forget_selection_presses(&mut self) {
        self.view.selection_press = None;
        for view in self.views.parked.values_mut() {
            view.selection_press = None;
        }
    }

    pub(in crate::client) fn host_view_busy(&self) -> bool {
        self.views.layout.pending()
            || self.viewport.pending.is_some()
            || self.restoration.as_ref().is_some_and(|r| !r.failed)
            || self.core.input.activation_in_flight()
            || std::iter::once(&self.view)
                .chain(self.views.parked.values())
                .any(|s| s.modes.in_flight())
    }

    pub(in crate::client) fn defer_api_view(
        &mut self,
        id: u64,
        connection_id: u64,
        action: ViewAction,
        background_restore: bool,
    ) {
        self.views.deferred_api_view = Some(DeferredViewRequest {
            id,
            connection_id,
            action,
            background_restore,
        });
    }

    pub(in crate::client) fn reject_deferred_api_view(&mut self, message: impl Into<String>) {
        if let Some(req) = self.views.deferred_api_view.take()
            && let Some(observer) = &self.observer
        {
            observer(EmbeddedEvent::Reply {
                id: req.id,
                result: Err(message.into()),
            });
        }
    }

    pub(super) fn flush_view_requests(&mut self) -> Result<()> {
        self.finish_drop_focus()?;
        self.finish_related_drags();
        self.follow_foreground();
        if !self.core.remote_allowed() {
            self.forget_selection_presses();
            self.reject_deferred_api_view("remote control is not active");
            self.views.close_requests.clear();
            self.views.background_restores.clear();
            self.views.focus_request = None;
            self.views.native_selection = None;
            return Ok(());
        }
        if self.core.view_transition() || self.core.switching.busy() || self.host_view_busy() {
            return Ok(());
        }
        if let Some(req) = self.views.deferred_api_view.take() {
            self.views.resume.apply_view_action(req.action, &self.core);
            if req.background_restore
                && let ViewAction::OpenWindow(window_id) = req.action
            {
                self.views.background_restores.insert(window_id);
            }
            if let Err(error) =
                self.core
                    .request_view(req.id, req.connection_id, req.action, Instant::now())
            {
                if req.background_restore
                    && let ViewAction::OpenWindow(window_id) = req.action
                {
                    self.views.background_restores.remove(&window_id);
                }
                if let Some(observer) = &self.observer {
                    observer(EmbeddedEvent::Reply {
                        id: req.id,
                        result: Err(error.to_string()),
                    });
                }
            }
            return Ok(());
        }
        self.views.native_selection = None;
        // A rejected SelectView leaves this HWND parked. Its original click
        // may never be delivered on a later independent selection.
        for (&id, view) in &mut self.views.parked {
            if self.views.focus_request != Some(id) {
                view.selection_press = None;
            }
        }
        self.views
            .close_requests
            .retain(|id| self.core.retained.contains_key(id));
        let action = if let Some(id) = self.views.close_requests.pop_first() {
            ViewAction::Close(id)
        } else if !self.core.releasing_view()
            && !self.is_pointer_drag_active()
            && let Some(id) = self.views.focus_request.take().filter(|id| {
                self.views
                    .parked
                    .get(id)
                    .is_some_and(|v| v.viewer.has_input_focus())
            })
        {
            self.views.native_selection = Some(id);
            ViewAction::Select(id)
        } else {
            return Ok(());
        };
        self.views.resume.apply_view_action(action, &self.core);
        self.core.request_native_view(action, Instant::now())
    }

    pub(super) fn publish_visible_parked_presentations(&mut self) {
        for (id, view) in &mut self.views.parked {
            if !view.picture.unrestricted() || !view.viewer.is_visible() {
                continue;
            }
            let Some(window_id) = self
                .core
                .retained
                .get(id)
                .and_then(|a| a.target.window_id())
            else {
                continue;
            };
            if self
                .core
                .windows
                .iter()
                .any(|w| w.window_id == window_id && !w.transient_popup && !w.floating_overlay)
            {
                let mapping_id = view.video.header().map_or(0, |h| h.mapping_id);
                view.picture.present_background(mapping_id);
            }
        }
    }

    pub(super) fn tick_parked(&mut self) -> Result<bool> {
        self.finish_related_drags();
        let local_viewer_foreground = self.view.viewer.is_foreground()
            || self.views.parked.values().any(|v| v.viewer.is_foreground());
        let selected_hwnd = self.view.viewer.hwnd();
        let foreground_root = crate::window_catalog::foreground_root(&self.core.windows);
        let drag_active = self.is_pointer_drag_active();
        let defer_focus = drag_active || self.core.view_transition();
        let mut defer_foreground_follow = false;
        let mut hevc_downgrade = false;
        let mut ready = false;
        for (id, view) in &mut self.views.parked {
            let Some(attachment) = self
                .core
                .retained
                .get(id)
                .filter(|_| self.core.remote_allowed())
            else {
                continue;
            };
            if attachment.target.window_id().is_none() && !view.configured {
                // The desktop's first frame belongs on its configured monitor
                // surface. Keep early media queued until selection sizes the HWND.
                continue;
            }
            let update = view
                .video
                .tick(Some(attachment), &view.viewer, view.parked_presentation)
                .inspect_err(|error| view.picture.fail(&error.to_string()))?;
            hevc_downgrade |= update.hevc_decode_failed;
            if update.presented
                && let Some(header) = view.video.header()
                && self.core.accepts_view_frame(header)
            {
                view.viewer.surface_presented();
                let live_rect = match &header.mapping {
                    anyremote_session::media::ViewMapping::Window {
                        window_id,
                        geometry,
                        ..
                    } => self
                        .views
                        .related
                        .project_client_rect(*window_id, geometry.client),
                    _ => None,
                };
                let recovered =
                    std::mem::take(&mut view.background_once) && view.picture.unrestricted();
                let requested = view.picture.presented(header);
                if view.related_dragging && drag_active {
                    if recovered || requested {
                        let _ = std::mem::take(&mut view.related_born_foreground);
                        let _ = std::mem::take(&mut view.related_foreground_once);
                        let _ = std::mem::take(&mut view.reopening_background);
                        // Show the live torn-off sibling visibly above the drag source
                        // at its current position without stealing focus or capture.
                        view.viewer.show_above_noactivate(live_rect);
                        defer_foreground_follow = true;
                    } else if let Some(rect) = live_rect {
                        view.viewer.reposition_related_client(rect, false);
                    }
                } else if (recovered || requested) && self.defer_window_focus {
                    let born_fg = std::mem::take(&mut view.related_born_foreground);
                    let focus_related = std::mem::take(&mut view.related_foreground_once)
                        && (born_fg
                            || attachment
                                .target
                                .window_id()
                                .is_some_and(|wid| foreground_root == Some(wid)))
                        && (local_viewer_foreground
                            || crate::uac_view::take_recent_uac_foreground_handoff());
                    let below_selected = std::mem::take(&mut view.reopening_background);
                    if view.viewer.is_floating_overlay() {
                        if !view.viewer.is_no_activate_overlay() && focus_related && !defer_focus {
                            view.viewer.show_mapping();
                        } else {
                            view.viewer.show_background_topmost();
                        }
                    } else if focus_related && !defer_focus {
                        view.viewer.show_mapping();
                    } else if focus_related {
                        // Never steal local capture from an active pointer drag
                        // (such as a browser tab tear-out). Show the related window
                        // passively and let follow_foreground activate it on UP.
                        view.viewer.show_background_if_hidden();
                        defer_foreground_follow = true;
                    } else if below_selected {
                        view.viewer.show_background_below_if_hidden(selected_hwnd);
                    } else {
                        view.viewer.show_background_if_hidden();
                    }
                }
                if view.picture.unrestricted() && view.viewer.is_visible() {
                    view.picture.present_background(header.mapping_id);
                }
            }
            if let Some(revision) = update.keyframe {
                self.core.request_view_keyframe(*id, Instant::now())?;
                view.video.mark_keyframe_requested(revision);
            }
            ready |= view.video.has_decoded_result()
                || (view.video.can_submit()
                    && view.frames.lock().expect("frame queue poisoned").len() != 0);
        }
        if defer_foreground_follow {
            self.views.follow.changed = true;
        }
        if hevc_downgrade {
            crate::log_diagnostic(
                "HEVC runtime decode failed on parked view; automatically downgrading session to H.264",
            );
            self.core.downgrade_video_to_h264(Instant::now())?;
        }
        Ok(ready)
    }

    pub(super) fn report_slot_position(
        observer: &dyn Fn(EmbeddedEvent),
        connection_id: u64,
        slot: &mut ViewSlot,
    ) {
        let Some(window_id) = slot.window_id else {
            return;
        };
        if !slot.viewer.is_visible()
            || slot.viewer.in_modal_loop()
            || slot.viewer.is_floating_overlay()
            || slot.viewer.is_transient_popup()
            || slot.viewer.is_desktop_fullscreen()
        {
            return;
        }
        let Some(pos) = slot.viewer.position() else {
            return;
        };
        let placement = crate::embedded::MappedWindowPlacement {
            bounds: pos.bounds,
            maximized: pos.maximized,
            minimized: pos.minimized,
        };
        if slot.last_reported_placement == Some(placement) {
            return;
        }
        slot.last_reported_placement = Some(placement);
        observer(EmbeddedEvent::WindowPositionChanged {
            connection_id,
            window_id,
            placement,
        });
    }

    pub(super) fn report_mapped_positions(&mut self) {
        if self.pending_topology_notify_at.is_some()
            || self
                .suppress_position_report_until
                .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        let Some(observer) = self.observer.clone() else {
            return;
        };
        let Some(connection_id) = self.core.connection_id else {
            return;
        };
        Self::report_slot_position(observer.as_ref(), connection_id, &mut self.view);
        for slot in self.views.parked.values_mut() {
            Self::report_slot_position(observer.as_ref(), connection_id, slot);
        }
    }
}

impl ViewSlot {
    fn capture_selection_press(
        &mut self,
        event: &viewer::Event,
        selecting: bool,
        mapped: bool,
    ) -> bool {
        if let Some(press) = self.selection_press.as_mut() {
            if self.viewer.has_input_focus()
                && self
                    .video
                    .header()
                    .is_some_and(|frame| press.observe(event, frame, Instant::now()))
            {
                return matches!(
                    event,
                    viewer::Event::Button(..)
                        | viewer::Event::Move(_)
                        | viewer::Event::Key(_)
                        | viewer::Event::Wheel(..)
                );
            }
            self.selection_press = None;
        } else if selecting
            && self.viewer.has_input_focus()
            && let Some(frame) = self.video.header()
        {
            let now = Instant::now();
            self.selection_press = match *event {
                viewer::Event::Button(point, button, true) => {
                    viewer::SelectionPress::start(point, button, mapped, frame, now)
                }
                viewer::Event::Key(key) if key.down && !key.repeat => {
                    viewer::SelectionPress::from_key(key, mapped, frame, now)
                }
                _ => None,
            };
            return self.selection_press.is_some();
        }
        false
    }
}

#[cfg(test)]
mod follow_tests {
    use super::ForegroundFollow;

    #[test]
    fn source_release_can_precede_or_follow_the_foreground_edge() {
        for release_first in [false, true] {
            let mut follow = ForegroundFollow::default();
            follow.update(Some(4), true);
            if release_first {
                follow.update(Some(4), false);
            }
            follow.observe(Some(4));
            follow.update(Some(4), false);
            assert!(std::mem::take(&mut follow.changed));
            assert!(!follow.changed);
        }
    }

    #[test]
    fn focus_loss_and_manual_selection_discard_the_old_edge() {
        let mut follow = ForegroundFollow::default();
        follow.observe(Some(4));
        assert!(!follow.changed);
        follow.update(Some(4), true);
        follow.observe(Some(4));
        follow.update(None, false);
        follow.observe(None);
        follow.update(Some(4), false);
        follow.observe(Some(4));
        assert!(!follow.changed);
        follow.update(Some(4), true);
        follow.observe(Some(4));
        follow.update(Some(5), false);
        assert!(!follow.changed);
        follow.observe(Some(5));
        assert!(!follow.changed);
        follow.update(Some(5), true);
        follow.observe(Some(4));
        assert!(!follow.changed);
    }
}
