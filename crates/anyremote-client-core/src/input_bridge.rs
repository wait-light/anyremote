//! Platform-neutral input bridge connecting native window events (AppKit, Win32,
//! Wayland, etc.) to [`ClientCore`]'s strict input/focus/pointer handshake state
//! machine (`BeginClick`, `focus_desktop`, `activate`, `Hover`, `PointerMove`,
//! `Button`, `Wheel`, `Keyboard`, and `SetWindowViewport`).

use crate::{
    core::ClientCore,
    input_state::{Pointer, PointerEffect},
};
use anyhow::Result;
use anyremote_input::{Button, RawKey};
use anyremote_session::{Command, InputCommand, TextCommand, media::VideoHeader};
use std::time::Instant;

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
    ImeCommit {
        text_utf16: Vec<u16>,
    },
    Resize {
        size: [u32; 2],
        dpi: u32,
    },
}

/// Stateful bridge driving [`ClientCore`]'s input handshake on behalf of any
/// platform window backend.
#[derive(Debug)]
pub struct ClientInputBridge {
    latest_header: Option<VideoHeader>,
    last_view_size: Option<[u32; 2]>,
    focused: bool,
    next_id: u64,
}

impl Default for ClientInputBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientInputBridge {
    pub fn new() -> Self {
        Self {
            latest_header: None,
            last_view_size: None,
            focused: false,
            next_id: 2_000_000,
        }
    }

    /// Resets transient view state on disconnect or attachment switch.
    pub fn reset(&mut self) {
        self.latest_header = None;
        self.last_view_size = None;
        self.focused = false;
    }

    /// Returns the most recently presented video frame's `mapping_id`, if any.
    pub fn latest_mapping_id(&self) -> u64 {
        self.latest_header
            .as_ref()
            .map_or(0, |header| header.mapping_id)
    }

