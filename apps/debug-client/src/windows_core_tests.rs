//! Windows-specific client-core integration tests exercising `Microphone` and `SourceDrag`.

use crate::core::{ClientCore, Effect};
use crate::test_support::{header, window};
use anyremote_session::{
    Attachment, Command, ErrorCode, Failure, InputCommand, LeaseState, MappedPointerPoint,
    PointerGestureSample, RequestId, ServerEvent, ViewTarget,
};
use std::time::{Duration, Instant};

fn id(value: u64) -> RequestId {
    RequestId::new(value).unwrap()
}

fn active() -> ClientCore {
    let mut core = ClientCore::default();
    core.connected_for_test(1, 1);
    core.windows.push(window(1, 100));
    core.attachment = Some(Attachment {
        id: 10,
        target: ViewTarget::Window {
            app_id: 1,
            window_id: 100,
        },
        generation: 1,
    });
    core.set_lease_for_test(LeaseState::Available);
    let _ = core.take_effects();
    let _ = header(1, 1);
    core
}

#[test]
fn microphone_cancel_before_authorization_never_opens_capture_and_releases_the_late_generation() {
    use crate::microphone::Microphone;
    use std::sync::Arc;
    let mut core = active();
    let mut mic = Microphone::default();
    let (send, mut receiver) = tokio::sync::mpsc::channel(1);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    assert!(mic.set(&mut core, 40, 1, 10, true).is_err());
    core.microphone = true;
    assert!(mic.set(&mut core, 40, 2, 10, true).is_err());
    mic.set(&mut core, 40, 1, 10, true).unwrap();
    let start = RequestId::new(core.last_wire_for_test()).unwrap();
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(!mic.enabled());
    assert!(receiver.try_recv().is_err());
    mic.set(&mut core, 41, 1, 10, false).unwrap();
    assert!(matches!(mic.replies().as_slice(), [(40, Err(_))]));
    // A different attachment cannot complete this request, even with the same wire ID.
    mic.server(&ServerEvent::MicrophoneStarted {
        request_id: start,
        attachment: 11,
        generation: 42,
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert_eq!(core.last_wire_for_test(), start.get());
    mic.server(&ServerEvent::MicrophoneStarted {
        request_id: start,
        attachment: 10,
        generation: 42,
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    let stop = RequestId::new(core.last_wire_for_test()).unwrap();
    assert_ne!(stop, start);
    assert!(core.take_effects().iter().any(|e| matches!(
        e,
        Effect::Control(c) if c.command == Command::StopMicrophone { attachment: 10, generation: 42 } && c.id == stop
    )));
    assert!(receiver.try_recv().is_err());
    mic.server(&ServerEvent::MicrophoneStopped {
        request_id: Some(stop),
        attachment: 10,
        generation: 41,
        reason: None,
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(mic.replies().is_empty());
    mic.server(&ServerEvent::MicrophoneStopped {
        request_id: Some(stop),
        attachment: 10,
        generation: 42,
        reason: None,
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert_eq!(mic.replies(), [(41, Ok(()))]);
    assert!(!mic.enabled());
}

#[test]
fn optional_audio_deadlines_keep_the_video_connection_and_foreground_loss_retires_microphone() {
    use crate::microphone::Microphone;
    let mut core = active();
    core.microphone = true;
    let mut mic = Microphone::default();
    mic.set(&mut core, 1, 1, 10, true).unwrap();
    let start = RequestId::new(core.last_wire_for_test()).unwrap();
    core.windows[0].foreground = false;
    let (send, mut receiver) = tokio::sync::mpsc::channel(1);
    let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
    mic.server(&ServerEvent::MicrophoneStarted {
        request_id: start,
        attachment: 10,
        generation: 1,
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(receiver.try_recv().is_err());
    assert!(Microphone::attachment(&core).is_none());
    core.timeout(Instant::now() + Duration::from_secs(11))
        .unwrap();
    assert!(core.connected());
    assert_eq!(core.pending_count(), 0);
    core.on_disconnected("test").unwrap();
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(matches!(mic.replies().as_slice(), [(1, Err(_))]));
}

#[test]
fn ordered_source_drag_sends_the_second_views_pixel_through_the_input_queue() {
    let mut core = active();
    let mut drag = crate::viewer::SourceDrag::test_press();
    let hit = id(2);
    core.set_wire_for_test(hit.get());
    let source = core.attachment.clone().unwrap();
    let target = Attachment {
        id: 11,
        target: ViewTarget::Window {
            app_id: 2,
            window_id: 21,
        },
        ..source
    };
    core.retained.insert(target.id, target.clone());
    core.mapped_window_layout = true;
    let now = Instant::now();
    let epoch = drag.epoch();
    let button = |down, point| InputCommand::Button {
        epoch,
        mapping_id: 7,
        point,
        button: anyremote_session::Button::Left,
        down,
    };
    let down = core
        .send_bound_input(vec![0], button(true, [18, 24]), Some(hit), None, now)
        .unwrap();
    drag.bind_landing(down, vec![source.id, target.id]);

    let b = MappedPointerPoint {
        attachment: target.id,
        mapping_id: 38,
        point: [140, 105],
    };
    assert!(drag.move_at(10, [466, 306], None));
    // The OS delivered UP at B without a separate MOVE at the release pixel.
    let release_point = drag
        .finish_motion(10, [1097, 390], Some(b), [519, 205])
        .unwrap();
    assert_eq!(release_point, [1116, 236]);
    for expected in [[695, 180], release_point] {
        let (query, sample) = drag.next(true).unwrap();
        assert_eq!(sample.point, expected);
        let command = InputCommand::PointerMove {
            epoch: drag.epoch(),
            mapping_id: 7,
            point: sample.point,
        };
        core.send_bound_input(vec![0], command, Some(query), sample.landing, now)
            .unwrap();
    }
    let up = button(false, release_point);
    let landing = drag.landing(Some(b));
    core.send_bound_input(vec![0], up.clone(), None, landing, now)
        .unwrap();
    let inputs: Vec<_> = core
        .take_effects()
        .into_iter()
        .filter_map(|e| match e {
            Effect::Input(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(inputs.len(), 4);
    for (r, over) in inputs[1..].iter().zip([None, Some(b), Some(b)]) {
        r.validate().unwrap();
        assert_eq!(r.attachment, source.id);
        assert_eq!(r.gesture, Some(PointerGestureSample { press: down, over }));
    }
    assert_eq!(inputs[2].observe_root_drag, Some(hit));
    assert_eq!(inputs[3].command, up);
    core.retained.remove(&target.id);
    assert!(
        core.send_bound_input(vec![0], up, None, landing, now)
            .is_err()
    );
}

#[test]
fn session_microphone_follows_demand_respects_mute_and_avoids_retry_loop_on_error() {
    use crate::microphone::Microphone;
    use anyremote_session::audio::AudioProfile;
    use std::sync::Arc;

    let mut core = active();
    core.microphone = true;
    core.microphone_session = true;
    // Legacy per-window microphone target is superseded by session microphone.
    assert_eq!(Microphone::attachment(&core), None);

    let mut mic = Microphone::default();
    let (send, _rx) = tokio::sync::mpsc::channel(4);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

    // When muted (default false), remote demand must NOT start session capture.
    mic.server(&ServerEvent::MicrophoneDemand { active: true });
    assert!(mic.session_demanded());
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(core.take_effects().is_empty());

    // Allowing microphone while demand is active immediately sends StartSessionMicrophone.
    mic.configure_session(true, None);
    mic.tick(&mut core, &send, &wake).unwrap();
    let start_req = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(c)
                if matches!(
                    c.command,
                    Command::StartSessionMicrophone {
                        profile: AudioProfile::Opus10
                    }
                ) =>
            {
                Some(c.id)
            }
            _ => None,
        })
        .expect("StartSessionMicrophone sent when allowed and demanded");

    // Host error surfaces session_error and suppresses tight retries until next toggle/demand.
    mic.server(&ServerEvent::Error {
        request_id: start_req,
        attachment: None,
        error: Failure {
            code: ErrorCode::SessionUnavailable,
            message: "session mic busy".into(),
        },
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert_eq!(mic.session_error().as_deref(), Some("session mic busy"));
    assert!(core.take_effects().is_empty());

    // Toggling off and back on clears the error and re-requests StartSessionMicrophone.
    mic.configure_session(false, None);
    mic.tick(&mut core, &send, &wake).unwrap();
    assert_eq!(mic.session_error(), None);
    mic.configure_session(true, None);
    mic.tick(&mut core, &send, &wake).unwrap();
    let retry_req = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(c) if matches!(c.command, Command::StartSessionMicrophone { .. }) => {
                Some(c.id)
            }
            _ => None,
        })
        .expect("StartSessionMicrophone retried after explicit re-enable");

    // Revoking demand before SessionMicrophoneStarted arrives cleanly stops the late generation.
    mic.server(&ServerEvent::MicrophoneDemand { active: false });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(!mic.session_demanded());
    assert!(core.take_effects().is_empty());

    mic.server(&ServerEvent::SessionMicrophoneStarted {
        request_id: retry_req,
        generation: 7,
        profile: AudioProfile::Opus10,
    });
    mic.tick(&mut core, &send, &wake).unwrap();
    assert!(core.take_effects().iter().any(|e| matches!(
        e,
        Effect::Control(c) if c.command == Command::StopSessionMicrophone { generation: 7 }
    )));
}
