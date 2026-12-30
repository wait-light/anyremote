use super::*;
use anyremote_session::{ErrorCode, Failure, InputSnapshot, KeyboardState};

fn empty(epoch: u64) -> InputSnapshot {
    InputSnapshot {
        keyboard: KeyboardState {
            epoch,
            synchronized: false,
            pressed: vec![],
        },
        buttons: vec![],
    }
}

fn released_request(core: &mut ClientCore) -> InputRequest {
    let mut request = None;
    for effect in core.take_effects() {
        match effect {
            Effect::Input(input) => {
                assert!(request.is_none(), "only one Release may be sent");
                assert!(matches!(input.command, InputCommand::Release));
                request = Some(input);
            }
            Effect::Log(value) => assert_ne!(value["event"], "reply"),
            _ => panic!("Release must not locally complete, detach or disconnect"),
        }
    }
    request.unwrap()
}

#[test]
fn explicit_and_native_release_keep_their_ids_until_the_actual_server_result() {
    for request_id in [0, 73] {
        let now = Instant::now();
        let mut core = super::tests::active();
        core.lease = LeaseState::Held { attachment: 10 };
        let server_epoch = core.input.epoch();
        if request_id == 0 {
            core.release(now).unwrap();
        } else {
            core.release_input(request_id, now).unwrap();
        }
        let request = released_request(&mut core);
        assert_eq!(request.attachment, 10);
        assert_eq!(core.pending_count(), 1);
        assert_eq!(core.lease, LeaseState::Held { attachment: 10 });
        assert!(!core.input.synchronized());
        core.server(
            ServerEvent::InputResult {
                request_id: request.id,
                attachment: 10,
                sequence: None,
                outcome: InputOutcome::Accepted,
                state: Some(empty(server_epoch)),
                cleanup: Some(CleanupResult::Complete),
            },
            now,
        )
        .unwrap();
        let effects = core.take_effects();
        assert!(!effects.iter().any(|effect| {
            matches!(effect, Effect::Input(_) | Effect::Control(_))
                || matches!(effect, Effect::Log(value) if value["event"] == "error")
        }));
        let replies: Vec<_> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Log(value) if !value["message"]["InputResult"].is_null() => Some(value),
                _ => None,
            })
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["message"]["InputResult"]["outcome"], "Accepted");
        if request_id == 0 {
            assert_eq!(replies[0]["event"], "server");
            assert!(replies[0]["id"].is_null());
        } else {
            assert_eq!(replies[0]["event"], "reply");
            assert_eq!(replies[0]["id"], request_id);
            assert_eq!(replies[0]["wire_id"], request.id.get());
        }
        assert_eq!(core.pending_count(), 0);
        assert_eq!(core.attachment.as_ref().unwrap().id, 10);
        assert_eq!(core.lease, LeaseState::Held { attachment: 10 });
        assert!(!core.input.synchronized());
    }
}

#[test]
fn explicit_release_preserves_pending_then_observes_completion_without_replay() {
    let now = Instant::now();
    let mut core = super::tests::active();
    core.lease = LeaseState::Held { attachment: 10 };
    let server_epoch = core.input.epoch();
    core.release_input(91, now).unwrap();
    let request = released_request(&mut core);
    let error = Failure {
        code: ErrorCode::CleanupPending,
        message: "native cleanup still pending".into(),
    };
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: 10,
            sequence: None,
            outcome: InputOutcome::Rejected {
                error: error.clone(),
            },
            state: Some(empty(server_epoch)),
            cleanup: Some(CleanupResult::Pending { error }),
        },
        now,
    )
    .unwrap();
    let effects = core.take_effects();
    assert!(!effects.iter().any(|e| matches!(e, Effect::Input(_))));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Log(value)
        if value["event"] == "reply" && value["id"] == 91
            && !value["message"]["InputResult"]["outcome"]["Rejected"].is_null()
            && !value["message"]["InputResult"]["cleanup"]["Pending"].is_null()))
    );
    assert_eq!(core.pending_count(), 0);
    assert_eq!(core.lease, LeaseState::Held { attachment: 10 });
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Releasing { attachment: 10 },
        },
        now,
    )
    .unwrap();
    assert_eq!(core.lease, LeaseState::Releasing { attachment: 10 });
    core.server(
        ServerEvent::InputState {
            attachment: 10,
            state: empty(server_epoch),
            cleanup: Some(CleanupResult::Complete),
            resume_after_mapping: Some(4),
        },
        now,
    )
    .unwrap();
    assert_eq!(core.lease, LeaseState::Releasing { attachment: 10 });
    core.server(
        ServerEvent::Lease {
            lease: LeaseState::Available,
        },
        now,
    )
    .unwrap();
    assert_eq!(core.lease, LeaseState::Available);
    assert_eq!(core.attachment.as_ref().unwrap().id, 10);
    assert!(!core.input.synchronized());
    assert!(core.resume_after_cleanup.is_none());
    assert!(!core.take_effects().iter().any(|effect| {
        matches!(effect, Effect::Input(_) | Effect::Control(_))
            || matches!(effect, Effect::Log(value) if value["event"] == "reply")
    }));
}

#[test]
fn explicit_release_without_a_current_route_errors_instead_of_silent_success() {
    for disconnected in [false, true] {
        let mut core = super::tests::active();
        if disconnected {
            core.connection = Connection::Disconnected;
        } else {
            core.attachment = None;
        }
        let epoch = core.input.epoch();
        assert!(core.release_input(92, Instant::now()).is_err());
        assert_eq!(core.input.epoch(), epoch);
        assert!(core.take_effects().is_empty());
        // Native focus loss still invalidates local input even without a route.
        core.release(Instant::now()).unwrap();
        assert!(core.input.epoch() > epoch);
        assert!(core.take_effects().is_empty());
    }
}
