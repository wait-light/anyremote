use super::*;
use crate::{
    frame_queue::FrameQueue,
    test_support::{header, window},
};
use anyremote_session::{ErrorCode, Failure, InputSnapshot, KeyboardState, media::VideoFrame};

fn id(n: u64) -> RequestId {
    RequestId::new(n).unwrap()
}
fn error() -> Failure {
    Failure {
        code: ErrorCode::InputRejected,
        message: "fixture rejection".into(),
    }
}
pub(super) fn active() -> ClientCore {
    let mut core = ClientCore::new(None);
    core.desktop_ready_revision = Some(1);
    core.input_desktop = Some((1, anyremote_session::InputDesktopState::DefaultActive));
    core.connection_id = Some(1);
    core.connection = Connection::Connected;
    core.authority
        .observe(&super::session_tests::allowed(1, 1))
        .unwrap();
    core.attachment = Some(Attachment {
        id: 10,
        connection_id: 1,
        target: ViewTarget::Window {
            app_id: 1,
            window_id: 20,
        },
    });
    core.windows.push(window(true, 1));
    core
}

#[test]
fn clipboard_requires_an_authorized_stable_attachment_and_survives_viewer_blur() {
    let mut core = active();
    core.connection_id = Some(1);
    assert_eq!(core.exchange_attachment(), None);
    core.clipboard_exchange = true;
    assert_eq!(core.lease, LeaseState::Available);
    assert!(!core.input.focused());
    assert_eq!(core.exchange_attachment(), Some(10));
    core.connection_id = Some(2);
    assert_eq!(core.exchange_attachment(), None);
    core.connection_id = Some(1);
    core.authority.disconnected();
    assert_eq!(core.exchange_attachment(), None);
    core.on_disconnected("fixture disconnect").unwrap();
    assert!(!core.clipboard_exchange);
}
fn state(epoch: u64, synchronized: bool) -> InputSnapshot {
    InputSnapshot {
        keyboard: KeyboardState {
            epoch,
            synchronized,
            pressed: vec![],
        },
        buttons: vec![],
    }
}
pub(super) fn reset(core: &mut ClientCore) -> (RequestId, u64, u64) {
    core.reset_input(1, Instant::now()).unwrap();
    let input = core
        .take_effects()
        .into_iter()
        .find_map(|e| {
            if let Effect::Input(r) = e {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    let InputCommand::Keyboard { sequence, .. } = input.command else {
        panic!()
    };
    (input.id, sequence, core.input.epoch())
}

#[test]
fn mapped_pointer_keeps_the_press_origin_across_destinations_and_on_release() {
    use crate::input_state::Pointer;
    use anyremote_input::Button;

    let now = Instant::now();
    let mut core = active();
    let frame = header(7, 1);
    let a = MappedPointerPoint {
        attachment: 10,
        mapping_id: 7,
        point: [9, 20],
    };
    let b = MappedPointerPoint {
        attachment: 11,
        mapping_id: 38,
        point: [13, 6],
    };
    assert!(core.start_pointer(&frame, a, Button::Left, now).is_err());
    assert!(!core.input.has_pressed_buttons());
    assert!(core.take_effects().is_empty());

    core.mapped_pointer_gestures = true;
    assert!(core.start_pointer(&frame, b, Button::Left, now).is_err());
    let press = core.start_pointer(&frame, a, Button::Left, now).unwrap();
    let epoch = core.input.epoch();
    let release = MappedPointerPoint {
        point: [9, 12],
        ..b
    };
    let samples = [
        ([-110, 24], Some(b), None),
        ([-86, 23], None, None),
        ([-110, 24], Some(b), None),
        ([-114, 30], Some(release), Some((Button::Left, false))),
    ];
    for (point, over, change) in samples {
        let pointer = match change {
            Some((button, down)) => Pointer::Button {
                point,
                button,
                down,
            },
            None => Pointer::Move(point),
        };
        core.continue_pointer(
            a.mapping_id,
            pointer,
            PointerGestureSample { press, over },
            now,
        )
        .unwrap();
    }
    assert!(!core.input.has_pressed_buttons());
    let sent: Vec<_> = core
        .take_effects()
        .into_iter()
        .filter_map(|e| match e {
            Effect::Input(request) => Some(request),
            Effect::Control(request) => {
                assert!(matches!(
                    request.command,
                    Command::RequestKeyframe { attachment: 10 }
                ));
                None
            }
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 5);
    assert_eq!(sent[0].id, press);
    for (req, (point, over)) in sent.iter().zip(
        std::iter::once((a.point, Some(a))).chain(samples.map(|(point, over, _)| (point, over))),
    ) {
        req.validate().unwrap();
        assert_eq!(req.attachment, a.attachment);
        assert_eq!(req.gesture, Some(PointerGestureSample { press, over }));
        assert_eq!(
            (req.observe_root_drag, req.observe_root_resize),
            (None, false)
        );
        let (actual, mapping, epoch_sent) = match req.command {
            InputCommand::BeginClick {
                point,
                mapping_id,
                epoch,
                ..
            }
            | InputCommand::PointerMove {
                point,
                mapping_id,
                epoch,
            }
            | InputCommand::Button {
                point,
                mapping_id,
                epoch,
                ..
            } => (point, mapping_id, epoch),
            _ => panic!("unexpected input"),
        };
        assert_eq!((actual, mapping, epoch_sent), (point, a.mapping_id, epoch));
    }
    assert!(matches!(
        sent.last().unwrap().command,
        InputCommand::Button { down: false, .. }
    ));
    let next = core.start_pointer(&frame, a, Button::Right, now).unwrap();
    assert!(next > sent.last().unwrap().id);
    core.on_disconnected("fixture ended").unwrap();
    assert!(!core.mapped_pointer_gestures);
    assert!(!core.input.has_pressed_buttons());
    assert!(core.start_pointer(&frame, a, Button::Left, now).is_err());
}

#[test]
fn pointer_ownership_changes_only_after_successful_submission() {
    use crate::input_state::Pointer;
    use anyremote_input::Button;

    let now = Instant::now();
    let mut core = active();
    let down = Pointer::Button {
        point: [20, 20],
        button: Button::Left,
        down: true,
    };
    let up = Pointer::Button {
        point: [20, 20],
        button: Button::Left,
        down: false,
    };

    core.wire = u64::MAX;
    assert!(core.send_pointer(vec![0], 7, down, now).is_err());
    assert!(!core.input.owns_button(Button::Left));
    assert!(core.take_effects().is_empty());

    core.wire = 0;
    assert!(core.send_pointer(vec![0], 7, down, now).unwrap().is_some());
    assert!(core.input.owns_button(Button::Left));
    assert_eq!(core.take_effects().len(), 2);

    core.wire = u64::MAX;
    assert!(core.send_pointer(vec![0], 7, up, now).is_err());
    assert!(core.input.owns_button(Button::Left));
    assert!(core.take_effects().is_empty());
}

#[test]
fn keyboard_ownership_changes_only_after_successful_submission() {
    let now = Instant::now();
    let mut core = active();
    let (reset_id, sequence, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: reset_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    core.take_effects();

    let key = anyremote_input::RawKey::from_win32_message(0x100, 65, (30 << 16) | 1).unwrap();
    assert!(core.input.observe(7, key, true).unwrap());
    core.wire = u64::MAX;
    assert!(core.flush_keys(now).is_err());
    assert!(!core.input.has_forwarded_input());
    assert!(!core.input.has_unsent_keys());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );

    core.wire = 0;
    let (reset_id, sequence, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: reset_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    core.take_effects();
    assert!(core.input.observe(8, key, true).unwrap());
    core.flush_keys(now).unwrap();
    let request = core
        .take_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Input(request) => Some(request),
            _ => None,
        })
        .unwrap();
    assert!(core.input.has_forwarded_input());
    let InputCommand::Keyboard { sequence, .. } = request.command else {
        panic!()
    };
    let mut held = state(epoch, true);
    held.keyboard.pressed.push(key.key.into());
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(held),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(core.input.has_forwarded_input());
}

#[test]
fn activation_click_admission_precedes_local_press_state() {
    use anyremote_input::Button;

    let now = Instant::now();
    let mut core = active();
    let frame = header(7, 1);
    core.wire = u64::MAX;

    assert!(
        core.begin_click(0, &frame, [20, 20], Button::Left, now)
            .is_err()
    );
    assert!(!core.input.owns_button(Button::Left));
    assert!(!core.input.arming());
    assert!(core.take_effects().is_empty());
}

#[test]
fn queued_activation_click_does_not_fail_when_keyframe_has_no_request_slot() {
    use anyremote_input::Button;

    let now = Instant::now();
    let mut core = active();
    let frame = header(7, 1);
    for _ in 0..255 {
        core.control(0, Command::RequestKeyframe { attachment: 10 }, now)
            .unwrap();
    }
    core.take_effects();

    core.begin_click(0, &frame, [20, 20], Button::Left, now)
        .unwrap();

    assert!(core.connected());
    assert_eq!(core.pending_count(), 256);
    assert!(core.input.owns_button(Button::Left));
    let effects = core.take_effects();
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Input(_)))
            .count(),
        1
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Control(_)))
    );
}

