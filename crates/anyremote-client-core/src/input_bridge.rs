//! Platform-neutral input bridge connecting native window events (AppKit, Win32,
//! Wayland, etc.) to [`ClientCore`]'s strict input/focus/pointer handshake state
//! machine (`BeginClick`, `focus_desktop`, `activate`, `Hover`, `PointerMove`,
//! `Button`, `Wheel`, `Keyboard`, and `SetWindowViewport`).

use crate::{
    core::ClientCore,
    ime::{Edit, Ime, Target as ImeTarget, desktop_window},
    input_state::{Pointer, PointerEffect},
};
use anyhow::Result;
use anyremote_input::{Button, RawKey};
use anyremote_session::{Command, InputCommand, ServerEvent, media::VideoHeader};
use anyremote_text::Preedit;
use std::{collections::HashMap, fmt, time::Instant};

/// Normalized platform-neutral view input event fed into [`ClientInputBridge`].
#[derive(Clone, Debug, PartialEq)]
pub enum ViewInputEvent {
    FocusChanged {
        focused: bool,
    },
    Key {
        raw: RawKey,
    },
    PointerButton {
        button: Button,
        down: bool,
        point: [i32; 2],
        view_size: Option<[u32; 2]>,
    },
    PointerMove {
        point: [i32; 2],
        view_size: Option<[u32; 2]>,
    },
    Scroll {
        point: [i32; 2],
        view_size: Option<[u32; 2]>,
        delta_x: i16,
        delta_y: i16,
    },
    ImePreedit {
        text_utf16: Vec<u16>,
        cursor: u32,
    },
    ImeCommit {
        text_utf16: Vec<u16>,
    },
    ImeCancel,
    Resize {
        size: [u32; 2],
        dpi: u32,
    },
}

/// Stateful bridge driving [`ClientCore`]'s input handshake and remote IME text
/// lease on behalf of any platform window backend.
pub struct ClientInputBridge {
    active_attachment: Option<u64>,
    headers: HashMap<u64, VideoHeader>,
    view_sizes: HashMap<u64, [u32; 2]>,
    last_viewport_sent: Option<(u64, [u32; 2], u32)>,
    focused: bool,
    ime: Ime,
    next_id: u64,
}

impl fmt::Debug for ClientInputBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientInputBridge")
            .field("active_attachment", &self.active_attachment)
            .field("focused", &self.focused)
            .field("ime_active_target", &self.ime.active_target())
            .field("next_id", &self.next_id)
            .finish()
    }
}

impl Default for ClientInputBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientInputBridge {
    pub fn new() -> Self {
        Self {
            active_attachment: None,
            headers: HashMap::new(),
            view_sizes: HashMap::new(),
            last_viewport_sent: None,
            focused: false,
            ime: Ime::default(),
            next_id: 2_000_000,
        }
    }

    /// Resets transient view state on disconnect or full session teardown.
    pub fn reset(&mut self) {
        self.active_attachment = None;
        self.headers.clear();
        self.view_sizes.clear();
        self.last_viewport_sent = None;
        self.focused = false;
        self.ime = Ime::default();
    }

    /// Returns the next pending remote IME retry deadline, if any.
    pub fn ime_deadline(&self) -> Option<Instant> {
        self.ime.deadline()
    }

    /// Feeds incoming remote text protocol events (`TextResult`, `TextContext`,
    /// `TextState`, `Error`) into the managed [`Ime`] lease state machine.
    pub fn on_server_event(&mut self, event: &ServerEvent, now: Instant) {
        self.ime.server_at(event, now);
    }

    /// Reconciles the managed remote text lease with `core`'s active attachment,
    /// synchronized input epoch, focus state, and foreground window.
    pub fn sync_ime(&mut self, core: &mut ClientCore, now: Instant) -> Result<()> {
        self.sync_attachment(core);
        let authority = core
            .active_input_attachment()
            .filter(|_| core.remote_allowed() && !core.switching.busy())
            .map(|attachment| (attachment, core.input.epoch()));
        let frame = self.active_header(core);
        let candidate = authority.and_then(|(attachment, keyboard_epoch)| {
            let header = frame.as_ref()?;
            if !self.focused
                || !core.input.focused()
                || !core.input.synchronized()
                || core.input.arming()
                || header.attachment != attachment
            {
                return None;
            }
            let (window, desktop_revision) = if core.is_desktop() {
                if !core.desktop_text {
                    return None;
                }
                let w = desktop_window(header, &core.windows)?;
                (w.window_id, Some(w.geometry.input_revision))
            } else {
                let surface = header
                    .mapping
                    .surfaces()
                    .iter()
                    .find(|s| s.foreground && s.enabled)?;
                (surface.window_id, None)
            };
            Some(ImeTarget {
                attachment,
                keyboard_epoch,
                window,
                desktop_revision,
            })
        });
        // While a mouse button is held down, avoid opening a brand-new lease
        // mid-drag, but keep any matching active lease open so clicking inside
        // an editor does not force a Close+Open round-trip on every click.
        let desired = if core.input.has_pressed_buttons() {
            candidate.filter(|c| {
                self.ime
                    .active_target()
                    .is_some_and(|active| active.same_identity(*c))
            })
        } else {
            candidate
        };

        while let Some(command) = self.ime.next_at(
            desired,
            authority,
            frame.as_ref().map(|h| h.mapping_id),
            now,
        ) {
            match core.text_request(0, command.clone(), now) {
                Ok(wire) => self.ime.sent(wire, &command),
                Err(_) => {
                    self.ime.send_failed();
                    break;
                }
            }
        }
        Ok(())
    }

    /// Returns `(attachment_id, ime_active, caret_rect_in_surface_px)` for the
    /// currently active attachment so native platform views (`NSTextInputClient`,
    /// IMM32) can enable local composition and anchor candidate windows.
    pub fn ime_active_context(&self, core: &ClientCore) -> Option<(u64, bool, Option<[i32; 4]>)> {
        let att_id = core.attachment.as_ref()?.id;
        let active_target = self.ime.active_target();
        let active = self.focused
            && active_target.is_some_and(|t| t.attachment == att_id)
            && self.ime.editor().is_some();
        let caret = if active {
            self.active_header(core).and_then(|header| {
                let placement = self.ime.placement_in_image(&header, &core.windows)?;
                let crop = crate::viewport::Crop::for_frame(&header, true);
                let view_size = self.active_view_size(core);
                map_rect_from_image_to_view(placement.caret, view_size, crop)
            })
        } else {
            None
        };
        Some((att_id, active, caret))
    }

