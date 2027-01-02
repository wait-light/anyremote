use crate::{
    input::MacInputInjector,
    observer::{MacDesktopObserver, MacWindowHandle},
    text::MacRemoteTextHost,
};
use anyremote_host_core::{RemoteTextHost, TextOutcome};
use anyremote_input::{Button, Buttons, KeyboardReceiver};
use anyremote_session::{ErrorCode, Failure, InputCommand, InputOutcome};

fn reject_input(message: impl ToString) -> InputOutcome {
    InputOutcome::Rejected {
        error: Failure {
            code: ErrorCode::InputRejected,
            message: message.to_string(),
        },
    }
}

pub(super) fn apply_input_command(
    kb: &mut KeyboardReceiver<MacInputInjector>,
    injector: &mut MacInputInjector,
    text_host: &mut MacRemoteTextHost,
    buttons: &mut Buttons,
    (origin, input_scale, target_pid): ([i32; 2], f64, Option<u32>),
    cmd: &InputCommand,
) -> (Option<u64>, InputOutcome) {
    let scale = if input_scale.is_finite() && input_scale > 0.0 {
        input_scale
    } else {
        1.0
    };
    let to_screen = |point: [i32; 2]| -> [f64; 2] {
        [
            f64::from(origin[0]) + f64::from(point[0]) / scale,
            f64::from(origin[1]) + f64::from(point[1]) / scale,
        ]
    };
    let ensure_front_for_click = |screen: [f64; 2]| {
        if let Some(pid) = target_pid {
            // Window mode: raise the mapped window if another macOS window is covering it.
            if let Some((top_pid, _)) = MacDesktopObserver::window_at_point(screen[0], screen[1])
                && top_pid != pid
            {
                MacInputInjector::activate_window(pid, Some(origin));
            }
        } else if let Some((top_pid, top_origin)) =
            MacDesktopObserver::window_at_point(screen[0], screen[1])
        {
            // Desktop mode: bring the clicked window's application to frontmost so
            // unfocused windows become active on click under `kCGSessionEventTap`.
            MacInputInjector::activate_window(top_pid, Some(top_origin));
        }
    };
    match cmd {
        InputCommand::Text { command, .. } => {
            match text_host.apply_text_command(MacWindowHandle(0), command) {
                Ok(TextOutcome::Applied | TextOutcome::Cleaned(_)) => {
                    (None, InputOutcome::Accepted)
                }
                Ok(TextOutcome::Rejected { reason }) => (None, reject_input(reason)),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::Keyboard { sequence, events } => {
            // Skip exotic Windows-only keys with no macOS kVK mapping so pressing one
            // never returns `InputOutcome::Rejected` and invalidates the input epoch.
            let native_events: Vec<anyremote_input::KeyboardEvent> = events
                .iter()
                .cloned()
                .map(Into::into)
                .filter(|ev| match ev {
                    anyremote_input::KeyboardEvent::KeyboardReset { .. } => true,
                    anyremote_input::KeyboardEvent::KeyEvent { key, .. } => {
                        MacInputInjector::supports_key(*key)
                    }
                })
                .collect();
            if native_events.is_empty() {
                return (Some(*sequence), InputOutcome::Accepted);
            }
            match kb.apply(*sequence, &native_events) {
                Ok(_) => (Some(*sequence), InputOutcome::Accepted),
                Err(err) => {
                    eprintln!("[anyremote-host-macos] keyboard input rejected: {err}");
                    (Some(*sequence), reject_input(err))
                }
            }
        }
        InputCommand::BeginClick {
            sequence,
            epoch,
            point,
            button,
            ..
        } => {
            // Synchronize keyboard epoch with `BeginClick` so `ClientCore::input`
            // accepts the ACK (`state.epoch == self.epoch && state.synchronized`).
            let reset = [anyremote_input::KeyboardEvent::KeyboardReset { epoch: *epoch }];
            if let Err(err) = kb.apply(*sequence, &reset) {
                eprintln!("[anyremote-host-macos] BeginClick reset rejected: {err}");
                return (Some(*sequence), reject_input(err));
            }
            let screen = to_screen(*point);
            ensure_front_for_click(screen);
            let _ = injector.move_pointer(screen, None);
            injector.set_cursor_point(screen);
            let btn: Button = (*button).into();
            match buttons.set(btn, true, injector) {
                Ok(()) => (Some(*sequence), InputOutcome::Accepted),
                Err(err) => {
                    eprintln!("[anyremote-host-macos] BeginClick button rejected: {err}");
                    (Some(*sequence), reject_input(err))
                }
            }
        }
        InputCommand::Button {
            point,
            button,
            down,
            ..
        } => {
            let screen = to_screen(*point);
            if *down {
                ensure_front_for_click(screen);
            }
            let drag_btn = (!*down)
                .then(|| Button::ALL.into_iter().find(|&b| buttons.contains(b)))
                .flatten();
            let _ = injector.move_pointer(screen, drag_btn);
            injector.set_cursor_point(screen);
            let btn: Button = (*button).into();
            match buttons.set(btn, *down, injector) {
                Ok(()) => (None, InputOutcome::Accepted),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::PointerMove { point, .. } | InputCommand::Hover { point, .. } => {
            let drag_btn = Button::ALL.into_iter().find(|&b| buttons.contains(b));
            match injector.move_pointer(to_screen(*point), drag_btn) {
                Ok(()) => (None, InputOutcome::Accepted),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::Wheel {
            point,
            delta,
            horizontal,
            ..
        }
        | InputCommand::HoverWheel {
            point,
            delta,
            horizontal,
            ..
        } => {
            let drag_btn = Button::ALL.into_iter().find(|&b| buttons.contains(b));
            let _ = injector.move_pointer(to_screen(*point), drag_btn);
            match injector.scroll(i32::from(*delta), *horizontal) {
                Ok(()) => (None, InputOutcome::Accepted),
                Err(err) => (None, reject_input(err)),
            }
        }
        InputCommand::Release => {
            let _ = kb.release_all();
            let _ = buttons.release_all(injector);
            (None, InputOutcome::Accepted)
        }
        _ => (None, InputOutcome::Accepted),
    }
}
