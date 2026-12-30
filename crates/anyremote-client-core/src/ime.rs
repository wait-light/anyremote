//! A local composition belongs to one acknowledged input lease and editor.
//! Only one text request is in flight. An unknown write is never retried.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use anyremote_session::{
    CleanupResult, ServerEvent, TextCommand, TextGeometry, WindowInfo, WindowRole,
    media::{VideoHeader, ViewMapping},
};
use anyremote_text::{Context, Operation, Preedit};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Bounded backoff when opening a window-mode text lease hits a transient
/// pre-open rejection (for example `Busy` during a foreground WinEvent burst or
/// `FocusLost` right after switching back from the host desktop).
const OPEN_RETRY_BACKOFF_MS: [u64; 6] = [40, 100, 200, 400, 800, 1500];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenRetry {
    target: Target,
    attempts: u8,
    after: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub attachment: u64,
    pub keyboard_epoch: u64,
    pub window: u64,
    pub desktop_revision: Option<u64>,
}

impl Target {
    /// Two targets refer to the same text lease identity when they share the
    /// same attachment, keyboard epoch, remote HWND, and desktop/window mode.
    /// In desktop mode, non-geometric `input_revision` advances (such as window
    /// title updates while typing) must not tear down an active IME lease.
    pub fn same_identity(self, other: Self) -> bool {
        self.attachment == other.attachment
            && self.keyboard_epoch == other.keyboard_epoch
            && self.window == other.window
            && self.desktop_revision.is_some() == other.desktop_revision.is_some()
    }
}

/// No foreground inference. Only an unambiguous foreground catalog entry
/// intersecting the presented monitor can be proposed to the source.
pub fn desktop_window<'a>(
    header: &VideoHeader,
    windows: &'a [WindowInfo],
) -> Option<&'a WindowInfo> {
    let ViewMapping::Desktop { bounds, .. } = &header.mapping else {
        return None;
    };
    let mut candidates = windows.iter().filter(|w| w.foreground);
    let w = candidates.next()?;
    let c = w.geometry.client;
    (candidates.next().is_none()
        && w.role != WindowRole::Menu
        && w.visible
        && w.enabled
        && !w.minimized
        && c[2] > c[0]
        && c[3] > c[1]
        && c[0] < bounds[2]
        && c[2] > bounds[0]
        && c[1] < bounds[3]
        && c[3] > bounds[1])
        .then_some(w)
}

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Editor {
    target: Target,
    generation: u64,
    epoch: u64,
    input_lifetime: u64,
    pub native_composition: bool,
}

/// The insertion point and the visible client area of the window hosting the
/// editor. Both rectangles must refer to the same frame and coordinate space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImePlacement {
    pub caret: [i32; 4],
    pub document: [i32; 4],
}

pub enum Edit {
    Start,
    Update(Preedit),
    Result(Vec<u16>),
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Open,
    Apply,
    Close,
}

#[derive(Default)]
pub struct Ime {
    target: Option<Target>,
    generation: Option<u64>,
    context: Option<Context>,
    geometry: Option<TextGeometry>,
    pending: Option<(u64, Request)>,
    edits: VecDeque<Edit>,
    last_id: u64,
    composition: Option<(u64, u64)>,
    blocked: bool,
    retiring: bool,
    close_failed: bool,
    input_lifetime: u64,
    open_retry: Option<OpenRetry>,
}

impl Ime {
    pub fn deadline(&self) -> Option<Instant> {
        (!self.blocked && !self.retiring && self.target.is_none() && self.pending.is_none())
            .then(|| self.open_retry.map(|retry| retry.after))
            .flatten()
    }

    fn schedule_open_retry(&mut self, target: Target, now: Instant) -> bool {
        let attempts = self
            .open_retry
            .filter(|retry| retry.target.same_identity(target))
            .map_or(0, |retry| retry.attempts);
        let Some(&delay_ms) = OPEN_RETRY_BACKOFF_MS.get(usize::from(attempts)) else {
            return false;
        };
        self.open_retry = Some(OpenRetry {
            target,
            attempts: attempts + 1,
            after: now + Duration::from_millis(delay_ms),
        });
        true
    }
    pub fn active_target(&self) -> Option<Target> {
        (!self.blocked
            && !self.retiring
            && (self.generation.is_some() || matches!(self.pending, Some((_, Request::Open)))))
        .then_some(self.target)
        .flatten()
    }

