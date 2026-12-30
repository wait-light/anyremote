//! One owner for a physical pointer gesture.
//!
//! A hit query, the request which actually delivered native DOWN and the
//! local physical contact are different identities. Only this module mutates
//! them. Routing, release ordering and visual feedback consume immutable
//! bindings or motion samples from the owner.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]

use crate::{drag::PressOrigin, input_state::Pointer};
use anyremote_input::Button;
use anyremote_session::{
    MappedPointerPoint, PointerGestureSample, RequestId, ServerEvent, media::VideoHeader,
};
use std::collections::VecDeque;

const MOTION_CAPACITY: usize = 32;
const INFLIGHT_CAPACITY: usize = 4;

/// The accepted native DOWN to which feedback and ordered continuation bind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Binding {
    pub attachment: u64,
    pub contact: u64,
    pub down: RequestId,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Motion {
    pub point: [i32; 2],
    pub landing: Option<PointerGestureSample>,
    /// The visible destination independently of what an older Host accepts.
    pub surface: Option<(u64, u64)>,
}

enum LandingScope {
    Root { presented: bool, members: Vec<u64> },
    Mapped,
}

impl LandingScope {
    fn accepts(&self, attachment: u64, over: MappedPointerPoint) -> bool {
        match self {
            Self::Root { presented, members } => {
                *presented || over.attachment == attachment || members.contains(&over.attachment)
            }
            Self::Mapped => true,
        }
    }

    fn signed_release(&self) -> bool {
        match self {
            Self::Root { presented, members } => *presented || !members.is_empty(),
            Self::Mapped => true,
        }
    }
}

pub struct Gesture {
    attachment: u64,
    contact: u64,
    hit: Option<RequestId>,
    down: Option<RequestId>,
    epoch: u64,
    button: Button,
    origin: PressOrigin,
    source: MappedPointerPoint,
    scope: LandingScope,
    supports_ordered_release: bool,
    preserves_drag_modifiers: bool,
    released: bool,
    origin_released: bool,
    moved: bool,
    last_screen: Option<[i32; 2]>,
    inflight: Vec<RequestId>,
    pending: VecDeque<Motion>,
    last: Option<Motion>,
}

impl Gesture {
    pub fn root(
        hit: RequestId,
        contact: u64,
        epoch: u64,
        origin: PressOrigin,
        source: MappedPointerPoint,
    ) -> Self {
        Self {
            attachment: source.attachment,
            contact,
            hit: Some(hit),
            down: None,
            epoch,
            button: Button::Left,
            origin,
            source,
            scope: LandingScope::Root {
                presented: false,
                members: Vec::new(),
            },
            supports_ordered_release: false,
            preserves_drag_modifiers: false,
            released: false,
            origin_released: false,
            moved: false,
            last_screen: None,
            inflight: Vec::new(),
            pending: VecDeque::new(),
            last: None,
        }
    }

    #[cfg(test)]
    pub fn mapped(
        down: RequestId,
        contact: u64,
        epoch: u64,
        button: Button,
        origin: PressOrigin,
        source: MappedPointerPoint,
    ) -> Self {
        let mut gesture = Self::mapped_pending(contact, epoch, button, origin, source);
        assert!(gesture.promote_mapped(down));
        gesture
    }

    /// Build the local owner before the request which carries native DOWN is
    /// created. This keeps a failed geometry observation from leaving an
    /// accepted remote button without a client owner.
    pub fn mapped_pending(
        contact: u64,
        epoch: u64,
        button: Button,
        origin: PressOrigin,
        source: MappedPointerPoint,
    ) -> Self {
        Self {
            attachment: source.attachment,
            contact,
            hit: None,
            down: None,
            epoch,
            button,
            origin,
            source,
            scope: LandingScope::Mapped,
            supports_ordered_release: true,
            preserves_drag_modifiers: true,
            released: false,
            origin_released: false,
            moved: false,
            last_screen: Some(origin.screen),
            inflight: Vec::new(),
            pending: VecDeque::new(),
            last: None,
        }
    }

    pub fn contact(&self) -> u64 {
        self.contact
    }

    pub fn hit(&self) -> Option<RequestId> {
        self.hit
    }

