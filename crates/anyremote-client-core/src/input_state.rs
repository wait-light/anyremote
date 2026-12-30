//! Portable sender state. Keyboard owns key acknowledgments; buttons below are
//! local send intent, never a second copy of the host's accepted ownership.
// Linux builds these private state modules for tests without their Windows adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use anyhow::{Context, Result, bail};
use anyremote_input::{Button, Keyboard, KeyboardEvent, KeyboardState, RawKey};
use anyremote_session::{
    ActivationOutcome, InputCommand, WindowInfo,
    media::{SurfaceMapping, VideoHeader, ViewMapping},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const GESTURE_LIMIT: usize = 16;
const KEY_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Barrier {
    attachment: u64,
    mapping: u64,
    window: u64,
    input_revision: u64,
    deadline: Instant,
}

impl Barrier {
    fn admits(self, header: &VideoHeader, windows: &[WindowInfo]) -> bool {
        let revision = windows
            .iter()
            .find(|w| w.window_id == self.window)
            .map_or(0, |w| w.geometry.input_revision);
        header.attachment == self.attachment
            && header.mapping_id > self.mapping
            && (matches!(header.mapping, ViewMapping::Desktop { .. }) && self.window == 0
                || header.mapping.surfaces().iter().any(|surface| {
                    if self.window == 0 {
                        surface.enabled && surface.foreground
                    } else {
                        surface.window_id == self.window
                            && surface.geometry.input_revision >= revision.max(self.input_revision)
                    }
                }))
    }
}

#[derive(Clone, Copy, Debug)]
enum Handshake {
    Dormant,
    Activating { request: u64, barrier: Barrier },
    ClickMapping(Barrier),
    Reset { barrier: Option<Barrier> },
    FocusReset(Barrier),
    FocusRetry(Barrier),
    ClickAck(Barrier),
    Mapping { barrier: Barrier, click: bool },
    Ready,
}

impl Handshake {
    fn barrier(self) -> Option<Barrier> {
        match self {
            Self::Activating { barrier, .. }
            | Self::ClickMapping(barrier)
            | Self::FocusReset(barrier)
            | Self::FocusRetry(barrier)
            | Self::ClickAck(barrier)
            | Self::Mapping { barrier, .. } => Some(barrier),
            Self::Reset { barrier } => barrier,
            Self::Dormant | Self::Ready => None,
        }
    }
}

/// One retry of an explicit activation handshake, independent of local viewer
/// focus. Only the original reset can create this token; the retry cannot.
#[derive(Clone, Copy)]
pub struct FocusRecovery(Barrier);

impl FocusRecovery {
    pub fn deadline(self) -> Instant {
        self.0.deadline
    }

    pub fn matches(self, header: &VideoHeader, windows: &[WindowInfo]) -> bool {
        let revision = windows
            .iter()
            .find(|window| window.window_id == self.0.window)
            .map_or(0, |window| window.geometry.input_revision);
        header.attachment == self.0.attachment
            && header.mapping_id > self.0.mapping
            && header.mapping.surfaces().iter().any(|surface| {
                surface.window_id == self.0.window
                    && surface.enabled
                    && surface.foreground
                    && surface.geometry.input_revision >= revision.max(self.0.input_revision)
            })
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Pointer {
    Move([i32; 2]),
    Button {
        point: [i32; 2],
        button: Button,
        down: bool,
    },
    Wheel {
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
    },
}

#[derive(Clone, Debug)]
struct Gesture {
    attachment: u64,
    layout: u64,
    size: [u32; 2],
    mapping: ViewMapping,
    step: ActivationInput,
}

#[derive(Clone, Copy, Debug)]
enum ActivationInput {
    Pointer(Pointer),
    Key(RawKey),
}

impl Gesture {
    fn pointer(&self) -> Option<Pointer> {
        match self.step {
            ActivationInput::Pointer(pointer) => Some(pointer),
            ActivationInput::Key(_) => None,
        }
    }
}

#[derive(Debug)]
pub struct PlannedPointer {
    command: InputCommand,
    pointer: Pointer,
}

impl PlannedPointer {
    pub fn command(&self) -> &InputCommand {
        &self.command
    }

    pub fn into_command(self) -> InputCommand {
        self.command
    }

    pub fn pointer(&self) -> Pointer {
        self.pointer
    }
}

#[derive(Debug)]
pub enum PointerEffect {
    Send(PlannedPointer),
    Key(RawKey),
    BeginClick { point: [i32; 2], button: Button },
    Release(&'static str),
}

pub struct InputState {
    keyboard: Keyboard,
    acknowledged_keys: Vec<anyremote_input::KeyIdentity>,
    keyboard_in_flight: bool,
    remote_keys: bool,
    keys: VecDeque<(KeyboardEvent, u64)>,
    epoch: u64,
    focused: bool,
    pointer_epoch_active: bool,
    phase: Handshake,
    gesture: VecDeque<Gesture>,
    buttons: Vec<Button>,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            keyboard: Keyboard::new(),
            acknowledged_keys: Vec::new(),
            keyboard_in_flight: false,
            remote_keys: false,
            keys: VecDeque::new(),
            epoch: 0,
            focused: false,
            pointer_epoch_active: false,
            phase: Handshake::Dormant,
            gesture: VecDeque::new(),
            buttons: Vec::new(),
        }
    }
}

impl InputState {
    /// A newly selected viewer may still be painting its parked, background
    /// frame while Activate is in flight. A native hit query uses the same
    /// input revision and picture barrier as the eventual button gesture.
    pub fn selection_hit_ready(&self, frame: &VideoHeader, windows: &[WindowInfo]) -> bool {
        let current_foreground = || {
            frame.mapping.surfaces().iter().any(|surface| {
                surface.enabled
                    && surface.foreground
                    && windows.iter().any(|w| {
                        w.window_id == surface.window_id
                            && w.foreground
                            && surface.geometry.input_revision >= w.geometry.input_revision
                    })
            })
        };
        match self.phase {
            Handshake::Ready => current_foreground(),
            // The viewer examines the buffered physical press immediately
            // before poll advances this same presented frame to Ready. Static
            // windows need not produce another picture or native event.
            Handshake::Mapping {
                barrier,
                click: false,
            } => barrier.admits(frame, windows) && current_foreground(),
            Handshake::ClickMapping(barrier) => barrier.admits(frame, windows),
            _ => false,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn needs_activation_click(&self) -> bool {
        matches!(self.phase, Handshake::ClickMapping(_))
    }
    pub fn focused(&self) -> bool {
        self.focused
    }
    pub fn focus(&mut self, focused: bool) {
        self.focused = focused;
    }
    pub fn synchronized(&self) -> bool {
        self.keyboard.is_synchronized()
    }
    pub fn matches_acknowledged_keyboard(&self, state: &anyremote_session::KeyboardState) -> bool {
        self.synchronized()
            && state.synchronized
            && state.epoch == self.epoch
            && state
                .pressed
                .iter()
                .copied()
                .map(anyremote_input::KeyIdentity::from)
                .eq(self.acknowledged_keys.iter().copied())
    }
    pub fn arming(&self) -> bool {
        !matches!(self.phase, Handshake::Dormant | Handshake::Ready)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.phase.barrier().map(|b| b.deadline)
    }
    pub fn activating(&self, wire: u64) -> bool {
        matches!(self.phase, Handshake::Activating { request, .. } if request == wire)
    }
    pub fn focus_retry(&self) -> bool {
        matches!(self.phase, Handshake::FocusRetry(_))
    }
    pub fn focus_recovery(&self, now: Instant) -> Option<FocusRecovery> {
        match self.phase {
            Handshake::FocusReset(barrier)
            | Handshake::Reset {
                barrier: Some(barrier),
            } if now < barrier.deadline => Some(FocusRecovery(barrier)),
            _ => None,
        }
    }
    pub fn contains_id(&self, id: u64) -> bool {
        self.keys.iter().any(|(_, queued)| *queued == id)
    }
    pub fn owns_button(&self, button: Button) -> bool {
        self.buttons.contains(&button)
    }
    pub fn has_pressed_buttons(&self) -> bool {
        !self.buttons.is_empty()
    }

    /// True when this connection has remote input which an explicit Release
    /// would have to return. Local hit/native arbitration which never created
    /// a button or key request must not manufacture one.
    pub fn has_forwarded_input(&self) -> bool {
        !self.buttons.is_empty() || self.remote_keys || self.pointer_epoch_active
    }

    pub fn pointer_epoch_active(&self) -> bool {
        self.pointer_epoch_active
    }

    pub fn mark_pointer_active(&mut self) {
        self.pointer_epoch_active = true;
    }

    pub fn begin_pointer(&mut self) -> Result<(u64, Vec<u64>)> {
        self.gesture.clear();
        let cancelled = self
            .keys
            .drain(..)
            .map(|(_, id)| id)
            .filter(|id| *id != 0)
            .collect();
        let reset = self.reset_sender()?;
        let batch = self.keyboard.prepare(&[reset])?;
        let sequence = batch.sequence();
        self.keyboard_in_flight = true;
        self.buttons.clear();
        self.pointer_epoch_active = true;
        self.phase = Handshake::Reset { barrier: None };
        Ok((sequence, cancelled))
    }
    pub fn click_in_progress(&self) -> bool {
        !self.gesture.is_empty()
            || matches!(
                self.phase,
                Handshake::ClickAck(_) | Handshake::Mapping { click: true, .. }
            )
    }

    pub fn activation_in_flight(&self) -> bool {
        matches!(self.phase, Handshake::Activating { .. })
    }
    pub fn reconcile_released(&mut self, held: impl FnMut(anyremote_input::KeyIdentity) -> bool) {
        self.keyboard.reconcile_released(held);
    }
    pub fn owns_key(&self, key: anyremote_input::KeyIdentity) -> bool {
        self.keyboard.owns_key(key)
    }
    pub fn has_owned_keys(&self) -> bool {
        self.keyboard.has_owned_keys()
    }
    pub fn reconcile_released_owned(
        &mut self,
        forwarding: bool,
        is_down: impl FnMut(anyremote_input::KeyIdentity) -> bool,
    ) -> Result<usize> {
        let events = self.keyboard.reconcile_released_owned(forwarding, is_down);
        let count = events.len();
        if self.keys.len() + count > KEY_LIMIT {
            bail!("keyboard queue overflow; release required before further input");
        }
        for event in events {
            self.keys.push_back((event, 0));
        }
        Ok(count)
    }
    pub fn has_keyboard_blockers(&self) -> bool {
        self.keyboard.has_blockers()
    }
    pub fn keyboard_blocker_counts(&self) -> (usize, usize) {
        self.keyboard.blocker_counts()
    }
    pub fn block_held(&mut self, keys: impl IntoIterator<Item = u16>) {
        self.keyboard.block_held(keys);
    }

    /// Retires the entire local epoch before any cleanup request is emitted.
    pub fn invalidate(&mut self) -> Result<(KeyboardEvent, Vec<u64>)> {
        self.phase = Handshake::Dormant;
        self.gesture.clear();
        self.buttons.clear();
        self.pointer_epoch_active = false;
        let ids = self
            .keys
            .drain(..)
            .map(|(_, id)| id)
            .filter(|id| *id != 0)
            .collect();
        Ok((self.reset_sender()?, ids))
    }

    fn reset_sender(&mut self) -> Result<KeyboardEvent> {
        let reset = self.keyboard.reset()?;
        let KeyboardEvent::KeyboardReset { epoch } = reset else {
            unreachable!()
        };
        self.epoch = epoch;
        self.acknowledged_keys.clear();
        self.keyboard_in_flight = false;
        self.pointer_epoch_active = false;
        Ok(reset)
    }

    /// Abandon a prepared keyboard batch which never entered the ordered
    /// request queue. Committed buttons and possible remote key ownership are
    /// deliberately preserved for the caller's explicit cleanup decision.
    pub fn abort_prepared_keyboard(&mut self) -> Result<Vec<u64>> {
        self.phase = Handshake::Dormant;
        self.gesture.clear();
        self.reset_sender()?;
        Ok(self
            .keys
            .drain(..)
            .map(|(_, id)| id)
            .filter(|id| *id != 0)
            .collect())
    }

    /// Record that a prepared keyboard command entered the ordered request
    /// queue. A reset does not prove that its remote cleanup has completed.
    pub fn commit_keyboard(&mut self, forwarded: bool) {
        self.remote_keys |= forwarded;
    }

    /// A completed native cleanup observed an empty remote keyboard.
    pub fn confirm_release(&mut self) {
        self.buttons.clear();
        if !self.keyboard_in_flight {
            self.remote_keys = false;
            self.acknowledged_keys.clear();
        }
    }

    /// A disconnected connection can no longer carry an explicit cleanup.
    pub fn forget_forwarded_input(&mut self) {
        self.buttons.clear();
        self.remote_keys = false;
        self.acknowledged_keys.clear();
    }

    pub fn queue_reset(&mut self, reset: KeyboardEvent, id: u64) {
        self.phase = Handshake::Reset { barrier: None };
        self.keys.push_back((reset, id));
    }

    pub fn queue_resume(&mut self, reset: KeyboardEvent, header: &VideoHeader, now: Instant) {
        self.queue_view_reset(reset, header, 0, now);
    }

    pub fn queue_view_reset(
        &mut self,
        reset: KeyboardEvent,
        header: &VideoHeader,
        id: u64,
        now: Instant,
    ) {
        self.phase = Handshake::Reset {
            barrier: Some(Barrier {
                attachment: header.attachment,
                mapping: header.mapping_id,
                // Membership cleanup can precede the control-channel catalog
                // update. No activation target is promised here: the fresh
                // presented family, plus reset ACK, establishes where to resume.
                window: 0,
                input_revision: 0,
                deadline: now + Duration::from_secs(5),
            }),
        };
        self.keys.push_back((reset, id));
    }

    pub fn queue_focus_retry(
        &mut self,
        reset: KeyboardEvent,
        recovery: FocusRecovery,
        header: &VideoHeader,
    ) {
        let mut barrier = recovery.0;
        barrier.mapping = header.mapping_id;
        // Preserve the original focus deadline. Success still needs its own
        // reset ACK and a subsequently presented mapping, as the first attempt did.
        self.phase = Handshake::FocusRetry(barrier);
        self.keys.push_back((reset, 0));
    }

    pub fn activate(&mut self, request: u64, attachment: u64, mapping: u64, now: Instant) {
        self.phase = Handshake::Activating {
            request,
            barrier: Barrier {
                attachment,
                mapping,
                window: 0,
                input_revision: 0,
                deadline: now + Duration::from_secs(5),
            },
        };
    }

    /// Activation carries its own geometry barrier; WindowChanged ordering is irrelevant.
    pub fn activation(
        &mut self,
        wire: u64,
        outcome: ActivationOutcome,
        window: u64,
        input_revision: u64,
    ) -> Result<bool> {
        let Handshake::Activating {
            request,
            mut barrier,
        } = self.phase
        else {
            return Ok(false);
        };
        if request != wire {
            return Ok(false);
        }
        barrier.input_revision = input_revision;
        barrier.window = window;
        match outcome {
            ActivationOutcome::Foreground => {
                let reset = self.reset_sender()?;
                self.keys.push_back((reset, 0));
                self.phase = Handshake::FocusReset(barrier);
            }
            ActivationOutcome::NotForeground => self.phase = Handshake::ClickMapping(barrier),
        }
        Ok(true)
    }

    pub fn begin_click(
        &mut self,
        header: &VideoHeader,
        window: u64,
        button: Button,
        now: Instant,
    ) -> Result<(u64, Vec<u64>)> {
        let target = header
            .mapping
            .surfaces()
            .iter()
            .find(|surface| surface.window_id == window)
            .context("activation click target is absent from presented surfaces")?;
        // Only a denied activation owns a deferred gesture to continue. An
        // explicit new click retires all previous unsent keyboard/pointer intent.
        if !matches!(self.phase, Handshake::ClickMapping(_)) {
            self.gesture.clear();
        }
        let cancelled = self
            .keys
            .drain(..)
            .map(|(_, id)| id)
            .filter(|id| *id != 0)
            .collect();
        let reset = self.reset_sender()?;
        let batch = self.keyboard.prepare(&[reset])?;
        let sequence = batch.sequence();
        self.keyboard_in_flight = true;
        self.buttons.clear();
        self.buttons.push(button);
        self.phase = Handshake::ClickAck(Barrier {
            attachment: header.attachment,
            mapping: header.mapping_id,
            window,
            input_revision: target.geometry.input_revision,
            deadline: now + Duration::from_secs(5),
        });
        Ok((sequence, cancelled))
    }

    pub fn observe(&mut self, id: u64, raw: RawKey, forwarding: bool) -> Result<bool> {
        if self.keys.len() >= KEY_LIMIT {
            bail!("keyboard queue overflow; release required before further input");
        }
        let Some(event) = self.keyboard.observe(raw, forwarding)? else {
            return Ok(false);
        };
        self.keys.push_back((event, id));
        Ok(true)
    }

    pub fn has_unsent_keys(&self) -> bool {
        !self.keys.is_empty()
    }

    pub fn prepare(&mut self) -> Result<Option<(Vec<u64>, InputCommand)>> {
        if self.keys.is_empty() {
            return Ok(None);
        }
        let count = if matches!(
            self.keys.front(),
            Some((KeyboardEvent::KeyboardReset { .. }, _))
        ) {
            1
        } else {
            self.keys.len()
        };
        let events: Vec<_> = self
            .keys
            .iter()
            .take(count)
            .map(|(event, _)| event.clone())
            .collect();
        let batch = match self.keyboard.prepare(&events) {
            Ok(batch) => batch,
            Err(anyremote_input::Error::InFlight) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        self.keyboard_in_flight = true;
        let command = InputCommand::Keyboard {
            sequence: batch.sequence(),
            events: batch.events().iter().cloned().map(Into::into).collect(),
        };
        Ok(Some((
            self.keys.drain(..count).map(|(_, id)| id).collect(),
            command,
        )))
    }

    /// An unsolicited snapshot may invalidate synchronization, but cannot ACK a batch.
    /// Return false for a retired epoch, before inspecting its synchronization flag.
    pub fn snapshot(&mut self, sequence: Option<u64>, state: &KeyboardState) -> Result<bool> {
        if state.epoch != self.epoch {
            return Ok(false);
        }
        if !state.synchronized {
            return Ok(true);
        }
        if let Some(sequence) = sequence {
            match self.keyboard.acknowledge(sequence, state) {
                Ok(anyremote_input::Acknowledgment::Applied) => {
                    self.acknowledged_keys.clone_from(&state.pressed);
                    self.remote_keys = !state.pressed.is_empty();
                    self.keyboard_in_flight = false;
                }
                Ok(anyremote_input::Acknowledgment::Stale) => {}
                Err(error) => {
                    self.keyboard_in_flight = false;
                    return Err(error.into());
                }
            }
            if self.keyboard.is_synchronized() {
                self.phase = match self.phase {
                    Handshake::FocusReset(barrier) | Handshake::FocusRetry(barrier) => {
                        Handshake::Mapping {
                            barrier,
                            click: false,
                        }
                    }
                    Handshake::Reset {
                        barrier: Some(barrier),
                    } => Handshake::Mapping {
                        barrier,
                        click: false,
                    },
                    Handshake::Reset { barrier: None } => Handshake::Ready,
                    Handshake::ClickAck(barrier) => Handshake::Mapping {
                        barrier,
                        click: true,
                    },
                    phase => phase,
                };
            }
        } else if !self.keyboard_in_flight {
            // An unsolicited synchronized observation can reveal ownership,
            // but it cannot acknowledge a sent batch or disprove an earlier
            // one which raced this independent reply.
            self.remote_keys |= !state.pressed.is_empty();
        }
        Ok(false)
    }

    pub fn queue_pointer(&mut self, header: &VideoHeader, pointer: Pointer) -> Result<()> {
        let keep = match pointer {
            Pointer::Button { button, down, .. } => down || self.owns_button(button)
                || self.gesture.iter().any(|g| matches!(g.pointer(), Some(Pointer::Button { button: b, down: true, .. }) if b == button)),
            Pointer::Move(_) => !self.buttons.is_empty() || self.gesture.iter().any(|g| matches!(g.pointer(), Some(Pointer::Button { down: true, .. }))),
            Pointer::Wheel { .. } => false,
        };
        if !keep {
            return Ok(());
        }
        self.queue_activation_input(header, ActivationInput::Pointer(pointer))
    }

    /// Preserve keyboard transitions immediately following a real activation
    /// click until its own view has foreground and the input epoch is ready.
    pub fn queue_key_after_click(&mut self, header: &VideoHeader, raw: RawKey) -> Result<bool> {
        let Some(barrier) = self.phase.barrier() else {
            return Ok(false);
        };
        if !self.focused || header.attachment != barrier.attachment {
            return Ok(false);
        }
        let released = self
            .gesture
            .iter()
            .rev()
            .find_map(|step| match step.pointer() {
                Some(Pointer::Button {
                    button: Button::Left,
                    down,
                    ..
                }) => Some(!down),
                _ => None,
            })
            .unwrap_or_else(|| {
                matches!(self.phase, Handshake::Mapping { click: true, .. })
                    && !self.owns_button(Button::Left)
            });
        if released {
            self.queue_activation_input(header, ActivationInput::Key(raw))?;
        }
        Ok(released)
    }

    fn queue_activation_input(
        &mut self,
        header: &VideoHeader,
        step: ActivationInput,
    ) -> Result<()> {
        let value = Gesture {
            attachment: header.attachment,
            layout: header.mapping.layout_revision(),
            size: header.size,
            mapping: header.mapping.clone(),
            step,
        };
        if matches!(step, ActivationInput::Pointer(Pointer::Move(_)))
            && let Some(last) = self.gesture.back_mut()
            && matches!(last.pointer(), Some(Pointer::Move(_)))
        {
            *last = value;
            return Ok(());
        }
        if self.gesture.len() >= KEY_LIMIT
            || (value.pointer().is_some()
                && self
                    .gesture
                    .iter()
                    .filter(|g| g.pointer().is_some())
                    .count()
                    >= GESTURE_LIMIT)
        {
            bail!("activation gesture overflow; held input must be released");
        }
        self.gesture.push_back(value);
        Ok(())
    }

    /// Build the wire command without changing local ownership. A caller must
    /// commit only after the command has been accepted by the submission path.
    pub fn pointer_command(&self, mapping: u64, pointer: Pointer) -> Option<PlannedPointer> {
        self.pointer_command_with(mapping, pointer, &self.buttons)
    }

    fn pointer_command_with(
        &self,
        mapping: u64,
        pointer: Pointer,
        buttons: &[Button],
    ) -> Option<PlannedPointer> {
        let command = match pointer {
            Pointer::Move(point) => InputCommand::PointerMove {
                epoch: self.epoch,
                mapping_id: mapping,
                point,
            },
            Pointer::Button {
                point,
                button,
                down,
            } => {
                if !down && !buttons.contains(&button) {
                    return None;
                }
                InputCommand::Button {
                    epoch: self.epoch,
                    mapping_id: mapping,
                    point,
                    button: button.into(),
                    down,
                }
            }
            Pointer::Wheel {
                point,
                delta,
                horizontal,
            } => InputCommand::Wheel {
                epoch: self.epoch,
                mapping_id: mapping,
                point,
                delta,
                horizontal,
            },
        };
        Some(PlannedPointer { command, pointer })
    }

    /// Record ownership for a command which was actually submitted.
    pub fn commit_pointer(&mut self, pointer: Pointer) {
        Self::record_planned_button(&mut self.buttons, pointer);
    }

    #[cfg(test)]
    pub fn pointer(&mut self, mapping: u64, pointer: Pointer) -> Option<InputCommand> {
        let planned = self.pointer_command(mapping, pointer)?;
        self.commit_pointer(pointer);
        Some(planned.command)
    }

    pub fn poll(
        &mut self,
        header: Option<&VideoHeader>,
        foreground: bool,
        windows: &[WindowInfo],
        now: Instant,
    ) -> Result<Vec<PointerEffect>> {
        let Some(barrier) = self.phase.barrier() else {
            return Ok(Vec::new());
        };
        if now >= barrier.deadline {
            return Ok(vec![PointerEffect::Release("activation_timeout")]);
        }
        let Some(header) = header else {
            return Ok(Vec::new());
        };
        let fresh = barrier.admits(header, windows);
        let no_activate_overlay = windows
            .iter()
            .any(|w| w.window_id == barrier.window && w.floating_overlay && w.no_activate);
        let foreground = foreground && crate::input_gate::input_ready(&header.mapping);
        let compatible = self.gesture.iter().all(|g| {
            g.attachment == header.attachment
                && g.layout == header.mapping.layout_revision()
                && g.size == header.size
                && same_mapping(&g.mapping, &header.mapping)
        });
        if !compatible {
            return Ok(vec![PointerEffect::Release("gesture_scene_changed")]);
        }
        if matches!(self.phase, Handshake::ClickMapping(_)) {
            if !fresh {
                return Ok(Vec::new());
            }
            if !self.focused || !compatible {
                return Ok(vec![PointerEffect::Release("gesture_cancelled")]);
            }
            let Some(first) = self.gesture.front() else {
                return Ok(Vec::new());
            };
            let Some(Pointer::Button {
                point,
                button,
                down: true,
            }) = first.pointer()
            else {
                bail!("activation requires initial DOWN");
            };
            self.gesture.pop_front();
            return Ok(vec![PointerEffect::BeginClick { point, button }]);
        }
        let Handshake::Mapping { click, .. } = self.phase else {
            return Ok(Vec::new());
        };
        let mut effects = Vec::new();
        // A poll can plan several ordered commands before the caller submits
        // any of them. Predict button ownership across that batch without
        // committing it; each planned command commits after its own submit.
        let mut planned_buttons = self.buttons.clone();
        if click && !(fresh && foreground) {
            if no_activate_overlay && fresh && self.focused && compatible {
                // Explicitly scoped `WS_EX_NOACTIVATE` overlays never become
                // the Win32 foreground window; flush queued pointer motion/UP
                // once the click mapping is fresh and discard keyboard events.
                self.phase = Handshake::Ready;
                while let Some(gesture) = self.gesture.pop_front() {
                    if let ActivationInput::Pointer(pointer) = gesture.step
                        && let Some(planned) =
                            self.pointer_command_with(header.mapping_id, pointer, &planned_buttons)
                    {
                        Self::record_planned_button(&mut planned_buttons, pointer);
                        effects.push(PointerEffect::Send(planned));
                    }
                }
                return Ok(effects);
            }
            if self.gesture.iter().enumerate().any(|(index, g)| index > 0 && matches!(g.pointer(), Some(Pointer::Button { button, down: false, .. }) if self.owns_button(button))) {
                return Ok(vec![PointerEffect::Release("gesture_cancelled")]);
            }
            while self
                .gesture
                .front()
                .is_some_and(|g| matches!(g.pointer(), Some(Pointer::Button { down: false, .. })))
            {
                let gesture = self.gesture.pop_front().context("UP exists")?;
                let pointer = gesture.pointer().expect("checked UP");
                if let Some(planned) =
                    self.pointer_command_with(header.mapping_id, pointer, &planned_buttons)
                {
                    Self::record_planned_button(&mut planned_buttons, pointer);
                    effects.push(PointerEffect::Send(planned));
                }
            }
        }
        if !fresh {
            return Ok(effects);
        }
        if self.gesture.is_empty() {
            // Button-up and the next physical keystroke can arrive in two
            // different event-loop turns, before the catalog shows focus.
            if !click || foreground || no_activate_overlay {
                self.phase = Handshake::Ready;
            }
            return Ok(effects);
        }
        if !foreground {
            return Ok(effects);
        }
        if !self.focused || !compatible {
            effects.push(PointerEffect::Release("gesture_cancelled"));
            return Ok(effects);
        }
        self.phase = Handshake::Ready;
        while let Some(gesture) = self.gesture.pop_front() {
            match gesture.step {
                ActivationInput::Pointer(pointer) => {
                    if let Some(planned) =
                        self.pointer_command_with(header.mapping_id, pointer, &planned_buttons)
                    {
                        Self::record_planned_button(&mut planned_buttons, pointer);
                        effects.push(PointerEffect::Send(planned));
                    }
                }
                ActivationInput::Key(key) => effects.push(PointerEffect::Key(key)),
            }
        }
        Ok(effects)
    }

    fn record_planned_button(buttons: &mut Vec<Button>, pointer: Pointer) {
        let Pointer::Button { button, down, .. } = pointer else {
            return;
        };
        if down {
            if !buttons.contains(&button) {
                buttons.push(button);
            }
        } else {
            buttons.retain(|owned| *owned != button);
        }
    }
}

pub fn same_mapping(before: &ViewMapping, after: &ViewMapping) -> bool {
    match (before, after) {
        (
            ViewMapping::Window {
                window_id: a,
                surfaces: sa,
                ..
            },
            ViewMapping::Window {
                window_id: b,
                surfaces: sb,
                ..
            },
        ) => a == b && same_scene(sa, sb),
        (ViewMapping::Desktop { .. }, ViewMapping::Desktop { .. }) => before == after,
        _ => false,
    }
}

fn same_scene(before: &[SurfaceMapping], after: &[SurfaceMapping]) -> bool {
    before.len() == after.len()
        && before.iter().zip(after).all(|(a, b)| {
            a.window_id == b.window_id
                && a.enabled == b.enabled
                && a.geometry.window == b.geometry.window
                && a.geometry.client == b.geometry.client
                && a.geometry.capture_origin == b.geometry.capture_origin
                && a.geometry.layout_revision == b.geometry.layout_revision
        })
}

#[cfg(test)]
mod tests;
