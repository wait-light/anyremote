use super::*;
use crate::test_support::header;

fn submit_pointer_effects(input: &mut InputState, effects: &[PointerEffect]) {
    for effect in effects {
        if let PointerEffect::Send(planned) = effect {
            input.commit_pointer(planned.pointer());
        }
    }
}

#[test]
fn selection_hit_waits_for_activation_and_a_currently_presented_input_revision() {
    use crate::test_support::{surfaces, window};
    let now = Instant::now();
    let mut input = InputState::default();
    input.focus(true);
    input.activate(1, 10, 8, now);
    let windows = [window(true, 12)];
    let parked = header(8, 10);
    let fresh = header(9, 12);
    assert!(!input.selection_hit_ready(&parked, &windows));
    assert!(!input.selection_hit_ready(&fresh, &windows));
    input
        .activation(1, ActivationOutcome::Foreground, 20, 12)
        .unwrap();
    acknowledge_reset(&mut input);
    assert!(!input.selection_hit_ready(&parked, &windows));
    assert!(input.selection_hit_ready(&fresh, &windows));
    input.poll(Some(&fresh), true, &windows, now).unwrap();
    assert!(input.selection_hit_ready(&fresh, &windows));
    assert!(!input.selection_hit_ready(&parked, &windows));

    let mut background = header(10, 15);
    surfaces(&mut background)[0].foreground = false;
    let windows = [window(false, 15)];
    input.activate(2, 10, 9, now);
    input
        .activation(2, ActivationOutcome::NotForeground, 20, 15)
        .unwrap();
    assert!(!input.selection_hit_ready(&fresh, &windows));
    assert!(input.selection_hit_ready(&background, &windows));
}

#[test]
fn modal_activation_waits_for_that_surface_revision_not_the_root_revision() {
    let mut input = InputState::default();
    input.focus(true);
    input.invalidate().unwrap();
    input.activate(1, 10, 1, Instant::now());
    input
        .activation(1, ActivationOutcome::Foreground, 21, 7)
        .unwrap();
    acknowledge_reset(&mut input);
    let mut frame = header(2, 100);
    crate::test_support::surfaces(&mut frame)[0].foreground = false;
    let mut popup = crate::test_support::surfaces(&mut frame)[0].clone();
    popup.window_id = 21;
    popup.geometry.input_revision = 6;
    popup.foreground = true;
    crate::test_support::surfaces(&mut frame).insert(0, popup);
    input.poll(Some(&frame), true, &[], Instant::now()).unwrap();
    assert!(input.arming());
    crate::test_support::surfaces(&mut frame)[0]
        .geometry
        .input_revision = 7;
    input.poll(Some(&frame), true, &[], Instant::now()).unwrap();
    assert!(!input.arming());
}

#[test]
fn popup_open_close_disable_or_canvas_move_cancels_old_gesture() {
    for mutation in 0..4 {
        let mut input = begin_activation();
        input
            .activation(1, ActivationOutcome::NotForeground, 20, 2)
            .unwrap();
        let mut frame = header(2, 2);
        match mutation {
            0 => {
                let mut popup = crate::test_support::surfaces(&mut frame)[0].clone();
                popup.window_id = 21;
                crate::test_support::surfaces(&mut frame).insert(0, popup);
            }
            1 => crate::test_support::surfaces(&mut frame).clear(),
            2 => crate::test_support::surfaces(&mut frame)[0].enabled = false,
            _ => {
                crate::test_support::surfaces(&mut frame)[0]
                    .geometry
                    .capture_origin[0] += 1
            }
        }
        assert!(matches!(
            &input
                .poll(Some(&frame), false, &[], Instant::now())
                .unwrap()[..],
            [PointerEffect::Release("gesture_scene_changed")]
        ));
    }
}

fn down() -> Pointer {
    Pointer::Button {
        point: [30, 30],
        button: Button::Left,
        down: true,
    }
}
fn up() -> Pointer {
    Pointer::Button {
        point: [-100, -100],
        button: Button::Left,
        down: false,
    }
}
fn state(epoch: u64, synchronized: bool) -> KeyboardState {
    KeyboardState {
        epoch,
        synchronized,
        pressed: vec![],
    }
}
fn begin_activation() -> InputState {
    let mut input = InputState::default();
    input.focus(true);
    input.invalidate().unwrap();
    input.activate(1, 10, 1, Instant::now());
    input.queue_pointer(&header(1, 1), down()).unwrap();
    input
}
fn acknowledge_reset(input: &mut InputState) {
    let (_, InputCommand::Keyboard { sequence, .. }) = input.prepare().unwrap().unwrap() else {
        panic!()
    };
    assert!(
        !input
            .snapshot(Some(sequence), &state(input.epoch(), true))
            .unwrap()
    );
}

