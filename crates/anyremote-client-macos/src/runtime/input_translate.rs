use crate::{
    appkit_view::MacViewEvent,
    keymap::{ModifierPolicy, macos_keycode_to_win32},
};
use anyremote_client_core::{
    core::{ClientCore, Effect},
    input_bridge::ViewInputEvent,
};
use anyremote_input::{RawKey, ScrollDelta};
use anyremote_session::{ControlRequest, InputCommand, InputRequest};
use tokio::sync::mpsc;

/// Reserve this many slots in the bounded input channel exclusively for
/// state-bearing commands (`Keyboard`, `Button`, `BeginClick`, `Release`, `Text`)
/// so high-frequency `Hover`/`PointerMove` streams can never starve or drop them.
const CRITICAL_INPUT_HEADROOM: usize = 32;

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
        MacViewEvent::ImePreedit {
            text_utf16, cursor, ..
        } => Some(ViewInputEvent::ImePreedit { text_utf16, cursor }),
        MacViewEvent::ImeCommit { text_utf16, .. } => {
            Some(ViewInputEvent::ImeCommit { text_utf16 })
        }
        MacViewEvent::ImeCancel { .. } => Some(ViewInputEvent::ImeCancel),
        MacViewEvent::Resize { size_px, scale, .. } => Some(ViewInputEvent::Resize {
            size: size_px,
            dpi: (96.0 * scale.factor()).round() as u32,
        }),
        MacViewEvent::CloseRequested { .. } | MacViewEvent::FilesDropped { .. } => None,
    }
}

fn is_expendable_pointer_motion(req: &InputRequest) -> bool {
    matches!(
        req.command,
        InputCommand::Hover { .. } | InputCommand::PointerMove { .. }
    )
}

/// Drains all effects produced by `ClientCore`, delivering every critical
/// `ControlRequest` and state-bearing `InputRequest` reliably (awaiting channel
/// capacity instead of silently dropping), while shedding expendable high-rate
/// pointer motion if channel headroom drops below [`CRITICAL_INPUT_HEADROOM`].
///
/// Returns `true` if `ClientCore` emitted [`Effect::Disconnect`].
pub(super) async fn drain_core_effects(
    core: &mut ClientCore,
    ctrl_tx: Option<&mpsc::Sender<ControlRequest>>,
    input_tx: Option<&mpsc::Sender<InputRequest>>,
) -> bool {
    let mut should_disconnect = false;
    for effect in core.take_effects() {
        match effect {
            Effect::Control(req) => {
                if let Some(tx) = ctrl_tx
                    && let Err(mpsc::error::TrySendError::Full(req)) = tx.try_send(req)
                {
                    let _ = tx.send(req).await;
                }
            }
            Effect::Input(req) => {
                if let Some(tx) = input_tx {
                    if is_expendable_pointer_motion(&req) {
                        if tx.capacity() > CRITICAL_INPUT_HEADROOM {
                            let _ = tx.try_send(req);
                        }
                    } else if let Err(mpsc::error::TrySendError::Full(req)) = tx.try_send(req) {
                        let _ = tx.send(req).await;
                    }
                }
            }
            Effect::Disconnect(_) => {
                should_disconnect = true;
            }
            _ => {}
        }
    }
    should_disconnect
}
