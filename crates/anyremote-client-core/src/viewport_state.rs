//! Serializes changes to the active source window's viewport. Input waits for
//! both the host's native result and presentation of a matching capture.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use crate::viewport::LocalViewport;
use anyremote_session::media::VideoHeader;
use anyremote_session::{ServerEvent, WindowInfo};
use std::time::{Duration, Instant};

const RETRY_DELAYS_MS: [u64; 6] = [50, 100, 150, 200, 300, 500];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub attachment: u64,
    pub root: u64,
}

pub struct Restoration {
    pub target: Target,
    pub wire: Option<u64>,
    pub failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenStep {
    Restore,
    Configure,
    Wait,
}

/// The shell's minimized rectangle is not an APP viewport. Wait for the
/// source to publish an actual visible client before deriving its size.
pub fn open_step(
    window: &WindowInfo,
    opening: bool,
    refocus: bool,
    waiting: Option<&Restoration>,
) -> OpenStep {
    let [left, top, right, bottom] = window.geometry.client;
    let drawable = window.visible && !window.minimized && left < right && top < bottom;
    if drawable && (opening || waiting.is_some()) {
        return OpenStep::Configure;
    }
    if !drawable && (opening || refocus) && waiting.is_none_or(|r| r.wire.is_none()) {
        return OpenStep::Restore;
    }
    OpenStep::Wait
}

#[derive(Clone, Copy, Debug)]
pub struct Pending {
    pub wire: u64,
    pub target: Target,
    pub viewport: LocalViewport,
}

#[derive(Clone, Copy, Debug)]
pub struct FrameFloor {
    pub target: Target,
    pub mapping: u64,
}

impl FrameFloor {
    pub fn admits(self, frame: &VideoHeader) -> bool {
        self.target.attachment == frame.attachment
            && frame.mapping_id >= self.mapping
            && frame
                .mapping
                .window()
                .is_some_and(|(root, _, _)| root == self.target.root)
    }
}

/// A retained HWND can reuse a host layout on selection. Keyboard authority
/// is acquired separately, after checking the frame actually on that surface.
#[derive(Clone, Copy)]
pub struct ConfirmedLayout {
    pub floor: FrameFloor,
    pub local: LocalViewport,
    pub source_size: [u32; 2],
    pub window_dpi: u32,
    pub monitor_dpi: u32,
}

impl ConfirmedLayout {
    pub fn matches(
        &self,
        target: Target,
        local: Option<LocalViewport>,
        window: &WindowInfo,
        frame: Option<&VideoHeader>,
    ) -> bool {
        let Some(frame) = frame else { return false };
        let Some((_, geometry, _)) = frame.mapping.window() else {
            return false;
        };
        let [l, t, r, b] = window.geometry.client;
        self.floor.target == target
            && self.floor.admits(frame)
            && window.window_id == target.root
            && window.visible
            && !window.minimized
            && local == Some(self.local)
            && window.dpi == self.window_dpi
            && window.monitor_dpi == self.monitor_dpi
            && r > l
            && b > t
            && [r.abs_diff(l), b.abs_diff(t)] == self.source_size
            && geometry.layout_revision == window.geometry.layout_revision
            && geometry.client == window.geometry.client
    }
}

/// Control and video arrive on separate streams. Keep at most the latest
/// decoded picture while the host's capture barrier is still unknown.
#[derive(Clone, Copy)]
pub enum Presentation {
    Unrestricted,
    Wait,
    Awaiting(Pending),
    From(FrameFloor),
}

impl Presentation {
    /// An inactive window can receive the reply to its last local resize.
    /// Advance only its picture barrier. Input and size negotiation belong
    /// to the selected window and are reconciled again on selection.
    pub fn parked_reply(&mut self, event: &ServerEvent) {
        let Self::Awaiting(request) = *self else {
            return;
        };
        if !event
            .request_id()
            .is_some_and(|id| id.get() == request.wire)
        {
            return;
        }
        *self = match event {
            ServerEvent::WindowViewport {
                attachment,
                min_mapping_id,
                ..
            } if *attachment == request.target.attachment => Self::From(FrameFloor {
                target: request.target,
                mapping: *min_mapping_id,
            }),
            _ => Self::Wait,
        };
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unrestricted => "unres",
            Self::Wait => "wait",
            Self::Awaiting(_) => "await",
            Self::From(_) => "floor",
        }
    }

