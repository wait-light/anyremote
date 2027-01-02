use crate::{
    appkit_view::MacViewEvent,
    keymap::{ModifierPolicy, macos_keycode_to_win32},
};
use anyremote_client_core::{
    core::{ClientCore, Effect},
    input_bridge::ViewInputEvent,
};
use anyremote_input::{RawKey, ScrollDelta};
use anyremote_session::{ControlRequest, InputRequest};
use tokio::sync::mpsc;

pub(super) fn translate_view_event(
    policy: ModifierPolicy,
    event: MacViewEvent,
) -> Option<ViewInputEvent> {
    match event {
        MacViewEvent::Key {
            keycode,
            down,
            repeat,
            ..
        } => {
            let key = macos_keycode_to_win32(keycode, policy)?;
            Some(ViewInputEvent::Key {
                raw: RawKey {
                    key,
                    down,
                    repeat: down && repeat,
                    repeat_count: 1,
                    system: false,
                },
            })
        }
        MacViewEvent::PointerButton {
            button,
            down,
            surface_px,
            surface_size_px,
            ..
        } => Some(ViewInputEvent::PointerButton {
            button,
            down,
            point: surface_px,
            view_size: Some(surface_size_px),
        }),
        MacViewEvent::PointerMove {
            surface_px,
            surface_size_px,
            ..
        } => Some(ViewInputEvent::PointerMove {
            point: surface_px,
            view_size: Some(surface_size_px),
        }),
        MacViewEvent::Scroll {
            delta,
            surface_px,
            surface_size_px,
            ..
        } => {
            let (delta_x, delta_y) = match delta {
                ScrollDelta::Lines { x, y } => (
                    (x * 120.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                    (y * 120.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                ),
                ScrollDelta::Pixels { x, y } => (
                    (x * 4.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                    (y * 4.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                ),
            };
            Some(ViewInputEvent::Scroll {
                point: surface_px,
                view_size: Some(surface_size_px),
                delta_x,
                delta_y,
            })
        }
        MacViewEvent::FocusChanged { focused, .. } => {
            Some(ViewInputEvent::FocusChanged { focused })
        }
        MacViewEvent::ImeCommit { text_utf16, .. } => {
            Some(ViewInputEvent::ImeCommit { text_utf16 })
        }
        MacViewEvent::Resize { size_px, scale, .. } => Some(ViewInputEvent::Resize {
            size: size_px,
            dpi: (96.0 * scale.factor()).round() as u32,
        }),
        MacViewEvent::ImePreedit { .. }
        | MacViewEvent::ImeCancel { .. }
        | MacViewEvent::CloseRequested { .. }
        | MacViewEvent::FilesDropped { .. } => None,
    }
}

pub(super) fn drain_core_effects(
    core: &mut ClientCore,
    ctrl_tx: Option<&mpsc::Sender<ControlRequest>>,
    input_tx: Option<&mpsc::Sender<InputRequest>>,
) {
    for effect in core.take_effects() {
        match effect {
            Effect::Control(req) => {
                if let Some(tx) = ctrl_tx {
                    let _ = tx.try_send(req);
                }
            }
            Effect::Input(req) => {
                if let Some(tx) = input_tx {
                    let _ = tx.try_send(req);
                }
            }
            _ => {}
        }
    }
}