#[test]
fn a_root_resize_during_an_authorized_press_preserves_one_move_and_one_release() {
    use crate::input_state::Pointer;
    use anyremote_input::Button;

    let mut core = active();
    let now = Instant::now();
    let (reset_id, sequence, epoch) = reset(&mut core);
    let accepted = |request_id, sequence, buttons| ServerEvent::InputResult {
        request_id,
        attachment: 10,
        sequence,
        outcome: InputOutcome::Accepted,
        state: Some(InputSnapshot {
            buttons,
            ..state(epoch, true)
        }),
        cleanup: None,
    };
    core.server(accepted(reset_id, Some(sequence), vec![]), now)
        .unwrap();
    let left = Button::Left;
    let button = |down| Pointer::Button {
        button: left,
        down,
        point: [90, 90],
    };
    let hit = id(core
        .control(
            0,
            Command::WindowHitTest {
                detached_feedback: false,
                presented_landings: false,
                layout_generation: None,
                attachment: 10,
                mapping_id: 1,
                window_id: 20,
                point: [90, 90],
            },
            now,
        )
        .unwrap());
    core.server(
        ServerEvent::WindowHitTest {
            request_id: hit,
            attachment: 10,
            mapping_id: 1,
            window_id: 20,
            point: [90, 90],
            hit: anyremote_session::WindowHit::Client,
            supports_root_drag: true,
            supports_ordered_release: false,
            supports_source_landing: false,
            presented_landings: false,
            layout_generation: None,
            preserves_drag_modifiers: false,
            caption_menu: false,
        },
        now,
    )
    .unwrap();
    let down = core.input.pointer(1, button(true)).unwrap();
    let down_id = core
        .send_bound_input(vec![0], down, Some(hit), None, now)
        .unwrap();

    let mut resized = header(2, 2);
    resized.size = [140, 170];
    let geometry = crate::test_support::geometry(&mut resized);
    geometry.window = [0, 0, 140, 170];
    geometry.client = geometry.window;
    geometry.layout_revision = 2;
    let mut source = window(true, 2);
    source.geometry = geometry.clone();
    crate::test_support::surfaces(&mut resized)[0].geometry = source.geometry.clone();
    core.server(
        ServerEvent::WindowChanged {
            root_translation: None,
            window: source,
        },
        now,
    )
    .unwrap();
    core.resume_input(Some(&resized), now).unwrap();
    core.server(
        ServerEvent::Mapping {
            attachment: 10,
            mapping_id: resized.mapping_id,
            size: resized.size,
            root_resize: Some(hit),
            root_drag: None,
            mapping: resized.mapping,
        },
        now,
    )
    .unwrap();
    // Input replies and geometry updates travel independently. A newer scene
    // arriving before the DOWN reply must not reset or replay the physical press.
    core.server(accepted(down_id, None, vec![left.into()]), now)
        .unwrap();
    assert!(core.input.synchronized() && core.input.owns_button(left));
    assert_eq!(core.input.epoch(), epoch);

    let point = [108, 112];
    let motion = core.input.pointer(2, Pointer::Move(point)).unwrap();
    let motion_id = core
        .send_bound_input(vec![0], motion, Some(hit), None, now)
        .unwrap();
    let up = core.input.pointer(2, button(false)).unwrap();
    core.send_input(vec![0], up, now).unwrap();
    // The last tagged motion can still be in flight when WM_LBUTTONUP arrives.
    core.server(accepted(motion_id, None, vec![left.into()]), now)
        .unwrap();
    assert!(!core.input.owns_button(left));
    assert!(core.input.pointer(2, button(false)).is_none());
    let sent: Vec<_> = core
        .take_effects()
        .into_iter()
        .filter_map(|e| {
            if let Effect::Input(input) = e {
                Some(input)
            } else {
                None
            }
        })
        .collect();
    let [down, motion, up] = sent.as_slice() else {
        panic!("unexpected input: {sent:?}");
    };
    assert_eq!(
        (down.observe_root_drag, down.observe_root_resize),
        (Some(hit), true)
    );
    assert_eq!(
        (motion.observe_root_drag, motion.observe_root_resize),
        (Some(hit), false)
    );
    assert_eq!(
        (up.observe_root_drag, up.observe_root_resize),
        (None, false)
    );
    assert!(matches!(
        up.command,
        InputCommand::Button {
            mapping_id: 2,
            button: anyremote_session::Button::Left,
            down: false,
            ..
        }
    ));
    for input in &sent {
        input.validate().unwrap()
    }
}