    /// True while a text lease is actively opening or backing off after a
    /// transient pre-mutation `Busy`/`FocusLost` rejection. Callers keep the
    /// HWND's local HIMC attached during this short window so Windows 11 does
    /// not flash IME to English or disable Shift toggles.
    pub fn is_opening_or_retrying(&self) -> bool {
        !self.blocked
            && !self.retiring
            && (matches!(self.pending, Some((_, Request::Open))) || self.open_retry.is_some())
    }

    pub fn editor(&self) -> Option<Editor> {
        let context = self.context.as_ref()?;
        if self.blocked || self.retiring || !(context.can_insert || context.supported) {
            return None;
        }
        Some(Editor {
            target: self.target?,
            generation: self.generation?,
            epoch: context.epoch,
            input_lifetime: self.input_lifetime,
            native_composition: context.supported,
        })
    }

    pub fn local_editor(
        &self,
        target: Option<Target>,
        _placement: Option<ImePlacement>,
    ) -> Option<Editor> {
        let desired = target?;
        self.editor()
            .filter(|editor| editor.target.same_identity(desired))
    }

    pub fn context(&self) -> Option<&Context> {
        self.editor()?;
        self.context.as_ref()
    }

    pub fn placement_in_image(
        &self,
        frame: &VideoHeader,
        windows: &[WindowInfo],
    ) -> Option<ImePlacement> {
        let editor = self.editor()?;
        let context = self.context.as_ref()?;
        let observed = self.geometry.as_ref()?;
        let g = match &frame.mapping {
            ViewMapping::Window { surfaces, .. } if editor.target.desktop_revision.is_none() => {
                &surfaces
                    .iter()
                    .find(|s| s.window_id == editor.target.window && s.enabled && s.foreground)?
                    .geometry
            }
            ViewMapping::Desktop { .. } => {
                let w = desktop_window(frame, windows)?;
                if w.window_id != editor.target.window || w.dpi != observed.dpi {
                    return None;
                }
                &w.geometry
            }
            _ => return None,
        };
        let caret = context.caret?;
        let bounds_envelope = g.window;
        if frame.attachment != editor.target.attachment
            || context.clipped
            || g.position_revision != observed.position_revision
            || g.layout_revision != observed.layout_revision
            || g.window != observed.window
            || g.client != observed.client
            || caret[0] < bounds_envelope[0].saturating_sub(4)
            || caret[1] < bounds_envelope[1].saturating_sub(4)
            || caret[2] > bounds_envelope[2].saturating_add(4)
            || caret[3] > bounds_envelope[3].saturating_add(4)
            || caret[3] <= caret[1]
            || caret[2] < caret[0]
        {
            return None;
        }
        let [x, y] = frame.mapping.origin();
        let bounds = g.client;
        let extent = [
            i32::try_from(frame.size[0]).ok()?,
            i32::try_from(frame.size[1]).ok()?,
        ];
        let document = std::array::from_fn(|i| {
            bounds[i]
                .saturating_sub([x, y][i % 2])
                .clamp(0, extent[i % 2])
        });
        let caret = [
            caret[0].checked_sub(x)?.clamp(0, extent[0]),
            caret[1].checked_sub(y)?.clamp(0, extent[1]),
            caret[2].checked_sub(x)?.clamp(0, extent[0]),
            caret[3].checked_sub(y)?.clamp(0, extent[1]),
        ];
        if caret[3] <= caret[1] {
            return None;
        }
        Some(ImePlacement { caret, document })
    }

