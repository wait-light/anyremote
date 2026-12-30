//! Follow new independent roots of mapped application instances. The directory
//! describes relationships; an ordinary authorized Attach grants each view.
use crate::core::{ClientCore, MAX_WINDOW_VIEWS, ViewAction};
use anyremote_session::{RetirementReason, ServerEvent, WindowInfo, WindowRole};
use std::{
    collections::{BTreeSet, VecDeque},
    time::{Duration, Instant},
};

const SOURCE_CLOSE_FOLLOW_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct Instance {
    app: u64,
    process: Option<(u32, u64)>,
}

impl Instance {
    fn of(w: &WindowInfo) -> Self {
        Self {
            app: w.app_id,
            process: w.process_start_time.map(|time| (w.process_id, time)),
        }
    }

    fn includes(self, w: &WindowInfo) -> bool {
        self.app == w.app_id || self.process.is_some_and(|p| Self::of(w).process == Some(p))
    }

    fn mapped(self, core: &ClientCore, except: Option<u64>) -> bool {
        core.retained.values().any(|a| {
            Some(a.id) != except
                && !core.closing_view(a.id)
                && core
                    .windows
                    .iter()
                    .any(|w| a.target.window_id() == Some(w.window_id) && self.includes(w))
        })
    }
}

struct Watch {
    instance: Instance,
    anchor: Option<Anchor>,
    // A hidden root can leave the directory and return with the same ID.
    seen: BTreeSet<u64>,
}

/// Physical client rectangles of one presented source, sampled before the
/// directory can retire it. A tear-out may replace the last root entirely.
#[derive(Clone, Copy)]
pub struct Anchor {
    pub source: [i32; 4],
    pub origin: [i32; 2],
    pub size: [u32; 2],
}

impl Anchor {
    fn project(self, client: [i32; 4]) -> Option<[i32; 2]> {
        let axis = |i: usize| {
            let span = i64::from(self.source[i + 2]) - i64::from(self.source[i]);
            if span <= 0 || self.size[i] == 0 {
                return None;
            }
            let offset = i64::from(client[i]) - i64::from(self.source[i]);
            let pixels = offset.checked_mul(i64::from(self.size[i]))?;
            i32::try_from(i64::from(self.origin[i]).checked_add(pixels / span)?).ok()
        };
        Some([axis(0)?, axis(1)?])
    }
}

#[derive(Default)]
pub struct RelatedWindows {
    scope: Option<(u64, u64)>,
    workspace_displays: bool,
    workspace_origin: [i32; 2],
    twin_bounds: Vec<[i32; 4]>,
    desktop_active: bool,
    desktop_grace_until: Option<Instant>,
    desktop_seen: BTreeSet<u64>,
    twin_seen: BTreeSet<u64>,
    overlay_baseline_ready: bool,
    overlay_seen: BTreeSet<u64>,
    foreground_born: BTreeSet<u64>,
    retried: BTreeSet<u64>,
    last_anchor: Option<Anchor>,
    watches: Vec<Watch>,
    pending: VecDeque<u64>,
    opening: Option<u64>,
}

