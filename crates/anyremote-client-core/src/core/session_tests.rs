use super::*;
use anyremote_session::{
    ActivationOutcome, AppState, ErrorCode, Failure, InputSnapshot, KeyboardState,
    WindowsSessionState,
};

pub(super) fn allowed(generation: u64, revision: u64) -> WindowsSessionInfo {
    WindowsSessionInfo {
        windows_session_id: 1,
        session_identity: "ab".repeat(32),
        generation,
        revision,
        state: WindowsSessionState::RemoteAllowed,
        reason: None,
        cleanup: CleanupResult::Complete,
    }
}

fn changed(core: &mut ClientCore, status: WindowsSessionInfo) {
    core.server(
        ServerEvent::WindowsSessionChanged { status },
        Instant::now(),
    )
    .unwrap();
}

#[test]
fn ordinary_desktop_resume_requires_the_original_grant_retirement_and_ready_revision() {
    use crate::desktop_resume::DesktopResume;
    use anyremote_session::{InputDesktopState, RetirementReason};
    for change_grant in [false, true] {
        let mut core = tests::active();
        let original = core.attachment.clone().unwrap();
        core.retained.insert(original.id, original.clone());
        let mut resume = DesktopResume::default();
        let mut deliver = |core: &mut ClientCore, event: ServerEvent| {
            resume.observe(core, &event, |_| None);
            core.server(event, Instant::now()).unwrap();
            resume.advance(core, false).unwrap();
            core.take_effects()
        };
        let has_attach = |effects: &[Effect]| {
            effects.iter().any(|e| matches!(e, Effect::Control(request) if matches!(request.command, Command::Attach {..})))
        };
        let suspended = ServerEvent::InputDesktopChanged {
            revision: 2,
            state: InputDesktopState::WinlogonDesktop,
        };
        assert!(!has_attach(&deliver(&mut core, suspended)));
        let retired = ServerEvent::AttachmentRetired {
            attachment: original.id,
            reason: RetirementReason::Failure(Failure {
                code: ErrorCode::SessionUnavailable,
                message: "input desktop changed".into(),
            }),
            cleanup: CleanupResult::Complete,
            retained_press: None,
        };
        assert!(!has_attach(&deliver(&mut core, retired)));
        if change_grant {
            assert!(!has_attach(&deliver(
                &mut core,
                ServerEvent::WindowsSessionChanged {
                    status: allowed(2, 2)
                }
            )));
        }
        assert!(!has_attach(&deliver(
            &mut core,
            ServerEvent::InputDesktopChanged {
                revision: 3,
                state: InputDesktopState::DefaultActive
            }
        )));
        assert!(!has_attach(&deliver(
            &mut core,
            ServerEvent::InputDesktopReady { revision: 2 }
        )));
        let effects = deliver(&mut core, ServerEvent::InputDesktopReady { revision: 3 });
        assert_eq!(has_attach(&effects), !change_grant);
        assert!(!effects.iter().any(|e| matches!(e, Effect::Input(_))));
    }
}