    pub fn take_ready<T>(
        self,
        latest: &mut Option<T>,
        header: impl FnOnce(&T) -> &VideoHeader,
    ) -> Option<T> {
        match self {
            Self::Unrestricted => latest.take(),
            Self::Wait | Self::Awaiting(_) => None,
            Self::From(floor) => latest.take().filter(|frame| floor.admits(header(frame))),
        }
    }
}

#[derive(Default)]
pub struct ViewportState {
    pub pending: Option<Pending>,
    /// An externally changed show state whose new viewport is being prepared
    /// while the previous image and local frame remain together.
    pub mode_change: Option<ModeViewport>,
    queued: Option<LocalViewport>,
    deferred: Option<LocalViewport>,
    retry: Option<(LocalViewport, Instant)>,
    retry_target: Option<LocalViewport>,
    retry_attempts: u8,
    floor: Option<FrameFloor>,
    waiting_frame: bool,
    failed: bool,
}

#[derive(Clone, Copy)]
pub struct ModeViewport {
    pub mode: anyremote_session::WindowMode,
    pub local: LocalViewport,
    pub native_size: Option<[u32; 2]>,
}

impl ViewportState {
    /// Only native GUI intents coalesce. Script requests retain their own
    /// completion identity and are rejected while a command is in flight.
    pub fn queue(&mut self, latest: LocalViewport) {
        self.queued = self
            .pending
            .and_then(|p| (p.viewport != latest).then_some(latest));
    }

    pub fn sent(&mut self, pending: Pending) -> Presentation {
        self.mode_change = None;
        self.pending = Some(pending);
        self.deferred = None;
        self.retry = None;
        if self.retry_target != Some(pending.viewport) {
            self.retry_target = None;
            self.retry_attempts = 0;
        }
        self.waiting_frame = false;
        self.failed = false;
        Presentation::Awaiting(pending)
    }

    /// Defer a native viewport change while another serialized host layout or
    /// window-mode operation is in flight so the two never race on the wire.
    pub fn defer(&mut self, latest: LocalViewport) -> Presentation {
        self.deferred = Some(latest);
        self.retry = None;
        if self.retry_target != Some(latest) {
            self.retry_target = None;
            self.retry_attempts = 0;
        }
        self.failed = false;
        Presentation::Wait
    }

    /// Bounded backoff retry for transient host rejections (such as Busy or
    /// StaleGeometry when a layout write finishes concurrently with a snap).
    pub fn schedule_retry(&mut self, local: LocalViewport, now: Instant) -> bool {
        if self.retry_target != Some(local) {
            self.retry_target = Some(local);
            self.retry_attempts = 0;
        }
        let Some(&delay_ms) = RETRY_DELAYS_MS.get(self.retry_attempts as usize) else {
            return false;
        };
        self.retry_attempts += 1;
        self.retry = Some((local, now + Duration::from_millis(delay_ms)));
        self.failed = false;
        true
    }

    pub fn take_ready(&mut self, now: Instant) -> Option<LocalViewport> {
        if self.pending.is_some() {
            return None;
        }
        if let Some(local) = self.deferred.take() {
            self.retry = None;
            return Some(local);
        }
        if let Some((local, at)) = self.retry
            && now >= at
        {
            self.retry = None;
            return Some(local);
        }
        None
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.retry.map(|(_, at)| at)
    }

    pub fn has_pending_work(&self) -> bool {
        self.pending.is_some() || self.deferred.is_some() || self.retry.is_some()
    }