#[test]
fn forwarded_input_is_distinct_from_local_arbitration() {
    let mut input = InputState::default();
    input.focus(true);
    assert!(!input.has_forwarded_input());

    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 1);
    acknowledge_reset(&mut input);
    assert!(!input.has_forwarded_input());

    let key = RawKey {
        key: anyremote_input::KeyIdentity {
            virtual_key: 0x41,
            scan_code: 0x1e,
            extended: false,
        },
        down: true,
        repeat: false,
        repeat_count: 1,
        system: false,
    };
    assert!(input.observe(7, key, true).unwrap());
    assert!(!input.has_forwarded_input());
    input.prepare().unwrap().unwrap();
    assert!(!input.has_forwarded_input());
    input.commit_keyboard(true);
    assert!(input.has_forwarded_input());
    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 2);
    acknowledge_reset(&mut input);
    assert!(!input.has_forwarded_input());

    input.queue_pointer(&header(1, 1), down()).unwrap();
    assert!(!input.has_forwarded_input());

    assert!(matches!(
        input.pointer(1, down()),
        Some(InputCommand::Button { down: true, .. })
    ));
    assert!(input.has_forwarded_input());
}

#[test]
fn failed_keyboard_submission_keeps_unsent_keys_out_of_remote_ownership() {
    let mut input = InputState::default();
    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 1);
    acknowledge_reset(&mut input);
    let key = RawKey::from_win32_message(0x100, 0x41, 0x1e0001).unwrap();
    assert!(input.observe(7, key, true).unwrap());
    input.prepare().unwrap().unwrap();

    assert!(input.abort_prepared_keyboard().unwrap().is_empty());
    assert!(!input.has_forwarded_input());
    assert!(!input.has_unsent_keys());
    assert!(!input.synchronized());
    assert!(!input.arming());
}

#[test]
fn remote_key_ownership_survives_reset_until_an_applied_empty_state() {
    let mut input = InputState::default();
    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 1);
    acknowledge_reset(&mut input);
    let key = RawKey::from_win32_message(0x100, 0x41, 0x1e0001).unwrap();
    assert!(input.observe(7, key, true).unwrap());
    input.prepare().unwrap().unwrap();
    input.commit_keyboard(true);

    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 2);
    let (_, InputCommand::Keyboard { sequence, .. }) = input.prepare().unwrap().unwrap() else {
        panic!()
    };
    assert!(input.has_forwarded_input());
    assert!(
        !input
            .snapshot(Some(sequence), &state(input.epoch(), true))
            .unwrap()
    );
    assert!(!input.has_forwarded_input());
}

#[test]
fn completed_cleanup_forgets_committed_buttons_and_keys() {
    let mut input = InputState::default();
    input.commit_pointer(down());
    input.commit_keyboard(true);
    assert!(input.has_forwarded_input());

    input.confirm_release();
    assert!(!input.has_forwarded_input());
    assert!(!input.owns_button(Button::Left));
}

#[test]
fn foreground_handshake_preserves_same_batch_first_click_and_up() {
    let mut input = begin_activation();
    input.queue_pointer(&header(1, 1), up()).unwrap();
    assert!(
        input
            .activation(1, ActivationOutcome::Foreground, 20, 3)
            .unwrap()
    );
    acknowledge_reset(&mut input);
    assert!(
        input
            .poll(
                Some(&header(2, 2)),
                true,
                &[crate::test_support::window(true, 2)],
                Instant::now()
            )
            .unwrap()
            .is_empty()
    );
    let effects = input
        .poll(
            Some(&header(3, 3)),
            true,
            &[crate::test_support::window(true, 3)],
            Instant::now(),
        )
        .unwrap();
    assert!(matches!(
        &effects[..],
        [
            PointerEffect::Send(down),
            PointerEffect::Send(up)
        ] if matches!(
            (down.command(), up.command()),
            (
                InputCommand::Button { down: true, .. },
                InputCommand::Button { down: false, .. }
            )
        )
    ));
    submit_pointer_effects(&mut input, &effects);
    assert!(!input.arming());
    assert!(!input.owns_button(Button::Left));
}