    pub fn enqueue(&mut self, editor: Editor, edit: Edit) {
        if self.editor() != Some(editor) {
            return;
        }
        if matches!(edit, Edit::Update(_)) && matches!(self.edits.back(), Some(Edit::Update(_))) {
            self.edits.pop_back();
        }
        if self.edits.len() >= 32 {
            self.stop_editing();
        } else {
            self.edits.push_back(edit);
        }
    }

    fn stop_editing(&mut self) {
        self.edits.clear();
        self.composition = None;
        self.blocked = true;
        // Close releases even a composition whose preceding ACK was unknown.
        self.retiring = self.generation.is_some();
    }

    fn closed(&mut self) {
        let failed_target = self.blocked.then_some(self.target).flatten();
        let open_retry = (!self.blocked).then_some(self.open_retry).flatten();
        *self = Self {
            target: failed_target,
            blocked: failed_target.is_some(),
            open_retry,
            ..Default::default()
        };
    }

    fn operation(&mut self) -> Option<Operation> {
        let editor = self.editor()?;
        while let Some(edit) = self.edits.pop_front() {
            match edit {
                Edit::Start if editor.native_composition && self.composition.is_none() => {
                    self.last_id += 1;
                    self.composition = Some((self.last_id, 0));
                    return Some(Operation::Begin {
                        context: editor.epoch,
                        composition: self.last_id,
                    });
                }
                // Some IMEs commit a segment and immediately start a new preedit.
                Edit::Update(preedit) if editor.native_composition => {
                    if let Some((composition, serial)) = &mut self.composition {
                        *serial += 1;
                        return Some(Operation::Update {
                            composition: *composition,
                            serial: *serial,
                            preedit,
                        });
                    }
                    self.edits.push_front(Edit::Update(preedit));
                    self.edits.push_front(Edit::Start);
                }
                Edit::Result(text) if !text.is_empty() => {
                    if let Some((composition, serial)) = self.composition.take() {
                        return Some(Operation::Commit {
                            composition,
                            serial: serial + 1,
                            text,
                        });
                    }
                    if editor.native_composition {
                        self.edits.push_front(Edit::Result(text));
                        self.edits.push_front(Edit::Start);
                    } else {
                        self.last_id += 1;
                        return Some(Operation::Insert {
                            context: editor.epoch,
                            transaction: self.last_id,
                            text,
                        });
                    }
                }
                Edit::End | Edit::Result(_) => {
                    if let Some((composition, serial)) = self.composition.take() {
                        return Some(Operation::Cancel {
                            composition,
                            serial: serial + 1,
                        });
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The host revokes text on attachment/keyboard lease loss. Within the
    /// same lease wait for exact-generation Close before targeting another HWND.
    #[cfg(test)]
    pub fn next(
        &mut self,
        desired: Option<Target>,
        authority: Option<(u64, u64)>,
        mapping: Option<u64>,
    ) -> Option<TextCommand> {
        self.next_at(desired, authority, mapping, Instant::now())
    }

    pub fn next_at(
        &mut self,
        desired: Option<Target>,
        authority: Option<(u64, u64)>,
        mapping: Option<u64>,
        now: Instant,
    ) -> Option<TextCommand> {
        if self
            .open_retry
            .is_some_and(|retry| !desired.is_some_and(|d| retry.target.same_identity(d)))
        {
            self.open_retry = None;
        }
        if let Some(old) = self.target
            && !desired.is_some_and(|d| old.same_identity(d))
        {
            if Some((old.attachment, old.keyboard_epoch)) != authority
                || (self.generation.is_none() && self.pending.is_none())
            {
                *self = Self::default();
            } else {
                self.retiring = true;
                self.edits.clear();
            }
        }
        if self.pending.is_some() {
            return None;
        }
        if self.retiring {
            return (!self.close_failed).then_some(TextCommand::Close {
                generation: self.generation?,
            });
        }
        if self.target.is_none() {
            let target = desired?;
            if let Some(retry) = self.open_retry
                && retry.target.same_identity(target)
                && now < retry.after
            {
                return None;
            }
            let command = match target.desktop_revision {
                Some(input_revision) => TextCommand::OpenDesktop {
                    window_id: target.window,
                    mapping_id: mapping?,
                    input_revision,
                },
                None => TextCommand::Open {
                    window_id: target.window,
                },
            };
            self.target = Some(target);
            return Some(command);
        }
        Some(TextCommand::Apply {
            generation: self.generation?,
            operation: self.operation()?,
        })
    }

    pub fn sent(&mut self, wire: u64, command: &TextCommand) {
        let request = match command {
            TextCommand::Open { .. } | TextCommand::OpenDesktop { .. } => Request::Open,
            TextCommand::Close { .. } => Request::Close,
            _ => Request::Apply,
        };
        self.pending = Some((wire, request));
    }

    pub fn send_failed(&mut self) {
        self.stop_editing();
        self.close_failed = true;
    }

    pub fn rejected_write(&self, event: &ServerEvent) -> bool {
        matches!(event, ServerEvent::TextResult{request_id,outcome,..}
            if self.pending==Some((request_id.get(),Request::Apply)) && !outcome.as_ref().is_ok_and(|reply|reply.accepted))
    }

    #[cfg(test)]
    pub fn server(&mut self, event: &ServerEvent) {
        self.server_at(event, Instant::now());
    }

    pub fn server_at(&mut self, event: &ServerEvent, now: Instant) {
        let Some(target) = self.target else { return };
        match event {
            ServerEvent::TextResult {
                request_id,
                attachment,
                generation,
                outcome,
                cleanup,
            } if *attachment == target.attachment
                && self.pending.is_some_and(|(id, _)| id == request_id.get()) =>
            {
                let request = self.pending.take().expect("matched pending request").1;
                if request == Request::Close {
                    if matches!(cleanup, Some(CleanupResult::Complete)) {
                        self.closed();
                    } else {
                        self.close_failed = true;
                    }
                    return;
                }
                if request == Request::Open && outcome.as_ref().is_ok_and(|r| r.accepted) {
                    self.generation = *generation;
                    self.open_retry = None;
                }
                if request == Request::Open
                    && generation.is_none()
                    && cleanup.is_none()
                    && outcome.as_ref().is_err_and(|failure| {
                        matches!(
                            failure.kind,
                            anyremote_text::FailureKind::Busy
                                | anyremote_text::FailureKind::FocusLost
                                | anyremote_text::FailureKind::StaleContext
                                | anyremote_text::FailureKind::Cancelled
                        )
                    })
                {
                    // Transient pre-open rejection (zero native mutations):
                    // never permanently brick IME for this window/epoch; retry
                    // after bounded backoff unless the budget is exhausted.
                    if self.schedule_open_retry(target, now) {
                        self.target = None;
                    } else {
                        self.stop_editing();
                    }
                    return;
                }
                if (request == Request::Apply && self.generation != *generation)
                    || cleanup.is_some()
                {
                    self.stop_editing();
                    return;
                }
                match outcome {
                    Ok(reply) if reply.accepted => {
                        self.observe(&reply.context, None);
                    }
                    Ok(reply) if request == Request::Apply => {
                        let fatal = reply.failure.as_ref().is_some_and(|failure| {
                            matches!(
                                failure.kind,
                                anyremote_text::FailureKind::OutcomeUnknown
                                    | anyremote_text::FailureKind::CleanupPending
                            )
                        });
                        if fatal {
                            self.stop_editing();
                        } else {
                            // Deterministic pre-mutation rejection (for example
                            // StaleContext, FocusLost, ReadOnly, or Sensitive):
                            // abort only the stale local edits and adopt the
                            // fresh remote context so IME keeps working without
                            // requiring the user to leave and refocus the window.
                            self.edits.clear();
                            self.composition = None;
                            self.input_lifetime = self.input_lifetime.saturating_add(1);
                            self.observe(&reply.context, None);
                        }
                    }
                    Ok(_) => {
                        self.stop_editing();
                    }
                    Err(failure) if request == Request::Apply && cleanup.is_none() => {
                        match failure.kind {
                            anyremote_text::FailureKind::Busy => {
                                // Pre-mutation Busy on Apply (e.g. concurrent
                                // catalog observation race): discard only the
                                // unapplied local edit without bricking the
                                // live text lease.
                                self.edits.clear();
                                self.composition = None;
                                self.input_lifetime = self.input_lifetime.saturating_add(1);
                            }
                            anyremote_text::FailureKind::StaleContext
                            | anyremote_text::FailureKind::FocusLost
                            | anyremote_text::FailureKind::Cancelled => {
                                // Pre-mutation lease loss without native
                                // mutation: reopen with bounded backoff instead
                                // of locking IME out until refocus.
                                self.edits.clear();
                                self.composition = None;
                                self.generation = None;
                                self.context = None;
                                self.geometry = None;
                                self.input_lifetime = self.input_lifetime.saturating_add(1);
                                if self.schedule_open_retry(target, now) {
                                    self.target = None;
                                } else {
                                    self.stop_editing();
                                }
                            }
                            _ => self.stop_editing(),
                        }
                    }
                    Err(_) => {
                        self.stop_editing();
                    }
                }
            }
            ServerEvent::TextContext {
                attachment,
                generation,
                window_id,
                geometry,
                context,
            } if *attachment == target.attachment
                && self.generation == Some(*generation)
                && *window_id == target.window =>
            {
                self.observe(context, Some(geometry));
            }
            ServerEvent::TextState {
                attachment,
                generation,
                cleanup,
            } if *attachment == target.attachment && self.generation == Some(*generation) => {
                if matches!(cleanup, CleanupResult::Complete) {
                    // A clean spontaneous lease retirement (for example during a
                    // transient drag or focus handoff) has proven cleanup. Retry
                    // with bounded backoff instead of permanently bricking IME,
                    // while still honoring an explicit block after fatal errors.
                    if !self.retiring && !self.blocked {
                        if self.schedule_open_retry(target, now) {
                            self.closed();
                        } else {
                            self.blocked = true;
                            self.closed();
                        }
                    } else {
                        self.closed();
                    }
                } else {
                    if !self.retiring {
                        self.stop_editing();
                    }
                    self.close_failed = true;
                }
            }
            ServerEvent::Error { request_id, .. }
                if self.pending.is_some_and(|(id, _)| id == request_id.get()) =>
            {
                self.pending = None;
                self.stop_editing();
            }
            _ => {}
        }
    }

    fn observe(&mut self, context: &Context, geometry: Option<&TextGeometry>) {
        if self.retiring || self.blocked {
            return;
        }
        let mut next_context = context.clone();
        let mut next_geometry = geometry.cloned();
        if let Some(previous) = &self.context {
            if (context.epoch, context.revision) < (previous.epoch, previous.revision) {
                return;
            }
            let context_changed = context.epoch != previous.epoch
                || context.can_insert != previous.can_insert
                || context.supported != previous.supported;
            let ended = self.composition.is_some_and(|(id, _)| {
                context
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.composition == id)
            });
            if context_changed || ended {
                self.input_lifetime += 1;
                self.edits.clear();
                if self.composition.take().is_some() && context.composition.is_some() {
                    // Native cleanup owns any surviving range. A late commit must never
                    // become an insert into a different field or an app-ended range.
                    self.stop_editing();
                    return;
                }
            }
            if geometry.is_none()
                && (context.epoch, context.revision) == (previous.epoch, previous.revision)
            {
                return; // A request reply has no bound caret.
            }
            // A TextResult reply intentionally strips `context.caret` and carries
            // `geometry: None` (the companion `TextContext` follows with the fresh
            // verified caret). While staying on the same editor epoch, retain the
            // last verified caret and geometry instead of wiping placement to None
            // between every composition update or commit.
            if geometry.is_none() && context.epoch == previous.epoch && self.geometry.is_some() {
                next_context.caret = previous.caret;
                next_context.clipped = previous.clipped;
                next_geometry = self.geometry.clone();
            }
        }
        self.context = Some(next_context);
        self.geometry = next_geometry;
    }
}
