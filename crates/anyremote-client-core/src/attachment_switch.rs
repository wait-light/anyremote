//! One in-flight attachment transition and one latest requested destination.
use anyremote_session::ViewTarget;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub enum SelectionTarget {
    Window(u64),
    Desktop(u64),
}

impl SelectionTarget {
    #[cfg(windows)]
    pub fn display(self) -> Option<u64> {
        match self {
            Self::Desktop(id) => Some(id),
            Self::Window(_) => None,
        }
    }

    pub fn window(self) -> Option<u64> {
        match self {
            Self::Window(id) => Some(id),
            Self::Desktop(_) => None,
        }
    }
}

impl From<ViewTarget> for SelectionTarget {
    fn from(target: ViewTarget) -> Self {
        match target {
            ViewTarget::Window { window_id, .. } => Self::Window(window_id),
            ViewTarget::Desktop { display_id } => Self::Desktop(display_id),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub id: u64,
    pub target: Option<SelectionTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Detach(u64),
    Attach(SelectionTarget),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Send(Step),
    Complete(Selection),
}

enum Flight {
    Request {
        wire: u64,
        step: Step,
    },
    Cleanup {
        attachment: u64,
        generation: Option<u64>,
        text_complete: bool,
        lease_released: bool,
        deadline: Instant,
    },
}

#[derive(Default)]
pub struct AttachmentSwitch {
    desired: Option<Selection>,
    flight: Option<Flight>,
}

impl AttachmentSwitch {
    pub fn select(&mut self, selection: Selection) -> Option<Selection> {
        self.desired.replace(selection)
    }

    pub fn desired(&self) -> Option<Selection> {
        self.desired
    }

    pub fn busy(&self) -> bool {
        self.desired.is_some() || self.flight.is_some()
    }

    /// `current` is the client's single authoritative (attachment, view).
    pub fn plan(&mut self, current: Option<(u64, SelectionTarget)>) -> Option<Plan> {
        if self.flight.is_some() {
            return None;
        }
        let desired = self.desired?;
        if current.map(|(_, target)| target) == desired.target {
            self.desired = None;
            return Some(Plan::Complete(desired));
        }
        Some(Plan::Send(match current {
            Some((attachment, _)) => Step::Detach(attachment),
            None => Step::Attach(desired.target.expect("different from unattached")),
        }))
    }

    pub fn sent(&mut self, wire: u64, step: Step) {
        assert!(self.flight.is_none());
        self.flight = Some(Flight::Request { wire, step });
    }

    pub fn confirmed(&mut self, wire: u64, step: Step) -> bool {
        if !matches!(self.flight, Some(Flight::Request { wire: current, step: current_step }) if current == wire && current_step == step)
        {
            return false;
        }
        self.flight = None;
        true
    }

    pub fn failed(&mut self, wire: u64) -> bool {
        if !matches!(self.flight, Some(Flight::Request { wire: id, .. }) if id == wire) {
            return false;
        }
        self.flight = None;
        true
    }

    /// Native pointer/text cancellation can outlive Detach. A text-progress
    /// reply requires a generation completion even if it has not arrived yet;
    /// native-only cleanup has no such service until a generation is observed.
    pub fn wait_cleanup(&mut self, attachment: u64, now: Instant, text_pending: bool) {
        assert!(self.flight.is_none());
        self.flight = Some(Flight::Cleanup {
            attachment,
            generation: None,
            text_complete: !text_pending,
            lease_released: false,
            deadline: now + Duration::from_secs(10),
        });
    }

    /// Detach itself has a terminal protocol reply even if cleanup continues.
    /// A replacement selection remains pending until takeover is permitted.
    pub fn complete_detach_intent(&mut self) -> Option<Selection> {
        if self
            .desired
            .is_some_and(|selection| selection.target.is_none())
        {
            self.desired.take()
        } else {
            None
        }
    }

    pub fn cleanup_attachment(&self) -> Option<u64> {
        match self.flight {
            Some(Flight::Cleanup { attachment, .. }) => Some(attachment),
            _ => None,
        }
    }

    /// A newer generation supersedes an older observation; an older completion
    /// never closes a newer native service on the same attachment.
    pub fn text_cleanup(&mut self, attachment: u64, generation: u64, complete: bool) {
        if let Some(Flight::Cleanup {
            attachment: expected,
            generation: current,
            text_complete,
            ..
        }) = &mut self.flight
            && *expected == attachment
            && current.is_none_or(|old| generation >= old)
        {
            *current = Some(generation);
            *text_complete = complete;
        }
    }

    pub fn lease_released(&mut self, released: bool) {
        if let Some(Flight::Cleanup { lease_released, .. }) = &mut self.flight {
            *lease_released = released;
        }
    }

    pub fn finish_cleanup(&mut self) -> bool {
        if matches!(
            self.flight,
            Some(Flight::Cleanup {
                text_complete: true,
                lease_released: true,
                ..
            })
        ) {
            self.flight = None;
            true
        } else {
            false
        }
    }

    pub fn fail_cleanup(&mut self, attachment: u64) -> bool {
        if self.cleanup_attachment() == Some(attachment) {
            self.flight = None;
            true
        } else {
            false
        }
    }

    pub fn cleanup_deadline(&self) -> Option<Instant> {
        match self.flight {
            Some(Flight::Cleanup { deadline, .. }) => Some(deadline),
            _ => None,
        }
    }

    /// Stop user intent while retaining a wire operation until its terminal reply.
    pub fn cancel(&mut self) -> Option<Selection> {
        self.desired.take()
    }

    pub fn disconnected(&mut self) -> Option<Selection> {
        self.flight = None;
        self.cancel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choose(id: u64, window: u64) -> Selection {
        Selection {
            id,
            target: Some(SelectionTarget::Window(window)),
        }
    }

    #[test]
    fn switching_waits_for_matching_cleanup_confirmation_and_keeps_latest_choice() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 20));
        assert_eq!(
            state.plan(Some((100, SelectionTarget::Window(10)))),
            Some(Plan::Send(Step::Detach(100)))
        );
        state.sent(9, Step::Detach(100));
        assert_eq!(state.select(choose(2, 30)), Some(choose(1, 20)));
        assert_eq!(state.select(choose(3, 40)), Some(choose(2, 30)));
        assert_eq!(state.desired(), Some(choose(3, 40)));
        assert!(!state.confirmed(0, Step::Detach(100)));
        assert!(!state.confirmed(9, Step::Detach(101)));
        assert_eq!(state.plan(None), None);
        assert!(state.confirmed(9, Step::Detach(100)));
        assert_eq!(
            state.plan(None),
            Some(Plan::Send(Step::Attach(SelectionTarget::Window(40))))
        );
    }