    pub fn down(&self) -> Option<RequestId> {
        self.down
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn set_epoch(&mut self, epoch: u64) {
        self.epoch = epoch;
    }

    pub fn button(&self) -> Button {
        self.button
    }

    pub fn origin(&self) -> PressOrigin {
        self.origin
    }

    pub fn source(&self) -> MappedPointerPoint {
        self.source
    }

    #[cfg(test)]
    pub fn supports_ordered_release(&self) -> bool {
        self.supports_ordered_release
    }

    #[cfg(test)]
    pub fn presented_landings(&self) -> bool {
        matches!(
            self.scope,
            LandingScope::Root {
                presented: true,
                ..
            }
        )
    }

    pub fn preserves_drag_modifiers(&self) -> bool {
        self.preserves_drag_modifiers
    }

    pub fn origin_released(&self) -> bool {
        self.origin_released
    }

    pub fn mark_origin_released(&mut self) {
        self.origin_released = true;
    }

    pub fn moved(&self) -> bool {
        self.moved
    }

    pub fn binding(&self) -> Option<Binding> {
        Some(Binding {
            attachment: self.attachment,
            contact: self.contact,
            down: self.down?,
            epoch: self.epoch,
        })
    }

    /// Promote only after the request which carried native DOWN was created.
    /// A second promotion is a programming error, not a replacement press.
    pub fn promote(
        &mut self,
        down: RequestId,
        supports_ordered_release: bool,
        presented_landings: bool,
        members: Vec<u64>,
        preserves_drag_modifiers: bool,
    ) -> bool {
        if self.hit.is_none() || self.down.is_some() {
            return false;
        }
        self.down = Some(down);
        self.supports_ordered_release = supports_ordered_release;
        self.preserves_drag_modifiers = preserves_drag_modifiers;
        self.scope = LandingScope::Root {
            presented: presented_landings,
            members,
        };
        true
    }

    pub fn promote_mapped(&mut self, down: RequestId) -> bool {
        if self.hit.is_some() || self.down.is_some() {
            return false;
        }
        self.down = Some(down);
        self.last = Some(Motion {
            point: self.source.point,
            landing: Some(PointerGestureSample {
                press: down,
                over: Some(self.source),
            }),
            surface: Some((self.source.attachment, self.source.mapping_id)),
        });
        true
    }

    pub fn landing(&self, over: Option<MappedPointerPoint>) -> Option<PointerGestureSample> {
        Some(PointerGestureSample {
            press: self.down?,
            over: over.filter(|point| self.scope.accepts(self.attachment, *point)),
        })
    }

    fn sample(&self, point: [i32; 2], over: Option<MappedPointerPoint>) -> Motion {
        Motion {
            point,
            landing: self.landing(over),
            surface: over.map(|point| (point.attachment, point.mapping_id)),
        }
    }

    fn queue(&mut self, sample: Motion) {
        // Coalesce within the same destination. A leave and re-entry must
        // survive network backpressure even when the cursor returns to its
        // original pixel. The physical UP always carries its own landing.
        let mut tail = self.pending.iter().rev().copied();
        if let Some(middle) = tail.next()
            && middle.surface == sample.surface
            && (middle.point == sample.point
                || tail.next().or(self.last).is_some_and(|start| {
                    start.surface == middle.surface
                        && crate::drag::redundant_move(start.point, middle.point, sample.point)
                }))
        {
            *self.pending.back_mut().expect("matched a pending move") = sample;
        } else {
            if self.pending.len() == MOTION_CAPACITY {
                self.pending.pop_front();
            }
            self.pending.push_back(sample);
        }
    }

    /// Queue a root-route move. `accepting` is false after physical UP.
    pub fn root_motion(
        &mut self,
        contact: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
        accepting: bool,
    ) -> bool {
        if contact != self.contact || self.released || !accepting {
            return false;
        }
        let Some(point) = self.origin.point(screen) else {
            return false;
        };
        self.last_screen = Some(screen);
        self.moved |= point != self.origin.image;
        let sample = self.sample(point, over);
        self.queue(sample);
        true
    }

    /// Mapped input is already ordered on the input stream. Return only a
    /// real change in source pixel or visible destination.
    pub fn mapped_motion(
        &mut self,
        contact: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
    ) -> Option<Motion> {
        if contact != self.contact || self.origin_released {
            return None;
        }
        let point = self.origin.point(screen)?;
        self.last_screen = Some(screen);
        self.moved |= point != self.origin.image;
        let sample = self.sample(point, over);
        if self.last == Some(sample) {
            return None;
        }
        self.last = Some(sample);
        Some(sample)
    }

    pub fn mapped_release_displacement(
        &self,
        contact: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
    ) -> Option<Motion> {
        if contact != self.contact || self.origin_released {
            return None;
        }
        let point = self.origin.point(screen)?;
        let sample = self.sample(point, over);
        (screen != self.last_screen.unwrap_or(self.origin.screen) && self.last != Some(sample))
            .then_some(sample)
    }

    pub fn finish_root(
        &mut self,
        contact: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
        legacy_point: [i32; 2],
        signed_release: bool,
    ) -> Option<[i32; 2]> {
        if contact != self.contact || self.released {
            return None;
        }
        let point = self.origin.point(screen)?;
        // A different window can appear under a stationary pointer. UP names
        // what was visible then, but it must not invent a move to that window.
        if screen != self.last_screen.unwrap_or(self.origin.screen) {
            self.last_screen = Some(screen);
            self.moved |= point != self.origin.image;
            let sample = self.sample(point, over);
            self.queue(sample);
        }
        let in_source = over.is_some_and(|point| point.attachment == self.attachment);
        Some(
            if self.scope.signed_release() && !in_source && signed_release {
                point
            } else {
                legacy_point
            },
        )
    }

    pub fn next_root(&mut self, terminal: bool) -> Option<(RequestId, Motion)> {
        if self.released {
            return None;
        }
        let hit = self.hit?;
        if self.inflight.len() >= INFLIGHT_CAPACITY && !terminal {
            return None;
        }
        while let Some(sample) = self.pending.pop_front() {
            let duplicate = self
                .last
                .is_some_and(|last| last.point == sample.point && last.landing == sample.landing);
            self.last = Some(sample);
            if !duplicate {
                return Some((hit, sample));
            }
        }
        None
    }

    pub fn sent(&mut self, id: RequestId) {
        self.inflight.push(id);
    }

    pub fn release_dependencies(&mut self) -> Vec<RequestId> {
        let pending = std::mem::take(&mut self.inflight);
        if self.supports_ordered_release {
            Vec::new()
        } else {
            pending
        }
    }

    pub fn acknowledged(&mut self, event: &ServerEvent) -> Option<bool> {
        let ServerEvent::InputResult {
            attachment,
            request_id,
            outcome,
            ..
        } = event
        else {
            return None;
        };
        if *attachment != self.attachment {
            return None;
        }
        let index = self.inflight.iter().position(|id| id == request_id)?;
        self.inflight.swap_remove(index);
        Some(matches!(outcome, anyremote_session::InputOutcome::Accepted))
    }

    /// Stop accepting root motion. Geometry projection may still follow the
    /// released source for its own bounded observation period.
    pub fn release(&mut self, contact: u64) -> bool {
        if contact != self.contact || self.released {
            return false;
        }
        self.released = true;
        self.pending.clear();
        true
    }

    #[cfg(test)]
    pub fn released(&self) -> bool {
        self.released
    }
}

/// Immutable inputs for the ordered terminal UP. The release state machine
/// cannot mutate or replace the gesture which produced them.
pub struct Release {
    pub up: Pointer,
    pub landing: Option<PointerGestureSample>,
    pub pending: Vec<RequestId>,
    pub epoch: u64,
    pub frame: VideoHeader,
}

impl Gesture {
    pub fn release_order(
        &mut self,
        up: Pointer,
        over: Option<MappedPointerPoint>,
        frame: &VideoHeader,
    ) -> Release {
        Release {
            up,
            landing: self.landing(over),
            pending: self.release_dependencies(),
            epoch: self.epoch,
            frame: frame.clone(),
        }
    }
}

#[cfg(test)]
impl Gesture {
    pub fn queue_point(&mut self, point: [i32; 2], over: Option<MappedPointerPoint>) {
        self.moved |= point != self.origin.image;
        let sample = self.sample(point, over);
        self.queue(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> PressOrigin {
        PressOrigin {
            screen: [100, 100],
            local: [10, 10],
            image: [20, 20],
            pixels: [100, 100],
            extent: [100, 100],
        }
    }

    fn point(attachment: u64, mapping_id: u64, point: [i32; 2]) -> MappedPointerPoint {
        MappedPointerPoint {
            attachment,
            mapping_id,
            point,
        }
    }

    fn root() -> Gesture {
        Gesture::root(
            RequestId::new(2).unwrap(),
            7,
            4,
            origin(),
            point(10, 5, [20, 20]),
        )
    }

    #[test]
    fn hit_and_actual_down_remain_distinct_until_promotion() {
        let mut gesture = root();
        assert_eq!(gesture.hit(), Some(RequestId::new(2).unwrap()));
        assert_eq!(gesture.down(), None);
        assert_eq!(gesture.binding(), None);
        assert_eq!(gesture.landing(Some(point(11, 9, [1, 1]))), None);
        assert!(gesture.promote(RequestId::new(3).unwrap(), true, true, vec![10, 11], true));
        assert_eq!(
            gesture.binding(),
            Some(Binding {
                attachment: 10,
                contact: 7,
                down: RequestId::new(3).unwrap(),
                epoch: 4,
            })
        );
        assert!(!gesture.promote(RequestId::new(4).unwrap(), false, false, vec![], false));
        assert_eq!(gesture.down(), Some(RequestId::new(3).unwrap()));
    }

    #[test]
    fn root_scope_is_frozen_at_the_accepted_down() {
        let mut gesture = root();
        assert!(gesture.promote(RequestId::new(3).unwrap(), true, false, vec![10, 11], false));
        let allowed = point(11, 8, [40, 20]);
        let denied = point(12, 8, [40, 20]);
        assert_eq!(
            gesture.landing(Some(allowed)),
            Some(PointerGestureSample {
                press: RequestId::new(3).unwrap(),
                over: Some(allowed),
            })
        );
        assert_eq!(
            gesture.landing(Some(denied)),
            Some(PointerGestureSample {
                press: RequestId::new(3).unwrap(),
                over: None,
            })
        );
    }

    #[test]
    fn source_gap_target_and_return_keep_their_turns() {
        let mut gesture = root();
        assert!(gesture.promote(RequestId::new(3).unwrap(), true, true, vec![], false));
        let target = point(11, 9, [70, 20]);
        for (screen, over) in [
            ([110, 100], Some(point(10, 5, [30, 20]))),
            ([120, 100], None),
            ([150, 100], Some(target)),
            ([110, 100], Some(point(10, 5, [30, 20]))),
        ] {
            assert!(gesture.root_motion(7, screen, over, true));
        }
        let path: Vec<_> = std::iter::from_fn(|| gesture.next_root(true))
            .map(|(_, sample)| (sample.point, sample.surface))
            .collect();
        assert_eq!(
            path,
            [
                ([30, 20], Some((10, 5))),
                ([40, 20], None),
                ([70, 20], Some((11, 9))),
                ([30, 20], Some((10, 5))),
            ]
        );
    }

    #[test]
    fn mapped_targets_distinguish_attachment_and_mapping_at_one_pixel() {
        let mut gesture = Gesture::mapped(
            RequestId::new(3).unwrap(),
            7,
            4,
            Button::Left,
            origin(),
            point(10, 5, [20, 20]),
        );
        let first = gesture
            .mapped_motion(7, [160, 100], Some(point(11, 9, [80, 20])))
            .unwrap();
        assert_eq!(first.surface, Some((11, 9)));
        assert!(
            gesture
                .mapped_motion(7, [160, 100], Some(point(11, 9, [80, 20])))
                .is_none()
        );
        let replaced = gesture
            .mapped_motion(7, [160, 100], Some(point(12, 10, [80, 20])))
            .unwrap();
        assert_eq!(replaced.surface, Some((12, 10)));
        assert_eq!(replaced.point, first.point);
        assert!(gesture.mapped_motion(8, [160, 100], None).is_none());
    }

    #[test]
    fn mapped_route_keeps_source_gap_first_target_second_target_and_return() {
        let mut gesture = Gesture::mapped(
            RequestId::new(3).unwrap(),
            7,
            4,
            Button::Left,
            origin(),
            point(10, 5, [20, 20]),
        );
        let first = point(11, 9, [80, 20]);
        let second = point(12, 10, [90, 20]);
        let path = [
            ([160, 100], Some(first)),
            ([170, 100], None),
            ([180, 100], Some(second)),
            ([110, 100], Some(point(10, 5, [30, 20]))),
        ];
        let samples: Vec<_> = path
            .into_iter()
            .map(|(screen, over)| gesture.mapped_motion(7, screen, over).unwrap())
            .collect();
        assert_eq!(
            samples
                .iter()
                .map(|sample| sample.surface)
                .collect::<Vec<_>>(),
            [Some((11, 9)), None, Some((12, 10)), Some((10, 5)),]
        );
        assert_eq!(
            samples
                .iter()
                .map(|sample| sample.point)
                .collect::<Vec<_>>(),
            [[80, 20], [90, 20], [100, 20], [30, 20]]
        );
    }

    #[test]
    fn a_pending_mapped_owner_accepts_exactly_one_actual_down() {
        let mut gesture =
            Gesture::mapped_pending(7, 4, Button::Left, origin(), point(10, 5, [20, 20]));
        assert!(gesture.promote_mapped(RequestId::new(3).unwrap()));
        assert!(!gesture.promote_mapped(RequestId::new(4).unwrap()));
        assert_eq!(gesture.down(), Some(RequestId::new(3).unwrap()));
        assert_eq!(gesture.binding().unwrap().down, RequestId::new(3).unwrap());
    }

    #[test]
    fn stationary_up_reports_a_new_landing_without_a_synthetic_move() {
        let mut gesture = root();
        assert!(gesture.promote(RequestId::new(3).unwrap(), true, true, vec![], false));
        let target = point(11, 9, [20, 20]);
        assert!(gesture.root_motion(7, [100, 100], Some(point(10, 5, [20, 20])), true));
        assert!(gesture.next_root(true).is_some());
        assert_eq!(
            gesture.finish_root(7, [100, 100], Some(target), [20, 20], true),
            Some([20, 20])
        );
        assert!(gesture.next_root(true).is_none());
        assert_eq!(
            gesture.landing(Some(target)),
            Some(PointerGestureSample {
                press: RequestId::new(3).unwrap(),
                over: Some(target),
            })
        );
    }

    #[test]
    fn a_new_contact_or_released_gesture_cannot_reuse_the_old_owner() {
        let mut gesture = root();
        assert!(gesture.promote(RequestId::new(3).unwrap(), false, true, vec![], false));
        assert!(!gesture.root_motion(8, [120, 100], None, true));
        assert!(gesture.root_motion(7, [120, 100], None, true));
        assert!(gesture.release(7));
        assert!(!gesture.release(7));
        assert!(!gesture.root_motion(7, [130, 100], None, true));
        assert!(gesture.next_root(true).is_none());
        assert_eq!(
            gesture.finish_root(7, [130, 100], None, [30, 20], true),
            None
        );
    }

    #[test]
    fn mapped_release_flushes_only_a_real_final_displacement() {
        let gesture = Gesture::mapped(
            RequestId::new(3).unwrap(),
            7,
            4,
            Button::Left,
            origin(),
            point(10, 5, [20, 20]),
        );
        assert!(
            gesture
                .mapped_release_displacement(7, [100, 100], None)
                .is_none()
        );
        let displaced = gesture
            .mapped_release_displacement(7, [110, 100], None)
            .unwrap();
        assert_eq!((displaced.point, displaced.surface), ([30, 20], None));
    }

    #[test]
    fn release_ticket_does_not_change_when_the_owner_is_released() {
        let mut gesture = root();
        assert!(gesture.promote(RequestId::new(3).unwrap(), false, true, vec![], false));
        let pending = RequestId::new(8).unwrap();
        gesture.sent(pending);
        let target = point(11, 9, [70, 20]);
        let frame = crate::test_support::header(5, 1);
        let up = Pointer::Button {
            point: [70, 20],
            button: Button::Left,
            down: false,
        };
        let ticket = gesture.release_order(up, Some(target), &frame);

        assert!(gesture.release(7));

        assert!(matches!(
            ticket.up,
            Pointer::Button {
                point: [70, 20],
                button: Button::Left,
                down: false,
            }
        ));
        assert_eq!(ticket.pending, vec![pending]);
        assert_eq!(ticket.epoch, 4);
        assert_eq!(ticket.frame, frame);
        assert_eq!(
            ticket.landing,
            Some(PointerGestureSample {
                press: RequestId::new(3).unwrap(),
                over: Some(target),
            })
        );
    }

    #[test]
    fn high_rate_motion_has_four_credits_and_one_immediate_final_position() {
        let mut gesture = root();
        assert!(gesture.promote(RequestId::new(3).unwrap(), true, true, vec![], false));
        let motion = |x| Motion {
            point: [x, 0],
            landing: Some(PointerGestureSample {
                press: RequestId::new(3).unwrap(),
                over: None,
            }),
            surface: None,
        };
        for i in 1..=4 {
            gesture.queue_point([i, 0], None);
            assert_eq!(gesture.next_root(false).unwrap().1, motion(i));
            gesture.sent(RequestId::new(i as u64).unwrap());
        }
        for i in 5..4096 {
            gesture.queue_point([i, 0], None);
            assert!(gesture.next_root(false).is_none());
        }
        gesture.inflight.swap_remove(2);
        assert_eq!(gesture.next_root(false).unwrap().1, motion(4095));
        gesture.sent(RequestId::new(5).unwrap());
        gesture.queue_point([4096, 0], None);
        assert_eq!(gesture.next_root(true).unwrap().1, motion(4096));
        gesture.queue_point([4096, 0], None);
        assert!(gesture.next_root(true).is_none());
    }
}