#[test]
fn interrupted_reopen_waits_for_a_fresh_barrier_and_rechecks_the_original_source() {
    use crate::desktop_resume::{DesktopResume, WindowPosition};
    use anyremote_session::{InputDesktopState, RetirementReason};
    for source_closed in [false, true] {
        let mut core = tests::active();
        let original = core.attachment.clone().unwrap();
        core.retained.insert(original.id, original.clone());
        let frame = anyremote_session::WindowFrame {
            system_caption: false,
            can_resize: true,
            can_minimize: true,
            can_maximize: false,
        };
        let mut resume = DesktopResume::default();
        let mut deliver = |core: &mut ClientCore, event: ServerEvent| {
            resume.observe(core, &event, |_| {
                Some(WindowPosition {
                    frame: Some(frame),
                    bounds: [-700, 37, -60, 400],
                    maximized: true,
                    minimized: false,
                })
            });
            core.server(event, Instant::now()).unwrap();
            resume.advance(core, false).unwrap();
            let effects = core.take_effects();
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::Input(_)))
            );
            effects.into_iter().find_map(|effect| match effect {
                Effect::Control(req) if matches!(req.command, Command::Attach { .. }) => {
                    Some(req.id)
                }
                _ => None,
            })
        };
        let desktop = |revision, state| ServerEvent::InputDesktopChanged { revision, state };
        assert!(deliver(&mut core, desktop(2, InputDesktopState::OtherDesktop)).is_none());
        assert!(deliver(&mut core, desktop(3, InputDesktopState::DefaultActive)).is_none());
        assert!(deliver(&mut core, ServerEvent::InputDesktopReady { revision: 3 }).is_none());
        let old_request = deliver(
            &mut core,
            ServerEvent::AttachmentRetired {
                attachment: original.id,
                reason: RetirementReason::Failure(Failure {
                    code: ErrorCode::SessionUnavailable,
                    message: "input desktop changed".into(),
                }),
                cleanup: CleanupResult::Complete,
                retained_press: None,
            },
        )
        .expect("the source can now reopen");
        assert!(deliver(&mut core, desktop(4, InputDesktopState::OtherDesktop)).is_none());
        assert!(
            deliver(
                &mut core,
                ServerEvent::Error {
                    request_id: old_request,
                    attachment: None,
                    error: Failure {
                        code: ErrorCode::SessionUnavailable,
                        message: "unavailable".into()
                    }
                }
            )
            .is_none()
        );
        if source_closed {
            assert!(deliver(&mut core, ServerEvent::WindowClosed { window_id: 20 }).is_none());
        }
        assert!(deliver(&mut core, desktop(5, InputDesktopState::DefaultActive)).is_none());
        assert_eq!(
            deliver(&mut core, ServerEvent::InputDesktopReady { revision: 5 }).is_some(),
            !source_closed
        );
        assert_eq!(resume.is_reopening(original.target), !source_closed);
        let placement = resume.placement(original.target);
        assert_eq!(placement.is_some(), !source_closed);
        if let Some(position) = placement {
            assert_eq!(position.bounds, [-700, 37, -60, 400]);
            assert_eq!(position.frame, Some(frame));
            assert!(position.maximized && !position.minimized);
        }
    }
}

#[test]
fn four_window_resume_waits_for_the_selected_viewport_without_losing_parked_sources() {
    use crate::desktop_resume::DesktopResume;
    use anyremote_session::{InputDesktopState, RetirementReason, ViewInfo};

    let now = Instant::now();
    let mut core = tests::active();
    let mut resume = DesktopResume::default();
    let mut previous = Vec::new();
    for index in 0..4 {
        let mut window = crate::test_support::window(true, 1);
        window.window_id = 20 + index;
        core.update_window(&window);
        let attachment = Attachment {
            id: 10 + index,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: window.app_id,
                window_id: window.window_id,
            },
        };
        core.retained.insert(attachment.id, attachment.clone());
        previous.push(attachment);
    }
    core.attachment = previous.last().cloned();
    let mut deliver = |core: &mut ClientCore, event: ServerEvent| {
        resume.observe(core, &event, |_| None);
        core.server(event, now).unwrap();
    };
    deliver(
        &mut core,
        ServerEvent::InputDesktopChanged {
            revision: 2,
            state: InputDesktopState::OtherDesktop,
        },
    );
    for attachment in previous {
        deliver(
            &mut core,
            ServerEvent::AttachmentRetired {
                attachment: attachment.id,
                reason: RetirementReason::Failure(Failure {
                    code: ErrorCode::SessionUnavailable,
                    message: "input desktop changed".into(),
                }),
                cleanup: CleanupResult::Complete,
                retained_press: None,
            },
        );
    }
    deliver(
        &mut core,
        ServerEvent::InputDesktopChanged {
            revision: 3,
            state: InputDesktopState::DefaultActive,
        },
    );
    deliver(&mut core, ServerEvent::InputDesktopReady { revision: 3 });
    core.take_effects();

    for (index, expected) in [23, 20, 21, 22].into_iter().enumerate() {
        if index == 1 {
            // First the HWND has only queued its viewport event, then its
            // request is on the wire. Neither step may consume a saved view.
            for _ in 0..2 {
                resume.advance(&mut core, true).unwrap();
                assert!(core.take_effects().is_empty());
            }
        }
        resume.advance(&mut core, false).unwrap();
        let request = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(r)
                    if r.command
                        == (Command::Attach {
                            window_id: expected,
                        }) =>
                {
                    Some(r.id)
                }
                _ => None,
            })
            .expect("the next original source should open exactly once");
        let window = core
            .windows
            .iter()
            .find(|w| w.window_id == expected)
            .unwrap()
            .clone();
        let attachment = Attachment {
            id: 100 + index as u64,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: window.app_id,
                window_id: expected,
            },
        };
        core.server(
            ServerEvent::Attached {
                request_id: request,
                attachment,
                view: ViewInfo::Window(window),
                selected: index == 0,
            },
            now,
        )
        .unwrap();
        core.take_effects();
    }
    resume.advance(&mut core, false).unwrap();
    assert!(core.take_effects().is_empty());
    assert_eq!(core.retained.len(), 4);
    assert_eq!(core.attachment.as_ref().unwrap().id, 100);
}

