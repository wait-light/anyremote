//! Transport-independent input ownership for a remote control connection.
//!
//! [`Keyboard`] distinguishes observed physical keys, queued intent and the
//! last acknowledged remote state. Start with [`Keyboard::reset`], transmit
//! batches in order, and acknowledge the exact sequence. Observe local keys
//! even while forwarding is disabled. After losing focus or reconnecting,
//! reset again: held keys remain blocked until released, so a held Ctrl cannot
//! silently turn subsequent input into a shortcut in a new view.
//!
//! This crate does not inject input, own a transport, synthesize text, or poll.
//! The caller must preserve event order and explicitly release receiving-side
//! ownership on disconnect. See the `keyboard` and `receiver` examples.
#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod hid;
mod keyboard;
mod pointer;
mod receiver;
pub use hid::PhysicalKey;
pub use keyboard::RawKey;
pub use pointer::{Button, ButtonBackend, Buttons, GesturePhase, ScrollDelta};
pub use receiver::{KeyboardBackend, KeyboardReceiver, ReceiveError, ReceiveFailure};
use std::{error, fmt};

/// A rejected input transition or synchronization operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The virtual key, scan code or message kind is unsupported.
    InvalidKey,
    /// A transition, repeat count or acknowledgment is inconsistent.
    InvalidTransition,
    /// A batch is already awaiting acknowledgment.
    InFlight,
    /// A reset must be sent before further key transitions.
    ResetRequired,
    /// An identifier cannot be incremented; create a new connection state.
    Exhausted,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidKey => "unsupported key identity or keyboard message",
            Self::InvalidTransition => "inconsistent keyboard transition or acknowledgment",
            Self::InFlight => "a keyboard batch is already in flight",
            Self::ResetRequired => "keyboard reset must be transmitted first",
            Self::Exhausted => "keyboard identifier exhausted",
        })
    }
}
impl error::Error for Error {}

/// Set-1 physical key identity, or an explicit virtual-key fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyIdentity {
    /// Windows virtual key, retaining left/right modifier identity.
    pub virtual_key: u16,
    /// Set-1 byte; zero means virtual-key fallback. Pause uses zero.
    pub scan_code: u16,
    /// Whether the Set-1 scan code carries an E0 prefix.
    pub extended: bool,
}
impl KeyIdentity {
    /// Compare physical identity even if the keyboard layout changes the VK.
    pub fn same_physical_key(self, other: Self) -> bool {
        keyboard::key_tag(self) == keyboard::key_tag(other)
    }

    /// Construct a validated Windows [`KeyIdentity`] from a USB HID [`PhysicalKey`].
    pub fn from_physical_key(key: PhysicalKey) -> Option<Self> {
        key.to_win32_identity()
    }

    /// Convert this identity to a platform-neutral USB HID [`PhysicalKey`].
    pub fn to_physical_key(self) -> Option<PhysicalKey> {
        PhysicalKey::from_win32_identity(self)
    }
}
/// Validate a raw identity before forwarding or injecting it.
pub fn validate_key_identity(key: KeyIdentity) -> Result<(), Error> {
    if key.virtual_key == 0
        || key.virtual_key > 0xfe
        || matches!(key.virtual_key, 1 | 2 | 4..=6 | 0xe5 | 0xe7)
        || key.scan_code > 0xff
        || (key.virtual_key == 0x13 && key.scan_code != 0)
        || (key.scan_code == 0 && matches!(key.virtual_key, 0x10..=0x12))
    {
        return Err(Error::InvalidKey);
    }
    Ok(())
}
impl RawKey {
    /// Decode WM_KEYDOWN/UP or WM_SYSKEYDOWN/UP and their event-time lParam.
    /// WM_CHAR and IME messages must travel through a separate text path.
    pub fn from_win32_message(message: u32, virtual_key: u16, flags: isize) -> Result<Self, Error> {
        if !matches!(message, 0x100 | 0x101 | 0x104 | 0x105) {
            return Err(Error::InvalidKey);
        }
        let key = Self::from_message(message, virtual_key, flags);
        validate_key_identity(key.key)?;
        if key.repeat_count == 0 || (!key.down && (key.repeat_count != 1 || key.repeat)) {
            return Err(Error::InvalidTransition);
        }
        Ok(key)
    }
}