#[test]
fn rejected_release_is_terminal_and_never_retries_itself() {
    let mut core = active();
    core.release(Instant::now()).unwrap();
    let request = core
        .take_effects()
        .into_iter()
        .find_map(|e| {
            if let Effect::Input(r) = e {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: 10,
            sequence: None,
            outcome: InputOutcome::Rejected { error: error() },
            state: None,
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );
    assert_eq!(core.pending_count(), 0);
}

#[test]
fn rejection_without_cleanup_requests_one_release_but_pending_does_not() {
    for cleanup in [
        None,
        Some(CleanupResult::Pending { error: error() }),
        Some(CleanupResult::Complete),
    ] {
        let mut core = active();
        let (request, sequence, epoch) = reset(&mut core);
        core.server(
            ServerEvent::InputResult {
                request_id: request,
                attachment: 10,
                sequence: Some(sequence),
                outcome: InputOutcome::Rejected { error: error() },
                state: Some(state(epoch, false)),
                cleanup: cleanup.clone(),
            },
            Instant::now(),
        )
        .unwrap();
        let releases = core
            .take_effects()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Effect::Input(InputRequest {
                        command: InputCommand::Release,
                        ..
                    })
                )
            })
            .count();
        assert_eq!(releases, usize::from(cleanup.is_none()));
        assert!(!core.input.synchronized());
    }
}

#[derive(Clone, Copy)]
enum Motion {
    Hover,
    HoverWithKeyHeld,
    ButtonHeld,
    ObservedDrag,
}

fn reject_motion(
    motion: Motion,
    code: ErrorCode,
    snapshot: impl FnOnce(u64) -> Option<InputSnapshot>,
) -> (ClientCore, u64) {
    let now = Instant::now();
    let mut core = active();
    let (reset_id, sequence, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: reset_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    if matches!(motion, Motion::HoverWithKeyHeld) {
        // The hover races a key-up. The Host has acknowledged the DOWN, while
        // the sender's newest local intent already includes the UP.
        let down = anyremote_input::RawKey::from_win32_message(0x100, 65, (30 << 16) | 1).unwrap();
        core.input.observe(0, down, true).unwrap();
        core.flush_keys(now).unwrap();
        let request = core
            .take_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Input(r) => Some(r),
                _ => None,
            })
            .unwrap();
        let InputCommand::Keyboard { sequence, .. } = request.command else {
            panic!()
        };
        let mut held = state(epoch, true);
        held.keyboard.pressed.push(down.key.into());
        core.server(
            ServerEvent::InputResult {
                request_id: request.id,
                attachment: 10,
                sequence: Some(sequence),
                outcome: InputOutcome::Accepted,
                state: Some(held),
                cleanup: None,
            },
            now,
        )
        .unwrap();
        core.input
            .observe(
                0,
                anyremote_input::RawKey {
                    down: false,
                    ..down
                },
                true,
            )
            .unwrap();
    }
    if matches!(motion, Motion::ButtonHeld) {
        core.input
            .pointer(
                1,
                crate::input_state::Pointer::Button {
                    point: [20, 20],
                    button: anyremote_input::Button::Left,
                    down: true,
                },
            )
            .unwrap();
    }
    let command = InputCommand::PointerMove {
        epoch,
        mapping_id: 2,
        point: [44, 22],
    };
    let hit = matches!(motion, Motion::ObservedDrag).then(|| id(11));
    let request = core
        .send_bound_input(vec![81], command, hit, None, now)
        .unwrap();
    core.take_effects();
    core.server(
        ServerEvent::InputResult {
            request_id: request,
            attachment: 10,
            sequence: None,
            outcome: InputOutcome::Rejected {
                error: Failure { code, ..error() },
            },
            state: snapshot(epoch),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    (core, epoch)
}

#[test]
fn rejected_hover_on_an_old_frame_completes_without_releasing_idle_input() {
    for code in [ErrorCode::InputRejected, ErrorCode::StaleGeometry] {
        let (mut core, epoch) = reject_motion(Motion::Hover, code, |e| Some(state(e, true)));
        let effects = core.take_effects();
        assert!(!effects.iter().any(|e| matches!(e, Effect::Input(_))));
        assert!(effects.iter().any(|e| matches!(e, Effect::Log(v)
            if v["id"] == 81 && v["message"]["InputResult"]["outcome"]["Rejected"].is_object())));
        assert_eq!(core.pending_count(), 0);
        assert_eq!(core.input.epoch(), epoch);
        assert!(core.input.synchronized());
    }
}

#[test]
fn stale_hover_preserves_confirmed_keys_and_forwards_the_queued_key_up() {
    let (mut core, epoch) = reject_motion(
        Motion::HoverWithKeyHeld,
        ErrorCode::InputRejected,
        |epoch| {
            let mut held = state(epoch, true);
            held.keyboard.pressed.push(anyremote_session::KeyIdentity {
                virtual_key: 65,
                scan_code: 30,
                extended: false,
            });
            Some(held)
        },
    );
    assert_eq!(core.input.epoch(), epoch);
    let inputs: Vec<_> = core
        .take_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Input(r) => Some(r.command),
            _ => None,
        })
        .collect();
    assert!(
        matches!(inputs.as_slice(), [InputCommand::Keyboard { events, .. }]
        if matches!(events.as_slice(), [anyremote_session::KeyboardEvent::KeyEvent { down: false, .. }]))
    );
}