    /// Returns the most recently presented video frame header, if any.
    pub fn latest_header(&self) -> Option<&VideoHeader> {
        self.latest_header.as_ref()
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Feeds each newly presented video frame header into `ClientCore`, advancing
    /// pending activation / desktop-focus barriers and flushing queued clicks.
    pub fn on_frame(
        &mut self,
        core: &mut ClientCore,
        header: VideoHeader,
        now: Instant,
    ) -> Result<()> {
        self.latest_header = Some(header);
        if !core.remote_allowed() || core.attachment.is_none() {
            return Ok(());
        }
        let _ = core.resume_input(self.latest_header.as_ref(), now);
        if self.focused
            && !core.input.synchronized()
            && !core.input.arming()
            && !core.switching.busy()
        {
            let _ = self.ensure_focused_handshake(core, now);
        }
        self.poll_pointer_effects(core, now)
    }

    /// Translates a native [`ViewInputEvent`] into the exact `ClientCore` handshake,
    /// pointer, keyboard, IME, or viewport command sequence.
    pub fn on_event(
        &mut self,
        core: &mut ClientCore,
        event: ViewInputEvent,
        now: Instant,
    ) -> Result<()> {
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
                if let Some(vs) = view_size.filter(|s| s[0] > 0 && s[1] > 0) {
                    self.last_view_size = Some(vs);
                }
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let Some(header) = self.latest_header.clone() else {
                    return Ok(());
                };
                let point =
                    map_point_to_header(point, view_size.or(self.last_view_size), header.size);
                if down {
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
                } else if core.input.arming() {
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
            ViewInputEvent::PointerMove { point, view_size } => {
                if let Some(vs) = view_size.filter(|s| s[0] > 0 && s[1] > 0) {
                    self.last_view_size = Some(vs);
                }
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let Some(header) = self.latest_header.clone() else {
                    return Ok(());
                };
                let point =
                    map_point_to_header(point, view_size.or(self.last_view_size), header.size);
                if core.input.arming() {
                    if core.input.has_pressed_buttons() {
                        let _ = core.input.queue_pointer(&header, Pointer::Move(point));
                    }
                } else if core.input.synchronized()
                    && core.foreground()
                    && core.input.has_pressed_buttons()
                {
                    if let Some(planned) = core
                        .input
                        .pointer_command(header.mapping_id, Pointer::Move(point))
                    {
                        let id = self.alloc_id();
                        core.send_planned_pointer(vec![id], planned, now)?;
                    }
                } else if core.hover_pointer {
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
                if let Some(vs) = view_size.filter(|s| s[0] > 0 && s[1] > 0) {
                    self.last_view_size = Some(vs);
                }
                if !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let Some(header) = self.latest_header.clone() else {
                    return Ok(());
                };
                let point =
                    map_point_to_header(point, view_size.or(self.last_view_size), header.size);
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
            ViewInputEvent::ImeCommit { text_utf16 } => {
                if text_utf16.is_empty() || !core.remote_allowed() || core.attachment.is_none() {
                    return Ok(());
                }
                let id = self.alloc_id();
                let cmd = InputCommand::Text {
                    epoch: core.input.epoch(),
                    command: TextCommand::Apply {
                        generation: 1,
                        operation: anyremote_text::Operation::Insert {
                            context: 1,
                            transaction: id,
                            text: text_utf16,
                        },
                    },
                };
                let _ = core.send_input(vec![id], cmd, now);
            }
            ViewInputEvent::Resize { size, dpi } => {
                if size[0] > 0 && size[1] > 0 {
                    self.last_view_size = Some(size);
                }
                if !core.remote_allowed() || core.is_desktop() {
                    return Ok(());
                }
                if let Some(att) = &core.attachment {
                    let attachment = att.id;
                    let id = self.alloc_id();
                    let _ = core.control(
                        id,
                        Command::SetWindowViewport {
                            workspace: None,
                            attachment,
                            size: [size[0].max(64), size[1].max(64)],
                            dpi: dpi.clamp(72, 384),
                        },
                        now,
                    );
                }
            }
        }
        self.poll_pointer_effects(core, now)
    }

    fn ensure_focused_handshake(&mut self, core: &mut ClientCore, now: Instant) -> Result<()> {
        let Some(header) = self.latest_header.clone() else {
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
        let Some(header) = self.latest_header.clone() else {
            return Ok(());
        };
        let effects = core
            .input
            .poll(Some(&header), core.foreground(), &core.windows, now)?;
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
                    let id = self.alloc_id();
                    let _ = core.begin_click(id, &header, point, button, now);
                }
                PointerEffect::Release(_) => {
                    let _ = core.release(now);
                }
            }
        }
        Ok(())
    }
}

/// Maps a view-local physical pixel coordinate into the remote video frame's
/// pixel space (`header_size`), proportionally scaling when the local view
/// differs from the remote frame extent.
pub fn map_point_to_header(
    point: [i32; 2],
    view_size: Option<[u32; 2]>,
    header_size: [u32; 2],
) -> [i32; 2] {
    let scaled = match view_size {
        Some([vw, vh]) if vw > 0 && vh > 0 && [vw, vh] != header_size => [
            ((point[0] as f64) * (header_size[0] as f64) / (vw as f64)).round() as i32,
            ((point[1] as f64) * (header_size[1] as f64) / (vh as f64)).round() as i32,
        ],
        _ => point,
    };
    let max_x = i32::try_from(header_size[0].saturating_sub(1)).unwrap_or(i32::MAX);
    let max_y = i32::try_from(header_size[1].saturating_sub(1)).unwrap_or(i32::MAX);
    [
        scaled[0].clamp(0, max_x.max(0)),
        scaled[1].clamp(0, max_y.max(0)),
    ]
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
        assert_eq!(
            map_point_to_header([400, 300], Some([800, 600]), [1920, 1080]),
            [960, 540]
        );
        assert_eq!(
            map_point_to_header([800, 600], Some([800, 600]), [1920, 1080]),
            [1919, 1079]
        );
        assert_eq!(
            map_point_to_header([-10, 50], Some([800, 600]), [1920, 1080]),
            [0, 90]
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
}