#[test]
fn takeover_blocks_late_activation_and_reset_ack_and_clears_pending_gesture() {
    let mut core = tests::active();
    let now = Instant::now();
    core.activate(9, 1, now).unwrap();
    let activation = RequestId::new(core.wire).unwrap();
    core.take_effects();
    let mut local = allowed(1, 2);
    local.state = WindowsSessionState::Returning;
    changed(&mut core, local);
    core.server(
        ServerEvent::Activation {
            request_id: activation,
            attachment: 10,
            outcome: ActivationOutcome::Foreground,
            window: crate::test_support::window(true, 3),
        },
        now,
    )
    .unwrap();
    assert!(!core.input.arming());
    assert!(core.reset_input(10, now).is_err());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );

    changed(&mut core, allowed(2, 3));
    assert!(core.remote_allowed());
    assert!(!core.input.synchronized());
    let (request_id, sequence, epoch) = tests::reset(&mut core);
    let mut local = allowed(2, 4);
    local.state = WindowsSessionState::LocalOnly;
    changed(&mut core, local);
    core.server(
        ServerEvent::InputResult {
            request_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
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
    assert!(!core.input.synchronized());
    assert!(core.resume_after_cleanup.is_none());
}

#[test]
fn authority_is_confirmed_on_reconnect_and_old_generation_never_reclaims() {
    let mut core = tests::active();
    let mut local = allowed(1, 2);
    local.state = WindowsSessionState::LocalOnly;
    changed(&mut core, local.clone());
    changed(&mut core, allowed(1, 1));
    changed(&mut core, allowed(1, 3));
    assert_eq!(core.windows_session(), Some(&local));
    assert!(!core.remote_allowed());
    core.on_disconnected("test").unwrap();
    core.connection = Connection::Connected;
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(2, 4));
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopChanged {
            revision: 1,
            state: anyremote_session::InputDesktopState::DefaultActive,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopReady { revision: 2 },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopReady { revision: 1 },
        Instant::now(),
    )
    .unwrap();
    assert!(core.remote_allowed());
    assert!(!core.input.synchronized());
    assert!(!core.input.arming());

    core.on_disconnected("test").unwrap();
    core.connection = Connection::Connected;
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(2, 4));
    core.server(
        ServerEvent::InputDesktopChanged {
            revision: 1,
            state: anyremote_session::InputDesktopState::DefaultActive,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopReady { revision: 1 },
        Instant::now(),
    )
    .unwrap();
    assert!(core.remote_allowed());
}

#[test]
fn pending_return_immediately_blocks_input_and_old_status_cannot_reenable_it() {
    let mut core = tests::active();
    core.return_local(7, 1, Instant::now()).unwrap();
    let request_id = RequestId::new(core.wire).unwrap();
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(1, 1));
    assert!(!core.remote_allowed());
    assert!(core.activate(8, 1, Instant::now()).is_err());
    let mut status = allowed(1, 2);
    status.state = WindowsSessionState::Returning;
    core.server(
        ServerEvent::LocalReturnRequested { request_id, status },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    assert!(!core.input.arming());
}