    pub fn replied(&mut self, wire: u64) -> Option<(Pending, Option<LocalViewport>)> {
        if !self.pending.is_some_and(|p| p.wire == wire) {
            return None;
        }
        Some((self.pending.take()?, self.queued.take()))
    }

    pub fn wait_for(&mut self, floor: FrameFloor) -> Presentation {
        self.floor = Some(floor);
        self.waiting_frame = true;
        self.retry = None;
        self.retry_target = None;
        self.retry_attempts = 0;
        Presentation::From(floor)
    }

    pub fn rejected(&mut self) {
        self.deferred = None;
        self.retry = None;
        self.failed = true;
    }
    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn presented(&mut self, header: &VideoHeader) -> bool {
        if self.mode_change.is_none() && self.frame_ready(Some(header)) {
            self.waiting_frame = false;
            true
        } else {
            false
        }
    }

    pub fn frame_ready(&self, header: Option<&VideoHeader>) -> bool {
        self.pending.is_none()
            && self.waiting_frame
            && self
                .floor
                .zip(header)
                .is_some_and(|(floor, frame)| floor.admits(frame))
    }

    pub fn blocked(&self) -> bool {
        self.pending.is_some()
            || self.waiting_frame
            || self.failed
            || self.deferred.is_some()
            || self.retry.is_some()
    }

    pub fn presentation_for(
        &self,
        target: Option<anyremote_session::ViewTarget>,
        restoring: bool,
    ) -> Presentation {
        match target {
            Some(anyremote_session::ViewTarget::Desktop { .. }) => Presentation::Unrestricted,
            Some(anyremote_session::ViewTarget::Window { .. }) => {
                self.mapped_presentation(restoring)
            }
            None => Presentation::Wait,
        }
    }

    fn mapped_presentation(&self, restoring: bool) -> Presentation {
        if restoring || self.failed || self.deferred.is_some() || self.retry.is_some() {
            Presentation::Wait
        } else if let Some(request) = self.pending {
            Presentation::Awaiting(request)
        } else {
            self.floor.map_or(Presentation::Wait, Presentation::From)
        }
    }

    pub fn permits(&self, header: Option<&VideoHeader>, require_viewport: bool) -> bool {
        !self.blocked()
            && self
                .floor
                .map_or(!require_viewport, |f| header.is_some_and(|h| f.admits(h)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::header;

    #[test]
    fn mode_change_keeps_input_blocked_until_the_new_picture_and_placement_match() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let local = LocalViewport {
            size: [2214, 1249],
            dpi: 192,
        };
        let pending = Pending {
            wire: 4,
            target,
            viewport: local,
        };
        let transition = ModeViewport {
            mode: anyremote_session::WindowMode::Normal,
            local,
            native_size: None,
        };
        let mut state = ViewportState::default();
        state.sent(pending);
        state.mode_change = Some(transition);
        let frame = header(7, 1);
        assert!(!state.frame_ready(Some(&frame)));
        state.replied(pending.wire).unwrap();
        state.wait_for(FrameFloor { target, mapping: 7 });
        assert!(!state.frame_ready(Some(&header(6, 1))));
        let mut other = frame.clone();
        other.attachment += 1;
        assert!(!state.frame_ready(Some(&other)));
        assert!(state.frame_ready(Some(&frame)));
        assert!(!state.presented(&frame));
        assert!(!state.permits(Some(&frame), true));
        state.mode_change.take();
        assert!(state.presented(&frame));
        assert!(state.permits(Some(&frame), true));
        assert!(!state.presented(&frame));

        state.mode_change = Some(transition);
        state.sent(Pending { wire: 5, ..pending });
        assert!(state.mode_change.is_none());
        assert!(!state.frame_ready(Some(&frame)));
    }

    #[test]
    fn late_decode_keeps_the_parked_windows_floor_across_source_resizes() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let app = anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: target.root,
        };
        let mut active = ViewportState::default();
        let parked = active.wait_for(FrameFloor { target, mapping: 8 });
        // B becomes selected while A's pre-resize picture is still decoding.
        let mut late = Some(header(7, 1));
        assert!(parked.take_ready(&mut late, |h| h).is_none());
        assert!(late.is_none());

        // A is selected again and immediately parked before a new local
        // resize is sent. The fresh active handshake doesn't own A's floor.
        let reselected = ViewportState::default();
        let mut latest = Some(header(8, 1));
        assert!(
            reselected
                .presentation_for(Some(app), false)
                .take_ready(&mut latest, |h| h)
                .is_none()
        );
        assert_eq!(parked.take_ready(&mut latest, |h| h).unwrap().mapping_id, 8);

        let mut resized = header(9, 2);
        resized.size = [220, 110];
        let anyremote_session::media::ViewMapping::Window {
            geometry, surfaces, ..
        } = &mut resized.mapping
        else {
            unreachable!()
        };
        geometry.window = [0, 0, 220, 110];
        geometry.client = geometry.window;
        geometry.layout_revision += 1;
        surfaces[0].geometry.clone_from(geometry);
        let mut latest = Some(resized);
        assert_eq!(
            parked.take_ready(&mut latest, |h| h).unwrap().size,
            [220, 110]
        );
    }