#[test]
fn rejected_motion_requires_cleanup_when_ownership_is_held_or_uncertain() {
    use anyremote_session::{Button, KeyIdentity};
    let idle = |epoch| Some(state(epoch, true));
    let rejected = ErrorCode::InputRejected;
    let key = KeyIdentity {
        virtual_key: 65,
        scan_code: 30,
        extended: false,
    };
    for (index, (mut core, _)) in [
        reject_motion(Motion::ButtonHeld, rejected, idle),
        reject_motion(Motion::ObservedDrag, rejected, idle),
        reject_motion(Motion::HoverWithKeyHeld, rejected, idle),
        reject_motion(Motion::Hover, rejected, |e| {
            let mut s = state(e, true);
            s.keyboard.pressed.push(key);
            Some(s)
        }),
        reject_motion(Motion::Hover, rejected, |e| {
            Some(InputSnapshot {
                buttons: vec![Button::Left],
                ..state(e, true)
            })
        }),
        reject_motion(Motion::Hover, rejected, |e| Some(state(e, false))),
        reject_motion(Motion::Hover, rejected, |e| Some(state(e + 1, true))),
        reject_motion(Motion::Hover, rejected, |_| None),
        reject_motion(Motion::Hover, ErrorCode::NotForeground, idle),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(!core.input.synchronized(), "case {index}");
        assert_eq!(
            core.take_effects()
                .iter()
                .filter(|e| matches!(
                    e,
                    Effect::Input(InputRequest {
                        command: InputCommand::Release,
                        ..
                    })
                ))
                .count(),
            1
        );
    }
}