    /// Synchronizes cached per-attachment headers, view sizes, and focus state
    /// with `core`'s live active and retained attachments. Prevents a stale
    /// Desktop `VideoHeader` (and its high `mapping_id` / monitor bounds) from
    /// leaking into a newly opened Window attachment.
    pub fn sync_attachment(&mut self, core: &ClientCore) {
        let current = core.attachment.as_ref().map(|a| a.id);
        self.headers
            .retain(|id, _| current == Some(*id) || core.retained.contains_key(id));
        self.view_sizes
            .retain(|id, _| current == Some(*id) || core.retained.contains_key(id));
        if self.active_attachment != current {
            self.active_attachment = current;
            // Require an explicit focus/click/key on the newly active attachment
            // rather than carrying over a prior Desktop/Window focus bit.
            self.focused = false;
            if self
                .last_viewport_sent
                .is_some_and(|(att, _, _)| Some(att) != current)
            {
                self.last_viewport_sent = None;
            }
        }
    }

    /// Returns the most recently presented video frame's `mapping_id` for the
    /// active attachment, if any.
    pub fn latest_mapping_id(&self) -> u64 {
        self.latest_header().map_or(0, |header| header.mapping_id)
    }

    /// Returns the most recently presented video frame header for the active
    /// attachment, if any.
    pub fn latest_header(&self) -> Option<&VideoHeader> {
        self.active_attachment.and_then(|id| self.headers.get(&id))
    }

    fn active_header(&self, core: &ClientCore) -> Option<VideoHeader> {
        let att = core.attachment.as_ref()?;
        self.headers
            .get(&att.id)
            .filter(|h| h.attachment == att.id && h.mapping.matches_target(att.target))
            .cloned()
    }

    fn active_view_size(&self, core: &ClientCore) -> Option<[u32; 2]> {
        let att = core.attachment.as_ref()?;
        self.view_sizes.get(&att.id).copied()
    }