    #[test]
    fn ack_after_selection_changes_only_unblocks_its_own_parked_window() {
        use anyremote_session::{RequestId, ViewTarget, WindowViewportMode};
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let app = ViewTarget::Window {
            app_id: 1,
            window_id: target.root,
        };
        let mut active = ViewportState::default();
        active.wait_for(FrameFloor { target, mapping: 3 });
        let mut parked = active.sent(Pending {
            wire: 17,
            target,
            viewport: LocalViewport {
                size: [100, 100],
                dpi: 144,
            },
        });
        let ack = |wire, attachment| ServerEvent::WindowViewport {
            request_id: RequestId::new(wire).unwrap(),
            attachment,
            size: [100, 100],
            window_dpi: 144,
            monitor_dpi: 144,
            mode: WindowViewportMode::Adapted,
            min_mapping_id: 8,
            workspace_origin: [0, 0],
        };
        let mut latest = Some(header(8, 1));
        parked.parked_reply(&ack(18, 11));
        assert!(parked.take_ready(&mut latest, |h| h).is_none());
        assert!(latest.is_some());

        let mut wrong_target = parked;
        wrong_target.parked_reply(&ack(17, 11));
        wrong_target.parked_reply(&ack(17, 10));
        assert!(wrong_target.take_ready(&mut latest, |h| h).is_none());
        let mut rejected = parked;
        rejected.parked_reply(&ServerEvent::Error {
            request_id: RequestId::new(17).unwrap(),
            attachment: Some(10),
            error: anyremote_session::Failure {
                code: anyremote_session::ErrorCode::StaleGeometry,
                message: "viewport retired".into(),
            },
        });
        rejected.parked_reply(&ack(17, 10));
        assert!(rejected.take_ready(&mut latest, |h| h).is_none());
        let mut restoring = active.presentation_for(Some(app), true);
        restoring.parked_reply(&ack(17, 10));
        assert!(restoring.take_ready(&mut latest, |h| h).is_none());

        parked.parked_reply(&ack(17, 10));
        assert_eq!(parked.take_ready(&mut latest, |h| h).unwrap().mapping_id, 8);
        let mut late = Some(header(7, 1));
        assert!(parked.take_ready(&mut late, |h| h).is_none());
    }