#[test]
fn rejected_idle_wheel_preserves_keyboard_sync_while_held_button_wheel_releases() {
    let now = Instant::now();

    // Idle Wheel (no held mouse buttons) rejected on an old frame or stale geometry
    // must preserve keyboard synchronization and emit no Release.
    for code in [ErrorCode::InputRejected, ErrorCode::StaleGeometry] {
        let mut core = active();
        let (reset_id, sequence, epoch) = reset(&mut core);
        core.server(
            ServerEvent::InputResult {
                request_id: reset_id,
                attachment: 10,
                sequence: Some(sequence),
                outcome: InputOutcome::Accepted,
                state: Some(state(epoch, true)),
                cleanup: None,
            },
            now,
        )
        .unwrap();
        let wheel_wire = core
            .send_bound_input(
                vec![82],
                InputCommand::Wheel {
                    epoch,
                    mapping_id: 2,
                    point: [44, 22],
                    delta: -120,
                    horizontal: false,
                },
                None,
                None,
                now,
            )
            .unwrap();
        core.take_effects();
        core.server(
            ServerEvent::InputResult {
                request_id: wheel_wire,
                attachment: 10,
                sequence: None,
                outcome: InputOutcome::Rejected {
                    error: Failure { code, ..error() },
                },
                state: Some(state(epoch, true)),
                cleanup: None,
            },
            now,
        )
        .unwrap();
        let effects = core.take_effects();
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Input(_))),
            "idle wheel rejection ({code:?}) must not emit Release"
        );
        assert_eq!(core.pending_count(), 0);
        assert_eq!(core.input.epoch(), epoch);
        assert!(core.input.synchronized());
    }

    // Wheel while a mouse button is held owns pointer state, so rejection still releases.
    let mut core = active();
    let (reset_id, sequence, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: reset_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    core.input
        .pointer(
            1,
            crate::input_state::Pointer::Button {
                point: [20, 20],
                button: anyremote_input::Button::Left,
                down: true,
            },
        )
        .unwrap();
    let wheel_wire = core
        .send_bound_input(
            vec![83],
            InputCommand::Wheel {
                epoch,
                mapping_id: 2,
                point: [44, 22],
                delta: -120,
                horizontal: false,
            },
            None,
            None,
            now,
        )
        .unwrap();
    core.take_effects();
    core.server(
        ServerEvent::InputResult {
            request_id: wheel_wire,
            attachment: 10,
            sequence: None,
            outcome: InputOutcome::Rejected {
                error: Failure {
                    code: ErrorCode::StaleGeometry,
                    ..error()
                },
            },
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(!core.input.synchronized());
    assert_eq!(
        core.take_effects()
            .iter()
            .filter(|e| matches!(
                e,
                Effect::Input(InputRequest {
                    command: InputCommand::Release,
                    ..
                })
            ))
            .count(),
        1
    );
}

#[test]
fn activation_begin_click_resume_and_focus_desktop_do_not_request_keyframes() {
    let now = Instant::now();
    let has_keyframe_request = |effects: &[Effect]| {
        effects.iter().any(|e| {
            matches!(
                e,
                Effect::Control(ControlRequest {
                    command: Command::RequestKeyframe { .. },
                    ..
                })
            )
        })
    };

    // 1. Activate + ServerEvent::Activation emits zero RequestKeyframe commands.
    let mut core = active();
    core.activate(1, 1, now).unwrap();
    let activate_wire = id(core.wire);
    assert!(!has_keyframe_request(&core.take_effects()));
    core.server(
        ServerEvent::Activation {
            request_id: activate_wire,
            attachment: 10,
            outcome: anyremote_session::ActivationOutcome::Foreground,
            window: window(true, 7),
        },
        now,
    )
    .unwrap();
    assert!(!has_keyframe_request(&core.take_effects()));

    // 2. BeginClick + Accepted InputResult emits zero RequestKeyframe commands.
    let mut core = active();
    let frame_header = header(2, 1);
    core.begin_click(
        1,
        &frame_header,
        [20, 20],
        anyremote_input::Button::Left,
        now,
    )
    .unwrap();
    let effects = core.take_effects();
    assert!(!has_keyframe_request(&effects));
    let (press_wire, begin_seq) = effects
        .into_iter()
        .find_map(|e| match e {
            Effect::Input(InputRequest {
                id,
                command: InputCommand::BeginClick { sequence, .. },
                ..
            }) => Some((id, sequence)),
            _ => None,
        })
        .expect("begin_click emits InputCommand::BeginClick");
    core.server(
        ServerEvent::InputResult {
            request_id: press_wire,
            attachment: 10,
            sequence: Some(begin_seq),
            outcome: InputOutcome::Accepted,
            state: Some(state(core.input.epoch(), true)),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(!has_keyframe_request(&core.take_effects()));

    // 3. Automatic cleanup resume emits zero RequestKeyframe commands.
    let mut core = active();
    core.input.focus(true);
    let (_, _, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputState {
            resume_after_mapping: Some(4),
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Complete),
        },
        now,
    )
    .unwrap();
    core.take_effects();
    core.resume_input(Some(&header(5, 1)), now).unwrap();
    let effects = core.take_effects();
    assert!(!has_keyframe_request(&effects));
    assert!(effects.iter().any(|e| matches!(e, Effect::Input(_))));

    // 4. focus_desktop emits zero RequestKeyframe commands.
    let mut core = active();
    core.attachment = Some(Attachment {
        id: 10,
        connection_id: 1,
        target: ViewTarget::Desktop { display_id: 7 },
    });
    let mut desktop_header = header(3, 1);
    desktop_header.mapping = anyremote_session::media::ViewMapping::Desktop {
        display_id: 7,
        revision: 1,
        bounds: [0, 0, 120, 80],
        dpi: 96,
    };
    core.focus_desktop(1, &desktop_header, now).unwrap();
    let effects = core.take_effects();
    assert!(!has_keyframe_request(&effects));
    assert!(effects.iter().any(|e| matches!(e, Effect::Input(_))));
}

#[test]
fn old_input_reply_push_and_old_attachment_cannot_invalidate_new_epoch() {
    let mut core = active();
    let (old, sequence, epoch) = reset(&mut core);
    let (new, new_sequence, new_epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: old,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Rejected { error: error() },
            state: Some(state(epoch, false)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.server(
        ServerEvent::InputState {
            resume_after_mapping: None,
            attachment: 10,
            state: state(epoch, false),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.server(
        ServerEvent::InputState {
            resume_after_mapping: None,
            attachment: 9,
            state: state(new_epoch, false),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    assert_eq!(core.input.epoch(), new_epoch);
    assert!(!core.input.synchronized());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );
    core.server(
        ServerEvent::InputResult {
            request_id: new,
            attachment: 10,
            sequence: Some(new_sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(new_epoch, true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.input.synchronized());
}

#[test]
fn pending_detach_retires_view_without_attaching_latest_selection() {
    let mut core = active();
    core.select(1, Some(30), Instant::now()).unwrap();
    let wire = core.wire;
    core.select(2, Some(40), Instant::now()).unwrap();
    core.take_effects();
    core.server(
        ServerEvent::Detached {
            request_id: id(wire),
            attachment: 10,
            cleanup: CleanupResult::Pending { error: error() },
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.attachment.is_none());
    assert!(!core.switching.busy());
    assert!(!core.take_effects().iter().any(|e| matches!(
        e,
        Effect::Control(ControlRequest {
            command: Command::Attach { .. },
            ..
        })
    )));
}

#[test]
fn late_detached_for_old_attachment_does_not_cancel_new_selection() {
    let mut core = active();
    core.select(1, Some(40), Instant::now()).unwrap();
    let wire = core.wire;
    core.server(
        ServerEvent::Detached {
            request_id: id(wire + 100),
            attachment: 9,
            cleanup: CleanupResult::Complete,
        },
        Instant::now(),
    )
    .unwrap();
    assert_eq!(core.attachment.as_ref().unwrap().id, 10);
    assert_eq!(
        core.switching.desired().unwrap().target,
        Some(SelectionTarget::Window(40))
    );
}

#[test]
fn first_idr_before_attached_survives_clear_effect_before_presentation() {
    let mut core = ClientCore::new(None);
    core.desktop_ready_revision = Some(1);
    core.input_desktop = Some((1, anyremote_session::InputDesktopState::DefaultActive));
    core.connection = Connection::Connected;
    core.connection_id = Some(1);
    core.authority
        .observe(&super::session_tests::allowed(1, 1))
        .unwrap();
    core.select(1, Some(20), Instant::now()).unwrap();
    let wire = core.wire;
    // Apply effects from the selection before the network has sent first media.
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::SelectionResult(1, _))),
        "opening a mapping waits for the host attach reply"
    );
    let mut frames = FrameQueue::new();
    frames.push(VideoFrame {
        header: header(1, 1),
        h264: vec![],
        alpha: None,
    });
    core.server(
        ServerEvent::Attached {
            selected: true,
            request_id: id(wire),
            attachment: Attachment {
                id: 10,
                connection_id: 1,
                target: ViewTarget::Window {
                    app_id: 1,
                    window_id: 20,
                },
            },
            view: ViewInfo::Window(window(true, 1)),
        },
        Instant::now(),
    )
    .unwrap();
    let mut cleared = false;
    let effects = core.take_effects();
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::SelectionResult(1, Ok(()))))
    );
    for effect in effects {
        match effect {
            Effect::ClearVideo { queue } => {
                assert!(!queue);
                cleared = true;
                if queue {
                    frames.clear();
                }
            }
            Effect::SelectWindow(_) => assert!(
                cleared,
                "retire old display before synchronizing the selected row"
            ),
            _ => {}
        }
    }
    assert!(cleared);
    // The adapter presents only after it has drained these effects.
    assert_eq!(
        frames.pop().unwrap().frame.header.attachment,
        core.attachment.unwrap().id
    );
}

#[test]
fn activation_after_switch_and_disconnect_does_not_restore_input() {
    let mut core = active();
    core.activate(1, 1, Instant::now()).unwrap();
    let wire = core.wire;
    core.select(2, Some(30), Instant::now()).unwrap();
    core.take_effects();
    core.server(
        ServerEvent::Activation {
            request_id: id(wire),
            attachment: 10,
            outcome: anyremote_session::ActivationOutcome::Foreground,
            window: window(true, 7),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.input.arming());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );
    core.disconnect(3).unwrap();
    core.server(
        ServerEvent::Activation {
            request_id: id(wire),
            attachment: 10,
            outcome: anyremote_session::ActivationOutcome::Foreground,
            window: window(true, 7),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.input.arming());
}

#[test]
fn core_rejects_malformed_server_event_without_mutating_state() {
    let mut core = active();
    let epoch = core.input.epoch();
    assert!(
        core.server(
            ServerEvent::InputResult {
                request_id: id(1),
                attachment: 10,
                sequence: None,
                outcome: InputOutcome::Accepted,
                state: None,
                cleanup: None
            },
            Instant::now()
        )
        .is_err()
    );
    assert_eq!(core.input.epoch(), epoch);
}

#[test]
fn popup_discovery_and_closure_keep_the_attachment_and_other_independent_windows() {
    let mut core = active();
    let mut popup = window(true, 2);
    popup.window_id = 21;
    popup.role = anyremote_session::WindowRole::Owned;
    popup.parent_window_id = Some(20);
    core.windows[0].foreground = false;
    core.server(
        ServerEvent::WindowOpened {
            window: popup.clone(),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.foreground());
    assert_eq!(core.attachment.as_ref().unwrap().id, 10);
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Control(_)))
    );
    core.select(5, Some(21), Instant::now()).unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Control(_)))
    );
    core.server(ServerEvent::WindowClosed { window_id: 21 }, Instant::now())
        .unwrap();
    assert_eq!(core.attachment.as_ref().unwrap().id, 10);
    let mut independent = window(true, 2);
    independent.window_id = 22;
    core.server(
        ServerEvent::WindowOpened {
            window: independent,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(
        !core.foreground(),
        "same APP independent window is not this family"
    );
    core.server(ServerEvent::WindowClosed { window_id: 20 }, Instant::now())
        .unwrap();
    assert!(core.attachment.is_none());
    assert!(core.connected());
    assert_eq!(
        core.windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
        [22]
    );
}

#[test]
fn app_closure_only_retires_that_app_and_never_disconnects_transport() {
    let mut core = active();
    let mut other = window(true, 1);
    other.app_id = 2;
    other.window_id = 30;
    core.windows.push(other);
    core.server(ServerEvent::AppClosed { app_id: 2 }, Instant::now())
        .unwrap();
    assert_eq!(core.attachment.as_ref().unwrap().id, 10);
    core.server(ServerEvent::AppClosed { app_id: 1 }, Instant::now())
        .unwrap();
    assert!(core.attachment.is_none());
    assert!(core.windows.is_empty());
    assert!(core.connected());
}

#[test]
fn completed_membership_cleanup_resumes_once_and_waits_for_a_new_mapping() {
    let mut core = active();
    core.input.focus(true);
    let (request, sequence, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: request,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.take_effects();
    core.server(
        ServerEvent::InputState {
            resume_after_mapping: Some(4),
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Complete),
        },
        Instant::now(),
    )
    .unwrap();
    // Pictures published before cleanup can arrive afterward on media streams.
    for mapping in 1..=4 {
        core.resume_input(Some(&header(mapping, 1)), Instant::now())
            .unwrap();
    }
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );
    assert!(!core.input.synchronized());
    core.resume_input(Some(&header(5, 1)), Instant::now())
        .unwrap();
    let effects = core.take_effects();
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Input(_)))
            .count(),
        1
    );
    assert!(core.input.arming());
    core.resume_input(Some(&header(5, 1)), Instant::now())
        .unwrap();
    core.server(
        ServerEvent::InputState {
            resume_after_mapping: Some(4),
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Complete),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );
    let request = effects
        .into_iter()
        .find_map(|effect| {
            if let Effect::Input(request) = effect {
                Some(request)
            } else {
                None
            }
        })
        .unwrap();
    let InputCommand::Keyboard { sequence, .. } = request.command else {
        panic!()
    };
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(core.input.epoch(), true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.input
        .poll(Some(&header(5, 1)), true, &core.windows, Instant::now())
        .unwrap();
    assert!(core.input.arming());
    core.input
        .poll(Some(&header(6, 1)), true, &core.windows, Instant::now())
        .unwrap();
    assert!(!core.input.arming());
}

#[test]
fn cleanup_resume_is_cancelled_by_focus_loss_and_never_used_for_pending_cleanup() {
    for pending in [false, true] {
        let mut core = active();
        core.input.focus(true);
        let (_, _, epoch) = reset(&mut core);
        core.server(
            ServerEvent::InputState {
                resume_after_mapping: if pending { None } else { Some(4) },
                attachment: 10,
                state: state(epoch, false),
                cleanup: Some(if pending {
                    CleanupResult::Pending { error: error() }
                } else {
                    CleanupResult::Complete
                }),
            },
            Instant::now(),
        )
        .unwrap();
        core.input.focus(false);
        core.take_effects();
        core.resume_input(Some(&header(5, 1)), Instant::now())
            .unwrap();
        assert!(
            !core
                .take_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Input(_)))
        );
    }
}