#[test]
fn activation_after_focus_loss_or_switch_cannot_reopen_input() {
    for focus in [true, false] {
        let mut input = begin_activation();
        input.focus(focus);
        input.invalidate().unwrap();
        let epoch = input.epoch();
        assert!(
            !input
                .activation(1, ActivationOutcome::Foreground, 20, 3)
                .unwrap()
        );
        assert_eq!(input.epoch(), epoch);
        assert!(!input.arming());
        assert!(!input.synchronized());
    }
}

#[test]
fn denied_activation_uses_its_own_geometry_without_window_push() {
    let mut input = begin_activation();
    assert!(
        input
            .activation(1, ActivationOutcome::NotForeground, 20, 7)
            .unwrap()
    );
    assert!(
        input
            .poll(
                Some(&header(2, 6)),
                false,
                &[crate::test_support::window(false, 1)],
                Instant::now()
            )
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        &input
            .poll(
                Some(&header(3, 7)),
                false,
                &[crate::test_support::window(false, 1)],
                Instant::now()
            )
            .unwrap()[..],
        [PointerEffect::BeginClick {
            button: Button::Left,
            ..
        }]
    ));
}

#[test]
fn denied_focus_waits_for_a_real_click_even_after_a_new_frame_arrives() {
    let now = Instant::now();
    let mut input = InputState::default();
    input.focus(true);
    input.invalidate().unwrap();
    input.activate(1, 10, 1, now);
    input
        .activation(1, ActivationOutcome::NotForeground, 20, 2)
        .unwrap();
    let mut frame = header(2, 2);
    crate::test_support::surfaces(&mut frame)[0].foreground = false;
    let windows = [crate::test_support::window(false, 2)];
    input
        .queue_pointer(&frame, Pointer::Move([30, 30]))
        .unwrap();
    assert!(
        input
            .poll(Some(&frame), false, &windows, now)
            .unwrap()
            .is_empty()
    );
    input.queue_pointer(&frame, down()).unwrap();
    input.queue_pointer(&frame, up()).unwrap();
    assert!(matches!(
        &input.poll(Some(&frame), false, &windows, now).unwrap()[..],
        [PointerEffect::BeginClick {
            point: [30, 30],
            button: Button::Left
        }]
    ));
    let (sequence, _) = input.begin_click(&frame, 20, Button::Left, now).unwrap();
    input
        .snapshot(Some(sequence), &state(input.epoch(), true))
        .unwrap();
    assert!(matches!(
        &input.poll(Some(&frame), false, &windows, now).unwrap()[..],
        [PointerEffect::Send(up)] if matches!(
            up.command(),
            InputCommand::Button {
                down: false,
                button: anyremote_session::Button::Left,
                ..
            }
        )
    ));
    assert!(
        input
            .poll(Some(&frame), false, &windows, now)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn accepted_begin_click_up_does_not_wait_for_another_frame_or_foreground() {
    let mut input = begin_activation();
    input
        .activation(1, ActivationOutcome::NotForeground, 20, 2)
        .unwrap();
    input.queue_pointer(&header(1, 1), up()).unwrap();
    let frame = header(2, 2);
    assert!(matches!(
        &input
            .poll(
                Some(&frame),
                false,
                &[crate::test_support::window(false, 2)],
                Instant::now()
            )
            .unwrap()[..],
        [PointerEffect::BeginClick { .. }]
    ));
    let (sequence, _) = input
        .begin_click(&frame, 20, Button::Left, Instant::now())
        .unwrap();
    assert!(
        input
            .poll(
                Some(&frame),
                false,
                &[crate::test_support::window(false, 2)],
                Instant::now()
            )
            .unwrap()
            .is_empty()
    );
    assert!(
        !input
            .snapshot(Some(sequence), &state(input.epoch(), true))
            .unwrap()
    );
    let effects = input
        .poll(
            Some(&frame),
            false,
            &[crate::test_support::window(false, 2)],
            Instant::now(),
        )
        .unwrap();
    assert!(matches!(
        &effects[..],
        [PointerEffect::Send(up)] if matches!(
            up.command(),
            InputCommand::Button {
                down: false,
                point: [-100, -100],
                ..
            }
        )
    ));
    submit_pointer_effects(&mut input, &effects);
    assert!(!input.owns_button(Button::Left));
}

#[test]
fn typing_immediately_after_an_activation_click_waits_for_its_foreground_frame() {
    let now = Instant::now();
    let mut input = InputState::default();
    input.focus(true);
    let frame = header(2, 2);
    let key = RawKey::from_win32_message(0x100, 0x36, 0x00070001).unwrap();
    let key_up = RawKey::from_win32_message(0x101, 0x36, 0xc0070001).unwrap();
    let (sequence, _) = input.begin_click(&frame, 20, Button::Left, now).unwrap();
    assert!(!input.queue_key_after_click(&frame, key).unwrap());
    input.queue_pointer(&frame, up()).unwrap();
    assert!(input.queue_key_after_click(&frame, key).unwrap());
    let mut foreign = frame.clone();
    foreign.attachment += 1;
    assert!(!input.queue_key_after_click(&foreign, key_up).unwrap());
    input
        .snapshot(Some(sequence), &state(input.epoch(), true))
        .unwrap();
    let effects = input
        .poll(
            Some(&frame),
            false,
            &[crate::test_support::window(false, 2)],
            now,
        )
        .unwrap();
    assert!(matches!(
        effects.as_slice(),
        [PointerEffect::Send(up)] if matches!(
            up.command(),
            InputCommand::Button { down: false, .. }
        )
    ));
    submit_pointer_effects(&mut input, &effects);
    assert!(input.queue_key_after_click(&frame, key_up).unwrap());
    let shown = header(3, 2);
    assert!(
        input
            .poll(
                Some(&shown),
                false,
                &[crate::test_support::window(false, 2)],
                now
            )
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        input.poll(Some(&shown), true, &[crate::test_support::window(true, 2)], now).unwrap().as_slice(),
        [PointerEffect::Key(d), PointerEffect::Key(u)] if *d == key && *u == key_up
    ));
}

#[test]
fn acknowledged_click_keeps_its_keyboard_barrier_after_an_early_up() {
    let now = Instant::now();
    let mut input = InputState::default();
    input.focus(true);
    let frame = header(2, 2);
    let (sequence, _) = input.begin_click(&frame, 20, Button::Left, now).unwrap();
    input.queue_pointer(&frame, up()).unwrap();
    input
        .snapshot(Some(sequence), &state(input.epoch(), true))
        .unwrap();
    let next = header(3, 2);
    let background = crate::test_support::window(false, 2);
    let result = input.poll(Some(&next), false, &[background], now).unwrap();
    assert!(matches!(
        result.as_slice(),
        [PointerEffect::Send(up)] if matches!(
            up.command(),
            InputCommand::Button { down: false, .. }
        )
    ));
    submit_pointer_effects(&mut input, &result);
    assert!(input.click_in_progress());
    let key = RawKey::from_win32_message(0x100, 0x36, 0x00070001).unwrap();
    assert!(input.queue_key_after_click(&next, key).unwrap());
    assert!(
        matches!(input.poll(Some(&next), true, &[crate::test_support::window(true, 2)], now).unwrap().as_slice(), [PointerEffect::Key(k)] if *k == key)
    );
    assert!(!input.click_in_progress());
}

#[test]
fn early_drag_up_releases_instead_of_replaying_unsendable_motion() {
    let mut input = InputState::default();
    input.focus(true);
    let frame = header(1, 1);
    let (sequence, _) = input
        .begin_click(&frame, 20, Button::Left, Instant::now())
        .unwrap();
    input
        .queue_pointer(&frame, Pointer::Move([50, 50]))
        .unwrap();
    input.queue_pointer(&frame, up()).unwrap();
    input
        .snapshot(Some(sequence), &state(input.epoch(), true))
        .unwrap();
    assert!(matches!(
        &input
            .poll(
                Some(&frame),
                false,
                &[crate::test_support::window(false, 1)],
                Instant::now()
            )
            .unwrap()[..],
        [PointerEffect::Release("gesture_cancelled")]
    ));
}

#[test]
fn old_epoch_snapshot_and_push_cannot_ack_new_reset() {
    let mut input = InputState::default();
    let (reset, _) = input.invalidate().unwrap();
    let old = input.epoch();
    input.queue_reset(reset, 1);
    let (_, InputCommand::Keyboard { sequence, .. }) = input.prepare().unwrap().unwrap() else {
        panic!()
    };
    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 2);
    let (_, InputCommand::Keyboard { sequence: new, .. }) = input.prepare().unwrap().unwrap()
    else {
        panic!()
    };
    assert!(!input.snapshot(Some(sequence), &state(old, false)).unwrap());
    assert!(!input.snapshot(None, &state(input.epoch(), true)).unwrap());
    assert!(!input.synchronized());
    input
        .snapshot(Some(new), &state(input.epoch(), true))
        .unwrap();
    assert!(input.synchronized());
}