#[test]
fn last_window_closed_does_not_remove_the_running_app() {
    let mut core = tests::active();
    let app = AppInfo {
        app_id: 1,
        launcher_id: Some("fixture".into()),
        label: "Fixture".into(),
        process_id: Some(123),
        state: AppState::Running,
    };
    core.server(ServerEvent::AppChanged { app: app.clone() }, Instant::now())
        .unwrap();
    core.server(ServerEvent::AppClosed { app_id: 1 }, Instant::now())
        .unwrap();
    assert_eq!(core.apps, [app]);
    assert!(core.windows.is_empty());
    core.server(
        ServerEvent::AppExited {
            app_id: 1,
            exit_code: Some(0),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.apps.is_empty());
}

#[test]
fn unknown_session_cannot_launch_attach_or_send_input() {
    let mut core = ClientCore::new(None);
    core.connection = Connection::Connected;
    let now = Instant::now();
    assert!(
        core.control(
            1,
            Command::LaunchApp {
                workspace: None,
                launcher_id: "fixture".into()
            },
            now
        )
        .is_err()
    );
    assert!(core.select(2, Some(20), now).is_err());
    assert!(core.reset_input(3, now).is_err());
    core.control(4, Command::ListApps, now).unwrap();
    core.control(5, Command::WindowsSessionStatus, now).unwrap();
    assert_eq!(core.pending_count(), 2);
}

#[test]
fn uac_winlogon_round_trip_restores_reindexed_windows_and_auto_maps_new_elevated_root() {
    use crate::{
        desktop_resume::{DesktopResume, WindowPosition},
        related_windows::RelatedWindows,
    };
    use anyremote_session::{DisplayInfo, InputDesktopState, RetirementReason, ViewInfo};

    let now = Instant::now();
    let mut core = tests::active();
    core.exclusive_session = true;
    core.displays.push(DisplayInfo {
        display_id: 1,
        revision: 1,
        name: "DISPLAY1".into(),
        primary: true,
        dpi: 96,
        bounds: [0, 0, 1920, 1080],
    });

    // Window 20 (mapped parked, app_id 1), Window 72 (mapped selected, app_id 2),
    // and Window 40 (pre-existing unmapped background window, app_id 3).
    let mut win20 = core.windows[0].clone();
    win20.window_id = 20;
    win20.app_id = 1;
    let mut win72 = win20.clone();
    win72.window_id = 72;
    win72.app_id = 2;
    let mut win40 = win20.clone();
    win40.window_id = 40;
    win40.app_id = 3;
    win40.foreground = false;
    core.windows = vec![win20.clone(), win72.clone(), win40.clone()];

    let att20 = Attachment {
        id: 10,
        connection_id: 1,
        target: ViewTarget::Window {
            app_id: 1,
            window_id: 20,
        },
    };
    let att72 = Attachment {
        id: 11,
        connection_id: 1,
        target: ViewTarget::Window {
            app_id: 2,
            window_id: 72,
        },
    };
    core.retained.insert(att20.id, att20.clone());
    core.retained.insert(att72.id, att72.clone());
    core.attachment = Some(att72.clone());

    let mut resume = DesktopResume::default();
    let mut related = RelatedWindows::default();
    related.attached(&core, &win20);
    related.attached(&core, &win72);

    let deliver = |core: &mut ClientCore,
                   resume: &mut DesktopResume,
                   related: &mut RelatedWindows,
                   event: ServerEvent| {
        let is_ready = matches!(event, ServerEvent::InputDesktopReady { .. });
        related.observe_with_resume(core, &event, resume.has_pending(), now);
        resume.observe(core, &event, |id| {
            Some(WindowPosition {
                bounds: [id as i32 * 10, 20, 800, 600],
                frame: None,
                maximized: false,
                minimized: false,
            })
        });
        core.server(event, now).unwrap();
        if is_ready {
            related.on_desktop_ready(core, resume.has_pending(), now);
        }
    };

    // Enter WinlogonDesktop (UAC): retire both attachments and close ordinary desktop catalog.
    deliver(
        &mut core,
        &mut resume,
        &mut related,
        ServerEvent::InputDesktopChanged {
            revision: 2,
            state: InputDesktopState::WinlogonDesktop,
        },
    );
    for id in [10, 11] {
        deliver(
            &mut core,
            &mut resume,
            &mut related,
            ServerEvent::AttachmentRetired {
                attachment: id,
                reason: RetirementReason::Failure(Failure {
                    code: ErrorCode::SessionUnavailable,
                    message: "input desktop changed".into(),
                }),
                cleanup: CleanupResult::Complete,
                retained_press: None,
            },
        );
    }
    for wid in [20, 72, 40] {
        deliver(
            &mut core,
            &mut resume,
            &mut related,
            ServerEvent::WindowClosed { window_id: wid },
        );
    }
    assert!(core.windows.is_empty());

    // Return to DefaultActive: host publishes surviving roots with freshly minted app_ids
    // plus newly elevated Administrator cmd (window_id 99) BEFORE InputDesktopReady.
    deliver(
        &mut core,
        &mut resume,
        &mut related,
        ServerEvent::InputDesktopChanged {
            revision: 3,
            state: InputDesktopState::DefaultActive,
        },
    );
    let mut reindexed20 = win20;
    reindexed20.app_id = 101;
    let mut reindexed72 = win72;
    reindexed72.app_id = 102;
    let mut reindexed40 = win40;
    reindexed40.app_id = 103;
    let mut elevated99 = reindexed72.clone();
    elevated99.window_id = 99;
    elevated99.app_id = 104;
    elevated99.foreground = true;

    for w in [
        reindexed20.clone(),
        reindexed72.clone(),
        reindexed40,
        elevated99.clone(),
    ] {
        deliver(
            &mut core,
            &mut resume,
            &mut related,
            ServerEvent::WindowOpened { window: w },
        );
    }
    deliver(
        &mut core,
        &mut resume,
        &mut related,
        ServerEvent::InputDesktopReady { revision: 3 },
    );
    core.take_effects();

    // Step 1: DesktopResume restores selected window 72 (despite app_id 2 -> 102) and keeps placement.
    resume.advance(&mut core, false).unwrap();
    let new_target72 = ViewTarget::Window {
        app_id: 102,
        window_id: 72,
    };
    assert!(resume.is_reopening(new_target72));
    assert_eq!(resume.placement(new_target72).unwrap().bounds[0], 110);
    let req72 = core.wire;
    deliver(
        &mut core,
        &mut resume,
        &mut related,
        ServerEvent::Attached {
            request_id: RequestId::new(req72).unwrap(),
            attachment: Attachment {
                id: 21,
                connection_id: 1,
                target: new_target72,
            },
            view: ViewInfo::Window(reindexed72.clone()),
            selected: true,
        },
    );
    related.attached_with_resume(&core, &reindexed72, resume.is_reopening(new_target72));
    core.take_effects();

    // Explicit focus/select on restored window 72 must not abort restoring parked window 20.
    resume.apply_view_action(crate::core::ViewAction::Select(21), &core);
    assert!(resume.has_pending());

    // Step 2: DesktopResume restores parked window 20 (despite app_id 1 -> 101).
    resume.advance(&mut core, false).unwrap();
    let new_target20 = ViewTarget::Window {
        app_id: 101,
        window_id: 20,
    };
    assert!(resume.is_reopening(new_target20));
    assert_eq!(resume.placement(new_target20).unwrap().bounds[0], 100);
    let req20 = core.wire;
    deliver(
        &mut core,
        &mut resume,
        &mut related,
        ServerEvent::Attached {
            request_id: RequestId::new(req20).unwrap(),
            attachment: Attachment {
                id: 22,
                connection_id: 1,
                target: new_target20,
            },
            view: ViewInfo::Window(reindexed20.clone()),
            selected: false,
        },
    );
    related.attached_with_resume(&core, &reindexed20, resume.is_reopening(new_target20));
    core.take_effects();

    resume.advance(&mut core, false).unwrap();
    assert!(!resume.has_pending());

    // Step 3: RelatedWindows now auto-attaches ONLY newly elevated window 99 (leaving pre-existing 40 unmapped).
    related.advance(&mut core, now).unwrap();
    assert!(related.is_opening(Some(99)));
    assert!(related.take_opening_foreground(Some(99)));
    assert!(!related.take_opening_foreground(Some(99)));
    assert!(core.take_effects().iter().any(
        |e| matches!(e, Effect::Control(r) if r.command == Command::Attach { window_id: 99 })
    ));
    let req99 = core.wire;
    deliver(
        &mut core,
        &mut resume,
        &mut related,
        ServerEvent::Attached {
            request_id: RequestId::new(req99).unwrap(),
            attachment: Attachment {
                id: 23,
                connection_id: 1,
                target: ViewTarget::Window {
                    app_id: 104,
                    window_id: 99,
                },
            },
            view: ViewInfo::Window(elevated99),
            selected: false,
        },
    );
    core.take_effects();
    related.advance(&mut core, now).unwrap();
    assert!(
        !core.view_transition(),
        "pre-existing unmapped window 40 stays unmapped"
    );
}

#[test]
fn attachment_retired_with_retained_press_preserves_gesture_lease_until_up_completes() {
    use anyremote_session::{
        Button, InputCommand, InputOutcome, InputSnapshot, KeyboardState, LeaseState,
        MappedPointerPoint, PointerGestureSample, RetirementReason,
    };

    let now = Instant::now();
    let mut core = tests::active();
    core.mapped_pointer_gestures = true;
    let origin = core.attachment.clone().expect("active origin");
    core.retained.insert(origin.id, origin.clone());

    // Establish a synchronized input epoch and an accepted LMB press.
    core.reset_input(0, now).unwrap();
    let reset_wire = core.wire;
    let epoch = core.input.epoch();
    core.take_effects();
    core.server(
        ServerEvent::InputResult {
            request_id: RequestId::new(reset_wire).unwrap(),
            attachment: origin.id,
            sequence: Some(1),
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
    let press_id = RequestId::new(100).unwrap();
    let down_cmd = core
        .input
        .pointer_command(
            1,
            crate::input_state::Pointer::Button {
                point: [10, 10],
                button: anyremote_input::Button::Left,
                down: true,
            },
        )
        .expect("down planned");
    core.send_planned_pointer(vec![0], down_cmd, now).unwrap();
    let down_wire = core.wire;
    core.take_effects();
    core.server(
        ServerEvent::InputResult {
            request_id: RequestId::new(down_wire).unwrap(),
            attachment: origin.id,
            sequence: None,
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
                    synchronized: true,
                    pressed: Vec::new(),
                },
                buttons: vec![Button::Left],
            }),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(core.input.owns_button(anyremote_input::Button::Left));

    // Host retires the merged origin attachment while retaining the active press.
    core.server(
        ServerEvent::AttachmentRetired {
            attachment: origin.id,
            reason: RetirementReason::SourceClosed,
            cleanup: CleanupResult::Complete,
            retained_press: Some(press_id),
        },
        now,
    )
    .unwrap();
    assert!(core.attachment.is_none());
    assert!(!core.retained.contains_key(&origin.id));
    assert_eq!(core.active_input_attachment(), Some(origin.id));
    let retained = core
        .retained_gesture()
        .expect("retained gesture lease installed");
    assert_eq!(retained.attachment, origin.id);
    assert_eq!(retained.press, press_id);
    assert_eq!(retained.epoch, epoch);
    assert!(core.input.synchronized());
    assert!(core.input.owns_button(anyremote_input::Button::Left));
    core.take_effects();

    // PointerMove and Left UP continue routing onto origin.id under the same epoch.
    let sample = PointerGestureSample {
        press: press_id,
        over: Some(MappedPointerPoint {
            attachment: 99,
            mapping_id: 5,
            point: [40, 12],
        }),
    };
    let move_id = core
        .continue_pointer(1, crate::input_state::Pointer::Move([25, 12]), sample, now)
        .unwrap();
    let up_id = core
        .continue_pointer(
            1,
            crate::input_state::Pointer::Button {
                point: [25, 12],
                button: anyremote_input::Button::Left,
                down: false,
            },
            sample,
            now,
        )
        .unwrap();
    let effects = core.take_effects();
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::Input(req)
            if req.id == move_id
                && req.attachment == origin.id
                && matches!(req.command, InputCommand::PointerMove { epoch: e_id, .. } if e_id == epoch)
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::Input(req)
            if req.id == up_id
                && req.attachment == origin.id
                && matches!(req.command, InputCommand::Button { button: Button::Left, down: false, .. })
    )));

    // Completing UP clears the retained gesture lease and releases the epoch.
    core.server(
        ServerEvent::InputResult {
            request_id: up_id,
            attachment: origin.id,
            sequence: None,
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
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Available,
        },
        now,
    )
    .unwrap();
    assert!(core.retained_gesture().is_none());
    assert!(core.active_input_attachment().is_none());
}

