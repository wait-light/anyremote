use super::*;
use crate::test_support::{header, window};
use anyremote_session::{ActivationOutcome, ErrorCode, Failure, InputSnapshot, KeyboardState};

fn take_input(core: &mut ClientCore) -> Vec<InputRequest> {
    core.take_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Input(request) => Some(request),
            _ => None,
        })
        .collect()
}

fn activate(core: &mut ClientCore, now: Instant) -> InputRequest {
    core.activate(43, 0, now).unwrap();
    let request_id = core
        .take_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Control(request) if matches!(request.command, Command::Activate { .. }) => {
                Some(request.id)
            }
            _ => None,
        })
        .unwrap();
    core.server(
        ServerEvent::Activation {
            request_id,
            attachment: 10,
            outcome: ActivationOutcome::Foreground,
            window: window(true, 3),
        },
        now,
    )
    .unwrap();
    take_input(core).pop().unwrap()
}

fn rejected(request: RequestId, cleanup: Option<CleanupResult>) -> ServerEvent {
    ServerEvent::InputResult {
        request_id: request,
        attachment: 10,
        sequence: None,
        outcome: InputOutcome::Rejected {
            error: Failure {
                code: ErrorCode::InputRejected,
                message: "arbitrary diagnostic, never used for recovery policy".into(),
            },
        },
        // The native reset can fail before its epoch is accepted at all.
        state: Some(InputSnapshot {
            keyboard: KeyboardState::default(),
            buttons: Vec::new(),
        }),
        cleanup,
    }
}

fn armed(core: &mut ClientCore, now: Instant) -> InputRequest {
    let first = activate(core, now);
    core.server(rejected(first.id, Some(CleanupResult::Complete)), now)
        .unwrap();
    assert!(take_input(core).is_empty());
    first
}

#[test]
fn explicit_stdio_focus_recovers_once_after_cleanup_and_fresh_presented_mapping() {
    let now = Instant::now();
    let mut core = super::tests::active();
    assert!(!core.input.focused());
    let first = activate(&mut core, now);
    let first_epoch = core.input.epoch();
    // Control metadata arriving before the rejection is not a fresh picture.
    let old = header(4, 3);
    core.server(
        ServerEvent::Mapping {
            root_drag: None,
            root_resize: None,
            attachment: 10,
            mapping_id: 4,
            size: old.size,
            mapping: old.mapping.clone(),
        },
        now,
    )
    .unwrap();
    core.input
        .queue_pointer(
            &old,
            crate::input_state::Pointer::Button {
                point: [20, 20],
                button: anyremote_input::Button::Left,
                down: true,
            },
        )
        .unwrap();
    core.server(rejected(first.id, Some(CleanupResult::Complete)), now)
        .unwrap();
    assert!(take_input(&mut core).is_empty());
    for frame in [header(4, 3), header(5, 2)] {
        core.resume_input(Some(&frame), now).unwrap();
        assert!(take_input(&mut core).is_empty());
    }
    let mut background = header(5, 3);
    crate::test_support::surfaces(&mut background)[0].foreground = false;
    core.resume_input(Some(&background), now).unwrap();
    assert!(take_input(&mut core).is_empty());
    core.resume_input(Some(&header(6, 3)), now).unwrap();
    let retry = take_input(&mut core);
    assert_eq!(retry.len(), 1);
    let InputCommand::Keyboard { sequence, events } = &retry[0].command else {
        panic!()
    };
    assert!(
        matches!(events.as_slice(), [anyremote_session::KeyboardEvent::KeyboardReset { epoch }] if *epoch > first_epoch)
    );
    let epoch = core.input.epoch();
    // A repeated old rejection cannot affect the replacement reset.
    core.server(rejected(first.id, Some(CleanupResult::Complete)), now)
        .unwrap();
    assert_eq!(core.input.epoch(), epoch);
    core.server(
        ServerEvent::InputResult {
            request_id: retry[0].id,
            attachment: 10,
            sequence: Some(*sequence),
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
                    synchronized: true,
                    pressed: Vec::new(),
                },
                buttons: Vec::new(),
            }),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(core.input.synchronized());
    assert!(core.input.arming());
    assert!(
        core.input
            .poll(Some(&header(6, 3)), true, &core.windows, now)
            .unwrap()
            .is_empty()
    );
    assert!(core.input.arming());
    assert!(
        core.input
            .poll(Some(&header(7, 3)), true, &core.windows, now)
            .unwrap()
            .is_empty()
    );
    assert!(!core.input.arming());
    assert!(!core.input.owns_button(anyremote_input::Button::Left));
    assert!(take_input(&mut core).is_empty());
}