#[test]
fn cleanup_before_control_catalog_update_does_not_wait_for_the_closed_modal() {
    let mut core = active();
    core.input.focus(true);
    let (request, sequence, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: request,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.windows[0].foreground = false;
    let mut popup = window(true, 10);
    popup.window_id = 21;
    popup.role = anyremote_session::WindowRole::Owned;
    popup.parent_window_id = Some(20);
    core.windows.push(popup);
    core.take_effects();
    core.server(
        ServerEvent::InputState {
            resume_after_mapping: Some(4),
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Complete),
        },
        Instant::now(),
    )
    .unwrap();
    core.resume_input(Some(&header(5, 1)), Instant::now())
        .unwrap();
    let request = core
        .take_effects()
        .into_iter()
        .find_map(|effect| {
            if let Effect::Input(request) = effect {
                Some(request)
            } else {
                None
            }
        })
        .unwrap();
    let InputCommand::Keyboard { sequence, .. } = request.command else {
        panic!()
    };
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(core.input.epoch(), true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    // The independent video stream already shows the root-only scene while the
    // catalog still names the now-closed modal as foreground.
    core.input
        .poll(Some(&header(6, 2)), true, &core.windows, Instant::now())
        .unwrap();
    assert!(!core.input.arming());
}

#[test]
fn repeated_cleanup_tightens_floor_and_old_ack_cannot_resume_the_sender() {
    let mut core = active();
    core.input.focus(true);
    let (old_request, old_sequence, epoch) = reset(&mut core);
    let cleanup = |mapping| ServerEvent::InputState {
        attachment: 10,
        state: state(epoch, false),
        cleanup: Some(CleanupResult::Complete),
        resume_after_mapping: Some(mapping),
    };
    core.server(cleanup(4), Instant::now()).unwrap();
    core.server(cleanup(8), Instant::now()).unwrap();
    core.server(cleanup(5), Instant::now()).unwrap();
    core.server(
        ServerEvent::InputResult {
            request_id: old_request,
            attachment: 10,
            sequence: Some(old_sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(epoch, true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.take_effects();
    core.resume_input(Some(&header(8, 1)), Instant::now())
        .unwrap();
    assert!(!core.input.synchronized());
    assert!(core.take_effects().is_empty());
    let mut background = header(9, 1);
    crate::test_support::surfaces(&mut background)[0].foreground = false;
    core.resume_input(Some(&background), Instant::now())
        .unwrap();
    assert!(core.take_effects().is_empty());
    core.resume_input(Some(&header(9, 1)), Instant::now())
        .unwrap();
    let requests = core
        .take_effects()
        .into_iter()
        .filter(|effect| matches!(effect, Effect::Input(_)))
        .count();
    assert_eq!(requests, 1);
    core.resume_input(Some(&header(10, 1)), Instant::now())
        .unwrap();
    assert!(core.take_effects().is_empty());
}

#[test]
fn cleanup_without_barrier_and_expired_or_cancelled_barriers_never_reset() {
    for cancellation in 0..5 {
        let mut core = active();
        core.input.focus(true);
        let (_, _, epoch) = reset(&mut core);
        let now = Instant::now();
        core.server(
            ServerEvent::InputState {
                attachment: 10,
                state: state(epoch, false),
                cleanup: Some(CleanupResult::Complete),
                resume_after_mapping: if cancellation == 0 { None } else { Some(0) },
            },
            now,
        )
        .unwrap();
        match cancellation {
            1 => core.input.focus(false),
            2 => core.disconnect(0).unwrap(),
            3 => {
                core.select(1, Some(40), now).unwrap();
            }
            _ => {}
        }
        core.take_effects();
        core.resume_input(
            Some(&header(1, 1)),
            if cancellation == 4 {
                now + Duration::from_secs(6)
            } else {
                now
            },
        )
        .unwrap();
        assert!(
            !core
                .take_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Input(_)))
        );
    }
}

#[test]
fn cleanup_pending_push_withdraws_a_previous_automatic_resume() {
    let mut core = active();
    core.input.focus(true);
    let (_, _, epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputState {
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Complete),
            resume_after_mapping: Some(4),
        },
        Instant::now(),
    )
    .unwrap();
    core.server(
        ServerEvent::InputState {
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Pending { error: error() }),
            resume_after_mapping: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.take_effects();
    core.resume_input(Some(&header(5, 1)), Instant::now())
        .unwrap();
    assert!(core.take_effects().is_empty());
}

#[test]
fn pending_cleanup_followed_by_complete_resumes_focused_viewer_input() {
    let mut core = active();
    core.input.focus(true);
    let (_, _, epoch) = reset(&mut core);
    let now = Instant::now();
    // Asynchronous text-service cleanup initially reports Pending without a mapping floor.
    core.server(
        ServerEvent::InputState {
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Pending { error: error() }),
            resume_after_mapping: None,
        },
        now,
    )
    .unwrap();
    core.take_effects();
    core.resume_input(Some(&header(5, 1)), now).unwrap();
    assert!(core.take_effects().is_empty());

    // Once terminal cleanup completes for that same epoch, automatic resume arms and fires.
    core.server(
        ServerEvent::InputState {
            attachment: 10,
            state: state(epoch, false),
            cleanup: Some(CleanupResult::Complete),
            resume_after_mapping: Some(5),
        },
        now,
    )
    .unwrap();
    core.resume_input(Some(&header(5, 1)), now).unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );
    core.resume_input(Some(&header(6, 1)), now).unwrap();
    let requests = core
        .take_effects()
        .into_iter()
        .filter(|effect| matches!(effect, Effect::Input(_)))
        .count();
    assert_eq!(requests, 1);
}

#[test]
fn unfocused_hover_sends_without_focus_and_absorbs_transient_rejections() {
    let mut core = active();
    let now = Instant::now();
    // Without the host capability, unfocused hover is suppressed cleanly.
    assert!(!core.hover_pointer);
    assert!(core.send_hover(10, 1, [40, 20], now).unwrap().is_none());

    // Advertise capability and ensure unfocused selected + parked attachments work.
    core.hover_pointer = true;
    core.retained.insert(
        20,
        Attachment {
            id: 20,
            connection_id: 2,
            target: ViewTarget::Window {
                app_id: 2,
                window_id: 200,
            },
        },
    );
    core.take_effects();

    let wire = core
        .send_hover(20, 3, [55, 66], now)
        .unwrap()
        .expect("parked hover sent");
    let effects = core.take_effects();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Input(InputRequest {
            id,
            attachment: 20,
            command: InputCommand::Hover {
                mapping_id: 3,
                point: [55, 66],
            },
            ..
        }) if *id == wire
    )));

    // Transient rejection for unfocused hover never emits errors or mutates input state.
    core.server(
        ServerEvent::InputResult {
            request_id: wire,
            attachment: 20,
            sequence: None,
            outcome: InputOutcome::Rejected { error: error() },
            state: None,
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(core.take_effects().is_empty());
    assert!(!core.input.focused());

    // Unfocused wheel also routes to parked attachments without stealing focus.
    let wheel_wire = core
        .send_hover_wheel(20, 3, [55, 66], -120, false, now)
        .unwrap()
        .expect("parked hover wheel sent");
    let wheel_effects = core.take_effects();
    assert!(wheel_effects.iter().any(|effect| matches!(
        effect,
        Effect::Input(InputRequest {
            id,
            attachment: 20,
            command: InputCommand::HoverWheel {
                mapping_id: 3,
                point: [55, 66],
                delta: -120,
                horizontal: false,
            },
            ..
        }) if *id == wheel_wire
    )));
    core.server(
        ServerEvent::InputResult {
            request_id: wheel_wire,
            attachment: 20,
            sequence: None,
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot::default()),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(core.take_effects().is_empty());
    assert!(!core.input.focused());
}

#[test]
fn video_config_negotiates_hevc_and_arv2_and_downgrades_cleanly_to_h264() {
    use anyremote_session::media::VideoCodec;

    let now = Instant::now();
    let mut core = ClientCore::new(None);
    core.local_hevc_decoder = true;
    core.connect(1).unwrap();
    core.on_connected();
    core.server(
        ServerEvent::Welcome {
            version: anyremote_session::PROTOCOL_VERSION,
            session_id: 1,
            connection_id: 1,
            window_close: true,
            window_mode_control: true,
            desktop_text: false,
            mapped_pointer_gestures: false,
            mapped_window_layout: true,
            workspace_displays: false,
            workspace_launch: false,
            exclusive_session: false,
            tray_icons: false,
            hover_pointer: false,
            cursor_shape: false,
            clipboard_exchange: false,
            clipboard_sync: false,
            notifications: false,
            media_controls: false,
            window_occlusion: false,
            video_config: true,
            tray_audio: false,
            pointer_input: false,
            client_telemetry: false,
            client_identity: false,
            video_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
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
    let effects = core.take_effects();
    let config_req = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Control(ControlRequest {
                id,
                command:
                    Command::ConfigureVideo {
                        codec,
                        persistent_stream,
                    },
            }) => Some((*id, *codec, *persistent_stream)),
            _ => None,
        })
        .expect("ConfigureVideo sent on Welcome");
    assert_eq!((config_req.1, config_req.2), (VideoCodec::Hevc, true));

    core.server(
        ServerEvent::VideoConfigured {
            request_id: config_req.0,
            codec: VideoCodec::Hevc,
            persistent_stream: true,
        },
        now,
    )
    .unwrap();
    assert_eq!(core.active_video_codec, VideoCodec::Hevc);
    assert!(core.persistent_video_stream);

    // Runtime HEVC decoder failure downgrades to H.264 while preserving ARV2.
    core.downgrade_video_to_h264(now).unwrap();
    assert!(!core.local_hevc_decoder);
    assert_eq!(core.active_video_codec, VideoCodec::H264);
    let downgrade_effects = core.take_effects();
    assert!(downgrade_effects.iter().any(|effect| matches!(
        effect,
        Effect::Control(ControlRequest {
            command: Command::ConfigureVideo {
                codec: VideoCodec::H264,
                persistent_stream: true,
            },
            ..
        })
    )));
}

#[test]
fn welcome_with_client_identity_reports_hostname() {
    let now = Instant::now();
    let mut core = ClientCore::new(None);
    core.set_client_device_name(Some("WSH-SURFACE".into()));
    core.connect(1).unwrap();
    core.on_connected();
    core.server(
        ServerEvent::Welcome {
            version: anyremote_session::PROTOCOL_VERSION,
            session_id: 1,
            connection_id: 1,
            window_close: true,
            window_mode_control: true,
            desktop_text: false,
            mapped_pointer_gestures: false,
            mapped_window_layout: true,
            workspace_displays: false,
            workspace_launch: false,
            exclusive_session: false,
            tray_icons: false,
            hover_pointer: false,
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
            client_identity: true,
            video_codecs: Vec::new(),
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
    let effects = core.take_effects();
    let identify_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Control(ControlRequest {
                id,
                command: Command::IdentifyClient { name },
            }) if name == "WSH-SURFACE" => Some(*id),
            _ => None,
        })
        .expect("IdentifyClient sent on Welcome when client_identity is advertised");

    core.server(
        ServerEvent::ClientIdentified {
            request_id: identify_id,
        },
        now,
    )
    .unwrap();
}
