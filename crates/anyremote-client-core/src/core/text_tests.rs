use super::{tests::*, *};
use anyremote_session::ErrorCode;

fn progress() -> CleanupResult {
    CleanupResult::Pending {
        error: anyremote_session::Failure {
            code: ErrorCode::TextCleanupInProgress,
            message: "native cancellation queued".into(),
        },
    }
}
fn start_switch(core: &mut ClientCore, now: Instant) -> RequestId {
    core.select(99, Some(30), now).unwrap();
    core.take_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Control(request)
                if matches!(request.command, Command::Detach { attachment: 10 }) =>
            {
                Some(request.id)
            }
            _ => None,
        })
        .unwrap()
}
fn detached(request: RequestId) -> ServerEvent {
    ServerEvent::Detached {
        request_id: request,
        attachment: 10,
        cleanup: progress(),
    }
}
fn native_detached(request: RequestId) -> ServerEvent {
    ServerEvent::Detached {
        request_id: request,
        attachment: 10,
        cleanup: CleanupResult::Pending {
            error: anyremote_session::Failure {
                code: ErrorCode::CleanupPending,
                message: "native pointer cancellation awaits capture end".into(),
            },
        },
    }
}
fn cleaned(attachment: u64, generation: u64) -> ServerEvent {
    ServerEvent::TextState {
        attachment,
        generation,
        cleanup: CleanupResult::Complete,
    }
}
fn attachments(core: &mut ClientCore) -> Vec<u64> {
    core.take_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Control(ControlRequest {
                command: Command::Attach { window_id },
                ..
            }) => Some(window_id),
            _ => None,
        })
        .collect()
}

#[test]
fn async_cleanup_cross_stream_order_keeps_latest_selection_and_never_attaches_twice() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let now = Instant::now();
        let mut core = active();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Held { attachment: 10 },
            },
            now,
        )
        .unwrap();
        let request = start_switch(&mut core, now);
        core.select(100, Some(40), now).unwrap();
        let events = [
            detached(request),
            cleaned(10, 8),
            ServerEvent::Lease {
                lease: LeaseState::Available,
            },
        ];
        for (index, event) in order.into_iter().enumerate() {
            core.server(events[event].clone(), now).unwrap();
            assert_eq!(
                attachments(&mut core),
                if index == 2 { vec![40] } else { vec![] }
            );
        }
        core.server(cleaned(10, 8), now).unwrap();
        assert!(attachments(&mut core).is_empty());
    }
}

#[test]
fn native_cleanup_without_text_waits_for_lease_even_when_it_precedes_detach() {
    for lease_first in [false, true] {
        let now = Instant::now();
        let mut core = active();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Held { attachment: 10 },
            },
            now,
        )
        .unwrap();
        let request = start_switch(&mut core, now);
        core.select(100, Some(40), now).unwrap();
        let lease = ServerEvent::Lease {
            lease: LeaseState::Available,
        };
        let detached = native_detached(request);
        let events = if lease_first {
            [lease.clone(), detached]
        } else {
            [detached, lease.clone()]
        };
        core.server(events[0].clone(), now).unwrap();
        assert!(attachments(&mut core).is_empty());
        assert_eq!(
            core.switching.desired().unwrap().target,
            Some(SelectionTarget::Window(40))
        );
        assert!(core.text_observation.is_none());
        core.server(events[1].clone(), now).unwrap();
        assert_eq!(attachments(&mut core), [40]);
        core.server(lease, now).unwrap();
        assert!(attachments(&mut core).is_empty());
    }
}

#[test]
fn native_cleanup_preserves_known_text_generation_across_all_completion_orders() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let now = Instant::now();
        let mut core = active();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Held { attachment: 10 },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::TextState {
                attachment: 10,
                generation: 9,
                cleanup: progress(),
            },
            now,
        )
        .unwrap();
        let request = start_switch(&mut core, now);
        core.server(cleaned(10, 8), now).unwrap();
        core.server(cleaned(999, 90), now).unwrap();
        let events = [
            native_detached(request),
            cleaned(10, 9),
            ServerEvent::Lease {
                lease: LeaseState::Available,
            },
        ];
        for (index, event) in order.into_iter().enumerate() {
            core.server(events[event].clone(), now).unwrap();
            assert_eq!(
                attachments(&mut core),
                if index == 2 { vec![30] } else { vec![] }
            );
        }
    }
}

#[test]
fn another_lease_does_not_hide_completed_native_cleanup_from_late_text_state() {
    for successor in [
        LeaseState::Held { attachment: 20 },
        LeaseState::Releasing { attachment: 20 },
    ] {
        let now = Instant::now();
        let mut core = active();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Held { attachment: 10 },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::TextState {
                attachment: 10,
                generation: 9,
                cleanup: progress(),
            },
            now,
        )
        .unwrap();
        let request = start_switch(&mut core, now);
        core.server(native_detached(request), now).unwrap();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Available,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::Lease { lease: successor }, now)
            .unwrap();
        assert!(attachments(&mut core).is_empty());
        core.server(cleaned(10, 8), now).unwrap();
        assert!(attachments(&mut core).is_empty());
        core.server(cleaned(10, 9), now).unwrap();
        assert_eq!(attachments(&mut core), [30]);
        core.server(cleaned(10, 9), now).unwrap();
        assert!(attachments(&mut core).is_empty());
    }
}