#[test]
fn failed_retry_is_terminal_and_keeps_the_original_deadline() {
    let now = Instant::now();
    let mut core = super::tests::active();
    armed(&mut core, now);
    core.resume_input(Some(&header(1, 3)), now + Duration::from_secs(4))
        .unwrap();
    let retry = take_input(&mut core).pop().unwrap();
    assert_eq!(core.input.deadline(), Some(now + Duration::from_secs(5)));
    core.server(
        rejected(retry.id, Some(CleanupResult::Complete)),
        now + Duration::from_secs(4),
    )
    .unwrap();
    let effects = core.take_effects();
    assert!(effects.iter().any(
        |effect| matches!(effect, Effect::Log(value) if value["code"] == "focus_recovery_failed")
    ));
    for mapping in 2..8 {
        core.resume_input(Some(&header(mapping, 3)), now + Duration::from_secs(4))
            .unwrap();
    }
    assert!(take_input(&mut core).is_empty());
    assert!(!core.input.synchronized());
}

#[test]
fn focus_recovery_is_cancelled_by_release_switch_disconnect_or_replacement_click() {
    for cancel in 0..4 {
        let now = Instant::now();
        let mut core = super::tests::active();
        armed(&mut core, now);
        match cancel {
            0 => {
                core.input.focus(false);
                core.release(now).unwrap();
            }
            1 => core.select(9, None, now).unwrap(),
            2 => core.on_disconnected("fixture").unwrap(),
            _ => core
                .begin_click(
                    9,
                    &header(1, 3),
                    [20, 20],
                    anyremote_input::Button::Left,
                    now,
                )
                .unwrap(),
        }
        core.take_effects();
        core.resume_input(Some(&header(2, 3)), now).unwrap();
        assert!(take_input(&mut core).is_empty());
    }
}

#[test]
fn only_cleaned_activation_resets_can_create_focus_recovery() {
    for cleanup in [
        None,
        Some(CleanupResult::Pending {
            error: Failure {
                code: ErrorCode::CleanupPending,
                message: "pending".into(),
            },
        }),
    ] {
        let now = Instant::now();
        let mut core = super::tests::active();
        let request = activate(&mut core, now);
        core.server(rejected(request.id, cleanup), now).unwrap();
        core.take_effects();
        core.resume_input(Some(&header(1, 3)), now).unwrap();
        assert!(take_input(&mut core).is_empty());
    }
    let now = Instant::now();
    let mut core = super::tests::active();
    core.begin_click(
        9,
        &header(1, 1),
        [20, 20],
        anyremote_input::Button::Left,
        now,
    )
    .unwrap();
    let request = take_input(&mut core).pop().unwrap();
    core.server(rejected(request.id, Some(CleanupResult::Complete)), now)
        .unwrap();
    core.resume_input(Some(&header(2, 3)), now).unwrap();
    assert!(take_input(&mut core).is_empty());
}