    fn record_view_size(&mut self, core: &ClientCore, view_size: Option<[u32; 2]>) {
        if let Some(att) = core.attachment.as_ref()
            && let Some(vs) = view_size.filter(|s| s[0] > 0 && s[1] > 0)
        {
            self.view_sizes.insert(att.id, vs);
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Feeds each newly presented video frame header into `ClientCore`, advancing
    /// pending activation / desktop-focus barriers and flushing queued clicks.
    /// Stale frames belonging to retired or mismatched attachments are ignored.
    pub fn on_frame(
        &mut self,
        core: &mut ClientCore,
        header: VideoHeader,
        now: Instant,
    ) -> Result<()> {
        self.sync_attachment(core);
        let owner_target = core
            .attachment
            .as_ref()
            .filter(|a| a.id == header.attachment)
            .or_else(|| core.retained.get(&header.attachment))
            .map(|a| a.target);
        let Some(target) = owner_target else {
            return Ok(());
        };
        if !header.mapping.matches_target(target) {
            return Ok(());
        }
        let att_id = header.attachment;
        self.headers.insert(att_id, header);
        if !core.remote_allowed() || core.attachment.as_ref().is_none_or(|a| a.id != att_id) {
            return Ok(());
        }
        let active_hdr = self.headers.get(&att_id).cloned();
        let _ = core.resume_input(active_hdr.as_ref(), now);
        if self.focused
            && !core.input.synchronized()
            && !core.input.arming()
            && !core.switching.busy()
        {
            let _ = self.ensure_focused_handshake(core, now);
        }
        self.poll_pointer_effects(core, now)?;
        self.sync_ime(core, now)
    }

    /// Translates a native [`ViewInputEvent`] into the exact `ClientCore` handshake,
    /// pointer, keyboard, IME, or viewport command sequence.
    pub fn on_event(
        &mut self,
        core: &mut ClientCore,
        event: ViewInputEvent,
        now: Instant,
    ) -> Result<()> {
        self.sync_attachment(core);
        match event {
            ViewInputEvent::FocusChanged { focused: true } => {
                self.focused = true;
                core.input.focus(true);
                if core.remote_allowed() && core.attachment.is_some() {
                    let _ = self.ensure_focused_handshake(core, now);
                }
            }
            ViewInputEvent::FocusChanged { focused: false } => {
                self.focused = false;
                core.input.focus(false);
                if core.attachment.is_some() {
                    let _ = core.release(now);
                }
            }
            ViewInputEvent::Key { raw } => {
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                if !self.focused {
                    self.focused = true;
                    core.input.focus(true);
                }
                if !core.input.synchronized() && !core.input.arming() {
                    let _ = self.ensure_focused_handshake(core, now);
                }
                let id = self.alloc_id();
                let forwarding = core.remote_allowed() && core.foreground();
                if core.input.observe(id, raw, forwarding).is_ok() {
                    let _ = core.flush_keys(now);
                }
            }
            ViewInputEvent::PointerButton {
                button,
                down,
                point,
                view_size,
            } => {
                self.record_view_size(core, view_size);
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let Some(header) = self.active_header(core) else {
                    return Ok(());
                };
                let crop = crate::viewport::Crop::for_frame(&header, true);
                let effective_view = view_size.or_else(|| self.active_view_size(core));
                if down {
                    // Per client design, letterbox/pillarbox margins have no landing:
                    // ignore presses outside the aspect-fitted remote video rect.
                    let Some(point) = map_point_to_crop_strict(point, effective_view, crop) else {
                        return Ok(());
                    };
                    self.focused = true;
                    core.input.focus(true);
                    if core.input.synchronized() && !core.input.arming() && core.foreground() {
                        if let Some(planned) = core.input.pointer_command(
                            header.mapping_id,
                            Pointer::Button {
                                point,
                                button,
                                down: true,
                            },
                        ) {
                            let id = self.alloc_id();
                            core.send_planned_pointer(vec![id], planned, now)?;
                        }
                    } else if !core.is_desktop() {
                        if core.input.arming() {
                            let _ = core.input.queue_pointer(
                                &header,
                                Pointer::Button {
                                    point,
                                    button,
                                    down: true,
                                },
                            );
                        } else {
                            let id = self.alloc_id();
                            core.begin_click(id, &header, point, button, now)?;
                        }
                    } else {
                        // Full desktop mode: establish desktop focus reset, then queue DOWN
                        // so `poll_pointer_effects` flushes it once the reset ACKs.
                        if !core.input.arming() {
                            let id = self.alloc_id();
                            let _ = core.focus_desktop(id, &header, now);
                        }
                        let _ = core.input.queue_pointer(
                            &header,
                            Pointer::Button {
                                point,
                                button,
                                down: true,
                            },
                        );
                    }
                } else {
                    // Always deliver button release (clamped to video bounds) so an active
                    // drag that ends inside a letterbox bar never strands a held button.
                    let point = map_point_to_crop(point, effective_view, crop);
                    if core.input.arming() {
                        let _ = core.input.queue_pointer(
                            &header,
                            Pointer::Button {
                                point,
                                button,
                                down: false,
                            },
                        );
                    } else if core.input.owns_button(button)
                        && let Some(planned) = core.input.pointer_command(
                            header.mapping_id,
                            Pointer::Button {
                                point,
                                button,
                                down: false,
                            },
                        )
                    {
                        let id = self.alloc_id();
                        core.send_planned_pointer(vec![id], planned, now)?;
                    }
                }
            }
            ViewInputEvent::PointerMove { point, view_size } => {
                self.record_view_size(core, view_size);
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let Some(header) = self.active_header(core) else {
                    return Ok(());
                };
                let crop = crate::viewport::Crop::for_frame(&header, true);
                let effective_view = view_size.or_else(|| self.active_view_size(core));
                if core.input.arming() {
                    if core.input.has_pressed_buttons() {
                        let point = map_point_to_crop(point, effective_view, crop);
                        let _ = core.input.queue_pointer(&header, Pointer::Move(point));
                    }
                } else if core.input.synchronized()
                    && core.foreground()
                    && core.input.has_pressed_buttons()
                {
                    let point = map_point_to_crop(point, effective_view, crop);
                    if let Some(planned) = core
                        .input
                        .pointer_command(header.mapping_id, Pointer::Move(point))
                    {
                        let id = self.alloc_id();
                        core.send_planned_pointer(vec![id], planned, now)?;
                    }
                } else if core.hover_pointer {
                    let Some(point) = map_point_to_crop_strict(point, effective_view, crop) else {
                        return Ok(());
                    };
                    let id = self.alloc_id();
                    let _ = core.send_input(
                        vec![id],
                        InputCommand::Hover {
                            mapping_id: header.mapping_id,
                            point,
                        },
                        now,
                    );
                }
            }
            ViewInputEvent::Scroll {
                point,
                view_size,
                delta_x,
                delta_y,
            } => {
                self.record_view_size(core, view_size);
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let Some(header) = self.active_header(core) else {
                    return Ok(());
                };
                let crop = crate::viewport::Crop::for_frame(&header, true);
                let Some(point) = map_point_to_crop_strict(
                    point,
                    view_size.or_else(|| self.active_view_size(core)),
                    crop,
                ) else {
                    return Ok(());
                };
                let send_axis =
                    |core: &mut ClientCore, bridge_id: u64, delta: i16, horizontal: bool| {
                        if delta == 0 {
                            return;
                        }
                        if core.input.synchronized() && !core.input.arming() && core.foreground() {
                            if let Some(planned) = core.input.pointer_command(
                                header.mapping_id,
                                Pointer::Wheel {
                                    point,
                                    delta,
                                    horizontal,
                                },
                            ) {
                                let _ = core.send_planned_pointer(vec![bridge_id], planned, now);
                            }
                        } else if core.hover_pointer {
                            let _ = core.send_input(
                                vec![bridge_id],
                                InputCommand::HoverWheel {
                                    mapping_id: header.mapping_id,
                                    point,
                                    delta,
                                    horizontal,
                                },
                                now,
                            );
                        }
                    };
                let id_v = self.alloc_id();
                send_axis(core, id_v, delta_y, false);
                let id_h = self.alloc_id();
                send_axis(core, id_h, delta_x, true);
            }
            ViewInputEvent::ImePreedit { text_utf16, cursor } => {
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let _ = self.sync_ime(core, now);
                if let Some(editor) = self.ime.editor() {
                    if text_utf16.is_empty() {
                        self.ime.enqueue(editor, Edit::End);
                    } else {
                        let cursor = cursor.min(text_utf16.len() as u32);
                        let preedit = Preedit {
                            attributes: vec![0u8; text_utf16.len()],
                            text: text_utf16,
                            cursor,
                        };
                        if preedit.validate().is_ok() {
                            self.ime.enqueue(editor, Edit::Update(preedit));
                        }
                    }
                    let _ = self.sync_ime(core, now);
                }
            }
            ViewInputEvent::ImeCommit { text_utf16 } => {
                if text_utf16.is_empty() || !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                if anyremote_text::validate_text(&text_utf16).is_err() {
                    return Ok(());
                }
                let _ = self.sync_ime(core, now);
                if let Some(editor) = self.ime.editor() {
                    self.ime.enqueue(editor, Edit::Result(text_utf16));
                    let _ = self.sync_ime(core, now);
                }
            }
            ViewInputEvent::ImeCancel => {
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let _ = self.sync_ime(core, now);
                if let Some(editor) = self.ime.editor() {
                    self.ime.enqueue(editor, Edit::End);
                    let _ = self.sync_ime(core, now);
                }
            }
            ViewInputEvent::Resize { size, dpi } => {
                self.record_view_size(core, Some(size));
                if !core.remote_allowed()
                    || core.is_desktop()
                    || core.switching.busy()
                    || core.view_transition()
                {
                    return Ok(());
                }
                if let Some(att) = &core.attachment {
                    let attachment = att.id;
                    let clamped_size = [size[0].max(64), size[1].max(64)];
                    let clamped_dpi = dpi.clamp(72, 384);
                    if self.last_viewport_sent == Some((attachment, clamped_size, clamped_dpi)) {
                        return Ok(());
                    }
                    self.last_viewport_sent = Some((attachment, clamped_size, clamped_dpi));
                    let id = self.alloc_id();
                    let _ = core.control(
                        id,
                        Command::SetWindowViewport {
                            workspace: None,
                            attachment,
                            size: clamped_size,
                            dpi: clamped_dpi,
                        },
                        now,
                    );
                }
            }
        }
        self.poll_pointer_effects(core, now)?;
        self.sync_ime(core, now)
    }

    fn ensure_focused_handshake(&mut self, core: &mut ClientCore, now: Instant) -> Result<()> {
        let Some(header) = self.active_header(core) else {
            return Ok(());
        };
        let id = self.alloc_id();
        if core.is_desktop() {
            core.focus_desktop(id, &header, now)
        } else {
            core.activate(id, header.mapping_id, now)
        }
    }

    /// Polls `ClientCore::input` for ready queued pointer/activation effects and submits them.
    pub fn poll_pointer_effects(&mut self, core: &mut ClientCore, now: Instant) -> Result<()> {
        self.sync_attachment(core);
        let header = self.active_header(core);
        let effects = core
            .input
            .poll(header.as_ref(), core.foreground(), &core.windows, now)?;
        for effect in effects {
            match effect {
                PointerEffect::Key(raw) => {
                    let id = self.alloc_id();
                    let forwarding = core.remote_allowed() && core.foreground();
                    if core.input.observe(id, raw, forwarding).is_ok() {
                        let _ = core.flush_keys(now);
                    }
                }
                PointerEffect::Send(planned) => {
                    let id = self.alloc_id();
                    let _ = core.send_planned_pointer(vec![id], planned, now);
                }
                PointerEffect::BeginClick { point, button } => {
                    if let Some(ref header) = header {
                        let id = self.alloc_id();
                        let _ = core.begin_click(id, header, point, button, now);
                    }
                }
                PointerEffect::Release(_) => {
                    let _ = core.release(now);
                }
            }
        }
        self.sync_ime(core, now)
    }
}

/// Maps an image-space rectangle (`[left, top, right, bottom]` in remote capture
/// pixels) into the local view's physical pixel coordinates, accounting for
/// `crop` and centered aspect-ratio fitting inside `view_size`.
pub fn map_rect_from_image_to_view(
    rect: [i32; 4],
    view_size: Option<[u32; 2]>,
    crop: crate::viewport::Crop,
) -> Option<[i32; 4]> {
    if crop.size.contains(&0) {
        return None;
    }
    let [ox, oy, fw, fh] = match view_size {
        Some([vw, vh]) if vw > 0 && vh > 0 => crate::viewport::fit_rect(crop.size, [vw, vh]),
        _ => [0, 0, crop.size[0], crop.size[1]],
    };
    if fw == 0 || fh == 0 {
        return None;
    }
    let sx = fw as f64 / crop.size[0] as f64;
    let sy = fh as f64 / crop.size[1] as f64;
    let cx = crop.origin[0] as i32;
    let cy = crop.origin[1] as i32;
    let left = ox as i32 + ((rect[0].saturating_sub(cx)) as f64 * sx).round() as i32;
    let top = oy as i32 + ((rect[1].saturating_sub(cy)) as f64 * sy).round() as i32;
    let right = ox as i32 + ((rect[2].saturating_sub(cx)) as f64 * sx).round() as i32;
    let bottom = oy as i32 + ((rect[3].saturating_sub(cy)) as f64 * sy).round() as i32;
    let right = right.max(left.saturating_add(1));
    let bottom = bottom.max(top.saturating_add(1));
    Some([left, top, right, bottom])
}

/// Maps a view-local physical pixel coordinate into the remote video frame's
/// capture-origin space for `crop`, returning `None` if `point` lies outside
/// the centered aspect-ratio-preserving rectangle rendered inside `view_size`.
pub fn map_point_to_crop_strict(
    point: [i32; 2],
    view_size: Option<[u32; 2]>,
    crop: crate::viewport::Crop,
) -> Option<[i32; 2]> {
    if crop.size.contains(&0) {
        return None;
    }
    let [ox, oy, fw, fh] = match view_size {
        Some([vw, vh]) if vw > 0 && vh > 0 => crate::viewport::fit_rect(crop.size, [vw, vh]),
        _ => [0, 0, crop.size[0], crop.size[1]],
    };
    if fw == 0 || fh == 0 {
        return None;
    }
    let rel_x = point[0].checked_sub(ox as i32)?;
    let rel_y = point[1].checked_sub(oy as i32)?;
    if rel_x < 0 || rel_y < 0 || rel_x >= fw as i32 || rel_y >= fh as i32 {
        return None;
    }
    let max_x = i32::try_from(crop.size[0].saturating_sub(1)).unwrap_or(i32::MAX);
    let max_y = i32::try_from(crop.size[1].saturating_sub(1)).unwrap_or(i32::MAX);
    let mapped_x = ((rel_x as f64) * (crop.size[0] as f64) / (fw as f64)).floor() as i32;
    let mapped_y = ((rel_y as f64) * (crop.size[1] as f64) / (fh as f64)).floor() as i32;
    Some([
        crop.origin[0] as i32 + mapped_x.clamp(0, max_x.max(0)),
        crop.origin[1] as i32 + mapped_y.clamp(0, max_y.max(0)),
    ])
}

/// Maps a view-local physical pixel coordinate into the remote video frame's
/// capture-origin space for `crop`, clamping out-of-bounds drag/release
/// coordinates to `crop`'s edges.
pub fn map_point_to_crop(
    point: [i32; 2],
    view_size: Option<[u32; 2]>,
    crop: crate::viewport::Crop,
) -> [i32; 2] {
    let [ox, oy, fw, fh] = match view_size {
        Some([vw, vh]) if vw > 0 && vh > 0 => crate::viewport::fit_rect(crop.size, [vw, vh]),
        _ => [0, 0, crop.size[0], crop.size[1]],
    };
    let scaled = if fw > 0 && fh > 0 && [fw, fh] != crop.size {
        let rel_x = point[0].saturating_sub(ox as i32);
        let rel_y = point[1].saturating_sub(oy as i32);
        [
            ((rel_x as f64) * (crop.size[0] as f64) / (fw as f64)).round() as i32,
            ((rel_y as f64) * (crop.size[1] as f64) / (fh as f64)).round() as i32,
        ]
    } else if fw > 0 && fh > 0 {
        [
            point[0].saturating_sub(ox as i32),
            point[1].saturating_sub(oy as i32),
        ]
    } else {
        point
    };
    let max_x = i32::try_from(crop.size[0].saturating_sub(1)).unwrap_or(i32::MAX);
    let max_y = i32::try_from(crop.size[1].saturating_sub(1)).unwrap_or(i32::MAX);
    [
        crop.origin[0] as i32 + scaled[0].clamp(0, max_x.max(0)),
        crop.origin[1] as i32 + scaled[1].clamp(0, max_y.max(0)),
    ]
}

/// Maps a view-local physical pixel coordinate into the remote video frame's
/// pixel space (`header_size`), returning `None` if `point` lies outside the
/// centered aspect-ratio-preserving video rectangle (e.g. inside a black
/// letterbox or pillarbox margin).
pub fn map_point_to_header_strict(
    point: [i32; 2],
    view_size: Option<[u32; 2]>,
    header_size: [u32; 2],
) -> Option<[i32; 2]> {
    map_point_to_crop_strict(
        point,
        view_size,
        crate::viewport::Crop {
            origin: [0, 0],
            size: header_size,
        },
    )
}

/// Maps a view-local physical pixel coordinate into the remote video frame's
/// pixel space (`header_size`), inverting the centered aspect-ratio-preserving
/// rectangle (`viewport::fit_rect`) rendered inside `view_size` and clamping
/// out-of-bounds drag/release coordinates to the video edges.
pub fn map_point_to_header(
    point: [i32; 2],
    view_size: Option<[u32; 2]>,
    header_size: [u32; 2],
) -> [i32; 2] {
    map_point_to_crop(
        point,
        view_size,
        crate::viewport::Crop {
            origin: [0, 0],
            size: header_size,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Effect;
    use anyremote_session::{
        Attachment, CleanupResult, DisplayInfo, InputDesktopState, KeyboardEvent, PROTOCOL_VERSION,
        RequestId, ServerEvent, ViewInfo, ViewTarget, WindowsSessionInfo, WindowsSessionState,
        media::{VideoCodec, ViewMapping},
    };

    fn make_header(attachment: u64, desktop: bool, mapping_id: u64, size: [u32; 2]) -> VideoHeader {
        let mut frame = crate::test_support::header(mapping_id, 1);
        frame.attachment = attachment;
        frame.size = size;
        if desktop {
            frame.mapping = ViewMapping::Desktop {
                display_id: 1,
                revision: 1,
                bounds: [0, 0, size[0] as i32, size[1] as i32],
                dpi: 96,
            };
        } else if let ViewMapping::Window {
            geometry, surfaces, ..
        } = &mut frame.mapping
        {
            let rect = [0, 0, size[0] as i32, size[1] as i32];
            geometry.window = rect;
            geometry.client = rect;
            for surface in surfaces {
                surface.geometry.window = rect;
                surface.geometry.client = rect;
            }
        }
        frame
    }

    fn connected_core_with_attachment(desktop: bool) -> (ClientCore, u64, Instant) {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        let _ = core.take_effects();

        core.server(
            ServerEvent::Welcome {
                version: PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: true,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: false,
                tray_icons: false,
                hover_pointer: true,
                cursor_shape: false,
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
                video_codecs: vec![VideoCodec::H264],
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
        let _ = core.take_effects();

        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "ab".repeat(32),
                    generation: 1,
                    revision: 1,
                    state: WindowsSessionState::RemoteAllowed,
                    reason: None,
                    cleanup: CleanupResult::Complete,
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
        core.desktop_ready_revision = Some(1);
        let _ = core.take_effects();

        let att_id = 10u64;
        if desktop {
            let disp = DisplayInfo {
                display_id: 1,
                name: "Primary".into(),
                revision: 1,
                bounds: [0, 0, 1920, 1080],
                dpi: 96,
                primary: true,
            };
            core.server(
                ServerEvent::Displays {
                    request_id: RequestId::new(2).unwrap(),
                    displays: vec![disp.clone()],
                },
                now,
            )
            .unwrap();
            let _ = core.take_effects();
            core.select_desktop(50, 1, now).unwrap();
            let attach_req = core
                .take_effects()
                .into_iter()
                .find_map(|e| match e {
                    Effect::Control(req)
                        if matches!(req.command, Command::AttachDesktop { display_id: 1 }) =>
                    {
                        Some(req.id)
                    }
                    _ => None,
                })
                .expect("select_desktop must emit AttachDesktop");
            core.server(
                ServerEvent::Attached {
                    selected: true,
                    request_id: attach_req,
                    attachment: Attachment {
                        id: att_id,
                        connection_id: 1,
                        target: ViewTarget::Desktop { display_id: 1 },
                    },
                    view: ViewInfo::Desktop(disp),
                },
                now,
            )
            .unwrap();
        } else {
            let win = crate::test_support::window(false, 1);
            core.server(
                ServerEvent::Windows {
                    request_id: RequestId::new(2).unwrap(),
                    windows: vec![win.clone()],
                },
                now,
            )
            .unwrap();
            let _ = core.take_effects();
            core.select(50, Some(20), now).unwrap();
            let attach_req = core
                .take_effects()
                .into_iter()
                .find_map(|e| match e {
                    Effect::Control(req)
                        if matches!(req.command, Command::Attach { window_id: 20 }) =>
                    {
                        Some(req.id)
                    }
                    _ => None,
                })
                .expect("select must emit AttachWindow");
            core.server(
                ServerEvent::Attached {
                    selected: true,
                    request_id: attach_req,
                    attachment: Attachment {
                        id: att_id,
                        connection_id: 1,
                        target: ViewTarget::Window {
                            app_id: 1,
                            window_id: 20,
                        },
                    },
                    view: ViewInfo::Window(win),
                },
                now,
            )
            .unwrap();
        }
        assert!(core.attachment.is_some(), "attachment must be active");
        let _ = core.take_effects();

        (core, att_id, now)
    }

    #[test]
    fn maps_scaled_view_coordinates_to_remote_frame_space() {
        // 1920x1080 (16:9) inside 800x600 (4:3) letterboxes to 800x450 at y=[75..525].
        assert_eq!(
            map_point_to_header([400, 300], Some([800, 600]), [1920, 1080]),
            [960, 540]
        );
        assert_eq!(
            map_point_to_header([0, 75], Some([800, 600]), [1920, 1080]),
            [0, 0]
        );
        assert_eq!(
            map_point_to_header([800, 525], Some([800, 600]), [1920, 1080]),
            [1919, 1079]
        );
        // Coordinates inside top/left letterbox bars clamp cleanly to the video edge.
        assert_eq!(
            map_point_to_header([-10, 50], Some([800, 600]), [1920, 1080]),
            [0, 0]
        );
        // 1920x1080 (16:9) inside 1600x450 (wider) pillarboxes to 800x450 at x=[400..1200].
        assert_eq!(
            map_point_to_header([400, 0], Some([1600, 450]), [1920, 1080]),
            [0, 0]
        );
        assert_eq!(
            map_point_to_header([800, 225], Some([1600, 450]), [1920, 1080]),
            [960, 540]
        );
        assert_eq!(
            map_point_to_header([1200, 450], Some([1600, 450]), [1920, 1080]),
            [1919, 1079]
        );
        // Strict mapping rejects letterbox/pillarbox margins (no click/hover landing).
        assert_eq!(
            map_point_to_header_strict([400, 50], Some([800, 600]), [1920, 1080]),
            None
        );
        assert_eq!(
            map_point_to_header_strict([400, 550], Some([800, 600]), [1920, 1080]),
            None
        );
        assert_eq!(
            map_point_to_header_strict([100, 225], Some([1600, 450]), [1920, 1080]),
            None
        );
        assert_eq!(
            map_point_to_header_strict([400, 300], Some([800, 600]), [1920, 1080]),
            Some([960, 540])
        );
    }

    #[test]
    fn letterbox_clicks_and_hovers_are_ignored_in_desktop_mode() {
        let (mut core, att_id, now) = connected_core_with_attachment(true);
        let mut bridge = ClientInputBridge::new();
        bridge
            .on_frame(&mut core, make_header(att_id, true, 20, [1920, 1080]), now)
            .unwrap();
        let _ = core.take_effects();

        // Click and hover in the top black bar (y=20 < 75 for 16:9 inside 800x600).
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerMove {
                    point: [400, 20],
                    view_size: Some([800, 600]),
                },
                now,
            )
            .unwrap();
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerButton {
                    button: Button::Left,
                    down: true,
                    point: [400, 20],
                    view_size: Some([800, 600]),
                },
                now,
            )
            .unwrap();
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::Scroll {
                    point: [400, 20],
                    view_size: Some([800, 600]),
                    delta_x: 0,
                    delta_y: 120,
                },
                now,
            )
            .unwrap();
        assert!(
            core.take_effects().is_empty(),
            "letterbox bars must not trigger click, hover, or scroll"
        );
    }

    #[test]
    fn window_client_crop_stabilizes_fit_and_offsets_pointer_across_dwm_frame_jitter() {
        let mut frame_a = make_header(10, false, 1, [1758, 979]);
        let mut frame_b = make_header(10, false, 2, [1758, 980]);
        for frame in [&mut frame_a, &mut frame_b] {
            if let ViewMapping::Window { geometry, .. } = &mut frame.mapping {
                geometry.capture_origin = [131, 110];
                geometry.window = [123, 110, 1897, 1097];
                geometry.client = [131, 142, 1889, 1089];
            }
        }
        let crop_a = crate::viewport::Crop::for_frame(&frame_a, true);
        let crop_b = crate::viewport::Crop::for_frame(&frame_b, true);
        assert_eq!(crop_a, crop_b);
        assert_eq!(crop_a.origin, [0, 32]);
        assert_eq!(crop_a.size, [1758, 947]);
        // Top-left pixel of the displayed client area maps to capture-space [0, 32].
        assert_eq!(
            map_point_to_crop_strict([0, 0], Some([1758, 947]), crop_a),
            Some([0, 32])
        );
    }

    #[test]
    fn window_click_before_sync_uses_begin_click_and_unpressed_move_uses_hover() {
        let (mut core, att_id, now) = connected_core_with_attachment(false);
        let mut bridge = ClientInputBridge::new();
        bridge
            .on_frame(&mut core, make_header(att_id, false, 10, [800, 600]), now)
            .unwrap();
        let _ = core.take_effects();

        // Unpressed pointer move must send Hover, not PointerMove.
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerMove {
                    point: [120, 240],
                    view_size: Some([800, 600]),
                },
                now,
            )
            .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::Input(req)
                if matches!(req.command, InputCommand::Hover { mapping_id: 10, point: [120, 240] })
        )));

