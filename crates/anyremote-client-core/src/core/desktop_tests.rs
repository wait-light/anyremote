use super::*;
use anyremote_session::{
    InputSnapshot, KeyboardState,
    media::{VideoHeader, ViewMapping},
};

fn display() -> DisplayInfo {
    DisplayInfo {
        display_id: 20,
        name: "Display fixture".into(),
        revision: 3,
        bounds: [-100, -50, 0, 50],
        dpi: 144,
        primary: true,
    }
}

fn desktop() -> ClientCore {
    let mut core = super::tests::active();
    core.attachment.as_mut().unwrap().target = ViewTarget::Desktop { display_id: 20 };
    core.displays.push(display());
    core.windows[0].foreground = false;
    core.input.focus(true);
    core
}

fn picture(mapping: u64) -> VideoHeader {
    let mut frame = crate::test_support::header(mapping, 1);
    frame.mapping = ViewMapping::Desktop {
        display_id: 20,
        revision: 3,
        bounds: [-100, -50, 0, 50],
        dpi: 144,
    };
    frame
}

fn controls(core: &mut ClientCore) -> Vec<ControlRequest> {
    core.take_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Control(request) => Some(request),
            _ => None,
        })
        .collect()
}

fn reset(core: &mut ClientCore, now: Instant) -> InputRequest {
    core.focus_desktop(55, &picture(4), now).unwrap();
    let mut input = None;
    for effect in core.take_effects() {
        match effect {
            Effect::Input(request) => input = Some(request),
            Effect::Control(request) => assert!(matches!(
                request.command,
                Command::RequestKeyframe { attachment: 10 }
            )),
            _ => {}
        }
    }
    input.unwrap()
}

fn acknowledged(core: &mut ClientCore, request: &InputRequest, now: Instant) {
    let InputCommand::Keyboard { sequence, events } = &request.command else {
        panic!("expected reset")
    };
    let [anyremote_session::KeyboardEvent::KeyboardReset { epoch }] = events.as_slice() else {
        panic!("expected reset only")
    };
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: request.attachment,
            sequence: Some(*sequence),
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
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
}

#[test]
fn desktop_focus_needs_matching_pixels_reset_ack_and_newer_presented_mapping() {
    let now = Instant::now();
    let mut core = desktop();
    assert!(core.reset_input(1, now).is_err());
    assert!(
        core.focus_desktop(1, &crate::test_support::header(4, 1), now)
            .is_err()
    );
    let mut wrong = picture(4);
    wrong.attachment += 1;
    assert!(core.focus_desktop(1, &wrong, now).is_err());
    let request = reset(&mut core, now);
    assert!(core.input.arming());
    assert!(!core.input.synchronized());
    core.input
        .poll(Some(&picture(5)), true, &core.windows, now)
        .unwrap();
    assert!(
        core.input.arming(),
        "a new picture cannot acknowledge a reset"
    );
    acknowledged(&mut core, &request, now);
    core.input
        .poll(Some(&picture(4)), true, &core.windows, now)
        .unwrap();
    assert!(core.input.arming(), "pre-reset pixels cannot open input");
    core.input
        .poll(Some(&picture(5)), true, &core.windows, now)
        .unwrap();
    assert!(!core.input.arming());
    assert!(core.input.synchronized());
    assert!(
        core.foreground(),
        "desktop scope does not depend on APP catalog foreground"
    );
}