#[test]
fn same_attachment_held_observation_does_not_complete_a_delayed_detach() {
    let now = Instant::now();
    let mut core = active();
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Held { attachment: 10 },
        },
        now,
    )
    .unwrap();
    let request = start_switch(&mut core, now);
    core.server(native_detached(request), now).unwrap();
    assert!(attachments(&mut core).is_empty());
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Releasing { attachment: 10 },
        },
        now,
    )
    .unwrap();
    assert!(attachments(&mut core).is_empty());
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Available,
        },
        now,
    )
    .unwrap();
    assert_eq!(attachments(&mut core), [30]);
}

#[test]
fn native_cleanup_timeout_or_disconnect_does_not_replay_selection() {
    for disconnect in [false, true] {
        let now = Instant::now();
        let mut core = active();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Releasing { attachment: 10 },
            },
            now,
        )
        .unwrap();
        let request = start_switch(&mut core, now);
        core.server(native_detached(request), now).unwrap();
        if disconnect {
            core.on_disconnected("fixture closed").unwrap();
        } else {
            core.timeout(now + Duration::from_secs(11)).unwrap();
        }
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Available,
            },
            now,
        )
        .unwrap();
        assert!(attachments(&mut core).is_empty());
        assert!(core.switching.desired().is_none());
    }
}

#[test]
fn wrong_attachment_or_old_generation_cannot_complete_retiring_text() {
    let now = Instant::now();
    let mut core = active();
    let request = start_switch(&mut core, now);
    core.server(
        ServerEvent::TextState {
            attachment: 10,
            generation: 9,
            cleanup: progress(),
        },
        now,
    )
    .unwrap();
    core.server(detached(request), now).unwrap();
    core.server(cleaned(999, 90), now).unwrap();
    core.server(cleaned(10, 8), now).unwrap();
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Available,
        },
        now,
    )
    .unwrap();
    assert!(attachments(&mut core).is_empty());
    core.server(cleaned(10, 9), now).unwrap();
    assert_eq!(attachments(&mut core), [30]);
}

#[test]
fn text_cleanup_failure_timeout_and_disconnect_never_restore_selection() {
    for mode in 0..3 {
        let now = Instant::now();
        let mut core = active();
        let request = start_switch(&mut core, now);
        core.server(detached(request), now).unwrap();
        match mode {
            0 => core
                .server(
                    ServerEvent::TextState {
                        attachment: 10,
                        generation: 9,
                        cleanup: CleanupResult::Pending {
                            error: anyremote_session::Failure {
                                code: ErrorCode::CleanupPending,
                                message: "native abort failed".into(),
                            },
                        },
                    },
                    now,
                )
                .unwrap(),
            1 => core.timeout(now + Duration::from_secs(11)).unwrap(),
            _ => core.on_disconnected("fixture closed").unwrap(),
        }
        core.server(cleaned(10, 9), now).unwrap();
        core.server(
            ServerEvent::Lease {
                lease: LeaseState::Available,
            },
            now,
        )
        .unwrap();
        assert!(attachments(&mut core).is_empty());
        assert!(core.switching.desired().is_none());
    }
}

#[test]
fn text_result_cannot_acknowledge_keyboard_reset_or_replay_unknown_text() {
    let now = Instant::now();
    let mut core = active();
    let (reset_request, _, epoch) = reset(&mut core);
    assert!(!core.input.synchronized());
    assert!(
        core.text(9, TextCommand::Open { window_id: 20 }, now)
            .is_err()
    );
    core.text(10, TextCommand::Close { generation: 2 }, now)
        .unwrap();
    let request = core
        .take_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Input(request) if matches!(request.command, InputCommand::Text { .. }) => {
                Some(request.id)
            }
            _ => None,
        })
        .unwrap();
    core.server(
        ServerEvent::TextResult {
            request_id: request,
            attachment: 10,
            generation: Some(2),
            outcome: Err(anyremote_text::Failure::new(
                anyremote_text::FailureKind::OutcomeUnknown,
                "deadline",
            )),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(!core.input.synchronized());
    assert_eq!(core.input.epoch(), epoch);
    assert!(core.pending.contains_key(&reset_request.get()));
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Input(_)))
    );
}

#[test]
fn a_desktop_without_the_text_capability_keeps_all_editor_requests_local() {
    let now = Instant::now();
    let mut core = active();
    core.attachment.as_mut().unwrap().target = ViewTarget::Desktop { display_id: 3 };
    for command in [
        TextCommand::Open { window_id: 20 },
        TextCommand::OpenDesktop {
            window_id: 20,
            mapping_id: 9,
            input_revision: 4,
        },
        TextCommand::Snapshot { generation: 3 },
    ] {
        assert!(core.text(2, command, now).is_err());
    }
    assert!(core.take_effects().is_empty());
    core.desktop_text = true;
    core.on_disconnected("fixture closed").unwrap();
    assert!(!core.desktop_text);
}

#[test]
fn explicit_detach_returns_pending_reply_while_cleanup_waits_without_new_attachment() {
    let now = Instant::now();
    let mut core = active();
    core.select(77, None, now).unwrap();
    let request = core
        .take_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Control(request) => Some(request.id),
            _ => None,
        })
        .unwrap();
    core.server(detached(request), now).unwrap();
    assert!(core.take_effects().iter().any(|effect| matches!(effect, Effect::Log(value) if value["id"] == 77 && value["message"].get("Detached").is_some())));
    core.server(cleaned(10, 3), now).unwrap();
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Available,
        },
        now,
    )
    .unwrap();
    assert!(attachments(&mut core).is_empty());
    assert!(!core.switching.busy());
}
