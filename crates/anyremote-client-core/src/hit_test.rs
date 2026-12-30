//! A host hit test arbitrates one physical press. Buffered input belongs to
//! that press and may only continue in the same displayed window family.
// The portable tests exercise this state without its native event adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use crate::input_state::{Pointer, same_mapping};
use anyremote_input::{Button, RawKey};
use anyremote_session::{
    MappedPointerPoint, PointerGestureSample, ServerEvent, WindowHit, media::VideoHeader,
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub enum Input {
    PrimaryDown {
        press: u64,
        origin: crate::drag::PressOrigin,
        modified: bool,
        down_at: Instant,
    },
    /// The UP and its physical endpoint are one native event, including while
    /// hit arbitration or keyboard synchronization delays dispatch.
    PrimaryUp {
        press: u64,
        screen: Option<[i32; 2]>,
        legacy_point: [i32; 2],
        legacy_move: Option<[i32; 2]>,
        landing: Option<MappedPointerPoint>,
    },
    Pointer(Pointer, u64, Option<MappedPointerPoint>),
    /// Screen coordinates remain valid past the previous image edge. The
    /// ordinary route only forwards a move when it has a new mapped point.
    Motion {
        screen: [i32; 2],
        point: Option<[i32; 2]>,
        landing: Option<MappedPointerPoint>,
        press: u64,
    },
    Key(RawKey),
}

impl Input {
    /// The point and its coordinate space at dispatch. A change in the
    /// painted landing or the physical press starts a new run of movement.
    fn motion(self) -> Option<BufferedMotion> {
        let (screen, point, press, over) = match self {
            Self::Motion {
                screen,
                press,
                landing,
                ..
            } => (true, screen, press, landing),
            Self::Pointer(Pointer::Move(point), press, over) => (false, point, press, over),
            _ => return None,
        };
        Some(BufferedMotion {
            screen,
            point,
            press,
            surface: over.map(|p| (p.attachment, p.mapping_id)),
        })
    }
}

#[derive(Clone, Copy)]
struct BufferedMotion {
    screen: bool,
    point: [i32; 2],
    press: u64,
    surface: Option<(u64, u64)>,
}

impl BufferedMotion {
    fn same_space(self, other: Self) -> bool {
        self.screen == other.screen && self.press == other.press && self.surface == other.surface
    }
}

#[derive(Clone, Copy)]
pub enum GestureOutcome {
    Started,
    Forward,
    Released,
    Cancelled,
}

impl GestureOutcome {
    /// A chord or a border the local window cannot resize stays with the APP.
    /// A changed focus/attachment invalidates the whole buffered sequence.
    pub fn remote(self, chord_before_release: bool) -> Option<bool> {
        match self {
            Self::Cancelled => None,
            Self::Started => Some(false),
            Self::Released => Some(chord_before_release),
            Self::Forward => Some(true),
        }
    }
}

pub fn modifier(key: u16) -> bool {
    matches!(key,0x10..=0x12 | 0x5b..=0x5c | 0xa0..=0xa5)
}

pub fn drop_modifier(raw: RawKey) -> bool {
    !raw.system && anyremote_session::KeyIdentity::from(raw.key).is_drag_modifier()
}

/// The low word of a Win32 mouse message carries Shift, Ctrl and all five
/// button states. Alt and the Windows keys are observed separately.
pub fn solo_left(flags: usize, system_modifier: bool) -> bool {
    flags & 0x7f == 1 && !system_modifier
}

/// Remembers the most recent confirmed `WindowHit::Client` so the second press
/// of a rapid double-click (especially touchpad double-tap) can flow directly on
/// the ordered input stream without a redundant `WindowHitTest` round-trip.
#[derive(Clone, Copy, Debug)]
pub struct RecentClientHit {
    attachment: u64,
    window: u64,
    layout_revision: u64,
    client: [i32; 4],
    point: [i32; 2],
    dpi: u32,
    at: Instant,
}

impl RecentClientHit {
    const WINDOW_MS: u64 = 550;
    const LOGICAL_SLOP_PX: i64 = 8;
    const CUSTOM_CAPTION_BAND_DIP: u64 = 72;

    /// Returns whether `point` lies inside the top custom-chrome caption/tab
    /// band of a borderless window (`!system_caption`). Rapid clicks followed
    /// by a drag inside this band (e.g. selecting then tearing out a browser
    /// tab, or touchpad double-tap-dragging a tab) must always run
    /// `WindowHitTest` so `PointerRoute::Source` / `observe_drag` is armed.
    pub fn in_custom_caption_band(
        frame: &VideoHeader,
        point: [i32; 2],
        dpi: u32,
        hidden_caption: bool,
    ) -> bool {
        if !hidden_caption {
            return false;
        }
        let Some((_, geometry, _)) = frame.mapping.window() else {
            return false;
        };
        let client_top_y = geometry.client[1] - geometry.capture_origin[1];
        let rel_y = point[1] - client_top_y;
        let band = ((Self::CUSTOM_CAPTION_BAND_DIP * u64::from(dpi.max(96))) / 96).max(60) as i32;
        rel_y >= 0 && rel_y <= band
    }

    pub fn from_hit(
        frame: &VideoHeader,
        window: u64,
        point: [i32; 2],
        dpi: u32,
        hidden_caption: bool,
        now: Instant,
    ) -> Option<Self> {
        if Self::in_custom_caption_band(frame, point, dpi, hidden_caption) {
            return None;
        }
        let (root, geometry, _) = frame.mapping.window()?;
        (root == window).then_some(Self {
            attachment: frame.attachment,
            window,
            layout_revision: geometry.layout_revision,
            client: geometry.client,
            point,
            dpi: dpi.max(96),
            at: now,
        })
    }

    pub fn matches(&self, frame: &VideoHeader, window: u64, point: [i32; 2], now: Instant) -> bool {
        let Some((root, geometry, _)) = frame.mapping.window() else {
            return false;
        };
        let slop = ((Self::LOGICAL_SLOP_PX * i64::from(self.dpi.max(96))) / 96)
            .max(Self::LOGICAL_SLOP_PX) as i32;
        now.saturating_duration_since(self.at) <= Duration::from_millis(Self::WINDOW_MS)
            && self.attachment == frame.attachment
            && self.window == window
            && root == window
            && self.layout_revision == geometry.layout_revision
            && self.client == geometry.client
            && (point[0] - self.point[0]).abs() <= slop
            && (point[1] - self.point[1]).abs() <= slop
    }
}

pub struct HitTest {
    pub request: u64,
    pub window: u64,
    pub point: [i32; 2],
    pub screen: Option<[i32; 2]>,
    pub pressed_at: Instant,
    pub press: u64,
    frame: VideoHeader,
    pub deadline: Instant,
    pub following: VecDeque<Input>,
    pub chord: bool,
    pub only_drag_modifiers: bool,
    pub released: bool,
    refresh: Refresh,
}

#[derive(Clone, Copy, PartialEq)]
enum Refresh {
    Initial,
    AwaitingFrame,
    Reissued,
}

/// A hit test uses the control stream and can overtake UP on the input stream.
/// Keep subsequent physical input in order until the original UP was accepted.
/// Stored points refer to pixels the user saw; a translated view can reuse them
/// only when the same surface still presents the same client-relative point.
pub struct ReleaseOrder {
    phase: ReleasePhase,
    ticket: crate::gesture::Release,
    pub deadline: Instant,
    pub following: VecDeque<Input>,
}

enum ReleasePhase {
    Moving {
        pending: Vec<anyremote_session::RequestId>,
        up: Pointer,
    },
    Sent(anyremote_session::RequestId),
    Accepted,
}

impl ReleaseOrder {
    pub fn from_gesture(ticket: crate::gesture::Release, now: Instant) -> Self {
        Self {
            phase: ReleasePhase::Moving {
                pending: ticket.pending.clone(),
                up: ticket.up,
            },
            ticket,
            deadline: now + Duration::from_secs(2),
            following: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub fn new(
        up: Pointer,
        landing: Option<PointerGestureSample>,
        pending: Vec<anyremote_session::RequestId>,
        epoch: u64,
        frame: &VideoHeader,
        now: Instant,
    ) -> Self {
        Self::from_gesture(
            crate::gesture::Release {
                up,
                landing,
                pending,
                epoch,
                frame: frame.clone(),
            },
            now,
        )
    }

    pub fn epoch(&self) -> u64 {
        self.ticket.epoch
    }

    pub fn landing(&self) -> Option<PointerGestureSample> {
        self.ticket.landing
    }

    pub fn attachment(&self) -> u64 {
        self.ticket.frame.attachment
    }

    pub fn mapping_id(&self) -> u64 {
        self.ticket.frame.mapping_id
    }

    pub fn ready_up(&self) -> Option<Pointer> {
        match &self.phase {
            ReleasePhase::Moving { pending, up } if pending.is_empty() => Some(*up),
            _ => None,
        }
    }

    pub fn sent(&mut self, request: anyremote_session::RequestId) {
        self.phase = ReleasePhase::Sent(request);
    }

    pub fn accepted(&self) -> bool {
        matches!(self.phase, ReleasePhase::Accepted)
    }

    pub fn finished(&self) -> bool {
        self.accepted() && self.following.is_empty()
    }

    pub fn observe(&mut self, event: &ServerEvent) -> bool {
        let ServerEvent::InputResult {
            request_id,
            attachment,
            outcome,
            state,
            cleanup,
            ..
        } = event
        else {
            return true;
        };
        if *attachment != self.ticket.frame.attachment {
            return true;
        }
        let accepted = matches!(outcome, anyremote_session::InputOutcome::Accepted)
            && cleanup.is_none()
            && state
                .as_ref()
                .is_some_and(|s| s.keyboard.synchronized && s.keyboard.epoch == self.ticket.epoch);
        let down = state
            .as_ref()
            .is_some_and(|s| s.buttons.contains(&anyremote_session::Button::Left));
        match &mut self.phase {
            ReleasePhase::Moving { pending, .. } => {
                if let Some(index) = pending.iter().position(|id| id == request_id) {
                    if !accepted || !down {
                        return false;
                    }
                    pending.swap_remove(index);
                }
            }
            ReleasePhase::Sent(id) if id == request_id => {
                if !accepted || down {
                    return false;
                }
                self.phase = ReleasePhase::Accepted;
            }
            _ => {}
        }
        true
    }

    pub fn same_point(&self, input: Input, current: &VideoHeader) -> bool {
        let Some((root, old, _)) = self.ticket.frame.mapping.window() else {
            return false;
        };
        let Some((now_root, now, _)) = current.mapping.window() else {
            return false;
        };
        if self.ticket.frame.attachment != current.attachment
            || self.ticket.frame.size != current.size
            || root != now_root
            || old.layout_revision != now.layout_revision
        {
            return false;
        }
        let point = match input {
            Input::PrimaryDown { origin, .. } => origin.image,
            Input::PrimaryUp { legacy_point, .. } => legacy_point,
            Input::Pointer(
                Pointer::Move(p)
                | Pointer::Wheel { point: p, .. }
                | Pointer::Button { point: p, .. },
                _,
                _,
            ) => p,
            Input::Motion { point: Some(p), .. } => p,
            Input::Motion { point: None, .. } | Input::Key(_) => return true,
        };
        let at = |frame: &VideoHeader| {
            let s = crate::input_gate::hit_surface(point, frame.size, frame.mapping.surfaces())?;
            let g = &s.geometry;
            let local = [0, 1].map(|i| {
                i64::from(g.capture_origin[i]) + i64::from(point[i]) - i64::from(g.client[i])
            });
            Some((s.window_id, s.enabled, g.layout_revision, local))
        };
        at(&self.ticket.frame) == at(current)
    }

    pub fn push(&mut self, input: Input, current: &VideoHeader) -> bool {
        if self.following.len() >= 128 || !self.same_point(input, current) {
            return false;
        }
        self.following.push_back(input);
        true
    }
}

impl HitTest {
    pub fn pressed_frame(&self) -> &VideoHeader {
        &self.frame
    }
    pub fn new(
        request: u64,
        window: u64,
        point: [i32; 2],
        press: u64,
        frame: &VideoHeader,
        now: Instant,
    ) -> Self {
        Self {
            request,
            window,
            point,
            screen: None,
            pressed_at: now,
            press,
            frame: frame.clone(),
            deadline: now + Duration::from_secs(2),
            following: VecDeque::new(),
            chord: false,
            only_drag_modifiers: true,
            released: false,
            refresh: Refresh::Initial,
        }
    }

    /// The press still names the same displayed pixel if every surface moved
    /// together and the crop, layout, stacking and input ownership stayed put.
    pub fn translated(&self, next: &VideoHeader) -> bool {
        translated_scene(&self.frame, next)
    }
}

pub fn translated_scene(old: &VideoHeader, next: &VideoHeader) -> bool {
    let (Some((id, _, before)), Some((root, _, after))) =
        (old.mapping.window(), next.mapping.window())
    else {
        return false;
    };
    if next.mapping_id <= old.mapping_id
        || next.attachment != old.attachment
        || next.stream_id != old.stream_id
        || next.generation != old.generation
        || next.size != old.size
        || id != root
        || before.len() != after.len()
    {
        return false;
    }
    let [x, y] = old.mapping.origin();
    let [nx, ny] = next.mapping.origin();
    let delta = [i64::from(nx) - i64::from(x), i64::from(ny) - i64::from(y)];
    let moved = |a: &[i32], b: &[i32]| {
        a.iter()
            .zip(b)
            .enumerate()
            .all(|(i, (&u, &v))| i64::from(v) - i64::from(u) == delta[i % 2])
    };
    before.iter().zip(after).all(|(a, b)| {
        a.window_id == b.window_id
            && a.enabled == b.enabled
            && a.foreground == b.foreground
            && a.geometry.layout_revision == b.geometry.layout_revision
            && moved(&a.geometry.client, &b.geometry.client)
            && moved(&a.geometry.window, &b.geometry.window)
            && moved(&a.geometry.capture_origin, &b.geometry.capture_origin)
    })
}

impl HitTest {
    /// Only an unsent press can reach this state. Keep its original deadline
    /// and queued transitions while a newer mapping reaches presentation.
    pub fn await_frame(
        &mut self,
        reply: &ServerEvent,
        current: Option<&VideoHeader>,
        now: Instant,
    ) -> bool {
        let stale = matches!(reply, ServerEvent::Error { request_id, attachment: Some(a), error }
            if request_id.get() == self.request && *a == self.frame.attachment
                && error.code == anyremote_session::ErrorCode::StaleGeometry);
        let moved = self.result(reply).is_some()
            && current.is_some_and(|h| !self.current(h, now) && self.translated(h));
        if self.refresh != Refresh::Initial || now >= self.deadline || !(stale || moved) {
            return false;
        }
        self.refresh = Refresh::AwaitingFrame;
        true
    }

    pub fn awaiting_frame(&self) -> bool {
        self.refresh == Refresh::AwaitingFrame
    }

    pub fn reissued(&mut self, request: u64, frame: &VideoHeader) {
        self.request = request;
        self.frame = frame.clone();
        self.refresh = Refresh::Reissued;
    }

    pub fn current(&self, frame: &VideoHeader, now: Instant) -> bool {
        if now >= self.deadline
            || frame.attachment != self.frame.attachment
            || frame.stream_id != self.frame.stream_id
            || frame.generation != self.frame.generation
            || frame.size != self.frame.size
        {
            return false;
        }
        if same_mapping(&self.frame.mapping, &frame.mapping) {
            return true;
        }
        // A transient hover tooltip appearing or disappearing on another
        // surface (e.g. File Explorer file tooltips) must not cancel an
        // in-flight click as long as the root and hit surface at `self.point`
        // still have identical geometry and ownership.
        let (Some((old_root, old_geom, old_surfaces)), Some((new_root, new_geom, new_surfaces))) =
            (self.frame.mapping.window(), frame.mapping.window())
        else {
            return false;
        };
        if old_root != new_root
            || old_geom.layout_revision != new_geom.layout_revision
            || old_geom.window != new_geom.window
            || old_geom.client != new_geom.client
            || old_geom.capture_origin != new_geom.capture_origin
        {
            return false;
        }
        let old_hit = crate::input_gate::hit_surface(self.point, self.frame.size, old_surfaces);
        let new_hit = crate::input_gate::hit_surface(self.point, frame.size, new_surfaces);
        match (old_hit, new_hit) {
            (Some(a), Some(b)) => {
                a.window_id == self.window
                    && b.window_id == self.window
                    && a.enabled == b.enabled
                    && a.foreground == b.foreground
                    && a.geometry.layout_revision == b.geometry.layout_revision
                    && a.geometry.window == b.geometry.window
                    && a.geometry.client == b.geometry.client
                    && a.geometry.capture_origin == b.geometry.capture_origin
            }
            _ => false,
        }
    }

    pub fn result(&self, event: &ServerEvent) -> Option<WindowHit> {
        match event {
            ServerEvent::WindowHitTest {
                request_id,
                attachment,
                mapping_id,
                window_id,
                point,
                hit,
                ..
            } if request_id.get() == self.request
                && *attachment == self.frame.attachment
                && *mapping_id == self.frame.mapping_id
                && *window_id == self.window
                && *point == self.point =>
            {
                Some(*hit)
            }
            _ => None,
        }
    }

    pub fn push(&mut self, input: Input) -> bool {
        if !self.released {
            match input {
                Input::PrimaryUp { .. }
                | Input::Pointer(
                    Pointer::Button {
                        button: Button::Left,
                        down: false,
                        ..
                    },
                    ..,
                ) => self.released = true,
                Input::Pointer(
                    Pointer::Button {
                        button, down: true, ..
                    },
                    ..,
                ) if button != Button::Left => {
                    self.chord = true;
                    self.only_drag_modifiers = false;
                }
                Input::Pointer(Pointer::Wheel { .. }, ..) => {
                    self.chord = true;
                    self.only_drag_modifiers = false;
                }
                Input::Key(key) if modifier(key.key.virtual_key) => {
                    self.chord |= key.down;
                    self.only_drag_modifiers &= drop_modifier(key);
                }
                _ => {}
            }
        }
        let mut tail = self.following.iter().rev().copied();
        if let (Some(end), Some(middle)) = (input.motion(), tail.next().and_then(Input::motion))
            && middle.same_space(end)
            && (middle.point == end.point
                || tail.next().and_then(Input::motion).is_some_and(|start| {
                    start.same_space(middle)
                        && crate::drag::redundant_move(start.point, middle.point, end.point)
                }))
        {
            let mut next = input;
            let previous = self.following.back_mut().expect("matched a buffered move");
            if let (Input::Motion { point, .. }, Input::Motion { point: old, .. }) =
                (&mut next, *previous)
            {
                *point = point.or(old);
            }
            *previous = next;
            return true;
        }
        if self.following.len() >= 32 {
            return false;
        }
        self.following.push_back(input);
        true
    }

    /// Events through the matching UP belong to the locally owned gesture.
    /// Following clicks retain their individual physical press identities.
    pub fn consume_local_press(&mut self) -> bool {
        while let Some(input) = self.following.pop_front() {
            if matches!(
                input,
                Input::PrimaryUp { .. }
                    | Input::Pointer(
                        Pointer::Button {
                            button: Button::Left,
                            down: false,
                            ..
                        },
                        ..
                    )
            ) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header, surfaces};
    use anyremote_session::RequestId;

    fn query(now: Instant) -> HitTest {
        HitTest::new(5, 20, [20, 15], 41, &header(8, 1), now)
    }

    #[test]
    fn recent_client_hit_allows_fast_double_click_within_slop_and_window() {
        let now = Instant::now();
        let frame = header(8, 1);
        let hit = RecentClientHit::from_hit(&frame, 20, [100, 100], 96, false, now).unwrap();
        assert!(hit.matches(&frame, 20, [104, 97], now + Duration::from_millis(180)));
        assert!(!hit.matches(&frame, 20, [120, 100], now + Duration::from_millis(180)));
        assert!(!hit.matches(&frame, 20, [100, 100], now + Duration::from_millis(700)));
        assert!(!hit.matches(&frame, 21, [100, 100], now + Duration::from_millis(100)));

        // High-DPI (200%) scales slop to 16 physical pixels (8 logical px) so
        // touchpad double-tap jitter still matches in document content.
        let hidpi = RecentClientHit::from_hit(&frame, 20, [200, 260], 192, true, now).unwrap();
        assert!(hidpi.matches(&frame, 20, [214, 268], now + Duration::from_millis(180)));
        assert!(!hidpi.matches(&frame, 20, [220, 260], now + Duration::from_millis(180)));

        // Top custom-chrome tab/title strip never caches RecentClientHit so an
        // immediate follow-up drag (or double-tap-drag) always arms SourceDrag.
        assert!(
            RecentClientHit::from_hit(&frame, 20, [200, 40], 192, true, now).is_none(),
            "custom-chrome top strip must preserve WindowHitTest + observe_drag"
        );
    }

    #[test]
    fn release_and_its_final_position_take_one_pending_event() {
        let mut hit = query(Instant::now());
        for _ in 0..31 {
            assert!(hit.push(Input::Pointer(
                Pointer::Wheel {
                    point: [20, 15],
                    delta: 120,
                    horizontal: false,
                },
                41,
                None
            )));
        }
        assert!(hit.push(Input::PrimaryUp {
            press: 41,
            screen: Some([-190, 142]),
            legacy_point: [0, 25],
            legacy_move: Some([0, 25]),
            landing: None,
        }));
        assert!(hit.released);
        assert!(matches!(
            hit.following.back(),
            Some(Input::PrimaryUp {
                screen: Some([-190, 142]),
                ..
            })
        ));
    }

    #[test]
    fn a_stale_read_only_hit_can_follow_a_translation_without_losing_button_up() {
        let now = Instant::now();
        let mut test = query(now);
        let mut next = header(9, 2);
        let g = crate::test_support::geometry(&mut next);
        g.position_revision += 1;
        g.window = [137, 65, 237, 165];
        g.client = g.window;
        g.capture_origin = [137, 65];
        let geometry = g.clone();
        surfaces(&mut next)[0].geometry = geometry;

        assert!(test.translated(&next));
        assert!(!test.translated(&test.frame));
        let mut changed = next.clone();
        surfaces(&mut changed)[0].geometry.client[2] -= 1;
        assert!(!test.translated(&changed));
        let mut popup = next.clone();
        let extra = surfaces(&mut popup)[0].clone();
        surfaces(&mut popup).push(extra);
        assert!(!test.translated(&popup));
        let mut replaced = next.clone();
        replaced.generation += 1;
        assert!(!test.translated(&replaced));
        let mut obscured = next.clone();
        let surface = &mut surfaces(&mut obscured)[0];
        surface.foreground = !surface.foreground;
        assert!(!test.translated(&obscured));

        let deadline = test.deadline;
        let stale = |attachment, code| ServerEvent::Error {
            request_id: RequestId::new(5).unwrap(),
            attachment,
            error: anyremote_session::Failure {
                code,
                message: "lookup rejected".into(),
            },
        };
        use anyremote_session::ErrorCode;
        assert!(!test.await_frame(&reply(), Some(&header(8, 1)), now));
        assert!(!test.await_frame(&stale(None, ErrorCode::StaleGeometry), None, now));
        assert!(!test.await_frame(&stale(Some(10), ErrorCode::InvalidRequest), None, now));
        assert!(test.await_frame(&stale(Some(10), ErrorCode::StaleGeometry), None, now));
        assert!(test.push(button(41, false)));
        test.reissued(6, &next);
        assert!(!test.await_frame(&reply(), Some(&next), now));
        assert!(test.current(&next, now));
        assert_eq!(test.deadline, deadline);
        assert!(test.released);
        assert_eq!(test.following.len(), 1);
        assert!(test.result(&reply()).is_none());
    }
    fn reply() -> ServerEvent {
        ServerEvent::WindowHitTest {
            supports_root_drag: false,
            supports_ordered_release: false,
            supports_source_landing: false,
            presented_landings: false,
            layout_generation: None,
            preserves_drag_modifiers: false,
            caption_menu: false,
            request_id: RequestId::new(5).unwrap(),
            attachment: 10,
            mapping_id: 8,
            window_id: 20,
            point: [20, 15],
            hit: WindowHit::Caption,
        }
    }
    fn button(press: u64, down: bool) -> Input {
        Input::Pointer(
            Pointer::Button {
                button: Button::Left,
                down,
                point: [20, 15],
            },
            press,
            None,
        )
    }
    fn motion(press: u64, x: i32, mapped_x: Option<i32>) -> Input {
        Input::Motion {
            screen: [x, -100],
            landing: None,
            point: mapped_x.map(|mapped| [mapped, 15]),
            press,
        }
    }
    #[test]
    fn coalesced_motion_keeps_the_raw_position_and_last_ordinary_move() {
        let mut test = query(Instant::now());
        for x in 0..100 {
            assert!(test.push(motion(41, x, Some(x))));
        }
        for x in 100..200 {
            assert!(test.push(motion(41, x, None)));
        }
        assert!(matches!(
            test.following.make_contiguous(),
            [
                Input::Motion {
                    screen: [0, -100],
                    ..
                },
                Input::Motion {
                    screen: [199, -100],
                    point: Some([99, 15]),
                    press: 41,
                    ..
                }
            ]
        ));
        assert!(test.push(motion(41, 90, Some(90))));
        assert!(matches!(
            test.following.make_contiguous(),
            [
                Input::Motion {
                    screen: [0, -100],
                    ..
                },
                Input::Motion {
                    screen: [199, -100],
                    ..
                },
                Input::Motion {
                    screen: [90, -100],
                    point: Some([90, 15]),
                    press: 41,
                    ..
                }
            ]
        ));
    }
    #[test]
    fn pending_hit_replays_corners_and_changes_of_painted_surface_before_up() {
        let mut hit = query(Instant::now());
        let pixel = |x, y, revision: Option<u64>| {
            Input::Pointer(
                Pointer::Move([x, y]),
                41,
                revision.map(|mapping_id| MappedPointerPoint {
                    attachment: 10,
                    mapping_id,
                    point: [x, y],
                }),
            )
        };
        for input in [
            pixel(0, 0, Some(3)),
            pixel(10, 0, Some(3)),
            pixel(20, 0, Some(3)),
            pixel(20, 20, Some(3)),
            pixel(20, 20, None),
            pixel(20, 20, Some(4)),
            pixel(10, 20, Some(4)),
            pixel(0, 20, Some(4)),
            button(41, false),
        ] {
            assert!(hit.push(input));
        }
        let path = hit
            .following
            .iter()
            .filter_map(|p| p.motion())
            .map(|m| (m.point, m.surface.map(|(_, rev)| rev)))
            .collect::<Vec<_>>();
        assert_eq!(
            path,
            [
                ([0, 0], Some(3)),
                ([20, 0], Some(3)),
                ([20, 20], Some(3)),
                ([20, 20], None),
                ([20, 20], Some(4)),
                ([0, 20], Some(4))
            ]
        );
        assert!(hit.released);
    }
    #[test]
    fn buffered_motion_stays_on_its_side_of_chords_releases_and_press_changes() {
        let mut test = query(Instant::now());
        let ctrl = RawKey::from_win32_message(0x100, 0xa2, 0x001d0001).unwrap();
        for input in [
            motion(41, -10, None),
            Input::Key(ctrl),
            motion(41, -20, None),
            button(41, false),
            motion(0, -30, None),
            motion(42, -40, None),
        ] {
            assert!(test.push(input));
        }
        assert!(test.chord && test.released);
        assert!(matches!(
            test.following.make_contiguous(),
            [
                Input::Motion {
                    screen: [-10, -100],
                    press: 41,
                    ..
                },
                Input::Key(_),
                Input::Motion {
                    screen: [-20, -100],
                    press: 41,
                    ..
                },
                Input::Pointer(Pointer::Button { down: false, .. }, 41, ..),
                Input::Motion {
                    screen: [-30, -100],
                    press: 0,
                    ..
                },
                Input::Motion {
                    screen: [-40, -100],
                    press: 42,
                    ..
                },
            ]
        ));
        assert!(!test.consume_local_press());
        assert_eq!(test.following.len(), 2);
    }
    #[test]
    fn host_must_echo_the_press_and_painted_scene_must_still_match() {
        let now = Instant::now();
        let query = query(now);
        assert_eq!(query.result(&reply()), Some(WindowHit::Caption));
        let mut wrong = reply();
        if let ServerEvent::WindowHitTest { point, .. } = &mut wrong {
            point[0] += 1;
        }
        assert_eq!(query.result(&wrong), None);
        let mut newer = header(19, 1);
        assert!(query.current(&newer, now));
        surfaces(&mut newer)[0].geometry.client[0] += 1;
        assert!(!query.current(&newer, now));
        assert!(!query.current(&header(8, 1), query.deadline));
        let mut replacement = header(8, 1);
        replacement.attachment += 1;
        assert!(!query.current(&replacement, now));
    }
    #[test]
    fn delayed_caption_reply_after_up_cannot_take_a_new_press() {
        let mut query = query(Instant::now());
        for x in 0..200 {
            assert!(query.push(Input::Pointer(Pointer::Move([x, 1]), 41, None)));
        }
        assert!(matches!(
            query.following.make_contiguous(),
            [
                Input::Pointer(Pointer::Move([0, 1]), 41, None),
                Input::Pointer(Pointer::Move([199, 1]), 41, None)
            ]
        ));
        assert!(query.push(Input::PrimaryUp {
            press: 41,
            screen: Some([-12, 215]),
            legacy_point: [0, 92],
            legacy_move: Some([0, 92]),
            landing: None,
        }));
        assert!(query.push(button(42, true)));
        assert!(query.released);
        assert!(!query.consume_local_press());
        assert!(matches!(
            query.following.pop_front(),
            Some(Input::Pointer(Pointer::Button { down: true, .. }, 42, ..))
        ));
        assert!(query.following.is_empty());
    }
    #[test]
    fn pending_events_are_bounded_and_a_held_press_can_enter_local_move() {
        let mut query = query(Instant::now());
        for _ in 0..32 {
            assert!(query.push(Input::Pointer(
                Pointer::Wheel {
                    point: [20, 15],
                    delta: 120,
                    horizontal: false
                },
                41,
                None
            )));
        }
        assert!(!query.push(button(41, false)));
        // The caller cancels overflow. A solitary confirmed, still-held press
        // is independently rechecked against native capture before entering User32.
        let mut pending = HitTest::new(7, 20, [20, 15], 44, &header(9, 1), Instant::now());
        assert!(pending.consume_local_press());
    }
    #[test]
    fn exclusive_left_and_pending_chords_preserve_remote_input_order() {
        assert!(solo_left(1, false));
        for mask in [2, 4, 8, 16, 32, 64] {
            assert!(!solo_left(1 | mask, false));
        }
        assert!(!solo_left(1, true));
        let right = Input::Pointer(
            Pointer::Button {
                point: [20, 15],
                button: Button::Right,
                down: true,
            },
            0,
            None,
        );
        let mut first = query(Instant::now());
        assert!(first.push(right));
        assert!(first.chord);
        assert!(matches!(
            first.following.front(),
            Some(Input::Pointer(
                Pointer::Button {
                    button: Button::Right,
                    ..
                },
                ..
            ))
        ));
        let ctrl = Input::Key(RawKey::from_win32_message(0x100, 0xa2, 0x001d0001).unwrap());
        let mut late = query(Instant::now());
        assert!(late.push(ctrl));
        assert!(late.chord);
        let mut separate = query(Instant::now());
        assert!(separate.push(button(41, false)));
        assert!(separate.push(ctrl));
        assert!(separate.released && !separate.chord);
    }

    #[test]
    fn a_new_press_waits_for_its_predecessors_release_and_preserves_the_clicked_pixel() {
        let first = header(1, 1);
        let id = RequestId::new(17).unwrap();
        let up = Pointer::Button {
            point: [10, 12],
            button: Button::Left,
            down: false,
        };
        let moves = [RequestId::new(14).unwrap(), RequestId::new(15).unwrap()];
        let mut order = ReleaseOrder::new(up, None, moves.to_vec(), 9, &first, Instant::now());
        let result = |request_id, down| ServerEvent::InputResult {
            attachment: first.attachment,
            request_id,
            sequence: None,
            outcome: anyremote_session::InputOutcome::Accepted,
            cleanup: None,
            state: Some(anyremote_session::InputSnapshot {
                keyboard: anyremote_session::KeyboardState {
                    epoch: 9,
                    synchronized: true,
                    pressed: vec![],
                },
                buttons: if down {
                    vec![anyremote_session::Button::Left]
                } else {
                    vec![]
                },
            }),
        };
        let mut idle = ReleaseOrder::new(up, None, vec![], 9, &first, Instant::now());
        idle.sent(id);
        assert!(!idle.finished());
        assert!(idle.observe(&result(moves[0], false)));
        assert!(!idle.finished());
        assert!(idle.observe(&result(id, false)));
        assert!(idle.finished());

        assert!(order.push(button(42, true), &first));
        assert!(order.push(button(42, false), &first));
        assert!(order.observe(&result(RequestId::new(18).unwrap(), false)));
        assert!(!order.accepted());
        assert!(order.observe(&result(moves[1], true)));
        assert!(order.ready_up().is_none());
        assert!(order.observe(&result(moves[0], true)));
        assert!(matches!(
            order.ready_up(),
            Some(Pointer::Button {
                down: false,
                point: [10, 12],
                ..
            })
        ));
        order.sent(id);
        assert!(order.ready_up().is_none());
        assert!(!order.observe(&result(id, true)));
        assert!(order.observe(&result(id, false)));
        assert!(order.accepted());
        assert!(!order.finished());
        let mut moved = header(2, 2);
        let g = crate::test_support::geometry(&mut moved);
        g.client = [44, 22, 144, 122];
        g.window = g.client;
        g.capture_origin = [44, 22];
        g.position_revision += 1;
        let translated = g.clone();
        surfaces(&mut moved)[0].geometry = translated;
        assert!(order.following.iter().all(|e| order.same_point(*e, &moved)));
        let mut cover = surfaces(&mut moved)[0].clone();
        cover.window_id += 1;
        surfaces(&mut moved).insert(0, cover);
        assert!(!order.same_point(button(42, true), &moved));
    }

    #[test]
    fn failed_native_takeover_never_injects_a_delayed_down() {
        assert_eq!(GestureOutcome::Cancelled.remote(false), None);
        assert_eq!(GestureOutcome::Cancelled.remote(true), None);
        assert_eq!(GestureOutcome::Released.remote(false), Some(false));
        assert_eq!(GestureOutcome::Started.remote(false), Some(false));
        assert_eq!(GestureOutcome::Forward.remote(false), Some(true));
        assert_eq!(GestureOutcome::Released.remote(true), Some(true));
    }
}