#[test]
fn window_to_desktop_waits_for_text_and_lease_cleanup_in_both_orders() {
    for text_first in [false, true] {
        let now = Instant::now();
        let mut core = super::tests::active();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Held { attachment: 10 },
            },
            now,
        )
        .unwrap();
        core.select_desktop(77, 20, now).unwrap();
        let detach = controls(&mut core).pop().unwrap();
        assert!(matches!(detach.command, Command::Detach { attachment: 10 }));
        core.server(
            ServerEvent::Detached {
                request_id: detach.id,
                attachment: 10,
                cleanup: CleanupResult::Pending {
                    error: anyremote_session::Failure {
                        code: anyremote_session::ErrorCode::TextCleanupInProgress,
                        message: "composition cancellation".into(),
                    },
                },
            },
            now,
        )
        .unwrap();
        assert!(controls(&mut core).is_empty());
        let text = ServerEvent::TextState {
            attachment: 10,
            generation: 2,
            cleanup: CleanupResult::Complete,
        };
        let lease = ServerEvent::Lease {
            lease: LeaseState::Available,
        };
        let events = if text_first {
            [text, lease]
        } else {
            [lease, text]
        };
        core.server(events[0].clone(), now).unwrap();
        assert!(controls(&mut core).is_empty());
        core.server(events[1].clone(), now).unwrap();
        let attach = controls(&mut core).pop().unwrap();
        assert!(matches!(
            attach.command,
            Command::AttachDesktop { display_id: 20 }
        ));
        core.server(
            ServerEvent::Attached {
                selected: true,
                request_id: attach.id,
                attachment: Attachment {
                    id: 11,
                    connection_id: 1,
                    target: ViewTarget::Desktop { display_id: 20 },
                },
                view: ViewInfo::Desktop(display()),
            },
            now,
        )
        .unwrap();
        assert!(core.is_desktop());
        assert!(core.connected());
        assert_eq!(
            core.windows[0].window_id, 20,
            "same numbered window remains independently cataloged"
        );
        core.select(78, Some(20), now).unwrap();
        assert!(
            controls(&mut core)
                .iter()
                .any(|request| matches!(request.command, Command::Detach { attachment: 11 }))
        );
    }
}

#[test]
fn display_lifetime_retirement_does_not_reattach_a_replacement_or_accept_old_ack() {
    let now = Instant::now();
    let mut core = desktop();
    core.remembered = Some(SelectionTarget::Desktop(20));
    let request = reset(&mut core, now);
    let mut replacement = display();
    replacement.display_id = 21;
    core.server(
        ServerEvent::DisplaysChanged {
            displays: vec![replacement],
        },
        now,
    )
    .unwrap();
    assert!(core.attachment.is_none());
    assert!(core.remembered.is_none());
    acknowledged(&mut core, &request, now);
    assert!(!core.input.synchronized());
    assert!(
        !controls(&mut core)
            .iter()
            .any(|request| matches!(request.command, Command::AttachDesktop { .. }))
    );
}

#[test]
fn changed_desktop_geometry_releases_input_and_cannot_replay_pending_gesture() {
    let now = Instant::now();
    let mut core = desktop();
    let request = reset(&mut core, now);
    acknowledged(&mut core, &request, now);
    core.input
        .poll(Some(&picture(5)), true, &core.windows, now)
        .unwrap();
    core.take_effects();
    let mut changed = picture(6);
    let ViewMapping::Desktop { revision, .. } = &mut changed.mapping else {
        unreachable!()
    };
    *revision += 1;
    core.resume_input(Some(&changed), now).unwrap();
    assert!(!core.input.synchronized());
    assert!(core.take_effects().iter().any(|effect| matches!(
        effect,
        Effect::Input(InputRequest {
            command: InputCommand::Release,
            ..
        })
    )));
    core.resume_input(Some(&changed), now).unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );
}

#[test]
fn desktop_pointer_scope_includes_nonclient_pixels_but_not_outside_image() {
    let header = picture(1);
    assert!(crate::input_gate::in_view(
        [0, 0],
        header.size,
        &header.mapping
    ));
    assert!(crate::input_gate::in_view(
        [99, 99],
        header.size,
        &header.mapping
    ));
    assert!(!crate::input_gate::in_view(
        [100, 0],
        header.size,
        &header.mapping
    ));
    assert!(!crate::input_gate::in_view(
        [-1, 0],
        header.size,
        &header.mapping
    ));
    assert_eq!(header.mapping.origin(), [-100, -50]);
}

#[test]
fn reselecting_current_desktop_reports_full_view_without_a_wire_request() {
    let mut core = desktop();
    core.select_desktop(70, 20, Instant::now()).unwrap();
    let effects = core.take_effects();
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Control(_)))
    );
    let reply = effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Log(value) if value["event"] == "reply" => Some(value),
            _ => None,
        })
        .unwrap();
    assert_eq!(reply["id"], 70);
    assert_eq!(reply["unchanged"], true);
    assert_eq!(
        reply["message"]["Attached"]["view"],
        serde_json::to_value(ViewInfo::Desktop(display())).unwrap()
    );
}