        // Unfocused window click must initiate BeginClick handshake.
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerButton {
                    button: Button::Left,
                    down: true,
                    point: [200, 150],
                    view_size: Some([800, 600]),
                },
                now,
            )
            .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::Input(req)
                if matches!(
                    req.command,
                    InputCommand::BeginClick {
                        mapping_id: 10,
                        point: [200, 150],
                        button: anyremote_session::Button::Left,
                        ..
                    }
                )
        )));
    }

    #[test]
    fn desktop_click_establishes_focus_reset_and_scales_coordinates() {
        let (mut core, att_id, now) = connected_core_with_attachment(true);
        let mut bridge = ClientInputBridge::new();
        bridge
            .on_frame(&mut core, make_header(att_id, true, 20, [1920, 1080]), now)
            .unwrap();
        let _ = core.take_effects();

        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerButton {
                    button: Button::Left,
                    down: true,
                    point: [400, 300],
                    view_size: Some([800, 600]),
                },
                now,
            )
            .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::Input(req)
                if matches!(
                    &req.command,
                    InputCommand::Keyboard { events, .. }
                        if matches!(events.as_slice(), [KeyboardEvent::KeyboardReset { .. }])
                )
        )));
    }

    #[test]
    fn window_resize_emits_set_window_viewport() {
        let (mut core, att_id, now) = connected_core_with_attachment(false);
        let mut bridge = ClientInputBridge::new();
        bridge
            .on_frame(&mut core, make_header(att_id, false, 30, [800, 600]), now)
            .unwrap();
        let _ = core.take_effects();

        bridge
            .on_event(
                &mut core,
                ViewInputEvent::Resize {
                    size: [1280, 720],
                    dpi: 192,
                },
                now,
            )
            .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::Control(req)
                if matches!(
                    req.command,
                    Command::SetWindowViewport {
                        attachment: 10,
                        size: [1280, 720],
                        dpi: 192,
                        ..
                    }
                )
        )));
    }

    #[test]
    fn desktop_to_window_switch_discards_stale_desktop_header_and_activates_with_window_mapping() {
        let (mut core, desktop_att, now) = connected_core_with_attachment(true);
        let win = crate::test_support::window(false, 1);
        core.server(
            ServerEvent::Windows {
                request_id: RequestId::new(3).unwrap(),
                windows: vec![win.clone()],
            },
            now,
        )
        .unwrap();
        let _ = core.take_effects();

        let mut bridge = ClientInputBridge::new();
        // Desktop mode runs for many frames so its mapping_id is high (500).
        bridge
            .on_frame(
                &mut core,
                make_header(desktop_att, true, 500, [1920, 1080]),
                now,
            )
            .unwrap();
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::FocusChanged { focused: true },
                now,
            )
            .unwrap();
        let _ = core.take_effects();

        // Switch from Desktop (att 10) -> Window 20 (att 11).
        core.select_target(
            60,
            Some(crate::attachment_switch::SelectionTarget::Window(20)),
            now,
        )
        .unwrap();
        let detach_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(req)
                    if matches!(req.command, Command::Detach { attachment } if attachment == desktop_att) =>
                {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("Detach Desktop emitted");
        core.server(
            ServerEvent::Detached {
                request_id: detach_req,
                attachment: desktop_att,
                cleanup: CleanupResult::Complete,
            },
            now,
        )
        .unwrap();
        let attach_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(req)
                    if matches!(req.command, Command::Attach { window_id: 20 }) =>
                {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("Attach Window emitted");
        let win_att = 11u64;
        core.server(
            ServerEvent::Attached {
                selected: true,
                request_id: attach_req,
                attachment: Attachment {
                    id: win_att,
                    connection_id: 1,
                    target: ViewTarget::Window {
                        app_id: 1,
                        window_id: 20,
                    },
                },
                view: ViewInfo::Window(win.clone()),
            },
            now,
        )
        .unwrap();
        let _ = core.take_effects();

        // A stale in-flight Desktop frame (att 10, mapping_id 501) must be ignored
        // and MUST NOT arm Window 11 with a mapping_id=501 barrier.
        bridge
            .on_frame(
                &mut core,
                make_header(desktop_att, true, 501, [1920, 1080]),
                now,
            )
            .unwrap();
        assert!(bridge.latest_header().is_none());
        assert!(core.take_effects().is_empty());
        assert!(!core.input.arming());

        // Focus arriving before Window 11's first frame records focus without sending
        // an invalid Activate using Desktop's stale mapping_id.
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::FocusChanged { focused: true },
                now,
            )
            .unwrap();
        assert!(core.take_effects().is_empty());
        assert!(!core.input.arming());

        // Window 11's first frame starts at mapping_id = 1 (< Desktop's 500).
        bridge
            .on_frame(&mut core, make_header(win_att, false, 1, [800, 600]), now)
            .unwrap();
        let activate_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(req)
                    if matches!(req.command, Command::Activate { attachment } if attachment == win_att) =>
                {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("Activate must fire for Window 11 once its first frame arrives");

        // Host confirms activation foreground + keyboard reset ACK.
        let mut fg_win = win;
        fg_win.foreground = true;
        core.server(
            ServerEvent::WindowChanged {
                window: fg_win.clone(),
                root_translation: None,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::Activation {
                request_id: activate_req,
                attachment: win_att,
                outcome: anyremote_session::ActivationOutcome::Foreground,
                window: fg_win,
            },
            now,
        )
        .unwrap();
        let reset_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Input(req) => Some(req),
                _ => None,
            })
            .expect("KeyboardReset emitted after Activated");
        let anyremote_session::InputCommand::Keyboard { sequence, events } = &reset_req.command
        else {
            panic!("expected KeyboardReset");
        };
        let [KeyboardEvent::KeyboardReset { epoch }] = events.as_slice() else {
            panic!("expected KeyboardReset event");
        };
        core.server(
            ServerEvent::InputResult {
                request_id: reset_req.id,
                attachment: win_att,
                sequence: Some(*sequence),
                outcome: anyremote_session::InputOutcome::Accepted,
                state: Some(anyremote_session::InputSnapshot {
                    keyboard: anyremote_session::KeyboardState {
                        epoch: *epoch,
                        synchronized: true,
                        pressed: vec![],
                    },
                    buttons: vec![],
                }),
                cleanup: None,
            },
            now,
        )
        .unwrap();
        let _ = core.take_effects();

        // Window 11's frame mapping_id = 2 (> 1) MUST clear the barrier immediately
        // (would have stayed stuck forever if Desktop's mapping_id=500 had leaked!).
        let mut frame2 = make_header(win_att, false, 2, [800, 600]);
        if let ViewMapping::Window { surfaces, .. } = &mut frame2.mapping {
            for s in surfaces {
                s.foreground = true;
            }
        }
        bridge.on_frame(&mut core, frame2, now).unwrap();
        assert!(core.input.synchronized());
        assert!(!core.input.arming());
        let _ = core.take_effects();

        // Clicking at [200, 150] in Window 11 sends exact window coordinates with mapping_id=2.
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerButton {
                    button: Button::Left,
                    down: true,
                    point: [200, 150],
                    view_size: Some([800, 600]),
                },
                now,
            )
            .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::Input(req)
                if req.attachment == win_att
                    && matches!(
                        req.command,
                        InputCommand::Button {
                            mapping_id: 2,
                            point: [200, 150],
                            button: anyremote_session::Button::Left,
                            down: true,
                            ..
                        }
                    )
        )));
    }

    #[test]
    fn poll_pointer_effects_expires_input_deadline_even_without_active_frame_header() {
        let (mut core, att, now) = connected_core_with_attachment(false);
        let mut bridge = ClientInputBridge::new();

        // Feed one initial frame so focus+click arms an activation deadline,
        // then clear `bridge.headers` to simulate a state where no active frame
        // header is cached when the barrier expires.
        let mut frame = make_header(att, false, 1, [800, 600]);
        if let ViewMapping::Window { surfaces, .. } = &mut frame.mapping {
            for s in surfaces {
                s.foreground = false;
            }
        }
        bridge.on_frame(&mut core, frame, now).unwrap();
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::FocusChanged { focused: true },
                now,
            )
            .unwrap();
        let _ = core.take_effects();
        let deadline = core
            .input
            .deadline()
            .expect("focused background window arms an activation deadline");

        // Drop cached headers so `active_header(&core)` returns `None`.
        bridge.headers.clear();
        bridge
            .poll_pointer_effects(&mut core, deadline + std::time::Duration::from_millis(1))
            .unwrap();
        assert_eq!(
            core.input.deadline(),
            None,
            "expired input deadline must clear even without an active frame header"
        );
    }

    #[test]
    fn ime_lease_opens_composes_commits_cancels_and_projects_caret() {
        use anyremote_session::{TextCommand, TextGeometry};
        use anyremote_text::{Context, Operation, Reply};

        let (mut core, att, now) = connected_core_with_attachment(false);
        let mut bridge = ClientInputBridge::new();

        // Feed foreground window frame, focus, and complete activation + keyboard reset.
        let mut frame = make_header(att, false, 2, [800, 600]);
        if let ViewMapping::Window { surfaces, .. } = &mut frame.mapping {
            for s in surfaces {
                s.foreground = true;
            }
        }
        bridge.on_frame(&mut core, frame.clone(), now).unwrap();
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::FocusChanged { focused: true },
                now,
            )
            .unwrap();
        let act_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(req) if matches!(req.command, Command::Activate { .. }) => {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("focus emits Activate");
        let mut fg_win = crate::test_support::window(false, 1);
        fg_win.foreground = true;
        fg_win.geometry.window = [0, 0, 800, 600];
        fg_win.geometry.client = [0, 0, 800, 600];
        core.server(
            ServerEvent::Activation {
                request_id: act_req,
                attachment: att,
                outcome: anyremote_session::ActivationOutcome::Foreground,
                window: fg_win,
            },
            now,
        )
        .unwrap();
        let (reset_req_id, reset_seq, reset_epoch) = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Input(req) => match req.command {
                    InputCommand::Keyboard { sequence, events } => match events.first() {
                        Some(KeyboardEvent::KeyboardReset { epoch }) => {
                            Some((req.id, sequence, *epoch))
                        }
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .expect("activation emits KeyboardReset");
        core.server(
            ServerEvent::InputResult {
                request_id: reset_req_id,
                attachment: att,
                sequence: Some(reset_seq),
                outcome: anyremote_session::InputOutcome::Accepted,
                state: Some(anyremote_session::InputSnapshot {
                    keyboard: anyremote_session::KeyboardState {
                        epoch: reset_epoch,
                        synchronized: true,
                        pressed: vec![],
                    },
                    buttons: vec![],
                }),
                cleanup: None,
            },
            now,
        )
        .unwrap();
        // Frame with mapping_id > 2 clears the activation barrier and opens text lease!
        let mut frame3 = make_header(att, false, 3, [800, 600]);
        if let ViewMapping::Window { surfaces, .. } = &mut frame3.mapping {
            for s in surfaces {
                s.foreground = true;
            }
        }
        bridge.on_frame(&mut core, frame3, now).unwrap();

        let open_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Input(req)
                    if matches!(
                        req.command,
                        InputCommand::Text {
                            command: TextCommand::Open { window_id: 20 },
                            ..
                        }
                    ) =>
                {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("synchronized foreground window must emit TextCommand::Open");

        // Host grants generation 42 with inline TSF composition (`supported: true`, `epoch: 9`).
        let ctx = Context {
            epoch: 9,
            revision: 1,
            hwnd: 20,
            supported: true,
            can_insert: true,
            caret: Some([100, 50, 102, 70]),
            ..Default::default()
        };
        let open_reply = ServerEvent::TextResult {
            request_id: open_req,
            attachment: att,
            generation: Some(42),
            outcome: Ok(Reply::accepted(ctx.clone())),
            cleanup: None,
        };
        bridge.on_server_event(&open_reply, now);
        core.server(open_reply, now).unwrap();
        let text_ctx_ev = ServerEvent::TextContext {
            attachment: att,
            generation: 42,
            window_id: 20,
            geometry: TextGeometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 800, 600],
                client: [0, 0, 800, 600],
                dpi: 96,
            },
            context: ctx.clone(),
        };
        bridge.on_server_event(&text_ctx_ev, now);
        core.server(text_ctx_ev, now).unwrap();

        // Caret should project into the 800x600 surface (or scaled inside a 1600x1200 view).
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::Resize {
                    size: [1600, 1200],
                    dpi: 192,
                },
                now,
            )
            .unwrap();
        let _ = core.take_effects();
        assert_eq!(
            bridge.ime_active_context(&core),
            Some((att, true, Some([200, 100, 204, 140])))
        );

        // Preedit -> Begin (with real generation=42, context=9!), then ack -> Update, then Commit!
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::ImePreedit {
                    text_utf16: "ni".encode_utf16().collect(),
                    cursor: 2,
                },
                now,
            )
            .unwrap();
        let begin_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Input(req)
                    if matches!(
                        req.command,
                        InputCommand::Text {
                            command: TextCommand::Apply {
                                generation: 42,
                                operation: Operation::Begin { context: 9, .. }
                            },
                            ..
                        }
                    ) =>
                {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("first preedit must emit Operation::Begin with real generation and epoch");

        let ack_begin = ServerEvent::TextResult {
            request_id: begin_req,
            attachment: att,
            generation: Some(42),
            outcome: Ok(Reply::accepted(ctx.clone())),
            cleanup: None,
        };
        bridge.on_server_event(&ack_begin, now);
        core.server(ack_begin, now).unwrap();
        bridge.sync_ime(&mut core, now).unwrap();
        let update_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Input(req)
                    if matches!(
                        req.command,
                        InputCommand::Text {
                            command: TextCommand::Apply {
                                generation: 42,
                                operation: Operation::Update { .. }
                            },
                            ..
                        }
                    ) =>
                {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("after Begin ACK, queued preedit emits Operation::Update");

        let ack_update = ServerEvent::TextResult {
            request_id: update_req,
            attachment: att,
            generation: Some(42),
            outcome: Ok(Reply::accepted(ctx.clone())),
            cleanup: None,
        };
        bridge.on_server_event(&ack_update, now);
        core.server(ack_update, now).unwrap();

        bridge
            .on_event(
                &mut core,
                ViewInputEvent::ImeCommit {
                    text_utf16: "你".encode_utf16().collect(),
                },
                now,
            )
            .unwrap();
        let commit_emitted = core.take_effects().into_iter().any(|e| {
            matches!(
                e,
                Effect::Input(req)
                    if matches!(
                        req.command,
                        InputCommand::Text {
                            command: TextCommand::Apply {
                                generation: 42,
                                operation: Operation::Commit { ref text, .. }
                            },
                            ..
                        } if text == &"你".encode_utf16().collect::<Vec<u16>>()
                    )
            )
        });
        assert!(
            commit_emitted,
            "ImeCommit must emit Operation::Commit on real generation 42"
        );

        // Clicking inside the same focused window must keep the active IME lease open
        // instead of emitting a spurious `TextCommand::Close`.
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::PointerButton {
                    button: Button::Left,
                    down: true,
                    point: [120, 80],
                    view_size: Some([1600, 1200]),
                },
                now,
            )
            .unwrap();
        let closed_on_click = core.take_effects().into_iter().any(|e| {
            matches!(
                e,
                Effect::Input(req)
                    if matches!(
                        req.command,
                        InputCommand::Text {
                            command: TextCommand::Close { .. },
                            ..
                        }
                    )
            )
        });
        assert!(
            !closed_on_click,
            "clicking inside an active IME editor must not close the remote text lease"
        );
        assert!(
            bridge
                .ime_active_context(&core)
                .is_some_and(|(a, active, _)| a == att && active),
            "IME context must stay active across mouse-down inside the same window"
        );
    }

    #[test]
    fn ime_active_context_waits_for_acknowledged_editor_before_enabling_local_ime() {
        use anyremote_session::TextCommand;

        let (mut core, att, now) = connected_core_with_attachment(false);
        let mut bridge = ClientInputBridge::new();

        let mut frame = make_header(att, false, 2, [800, 600]);
        if let ViewMapping::Window { surfaces, .. } = &mut frame.mapping {
            for s in surfaces {
                s.foreground = true;
            }
        }
        bridge.on_frame(&mut core, frame, now).unwrap();
        bridge
            .on_event(
                &mut core,
                ViewInputEvent::FocusChanged { focused: true },
                now,
            )
            .unwrap();
        let act_req = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(req) if matches!(req.command, Command::Activate { .. }) => {
                    Some(req.id)
                }
                _ => None,
            })
            .expect("focus emits Activate");
        let mut fg_win = crate::test_support::window(false, 1);
        fg_win.foreground = true;
        fg_win.geometry.window = [0, 0, 800, 600];
        fg_win.geometry.client = [0, 0, 800, 600];
        core.server(
            ServerEvent::Activation {
                request_id: act_req,
                attachment: att,
                outcome: anyremote_session::ActivationOutcome::Foreground,
                window: fg_win,
            },
            now,
        )
        .unwrap();
        let (reset_req_id, reset_seq, reset_epoch) = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Input(req) => match req.command {
                    InputCommand::Keyboard { sequence, events } => match events.first() {
                        Some(KeyboardEvent::KeyboardReset { epoch }) => {
                            Some((req.id, sequence, *epoch))
                        }
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .expect("activation emits KeyboardReset");
        core.server(
            ServerEvent::InputResult {
                request_id: reset_req_id,
                attachment: att,
                sequence: Some(reset_seq),
                outcome: anyremote_session::InputOutcome::Accepted,
                state: Some(anyremote_session::InputSnapshot {
                    keyboard: anyremote_session::KeyboardState {
                        epoch: reset_epoch,
                        synchronized: true,
                        pressed: vec![],
                    },
                    buttons: vec![],
                }),
                cleanup: None,
            },
            now,
        )
        .unwrap();
        let mut frame3 = make_header(att, false, 3, [800, 600]);
        if let ViewMapping::Window { surfaces, .. } = &mut frame3.mapping {
            for s in surfaces {
                s.foreground = true;
            }
        }
        bridge.on_frame(&mut core, frame3, now).unwrap();
        let open_sent = core.take_effects().into_iter().any(|e| {
            matches!(
                e,
                Effect::Input(req)
                    if matches!(
                        req.command,
                        InputCommand::Text {
                            command: TextCommand::Open { .. },
                            ..
                        }
                    )
            )
        });
        assert!(open_sent);
        // Before `TextResult` acknowledges an editor, local IME must stay inactive so
        // physical keys are not swallowed and dropped by `ImePreedit`/`ImeCommit`.
        assert_eq!(bridge.ime_active_context(&core), Some((att, false, None)));
    }
}