    #[test]
    fn reselect_reuses_only_the_presented_layout_of_the_same_live_window() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let local = LocalViewport {
            size: [150, 150],
            dpi: 144,
        };
        // A shared remote display may retain 96 DPI for a 144 DPI client.
        let layout = ConfirmedLayout {
            floor: FrameFloor { target, mapping: 8 },
            local,
            source_size: [100, 100],
            window_dpi: 96,
            monitor_dpi: 96,
        };
        let mut window = crate::test_support::window(false, 1);
        let frame = header(9, 1);
        let fits = |target, local, window: &WindowInfo, frame| {
            layout.matches(target, local, window, frame)
        };
        assert!(fits(target, Some(local), &window, Some(&frame)));
        assert!(!fits(
            Target {
                attachment: 11,
                ..target
            },
            Some(local),
            &window,
            Some(&frame)
        ));
        assert!(!fits(
            target,
            Some(LocalViewport { dpi: 192, ..local }),
            &window,
            Some(&frame)
        ));
        assert!(!fits(
            target,
            Some(LocalViewport {
                size: [160, 160],
                ..local
            }),
            &window,
            Some(&frame)
        ));
        assert!(!fits(target, None, &window, Some(&frame)));
        assert!(!fits(target, Some(local), &window, None));
        let stale = header(7, 1);
        assert!(!fits(target, Some(local), &window, Some(&stale)));
        window.monitor_dpi = 120;
        assert!(!fits(target, Some(local), &window, Some(&frame)));
        window.monitor_dpi = 96;
        window.geometry.layout_revision += 1;
        assert!(!fits(target, Some(local), &window, Some(&frame)));
        window.geometry.layout_revision -= 1;
        window.minimized = true;
        assert!(!fits(target, Some(local), &window, Some(&frame)));
    }

    #[test]
    fn mapped_pixels_wait_for_native_ack_even_when_only_dpi_changes() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let mut viewport = ViewportState::default();
        let mut latest = Some(header(3, 1));
        let take = |state: &ViewportState, latest: &mut Option<VideoHeader>| {
            state.mapped_presentation(false).take_ready(latest, |h| h)
        };
        // First media may arrive before the local HWND submits its viewport.
        assert!(!viewport.permits(latest.as_ref(), true));
        assert!(take(&viewport, &mut latest).is_none());
        assert!(latest.is_some());
        for (wire, dpi, floor) in [(1, 144, 4), (2, 192, 5)] {
            viewport.sent(Pending {
                wire,
                target,
                viewport: LocalViewport {
                    size: [800, 500],
                    dpi,
                },
            });
            assert!(take(&viewport, &mut latest).is_none());
            latest = Some(header(floor, 1));
            assert!(take(&viewport, &mut latest).is_none());
            // The source may go idle after this frame. The ACK must unlock that
            // same decoded image without requiring another captured frame.
            viewport.replied(wire).unwrap();
            viewport.wait_for(FrameFloor {
                target,
                mapping: floor,
            });
            assert!(
                viewport
                    .mapped_presentation(true)
                    .take_ready(&mut latest, |h| h)
                    .is_none()
            );
            let visible = take(&viewport, &mut latest).unwrap();
            assert!(viewport.presented(&visible));
            assert!(viewport.permits(Some(&visible), true));
            latest = Some(header(floor - 1, 1));
            assert!(take(&viewport, &mut latest).is_none());
            assert!(latest.is_none());
        }
        viewport.rejected();
        latest = Some(header(6, 1));
        assert!(take(&viewport, &mut latest).is_none());
    }

    #[test]
    fn minimized_open_activates_once_and_sizes_only_from_restored_source() {
        let mut window = crate::test_support::window(true, 1);
        window.minimized = true;
        window.visible = false;
        window.geometry.client = [-32000, -32000, -31900, -31900];
        assert_eq!(open_step(&window, true, true, None), OpenStep::Restore);
        let mut restore = Restoration {
            target: Target {
                attachment: 10,
                root: 20,
            },
            wire: Some(4),
            failed: false,
        };
        assert_eq!(
            open_step(&window, false, true, Some(&restore)),
            OpenStep::Wait
        );
        restore.wire = None;
        assert_eq!(
            open_step(&window, false, false, Some(&restore)),
            OpenStep::Wait
        );
        assert_eq!(
            open_step(&window, false, true, Some(&restore)),
            OpenStep::Restore
        );
        window.visible = true;
        window.minimized = false;
        window.geometry.client = [80, 140, 80, 140];
        assert_eq!(
            open_step(&window, false, false, Some(&restore)),
            OpenStep::Wait
        );
        window.geometry.client = [80, 140, 880, 640];
        assert_eq!(
            open_step(&window, false, false, Some(&restore)),
            OpenStep::Configure
        );
        assert_eq!(open_step(&window, false, false, None), OpenStep::Wait);
    }

    #[test]
    fn only_latest_viewport_is_sent_and_old_pixels_cannot_resume_input() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let v = |dpi| LocalViewport {
            size: [800, 500],
            dpi,
        };
        let mut s = ViewportState::default();
        s.sent(Pending {
            wire: 1,
            target,
            viewport: v(96),
        });
        s.queue(v(144));
        s.queue(v(192));
        assert!(s.replied(9).is_none());
        assert!(s.blocked());
        let (_, next) = s.replied(1).unwrap();
        assert_eq!(next, Some(v(192)));
        s.sent(Pending {
            wire: 2,
            target,
            viewport: next.unwrap(),
        });
        assert!(s.replied(1).is_none());
        s.replied(2).unwrap();
        s.wait_for(FrameFloor { target, mapping: 5 });
        let mut old = header(4, 1);
        assert!(!s.presented(&old));
        old.mapping_id = 5;
        old.attachment = 11;
        assert!(!s.presented(&old));
        let good = header(6, 1);
        assert!(s.presented(&good));
        assert!(s.permits(Some(&good), true));
        assert!(!s.permits(Some(&old), true));
    }

    #[test]
    fn failure_and_queued_changes_require_a_new_ack_and_a_frame_for_this_root() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let spec = LocalViewport {
            size: [700, 400],
            dpi: 144,
        };
        let mut s = ViewportState::default();
        s.sent(Pending {
            wire: 1,
            target,
            viewport: spec,
        });
        s.queue(LocalViewport { dpi: 192, ..spec });
        s.queue(spec);
        assert!(s.replied(1).unwrap().1.is_none());
        s.rejected();
        let good = header(10, 1);
        assert!(!s.presented(&good));
        assert!(!s.permits(Some(&good), true));
        s.sent(Pending {
            wire: 2,
            target,
            viewport: spec,
        });
        s.replied(2).unwrap();
        s.wait_for(FrameFloor {
            target,
            mapping: 10,
        });
        let mut wrong = good.clone();
        if let anyremote_session::media::ViewMapping::Window { window_id, .. } = &mut wrong.mapping
        {
            *window_id += 1;
        }
        assert!(!s.presented(&wrong));
        assert!(s.presented(&good));
        assert!(!s.presented(&good));
        assert!(s.permits(Some(&good), true));
    }

    #[test]
    fn deferred_and_transient_retries_are_bounded_and_coalesced() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let first = LocalViewport {
            size: [1918, 1030],
            dpi: 96,
        };
        let newer = LocalViewport {
            size: [1920, 1030],
            dpi: 96,
        };
        let mut s = ViewportState::default();
        let start = Instant::now();
        s.defer(first);
        s.defer(newer);
        assert!(s.blocked());
        assert!(s.has_pending_work());
        assert_eq!(s.take_ready(start), Some(newer));
        assert!(s.take_ready(start).is_none());

        let mut now = start;
        for attempt in 0..RETRY_DELAYS_MS.len() {
            assert!(
                s.schedule_retry(first, now),
                "attempt {attempt} should schedule"
            );
            let due = s.deadline().expect("retry deadline");
            assert!(s.blocked());
            assert!(s.take_ready(now).is_none());
            assert_eq!(s.take_ready(due), Some(first));
            now = due;
        }
        // Exhausting all transient retries returns false so caller marks failed.
        assert!(!s.schedule_retry(first, now));
        s.rejected();
        assert!(s.failed());
        // A confirmed viewport resets the retry budget for future changes.
        s.sent(Pending {
            wire: 7,
            target,
            viewport: first,
        });
        s.replied(7).unwrap();
        s.wait_for(FrameFloor { target, mapping: 9 });
        assert!(s.schedule_retry(first, now));
    }
}