#[test]
fn background_drag_uses_one_activation_down_bound_to_its_presented_hit() {
    let mut core = super::tests::active();
    let now = Instant::now();
    let frame = header(7, 1);
    let point = [20, 20];
    let hit = RequestId::new(
        core.control(
            0,
            Command::WindowHitTest {
                detached_feedback: false,
                attachment: frame.attachment,
                mapping_id: frame.mapping_id,
                window_id: 20,
                presented_landings: false,
                layout_generation: Some(1),
                point,
            },
            now,
        )
        .unwrap(),
    )
    .unwrap();
    let prior_epoch = core.input.epoch();
    let down = core.activate_source_press(&frame, point, hit, now).unwrap();
    let inputs = take_input(&mut core);
    assert_eq!(inputs.len(), 1);
    let input = &inputs[0];
    input.validate().unwrap();
    assert_eq!(input.id, down);
    assert_eq!(input.observe_root_drag, Some(hit));
    assert!(
        matches!(input.command, InputCommand::BeginClick { mapping_id: 7, epoch, point: [20, 20], .. }
        if epoch == core.input.epoch() && epoch != prior_epoch)
    );
    assert!(core.input.arming());
    assert!(core.input.owns_button(anyremote_input::Button::Left));
}

#[test]
fn rejected_mapped_press_cannot_replay_or_cancel_the_next_physical_click() {
    use crate::input_state::Pointer;
    use anyremote_input::Button;

    let mut core = super::tests::active();
    core.mapped_pointer_gestures = true;
    let now = Instant::now();
    let first = header(7, 1);
    let mut over = MappedPointerPoint {
        attachment: first.attachment,
        mapping_id: first.mapping_id,
        point: [20, 20],
    };
    let press = core.start_pointer(&first, over, Button::Left, now).unwrap();
    let release = core
        .continue_pointer(
            first.mapping_id,
            Pointer::Button {
                point: over.point,
                button: Button::Left,
                down: false,
            },
            PointerGestureSample {
                press,
                over: Some(over),
            },
            now,
        )
        .unwrap();
    assert_eq!(take_input(&mut core).len(), 2);

    core.server(rejected(press, Some(CleanupResult::Complete)), now)
        .unwrap();
    let next = header(8, 2);
    core.resume_input(Some(&next), now).unwrap();
    assert!(take_input(&mut core).is_empty());
    assert!(!core.input.has_pressed_buttons());

    over.mapping_id = next.mapping_id;
    let new_press = core.start_pointer(&next, over, Button::Left, now).unwrap();
    let sent = take_input(&mut core);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].gesture,
        Some(PointerGestureSample {
            press: new_press,
            over: Some(over)
        })
    );
    // UP was already in flight when the Host rejected its DOWN.
    let epoch = core.input.epoch();
    core.server(rejected(release, Some(CleanupResult::Complete)), now)
        .unwrap();
    assert!(take_input(&mut core).is_empty());
    assert_eq!(core.input.epoch(), epoch);
    assert!(core.input.owns_button(Button::Left));
}

#[test]
fn recovery_timeout_is_observable_and_does_not_emit_reset() {
    let now = Instant::now();
    let mut core = super::tests::active();
    armed(&mut core, now);
    core.resume_input(Some(&header(1, 3)), now + Duration::from_secs(5))
        .unwrap();
    let effects = core.take_effects();
    assert!(effects.iter().any(
        |effect| matches!(effect, Effect::Log(value) if value["code"] == "focus_recovery_timeout")
    ));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );
    core.resume_input(Some(&header(2, 3)), now + Duration::from_secs(6))
        .unwrap();
    assert!(take_input(&mut core).is_empty());
}

#[test]
fn hidden_or_minimized_owned_popup_does_not_satisfy_attached_foreground() {
    let mut core = super::tests::active();
    assert!(core.foreground());
    core.windows[0].foreground = false;
    assert!(!core.foreground());

    let mut hidden_popup = crate::test_support::window(true, 1);
    hidden_popup.window_id = 233;
    hidden_popup.role = anyremote_session::WindowRole::Owned;
    hidden_popup.parent_window_id = Some(20);
    hidden_popup.visible = false;
    core.windows.push(hidden_popup);
    assert!(!core.foreground());

    core.windows[1].visible = true;
    core.windows[1].minimized = true;
    assert!(!core.foreground());

    core.windows[1].minimized = false;
    assert!(core.foreground());
}