/// Keyboard-only commands. Encoding and transport are chosen by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyboardEvent {
    /// Release remote ownership and acknowledge this new epoch before typing.
    KeyboardReset {
        /// Monotonically increasing ownership epoch within this connection.
        epoch: u64,
    },
    /// A raw key transition or repeat.
    KeyEvent {
        /// Ownership epoch.
        epoch: u64,
        /// Original key identity.
        key: KeyIdentity,
        /// Press/repeat when true, release when false.
        down: bool,
        /// Event-time previous-down flag.
        repeat: bool,
        /// Original nonzero Win32 repeat count; releases must have count one.
        repeat_count: u16,
        /// Original message was WM_SYSKEYDOWN/UP.
        system: bool,
    },
}

/// Receiver's injected ownership after processing an entire batch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeyboardState {
    /// Epoch of the applied batch.
    pub epoch: u64,
    /// True only if the receiver completed the reset and all transitions.
    pub synchronized: bool,
    /// Injected keys still owned by this connection, without duplicates.
    pub pressed: Vec<KeyIdentity>,
}

/// An immutable batch ready for transmission. Only one may be in flight.
#[derive(Debug)]
pub struct Batch {
    sequence: u64,
    events: Vec<KeyboardEvent>,
}
impl Batch {
    /// Sequence to echo in the acknowledgment.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Events to transmit in this exact order.
    pub fn events(&self) -> &[KeyboardEvent] {
        &self.events
    }
}

/// Result of an acknowledgment; stale responses never reopen a reset barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acknowledgment {
    /// The sent state is confirmed by the receiver.
    Applied,
    /// The response belongs to a batch invalidated by reset or already finished.
    Stale,
}