#[test]
fn gesture_is_bounded_motion_coalesces_and_deadline_releases() {
    let mut input = begin_activation();
    for n in 0..100 {
        input
            .queue_pointer(&header(1, 1), Pointer::Move([n, n]))
            .unwrap();
    }
    assert_eq!(input.gesture.len(), 2);
    for _ in 2..GESTURE_LIMIT {
        input.queue_pointer(&header(1, 1), down()).unwrap();
    }
    assert!(input.queue_pointer(&header(1, 1), up()).is_err());
    assert!(matches!(
        &input
            .poll(
                None,
                false,
                &[crate::test_support::window(false, 1)],
                Instant::now() + Duration::from_secs(6)
            )
            .unwrap()[..],
        [PointerEffect::Release("activation_timeout")]
    ));
}

#[test]
fn layout_change_cancels_initial_activation_click() {
    let mut input = begin_activation();
    input
        .activation(1, ActivationOutcome::NotForeground, 20, 2)
        .unwrap();
    let mut frame = header(2, 2);
    crate::test_support::geometry(&mut frame).layout_revision = 2;
    assert!(matches!(
        &input
            .poll(
                Some(&frame),
                false,
                &[crate::test_support::window(false, 2)],
                Instant::now()
            )
            .unwrap()[..],
        [PointerEffect::Release("gesture_scene_changed")]
    ));
}