    #[test]
    fn selection_during_attach_waits_then_detaches_the_intermediate_target() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 10));
        state.sent(1, Step::Attach(SelectionTarget::Window(10)));
        state.select(choose(2, 20));
        assert_eq!(state.plan(None), None);
        assert!(state.confirmed(1, Step::Attach(SelectionTarget::Window(10))));
        assert_eq!(
            state.plan(Some((100, SelectionTarget::Window(10)))),
            Some(Plan::Send(Step::Detach(100)))
        );
        state.sent(2, Step::Detach(100));
        assert!(state.confirmed(2, Step::Detach(100)));
        assert_eq!(
            state.plan(None),
            Some(Plan::Send(Step::Attach(SelectionTarget::Window(20))))
        );
        state.sent(3, Step::Attach(SelectionTarget::Window(20)));
        assert!(state.confirmed(3, Step::Attach(SelectionTarget::Window(20))));
        assert_eq!(
            state.plan(Some((200, SelectionTarget::Window(20)))),
            Some(Plan::Complete(choose(2, 20)))
        );
        assert!(!state.busy());
    }

    #[test]
    fn failure_and_disconnect_do_not_resume_cancelled_intent() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 20));
        state.sent(8, Step::Detach(100));
        assert_eq!(state.cancel(), Some(choose(1, 20)));
        assert!(state.busy());
        assert!(!state.failed(7));
        assert!(state.failed(8));
        assert_eq!(state.plan(None), None);
        state.select(choose(2, 30));
        state.sent(9, Step::Attach(SelectionTarget::Window(30)));
        assert_eq!(state.disconnected(), Some(choose(2, 30)));
        assert!(!state.confirmed(9, Step::Attach(SelectionTarget::Window(30))));
        assert!(!state.busy());
    }

    #[test]
    fn reselecting_current_window_is_a_noop_but_cannot_cancel_a_sent_detach() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 10));
        assert_eq!(
            state.plan(Some((100, SelectionTarget::Window(10)))),
            Some(Plan::Complete(choose(1, 10)))
        );
        state.select(choose(2, 20));
        state.sent(9, Step::Detach(100));
        state.select(choose(3, 10));
        assert_eq!(state.plan(Some((100, SelectionTarget::Window(10)))), None);
        assert!(state.confirmed(9, Step::Detach(100)));
        assert_eq!(
            state.plan(None),
            Some(Plan::Send(Step::Attach(SelectionTarget::Window(10))))
        );
    }

    #[test]
    fn absent_text_does_not_override_a_later_observed_generation() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 20));
        state.wait_cleanup(100, Instant::now(), false);
        state.text_cleanup(100, 9, false);
        state.lease_released(true);
        state.text_cleanup(100, 8, true);
        assert!(!state.finish_cleanup());
        assert_eq!(state.plan(None), None);
        state.text_cleanup(100, 9, true);
        assert!(state.finish_cleanup());
        assert_eq!(
            state.plan(None),
            Some(Plan::Send(Step::Attach(SelectionTarget::Window(20))))
        );
    }
}