/// Per-connection keyboard state. External event queues must preserve order.
#[derive(Default)]
pub struct Keyboard {
    inner: keyboard::Keyboard,
    sequence: u64,
    flight: Option<(u64, keyboard::Flight)>,
}
impl Keyboard {
    /// Start unsynchronized. Call `reset` before accepting remote key presses.
    pub fn new() -> Self {
        Self::default()
    }
    /// Invalidate the old batch and return a reset command. Discard unsent old
    /// events from the caller's queue. Physical held keys remain blockers.
    pub fn reset(&mut self) -> Result<KeyboardEvent, Error> {
        if self.inner.epoch == u64::MAX {
            return Err(Error::Exhausted);
        }
        self.inner.reset("application reset");
        self.flight = None;
        Ok(KeyboardEvent::KeyboardReset {
            epoch: self.inner.epoch,
        })
    }
    /// Observe a physical transition. `forward=false` records it without
    /// acquiring remote ownership. Returns a command to append to your queue.
    pub fn observe(&mut self, key: RawKey, forward: bool) -> Result<Option<KeyboardEvent>, Error> {
        validate_key_identity(key.key)?;
        self.inner
            .observe(key, forward)
            .map_err(|_| Error::InvalidTransition)
    }
    /// Freeze the expected remote state for 1..=256 ordered commands. An error
    /// leaves the caller's queue untouched; transmit only a successful batch.
    pub fn prepare(&mut self, events: &[KeyboardEvent]) -> Result<Batch, Error> {
        if self.flight.is_some() {
            return Err(Error::InFlight);
        }
        if events.is_empty() || events.len() > 256 {
            return Err(Error::InvalidTransition);
        }
        let reset = matches!(events, [KeyboardEvent::KeyboardReset { epoch }] if *epoch == self.inner.epoch);
        if reset && !self.inner.reset_pending {
            return Err(Error::ResetRequired);
        }
        if self.inner.reset_pending && !reset {
            return Err(Error::ResetRequired);
        }
        if !reset && !self.inner.synchronized {
            return Err(Error::ResetRequired);
        }
        for event in events {
            match event {
                KeyboardEvent::KeyboardReset { .. } if !reset => {
                    return Err(Error::InvalidTransition);
                }
                KeyboardEvent::KeyEvent {
                    epoch,
                    key,
                    down,
                    repeat,
                    repeat_count,
                    ..
                } => {
                    validate_key_identity(*key)?;
                    if *epoch != self.inner.epoch
                        || *repeat_count == 0
                        || (!down && (*repeat || *repeat_count != 1))
                    {
                        return Err(Error::InvalidTransition);
                    }
                }
                _ => {}
            }
        }
        let flight = self.inner.checked_flight(events)?;
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Exhausted)?;
        self.flight = Some((self.sequence, flight));
        self.inner.reset_pending = false;
        Ok(Batch {
            sequence: self.sequence,
            events: events.to_vec(),
        })
    }
    /// Validate an acknowledgment against the sent snapshot, not newer queued
    /// intent. On mismatch, call `reset` and discard the old outgoing queue.
    pub fn acknowledge(
        &mut self,
        sequence: u64,
        state: &KeyboardState,
    ) -> Result<Acknowledgment, Error> {
        let Some((expected, flight)) = &self.flight else {
            return Ok(Acknowledgment::Stale);
        };
        if *expected != sequence {
            return Ok(Acknowledgment::Stale);
        }
        if state.pressed.len() > 256
            || state
                .pressed
                .iter()
                .any(|key| validate_key_identity(*key).is_err())
        {
            self.inner.synchronized = false;
            self.flight = None;
            return Err(Error::InvalidTransition);
        }
        if self.inner.acknowledge(flight, state, true).is_err() {
            self.inner.synchronized = false;
            self.flight = None;
            return Err(Error::InvalidTransition);
        }
        self.flight = None;
        Ok(Acknowledgment::Applied)
    }
    /// Whether the remote reset has been acknowledged and forwarding is allowed.
    pub fn is_synchronized(&self) -> bool {
        self.inner.synchronized
    }
    /// Whether the sender currently tracks `key` as remotely pressed.
    pub fn owns_key(&self, key: KeyIdentity) -> bool {
        self.inner.owns_key(key)
    }
    /// Whether any key is currently tracked as remotely pressed.
    pub fn has_owned_keys(&self) -> bool {
        self.inner.has_owned_keys()
    }
    /// Reconcile remotely owned keys whose physical key-up was dropped by the
    /// OS or IME. Emits release-only events and never synthesizes key-downs.
    pub fn reconcile_released_owned(
        &mut self,
        forward: bool,
        is_down: impl FnMut(KeyIdentity) -> bool,
    ) -> Vec<KeyboardEvent> {
        self.inner.reconcile_released_owned(forward, is_down)
    }
    /// Whether previously held or unobserved physical keys are still blocking
    /// fresh key-down forwarding.
    pub fn has_blockers(&self) -> bool {
        self.inner.has_blockers()
    }
    /// Number of `(observed_blocked, unobserved_held)` keys currently blocking
    /// fresh key-down forwarding.
    pub fn blocker_counts(&self) -> (usize, usize) {
        self.inner.blocker_counts()
    }
    /// Reconcile missed key-ups after refocus. This only releases blockers;
    /// it never synthesizes a remote key-down from an asynchronous snapshot.
    pub fn reconcile_released(&mut self, is_down: impl FnMut(KeyIdentity) -> bool) {
        self.inner.forget_released_blockers(is_down);
    }
    /// Block held VKs discovered at focus acquisition until their release.
    pub fn block_held(&mut self, keys: impl IntoIterator<Item = u16>) {
        self.inner.block_unobserved_held(keys);
    }
}