#[test]
fn explicit_begin_click_discards_old_queued_keys_and_gesture() {
    let mut input = InputState::default();
    let (reset, _) = input.invalidate().unwrap();
    input.queue_reset(reset, 1);
    acknowledge_reset(&mut input);
    input
        .observe(
            7,
            RawKey::from_win32_message(0x100, 0x41, 0x1e0001).unwrap(),
            true,
        )
        .unwrap();
    input.prepare().unwrap().unwrap();
    input
        .observe(
            8,
            RawKey::from_win32_message(0x100, 0x42, 0x300001).unwrap(),
            true,
        )
        .unwrap();
    let (sequence, cancelled) = input
        .begin_click(&header(1, 1), 20, Button::Left, Instant::now())
        .unwrap();
    assert_eq!(cancelled, vec![8]);
    input
        .snapshot(Some(sequence), &state(input.epoch(), true))
        .unwrap();
    assert!(input.prepare().unwrap().is_none());
    assert!(input.synchronized());
}

#[test]
fn no_activate_floating_overlay_flushes_move_and_up_without_foreground() {
    let now = Instant::now();
    let mut input = InputState::default();
    input.focus(true);
    let mut overlay = crate::test_support::window(false, 2);
    overlay.floating_overlay = true;
    overlay.no_activate = true;

    let frame1 = header(1, 2);
    input.activate(1, 10, 1, now);
    input
        .activation(1, ActivationOutcome::NotForeground, 20, 2)
        .unwrap();
    input
        .queue_pointer(
            &frame1,
            Pointer::Button {
                point: [12, 12],
                button: Button::Left,
                down: true,
            },
        )
        .unwrap();
    input
        .queue_pointer(&frame1, Pointer::Move([13, 12]))
        .unwrap();
    input
        .queue_pointer(
            &frame1,
            Pointer::Button {
                point: [13, 12],
                button: Button::Left,
                down: false,
            },
        )
        .unwrap();

    let frame2 = header(2, 2);
    let effects = input
        .poll(Some(&frame2), false, std::slice::from_ref(&overlay), now)
        .unwrap();
    assert!(matches!(
        &effects[..],
        [PointerEffect::BeginClick {
            point: [12, 12],
            button: Button::Left
        }]
    ));

    let (seq, _) = input.begin_click(&frame2, 20, Button::Left, now).unwrap();
    input
        .snapshot(Some(seq), &state(input.epoch(), true))
        .unwrap();

    let frame3 = header(3, 2);
    let effects = input
        .poll(Some(&frame3), false, std::slice::from_ref(&overlay), now)
        .unwrap();
    assert_eq!(effects.len(), 2);
    assert!(
        matches!(effects[0], PointerEffect::Send(ref p) if matches!(p.pointer(), Pointer::Move([13, 12])))
    );
    assert!(matches!(
        effects[1],
        PointerEffect::Send(ref p)
            if matches!(
                p.pointer(),
                Pointer::Button {
                    point: [13, 12],
                    button: Button::Left,
                    down: false
                }
            )
    ));
    assert!(
        !input.arming(),
        "no_activate overlay must return to Ready after UP"
    );
}