#[test]
fn production_source_route_retained_gesture_works_without_mapped_pointer_gestures() {
    use anyremote_session::{
        Attachment, Button, InputCommand, InputOutcome, InputSnapshot, KeyboardState, LeaseState,
        MappedPointerPoint, PointerGestureSample, RetirementReason, ViewTarget,
    };

    let now = Instant::now();
    let mut core = tests::active();
    // Production Windows host advertises mapped_pointer_gestures = false,
    // mapped_window_layout = true, so all left-drags use PointerRoute::Source
    // (`send_bound_input` + `send_bound_pointer`).
    core.mapped_pointer_gestures = false;
    core.mapped_window_layout = true;
    let origin = core.attachment.clone().expect("active origin");
    core.retained.insert(origin.id, origin.clone());
    let sibling = Attachment {
        id: origin.id + 1,
        connection_id: origin.connection_id,
        target: ViewTarget::Window {
            app_id: 1,
            window_id: 222,
        },
    };
    core.retained.insert(sibling.id, sibling.clone());

    core.reset_input(0, now).unwrap();
    let reset_wire = core.wire;
    let epoch = core.input.epoch();
    core.take_effects();
    core.server(
        ServerEvent::InputResult {
            request_id: RequestId::new(reset_wire).unwrap(),
            attachment: origin.id,
            sequence: Some(1),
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

    let hit_id = RequestId::new(1).unwrap();
    let down_id = core
        .send_bound_pointer(
            vec![0],
            1,
            crate::input_state::Pointer::Button {
                point: [10, 10],
                button: anyremote_input::Button::Left,
                down: true,
            },
            Some(hit_id),
            None,
            now,
        )
        .unwrap()
        .expect("down sent");
    core.take_effects();
    core.server(
        ServerEvent::InputResult {
            request_id: down_id,
            attachment: origin.id,
            sequence: None,
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
                    synchronized: true,
                    pressed: Vec::new(),
                },
                buttons: vec![Button::Left],
            }),
            cleanup: None,
        },
        now,
    )
    .unwrap();

    // Origin closes mid-drag and host sends AttachmentRetired { retained_press }.
    core.server(
        ServerEvent::AttachmentRetired {
            attachment: origin.id,
            reason: RetirementReason::SourceClosed,
            cleanup: CleanupResult::Complete,
            retained_press: Some(down_id),
        },
        now,
    )
    .unwrap();
    core.take_effects();

    // PointerRoute::Source sends PointerMove via `send_bound_input` and UP via
    // `send_bound_pointer` with landing targeting the surviving parked sibling.
    let sample = PointerGestureSample {
        press: down_id,
        over: Some(MappedPointerPoint {
            attachment: sibling.id,
            mapping_id: 7,
            point: [42, 14],
        }),
    };
    let move_id = core
        .send_bound_input(
            vec![0],
            InputCommand::PointerMove {
                epoch,
                mapping_id: 1,
                point: [30, 14],
            },
            Some(hit_id),
            Some(sample),
            now,
        )
        .unwrap();
    let up_id = core
        .send_bound_pointer(
            vec![0],
            1,
            crate::input_state::Pointer::Button {
                point: [30, 14],
                button: anyremote_input::Button::Left,
                down: false,
            },
            None,
            Some(sample),
            now,
        )
        .unwrap()
        .expect("up sent");
    let effects = core.take_effects();
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::Input(req)
            if req.id == move_id
                && req.attachment == origin.id
                && req.observe_root_drag == Some(hit_id)
                && req.gesture == Some(sample)
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::Input(req)
            if req.id == up_id
                && req.attachment == origin.id
                && req.observe_root_drag.is_none()
                && req.gesture == Some(sample)
                && matches!(req.command, InputCommand::Button { button: Button::Left, down: false, .. })
    )));

    // Cross-stream race: Lease(Available) arrives on Control stream BEFORE the
    // final InputResult arrives on Input stream. Once the pending epoch drains,
    // gesture_lease must clear deterministically.
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Available,
        },
        now,
    )
    .unwrap();
    assert!(core.retained_gesture().is_some());
    core.server(
        ServerEvent::InputResult {
            request_id: move_id,
            attachment: origin.id,
            sequence: None,
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
                    synchronized: true,
                    pressed: Vec::new(),
                },
                buttons: vec![Button::Left],
            }),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(core.retained_gesture().is_some());
    core.server(
        ServerEvent::InputResult {
            request_id: up_id,
            attachment: origin.id,
            sequence: None,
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
    assert!(core.retained_gesture().is_none());
    assert!(core.active_input_attachment().is_none());
}