impl RelatedWindows {
    pub fn remember_anchor(&mut self, source: &WindowInfo, anchor: Anchor) {
        self.last_anchor = Some(anchor);
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|w| w.instance.includes(source))
        {
            watch.anchor = Some(anchor);
        }
    }

    pub fn opening_origin(&self, window: &WindowInfo) -> Option<[i32; 2]> {
        self.is_opening(Some(window.window_id)).then_some(())?;
        self.project_origin(window)
    }

    pub fn project_origin(&self, window: &WindowInfo) -> Option<[i32; 2]> {
        if self.workspace_displays
            && (!window.floating_overlay
                || self.born_on_twin(window)
                || self.twin_bounds.is_empty())
        {
            return Some([
                window.geometry.client[0].saturating_sub(self.workspace_origin[0]),
                window.geometry.client[1].saturating_sub(self.workspace_origin[1]),
            ]);
        }
        if window.floating_overlay {
            return None;
        }
        let anchor = self
            .watches
            .iter()
            .find(|w| w.instance.includes(window))
            .and_then(|w| w.anchor)
            .or(self.last_anchor)?;
        anchor.project(window.geometry.client)
    }

    pub fn overlay_origin(
        &self,
        window: &WindowInfo,
        core: &ClientCore,
        local_work: [i32; 4],
        local_size: [u32; 2],
    ) -> [i32; 2] {
        if let Some(exact) = self.project_origin(window) {
            return exact;
        }
        let rect = window.geometry.window;
        let cx = i64::from(rect[0]) + (i64::from(rect[2]) - i64::from(rect[0])) / 2;
        let cy = i64::from(rect[1]) + (i64::from(rect[3]) - i64::from(rect[1])) / 2;
        let host_display = core
            .displays
            .iter()
            .find(|d| {
                cx >= i64::from(d.bounds[0])
                    && cx < i64::from(d.bounds[2])
                    && cy >= i64::from(d.bounds[1])
                    && cy < i64::from(d.bounds[3])
            })
            .or_else(|| core.displays.iter().find(|d| d.primary))
            .or_else(|| core.displays.first())
            .map(|d| d.bounds);
        if let Some(host_bounds) = host_display {
            project_overlay_origin(rect, host_bounds, local_work, local_size)
        } else {
            let [wl, wt, wr, wb] = local_work;
            let w = i32::try_from(local_size[0])
                .unwrap_or(wr - wl)
                .clamp(1, (wr - wl).max(1));
            let h = i32::try_from(local_size[1])
                .unwrap_or(wb - wt)
                .clamp(1, (wb - wt).max(1));
            [wl + (wr - wl - w) / 2, wt + (wb - wt - h) / 2]
        }
    }

    pub fn project_client_rect(&self, window_id: u64, client: [i32; 4]) -> Option<[i32; 4]> {
        let [origin_x, origin_y] = if self.workspace_displays {
            [
                client[0].saturating_sub(self.workspace_origin[0]),
                client[1].saturating_sub(self.workspace_origin[1]),
            ]
        } else {
            let anchor = self
                .watches
                .iter()
                .find(|w| w.seen.contains(&window_id))
                .and_then(|w| w.anchor)
                .or(self.last_anchor)?;
            anchor.project(client)?
        };
        let width = client[2].checked_sub(client[0])?;
        let height = client[3].checked_sub(client[1])?;
        Some([
            origin_x,
            origin_y,
            origin_x.checked_add(width)?,
            origin_y.checked_add(height)?,
        ])
    }

    pub fn is_opening(&self, id: Option<u64>) -> bool {
        self.opening.is_some() && self.opening == id
    }

    pub fn take_opening_foreground(&mut self, id: Option<u64>) -> bool {
        id.is_some_and(|wid| self.is_opening(Some(wid)) && self.foreground_born.remove(&wid))
    }

    pub fn expects(&self, id: u64) -> bool {
        self.opening == Some(id) || self.pending.contains(&id)
    }

    fn sync(&mut self, core: &ClientCore) -> bool {
        let scope = core
            .connection_id
            .zip(core.windows_session())
            .filter(|(_, grant)| {
                grant.state == anyremote_session::WindowsSessionState::RemoteAllowed
                    && !core.is_desktop()
            })
            .map(|(id, grant)| (id, grant.generation));
        let twin_bounds = if core.workspace_displays
            && !core.exclusive_session
            && core.workspace_origin != [0, 0]
        {
            let [dx, dy] = core.workspace_origin;
            core.client_workspace_monitors
                .iter()
                .map(|m| {
                    [
                        m.bounds[0].saturating_add(dx),
                        m.bounds[1].saturating_add(dy),
                        m.bounds[2].saturating_add(dx),
                        m.bounds[3].saturating_add(dy),
                    ]
                })
                .collect()
        } else {
            Vec::new()
        };
        if self.scope != scope {
            *self = Self {
                scope,
                workspace_displays: core.workspace_displays,
                workspace_origin: core.workspace_origin,
                twin_bounds,
                ..Self::default()
            };
        } else {
            self.workspace_displays = core.workspace_displays;
            self.workspace_origin = core.workspace_origin;
            self.twin_bounds = twin_bounds;
        }
        if !core.remote_allowed() || core.switching.busy() {
            self.pending.clear();
            self.foreground_born.clear();
            self.retried.clear();
            self.opening = None;
            return false;
        }
        scope.is_some()
    }

    fn twin_following(&self, core: &ClientCore, resume_pending: bool, now: Instant) -> bool {
        !core.exclusive_session
            && core.workspace_displays
            && !self.twin_bounds.is_empty()
            && (resume_pending
                || core.retained.keys().any(|&id| !core.closing_view(id))
                || self.desktop_grace_until.is_some_and(|until| now < until))
    }

    fn born_on_twin(&self, w: &WindowInfo) -> bool {
        window_in_bounds(&self.twin_bounds, w)
    }

    fn desktop_following(&self, core: &ClientCore, resume_pending: bool, now: Instant) -> bool {
        core.exclusive_session
            && !core.displays.is_empty()
            && self.desktop_active
            && (resume_pending
                || core.retained.keys().any(|&id| !core.closing_view(id))
                || self.desktop_grace_until.is_some_and(|until| now < until))
    }

    fn enqueue(&mut self, window_id: u64) {
        if self.opening != Some(window_id)
            && !self.pending.contains(&window_id)
            && self.pending.len() < MAX_WINDOW_VIEWS
        {
            self.pending.push_back(window_id);
        }
    }

    /// Called only after the Host has attached this root. Subsequent native
    /// retirements do not end the watch: the application can briefly own no
    /// mapped HWND while recreating one. A deliberate last close ends it.
    #[cfg(test)]
    pub fn attached(&mut self, core: &ClientCore, w: &WindowInfo) {
        self.attached_with_resume(core, w, false);
    }

    pub fn attached_with_resume(&mut self, core: &ClientCore, w: &WindowInfo, reopening: bool) {
        if !self.sync(core) || w.role != WindowRole::Independent {
            return;
        }
        if w.floating_overlay {
            self.overlay_seen.insert(w.window_id);
            return;
        }
        if core.retained.len() == 1 && !reopening && !self.is_opening(Some(w.window_id)) {
            self.watches.clear();
            self.pending.clear();
            self.desktop_seen.clear();
            self.twin_seen.clear();
            self.foreground_born.clear();
            self.retried.clear();
            self.desktop_active = false;
            self.desktop_grace_until = None;
        }
        if core.exclusive_session && !core.displays.is_empty() {
            if !self.desktop_active {
                self.desktop_seen = core.windows.iter().map(|win| win.window_id).collect();
                self.desktop_active = true;
            }
            self.desktop_seen.insert(w.window_id);
            self.desktop_grace_until = None;
        } else if core.workspace_displays {
            if self.twin_seen.is_empty() {
                self.twin_seen = core.windows.iter().map(|win| win.window_id).collect();
            }
            self.twin_seen.insert(w.window_id);
            self.desktop_grace_until = None;
        }
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|watch| watch.instance.includes(w) || watch.seen.contains(&w.window_id))
        {
            watch.instance.app = w.app_id;
            watch.seen.insert(w.window_id);
            return;
        }
        if self.watches.len() == MAX_WINDOW_VIEWS {
            // Prefer live mappings when the user opens another instance.
            let Some(index) = self
                .watches
                .iter()
                .position(|watch| !watch.instance.mapped(core, None))
            else {
                return;
            };
            self.watches.remove(index);
        }
        let instance = Instance::of(w);
        let seen = core
            .windows
            .iter()
            .filter(|w| instance.includes(w))
            .map(|w| w.window_id)
            .collect();
        self.watches.push(Watch {
            instance,
            seen,
            anchor: None,
        });
    }

    /// Queue an existing unmapped independent window that just acquired remote
    /// foreground while the user was interacting with a mapped window (for
    /// example, double-clicking a `.txt` file in Explorer handing off to an
    /// already-running background Notepad instance).
    pub fn queue_activated(
        &mut self,
        core: &ClientCore,
        window: &WindowInfo,
        now: Instant,
    ) -> bool {
        if !self.sync(core)
            || !self.desktop_following(core, false, now)
            || window.role != WindowRole::Independent
            || window.transient_popup
            || !window.visible
            || window.minimized
            || core
                .retained
                .values()
                .any(|a| a.target.window_id() == Some(window.window_id))
        {
            return false;
        }
        self.desktop_seen.insert(window.window_id);
        self.foreground_born.insert(window.window_id);
        self.enqueue(window.window_id);
        self.expects(window.window_id)
    }

    fn observe_root(
        &mut self,
        w: &WindowInfo,
        desktop_following: bool,
        twin_following: bool,
        from_opened: bool,
    ) {
        if w.floating_overlay && w.role == WindowRole::Independent && !w.transient_popup {
            if from_opened {
                self.overlay_baseline_ready = true;
            }
            if self.overlay_baseline_ready && self.overlay_seen.insert(w.window_id) {
                if w.foreground && !w.no_activate {
                    self.foreground_born.insert(w.window_id);
                }
                self.enqueue(w.window_id);
            }
            return;
        }
        let mut matched = false;
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|watch| watch.instance.includes(w))
        {
            matched = watch.seen.insert(w.window_id);
        }
        if desktop_following {
            matched |= self.desktop_seen.insert(w.window_id);
        } else if twin_following && self.twin_seen.insert(w.window_id) && self.born_on_twin(w) {
            matched = true;
        }
        if matched && w.role == WindowRole::Independent && !w.transient_popup {
            if w.foreground {
                self.foreground_born.insert(w.window_id);
            }
            self.enqueue(w.window_id);
        }
    }

    pub fn on_desktop_ready(&mut self, core: &ClientCore, resume_pending: bool, now: Instant) {
        if !self.sync(core) {
            return;
        }
        if !self.overlay_baseline_ready && !core.windows.is_empty() {
            for w in &core.windows {
                if w.floating_overlay {
                    self.overlay_seen.insert(w.window_id);
                }
            }
            self.overlay_baseline_ready = true;
        }
        if self.watches.is_empty() && !self.desktop_active {
            return;
        }
        if self.desktop_active && resume_pending {
            self.desktop_grace_until = Some(now + SOURCE_CLOSE_FOLLOW_GRACE);
        }
        let desktop_following = self.desktop_following(core, resume_pending, now);
        let twin_following = self.twin_following(core, resume_pending, now);
        for w in &core.windows {
            // After a temporary desktop interruption (such as UAC), only auto-map
            // genuinely new foreground elevated windows, watched app windows, or
            // new floating overlays. Absorb all other non-foreground background
            // windows into the seen baseline so pre-existing unmapped desktop
            // windows can never burst open all at once after UAC closes.
            let watched = self.watches.iter().any(|watch| watch.instance.includes(w));
            let new_foreground = w.foreground
                && w.visible
                && !w.minimized
                && w.role == WindowRole::Independent
                && !w.transient_popup;
            if w.floating_overlay || watched || new_foreground {
                self.observe_root(w, desktop_following, twin_following, false);
            } else {
                if desktop_following {
                    self.desktop_seen.insert(w.window_id);
                }
                if twin_following {
                    self.twin_seen.insert(w.window_id);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn observe(&mut self, core: &ClientCore, event: &ServerEvent) {
        self.observe_with_resume(core, event, false, Instant::now());
    }

    pub fn observe_with_resume(
        &mut self,
        core: &ClientCore,
        event: &ServerEvent,
        resume_pending: bool,
        now: Instant,
    ) {
        if !self.sync(core) {
            return;
        }
        if !self.overlay_baseline_ready {
            if let ServerEvent::Windows { windows, .. } = event {
                for w in windows {
                    if w.floating_overlay {
                        self.overlay_seen.insert(w.window_id);
                    }
                }
                self.overlay_baseline_ready = true;
            } else if !core.windows.is_empty() {
                for w in &core.windows {
                    if w.floating_overlay {
                        self.overlay_seen.insert(w.window_id);
                    }
                }
                self.overlay_baseline_ready = true;
            }
        }
        if core.exclusive_session
            && let ServerEvent::Displays { displays, .. } = event
            && !displays.is_empty()
            && !self.desktop_active
            && (resume_pending || core.retained.keys().any(|&id| !core.closing_view(id)))
        {
            self.desktop_seen = core.windows.iter().map(|win| win.window_id).collect();
            self.desktop_active = true;
            self.desktop_grace_until = None;
        }
        if let ServerEvent::AttachmentRetired {
            attachment,
            reason: RetirementReason::SourceClosed,
            ..
        } = event
            && self.desktop_active
            && !core
                .retained
                .keys()
                .any(|&id| id != *attachment && !core.closing_view(id))
        {
            self.desktop_grace_until = Some(now + SOURCE_CLOSE_FOLLOW_GRACE);
        }
        let desktop_following = self.desktop_following(core, resume_pending, now);
        let twin_following = self.twin_following(core, resume_pending, now);
        match event {
            ServerEvent::WindowOpened { window } => {
                self.observe_root(window, desktop_following, twin_following, true)
            }
            ServerEvent::WindowChanged { window, .. } => {
                if window.foreground && !window.no_activate && self.expects(window.window_id) {
                    self.foreground_born.insert(window.window_id);
                }
            }
            ServerEvent::Windows { windows, .. } => {
                for w in windows {
                    self.observe_root(w, desktop_following, twin_following, false);
                }
            }
            ServerEvent::WindowClosed { window_id } => {
                self.pending.retain(|id| id != window_id);
                self.overlay_seen.remove(window_id);
                self.foreground_born.remove(window_id);
                self.retried.remove(window_id);
            }
            ServerEvent::Error { request_id, .. } => {
                if let Some(window_id) = core.pending_native_open(request_id.get())
                    && self.can_retry_live_window(
                        core,
                        window_id,
                        desktop_following,
                        twin_following,
                    )
                    && self.retried.insert(window_id)
                {
                    if self.opening == Some(window_id) {
                        self.opening = None;
                    }
                    self.enqueue(window_id);
                }
            }
            ServerEvent::AttachmentRetired {
                attachment,
                reason: RetirementReason::Failure(_),
                ..
            } => {
                if let Some(window_id) = core
                    .retained
                    .get(attachment)
                    .and_then(|a| a.target.window_id())
                    && self.can_retry_live_window(
                        core,
                        window_id,
                        desktop_following,
                        twin_following,
                    )
                    && self.retried.insert(window_id)
                {
                    if self.opening == Some(window_id) {
                        self.opening = None;
                    }
                    self.enqueue(window_id);
                }
            }
            _ => {}
        }
    }

    fn can_retry_live_window(
        &self,
        core: &ClientCore,
        window_id: u64,
        desktop_following: bool,
        twin_following: bool,
    ) -> bool {
        core.windows.iter().any(|w| {
            w.window_id == window_id
                && w.role == WindowRole::Independent
                && w.visible
                && !w.minimized
                && (w.floating_overlay
                    || desktop_following
                    || (twin_following && self.born_on_twin(w))
                    || self.watches.iter().any(|watch| watch.instance.includes(w)))
        })
    }

    pub fn closing(&mut self, core: &ClientCore, attachment: u64) {
        let source = core.retained.get(&attachment).and_then(|a| {
            core.windows
                .iter()
                .find(|w| a.target.window_id() == Some(w.window_id))
        });
        if source.is_some_and(|w| w.floating_overlay) {
            return;
        }
        let has_other_live = core
            .retained
            .keys()
            .any(|&id| id != attachment && !core.closing_view(id));
        if !has_other_live {
            self.desktop_active = false;
            self.desktop_grace_until = None;
            self.desktop_seen.clear();
            self.twin_seen.clear();
            self.retried.clear();
            self.pending.clear();
        }
        let Some(source) = source else {
            return;
        };
        self.watches.retain(|watch| {
            !watch.instance.includes(source) || watch.instance.mapped(core, Some(attachment))
        });
    }

    #[cfg(test)]
    pub fn advance(&mut self, core: &mut ClientCore, now: Instant) -> anyhow::Result<()> {
        self.advance_with_drag(core, false, now)
    }

    pub fn advance_with_drag(
        &mut self,
        core: &mut ClientCore,
        drag_active: bool,
        now: Instant,
    ) -> anyhow::Result<()> {
        if !self.sync(core) || core.view_transition() || core.releasing_view() {
            return Ok(());
        }
        self.opening = None;
        if core.retained.len() >= MAX_WINDOW_VIEWS {
            self.pending.clear();
        }
        let desktop_following = !drag_active && self.desktop_following(core, false, now);
        let twin_following = !drag_active && self.twin_following(core, false, now);
        let twin_bounds = &self.twin_bounds;
        let watches = &self.watches;
        let mut next = None;
        self.pending.retain(|&id| {
            let Some(w) = core.windows.iter().find(|w| w.window_id == id) else {
                return false;
            };
            let watched = watches.iter().any(|watch| watch.instance.includes(w));
            let on_twin = twin_following && window_in_bounds(twin_bounds, w);
            let overlay = w.floating_overlay && !w.transient_popup;
            if w.role != WindowRole::Independent
                || (!overlay && !desktop_following && !on_twin && !watched && !drag_active)
                || core
                    .retained
                    .values()
                    .any(|a| a.target.window_id() == Some(id))
            {
                return false;
            }
            if next.is_none() && w.visible && !w.minimized && (!drag_active || watched) {
                next = Some(id);
                return false;
            }
            true
        });
        if let Some(id) = next {
            core.request_native_view(ViewAction::OpenWindow(id), now)?;
            self.opening = Some(id);
        }
        Ok(())
    }
}

fn window_in_bounds(bounds: &[[i32; 4]], w: &WindowInfo) -> bool {
    let r = w.geometry.window;
    if r[2] <= r[0] || r[3] <= r[1] {
        return false;
    }
    let cx = i64::from(r[0]) + (i64::from(r[2]) - i64::from(r[0])) / 2;
    let cy = i64::from(r[1]) + (i64::from(r[3]) - i64::from(r[1])) / 2;
    bounds.iter().any(|b| {
        cx >= i64::from(b[0])
            && cx < i64::from(b[2])
            && cy >= i64::from(b[1])
            && cy < i64::from(b[3])
    })
}

/// Projects a floating overlay's position from its host display bounds onto the
/// local monitor work area while preserving screen-edge anchoring (e.g.
/// bottom-right SSH prompts stay bottom-right, centered unlock popups stay centered).
pub fn project_overlay_origin(
    window_rect: [i32; 4],
    host_display: [i32; 4],
    local_work: [i32; 4],
    local_size: [u32; 2],
) -> [i32; 2] {
    let [wl, wt, wr, wb] = local_work;
    let lw = (wr - wl).max(1);
    let lh = (wb - wt).max(1);
    let w = i32::try_from(local_size[0]).unwrap_or(lw).clamp(1, lw);
    let h = i32::try_from(local_size[1]).unwrap_or(lh).clamp(1, lh);
    let hw = (i64::from(host_display[2]) - i64::from(host_display[0])).max(1);
    let hh = (i64::from(host_display[3]) - i64::from(host_display[1])).max(1);
    let ow = (i64::from(window_rect[2]) - i64::from(window_rect[0])).clamp(1, hw);
    let oh = (i64::from(window_rect[3]) - i64::from(window_rect[1])).clamp(1, hh);
    let map_axis = |win_start: i32,
                    win_span: i64,
                    host_start: i32,
                    host_span: i64,
                    loc_start: i32,
                    loc_span: i32,
                    loc_size: i32| {
        let host_slack = (host_span - win_span).max(0);
        let loc_slack = i64::from((loc_span - loc_size).max(0));
        if host_slack == 0 || loc_slack == 0 {
            return loc_start;
        }
        let offset = (i64::from(win_start) - i64::from(host_start)).clamp(0, host_slack);
        let mapped = (offset * loc_slack + host_slack / 2) / host_slack;
        loc_start.saturating_add(mapped as i32)
    };
    let x =
        map_axis(window_rect[0], ow, host_display[0], hw, wl, lw, w).clamp(wl, (wr - w).max(wl));
    let y =
        map_axis(window_rect[1], oh, host_display[1], hh, wt, lh, h).clamp(wt, (wb - h).max(wt));
    [x, y]
}

#[cfg(test)]
mod placement_tests {
    use super::{Anchor, RelatedWindows, project_overlay_origin};
    use crate::core::ClientCore;
    use anyremote_session::{
        InputDesktopState, RequestId, ServerEvent, WindowsSessionInfo, WindowsSessionState,
    };
    use std::time::Instant;

    #[test]
    fn project_a_related_client_from_its_source_pixels_to_the_local_monitor() {
        let anchor = Anchor {
            source: [182, 182, 1295, 809],
            origin: [403, 199],
            size: [1113, 627],
        };
        assert_eq!(anchor.project([0, 0, 1113, 627]), Some([221, 17]));
        let scaled = Anchor {
            source: [-1000, 300, 0, 1100],
            origin: [50, -60],
            size: [1500, 1200],
        };
        assert_eq!(scaled.project([-1330, 460, -330, 1260]), Some([-445, 180]));
        assert_eq!(scaled.project([i32::MAX, 0, i32::MAX, 1]), None);
    }

    #[test]
    fn overlay_origin_preserves_corner_and_center_anchoring_across_resolutions() {
        // Bottom-right SSH prompt on 1920x1080 projected onto 2880x1860 work area.
        let br = project_overlay_origin(
            [1544, 875, 1904, 1016],
            [0, 0, 1920, 1080],
            [0, 0, 2880, 1860],
            [540, 212],
        );
        assert!(
            br[0] > 2280 && br[0] + 540 <= 2880,
            "expected bottom-right X, got {br:?}"
        );
        assert!(
            br[1] > 1520 && br[1] + 212 <= 1860,
            "expected bottom-right Y, got {br:?}"
        );
        // Centered password prompt stays centered.
        let center = project_overlay_origin(
            [760, 390, 1160, 690],
            [0, 0, 1920, 1080],
            [0, 0, 2880, 1860],
            [600, 450],
        );
        assert_eq!(center, [1140, 705]);
    }

    #[test]
    fn standalone_floating_overlays_auto_map_only_when_newly_opened() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: false,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
                    reason: None,
                    cleanup: anyremote_session::CleanupResult::Complete,
                },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::InputDesktopChanged {
                revision: 1,
                state: InputDesktopState::DefaultActive,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
            .unwrap();

        let mut pre_existing = crate::test_support::window(false, 1);
        pre_existing.window_id = 101;
        pre_existing.floating_overlay = true;
        pre_existing.no_activate = true;

        let mut related = RelatedWindows::default();
        let initial_list = ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: vec![pre_existing.clone()],
        };
        related.observe(&core, &initial_list);
        core.server(initial_list, now).unwrap();
        assert!(
            !related.expects(101),
            "pre-existing overlay must not ambush on connect"
        );

        // Newly appearing Monoid-style overlay auto-maps without setting foreground_born.
        let mut ssh_overlay = crate::test_support::window(false, 2);
        ssh_overlay.window_id = 202;
        ssh_overlay.floating_overlay = true;
        ssh_overlay.no_activate = true;
        let open_ssh = ServerEvent::WindowOpened {
            window: ssh_overlay.clone(),
        };
        related.observe(&core, &open_ssh);
        core.server(open_ssh, now).unwrap();
        assert!(related.expects(202));
        related.advance(&mut core, now).unwrap();
        assert!(related.is_opening(Some(202)));
        assert!(!related.take_opening_foreground(Some(202)));

        // Closing and re-opening the same overlay ID auto-maps again cleanly.
        let close_ssh = ServerEvent::WindowClosed { window_id: 202 };
        related.observe(&core, &close_ssh);
        core.server(close_ssh, now).unwrap();
        let reopen_ssh = ServerEvent::WindowOpened {
            window: ssh_overlay,
        };
        related.observe(&core, &reopen_ssh);
        assert!(related.expects(202));
    }

    #[test]
    fn on_desktop_ready_absorbs_unmapped_background_windows_while_mapping_new_foreground() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: true,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
                    reason: None,
                    cleanup: anyremote_session::CleanupResult::Complete,
                },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::Displays {
                request_id: RequestId::new(1).unwrap(),
                displays: vec![anyremote_session::DisplayInfo {
                    display_id: 1,
                    name: "primary".into(),
                    revision: 1,
                    bounds: [0, 0, 1920, 1080],
                    dpi: 96,
                    primary: true,
                }],
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::InputDesktopChanged {
                revision: 1,
                state: InputDesktopState::DefaultActive,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
            .unwrap();

        let mut mapped = crate::test_support::window(true, 1);
        mapped.window_id = 10;
        mapped.app_id = 1;
        core.server(
            ServerEvent::Windows {
                request_id: RequestId::new(2).unwrap(),
                windows: vec![mapped.clone()],
            },
            now,
        )
        .unwrap();
        core.retained.insert(
            1,
            anyremote_session::Attachment {
                id: 1,
                connection_id: 1,
                target: anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 10,
                },
            },
        );
        let mut related = RelatedWindows::default();
        related.attached(&core, &mapped);

        // Simulate post-UAC catalog containing 2 unmapped background windows plus
        // 1 newly elevated foreground window.
        let mut bg1 = crate::test_support::window(false, 2);
        bg1.window_id = 20;
        bg1.app_id = 2;
        bg1.foreground = false;
        let mut bg2 = crate::test_support::window(false, 3);
        bg2.window_id = 30;
        bg2.app_id = 3;
        bg2.foreground = false;
        let mut elevated = crate::test_support::window(true, 4);
        elevated.window_id = 40;
        elevated.app_id = 4;
        elevated.foreground = true;

        core.windows = vec![mapped, bg1, bg2, elevated];
        related.on_desktop_ready(&core, true, now);

        assert!(
            !related.expects(20),
            "background window 20 must be absorbed, not burst-mapped"
        );
        assert!(
            !related.expects(30),
            "background window 30 must be absorbed, not burst-mapped"
        );
        assert!(
            related.expects(40),
            "newly elevated foreground window 40 must auto-map"
        );
    }
}
