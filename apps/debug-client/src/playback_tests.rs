use super::*;
use crate::core::Effect;
use anyremote_session::{
    Attachment, CleanupResult, ControlRequest, ErrorCode, Failure, Geometry, InputDesktopState,
    RequestId, ViewTarget, WindowInfo, WindowRole, WindowsSessionInfo, WindowsSessionState,
};

fn connected(connection: u64) -> ClientCore {
    let mut core = ClientCore::new(None);
    core.connect(1).unwrap();
    core.on_connected();
    core.connection_id = Some(connection);
    core.app_audio = true;
    core.server(
        ServerEvent::WindowsSessionChanged {
            status: WindowsSessionInfo {
                windows_session_id: 1,
                session_identity: "ab".repeat(32),
                generation: 1,
                revision: 1,
                state: WindowsSessionState::RemoteAllowed,
                reason: None,
                cleanup: CleanupResult::Complete,
            },
        },
        Instant::now(),
    )
    .unwrap();
    core.input_desktop = Some((1, InputDesktopState::DefaultActive));
    core.desktop_ready_revision = Some(1);
    core.take_effects();
    core
}

fn make_attachment(core: &ClientCore, attachment: u64, app_id: u64, window_id: u64) -> Attachment {
    Attachment {
        id: attachment,
        connection_id: core.connection_id.unwrap(),
        target: ViewTarget::Window { app_id, window_id },
    }
}

fn select(core: &mut ClientCore, attachment: u64) {
    core.attachment = Some(make_attachment(core, attachment, attachment, attachment));
}

fn retain(core: &mut ClientCore, attachment: u64, app_id: u64, window_id: u64) {
    core.retained.insert(
        attachment,
        make_attachment(core, attachment, app_id, window_id),
    );
}

fn window_info(window_id: u64, app_id: u64, pid: u32, role: WindowRole, popup: bool) -> WindowInfo {
    WindowInfo {
        window_id,
        app_id,
        parent_window_id: None,
        role,
        transient_popup: popup,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
        title: format!("win-{window_id}"),
        app_name: Some("App".into()),
        app_group_id: None,
        process_id: pid,
        process_start_time: Some(1000),
        dpi: 96,
        monitor_dpi: 96,
        geometry: Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, 800, 600],
            client: [0, 0, 800, 600],
            capture_origin: [0, 0],
        },
        visible: true,
        minimized: false,
        foreground: false,
        enabled: true,
        frame: None,
        mode: None,
    }
}

fn sync(output: &mut Output, core: &mut ClientCore) -> Vec<ControlRequest> {
    output.sync(core).unwrap();
    core.take_effects()
        .into_iter()
        .filter_map(|e| match e {
            Effect::Control(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn only(output: &mut Output, core: &mut ClientCore, expected: Command) -> RequestId {
    let [c]: [ControlRequest; 1] = sync(output, core).try_into().unwrap();
    assert_eq!(c.command, expected);
    c.id
}

fn start(attachment: u64) -> Command {
    Command::StartAppAudio {
        attachment,
        profile: AudioProfile::Pcm,
    }
}

fn stop(b: Binding) -> Command {
    Command::StopAppAudio {
        attachment: b.attachment,
        generation: b.generation,
    }
}

fn started(request_id: RequestId, b: Binding, profile: AudioProfile) -> ServerEvent {
    ServerEvent::AppAudioStarted {
        request_id,
        attachment: b.attachment,
        generation: b.generation,
        profile,
    }
}

fn stopped(request_id: Option<RequestId>, b: Binding) -> ServerEvent {
    ServerEvent::AppAudioStopped {
        request_id,
        attachment: b.attachment,
        generation: b.generation,
        reason: None,
    }
}

fn failed(request_id: RequestId, attachment: u64) -> ServerEvent {
    ServerEvent::Error {
        request_id,
        attachment: Some(attachment),
        error: Failure {
            code: ErrorCode::Platform,
            message: "fixture error".into(),
        },
    }
}

const A: Binding = Binding {
    attachment: 3,
    generation: 8,
};

#[test]
fn unmapping_silences_old_sink_and_waits_for_its_native_end_before_restarting_same_attachment() {
    let mut core = connected(7);
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);
    only(&mut output, &mut core, start(A.attachment));
    // Exercise the production device queue without opening a machine speaker.
    let stream = Arc::new(Stream {
        binding: A,
        output: Playback::new().unwrap(),
        profile: AudioProfile::Pcm,
        decoder: Mutex::new((
            AudioReorder::default(),
            AppDecoder::new(A.attachment, A.generation, AudioProfile::Pcm).unwrap(),
        )),
        wake: Arc::new(|| {}),
        error: Default::default(),
        endpoint_changed: AtomicBool::new(false),
    });
    output.receiver.insert(stream.clone());
    output.routes.get_mut(&A.attachment).unwrap().route = Route::Active(A);
    stream.output.push(&[0; 4]).unwrap();

    // Removing attachment A silences it locally and sends StopAppAudio.
    core.attachment = None;
    let stopping = only(&mut output, &mut core, stop(A));
    assert!(stream.output.push(&[0; 4]).is_err());
    assert!(output.diagnostic().is_null());

    // Re-adding attachment A before Stop finishes must wait for exact stop event.
    select(&mut core, A.attachment);
    for irrelevant in [
        stopped(Some(stopping), Binding { attachment: 4, ..A }),
        stopped(Some(stopping), Binding { generation: 9, ..A }),
        stopped(Some(RequestId::new(999).unwrap()), A),
        failed(stopping, A.attachment),
    ] {
        output.server(&irrelevant);
        assert!(sync(&mut output, &mut core).is_empty());
    }
    output.server(&stopped(None, A));
    only(&mut output, &mut core, start(A.attachment));
    output.server(&stopped(Some(stopping), A));
    assert!(sync(&mut output, &mut core).is_empty());
}

#[test]
fn multiple_mapped_apps_stream_audio_concurrently_even_while_switching_focus() {
    let mut core = connected(1);
    let mut output = Output::new(Arc::new(|| {}));
    retain(&mut core, 3, 10, 100);
    retain(&mut core, 5, 20, 200);
    core.windows
        .push(window_info(100, 10, 1000, WindowRole::Independent, false));
    core.windows
        .push(window_info(200, 20, 2000, WindowRole::Independent, false));
    core.attachment = Some(core.retained[&3].clone());

    let cmds = sync(&mut output, &mut core);
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].command, start(3));
    assert_eq!(cmds[1].command, start(5));

    // Mark both active without touching real WASAPI speakers.
    output.routes.get_mut(&3).unwrap().route = Route::Active(Binding {
        attachment: 3,
        generation: 1,
    });
    output.routes.get_mut(&5).unwrap().route = Route::Active(Binding {
        attachment: 5,
        generation: 2,
    });

    // Switching focus from browser (3) to chat app (5) must NOT stop browser audio.
    core.attachment = Some(core.retained[&5].clone());
    assert!(sync(&mut output, &mut core).is_empty());
    assert_eq!(
        output.routes[&3].route,
        Route::Active(Binding {
            attachment: 3,
            generation: 1
        })
    );
    assert_eq!(
        output.routes[&5].route,
        Route::Active(Binding {
            attachment: 5,
            generation: 2
        })
    );

    // Unmapping chat app (5) stops ONLY 5 while browser (3) stays active.
    core.retained.remove(&5);
    core.attachment = Some(core.retained[&3].clone());
    only(
        &mut output,
        &mut core,
        stop(Binding {
            attachment: 5,
            generation: 2,
        }),
    );
}

#[test]
fn same_process_windows_deduplicate_to_one_capture_and_popups_are_ignored() {
    let mut core = connected(1);
    let mut output = Output::new(Arc::new(|| {}));
    // Two independent browser windows sharing PID 44540 + one transient popup menu.
    retain(&mut core, 6, 101, 600);
    retain(&mut core, 7, 102, 700);
    retain(&mut core, 8, 103, 800);
    core.windows
        .push(window_info(600, 101, 44540, WindowRole::Independent, false));
    core.windows
        .push(window_info(700, 102, 44540, WindowRole::Independent, false));
    core.windows
        .push(window_info(800, 103, 99999, WindowRole::Independent, true));
    core.attachment = Some(core.retained[&6].clone());

    only(&mut output, &mut core, start(6));
    output.routes.get_mut(&6).unwrap().route = Route::Active(Binding {
        attachment: 6,
        generation: 9,
    });

    // Focusing second browser window (7) keeps active capture on 6 without double-audio.
    core.attachment = Some(core.retained[&7].clone());
    assert!(sync(&mut output, &mut core).is_empty());

    // Closing first browser window (6) stops 6 and seamlessly starts 7 for the same browser.
    core.retained.remove(&6);
    let cmds = sync(&mut output, &mut core);
    assert_eq!(cmds.len(), 2);
    assert_eq!(
        cmds[0].command,
        stop(Binding {
            attachment: 6,
            generation: 9
        })
    );
    assert_eq!(cmds[1].command, start(7));
}

#[test]
fn superseded_start_is_held_until_denied_or_its_exact_late_generation_stops() {
    for admitted in [false, true] {
        let mut core = connected(1);
        let mut output = Output::new(Arc::new(|| {}));
        select(&mut core, A.attachment);
        let starting = only(&mut output, &mut core, start(A.attachment));
        core.attachment = None;
        assert!(sync(&mut output, &mut core).is_empty());
        output.server(&started(
            starting,
            Binding { attachment: 5, ..A },
            AudioProfile::Pcm,
        ));
        assert!(sync(&mut output, &mut core).is_empty());
        if admitted {
            output.server(&started(starting, A, AudioProfile::Pcm));
            assert!(output.workers.is_empty());
            let stopping = only(&mut output, &mut core, stop(A));
            assert!(sync(&mut output, &mut core).is_empty());
            output.server(&stopped(Some(stopping), A));
        } else {
            output.server(&failed(starting, A.attachment));
        }
        select(&mut core, A.attachment);
        only(&mut output, &mut core, start(A.attachment));
    }
}

#[test]
fn revoked_failed_and_misnegotiated_routes_are_not_restarted_on_every_sync() {
    for outcome in 0..3 {
        let mut core = connected(1);
        let mut output = Output::new(Arc::new(|| {}));
        select(&mut core, A.attachment);
        let opening = only(&mut output, &mut core, start(A.attachment));
        match outcome {
            0 => output.server(&failed(opening, A.attachment)),
            1 => {
                output.routes.get_mut(&A.attachment).unwrap().route = Route::Active(A);
                output.server(&stopped(None, A));
            }
            _ => {
                output.server(&started(opening, A, AudioProfile::Opus10));
                let stopping = only(&mut output, &mut core, stop(A));
                output.server(&stopped(Some(stopping), A));
            }
        }
        assert!(output.workers.is_empty());
        assert!(sync(&mut output, &mut core).is_empty());
        select(&mut core, 4);
        only(&mut output, &mut core, start(4));
    }
}

#[test]
fn disconnect_retires_the_barrier_without_sending_a_stop_to_a_new_connection() {
    let mut core = connected(5);
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);
    let old = only(&mut output, &mut core, start(A.attachment));
    output.routes.get_mut(&A.attachment).unwrap().route = Route::Active(A);
    core.attachment = None;
    only(&mut output, &mut core, stop(A));
    core.on_disconnected("test").unwrap();
    assert!(sync(&mut output, &mut core).is_empty());
    output.server(&started(old, A, AudioProfile::Pcm));
    assert!(output.workers.is_empty());
    core = connected(6);
    select(&mut core, 4);
    only(&mut output, &mut core, start(4));
    output.server(&stopped(None, A));
    assert!(sync(&mut output, &mut core).is_empty());
}

#[test]
fn selects_opus10_when_host_advertises_it_and_falls_back_to_pcm_otherwise() {
    let mut core = connected(9);
    core.app_audio_opus10 = true;
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);
    only(
        &mut output,
        &mut core,
        Command::StartAppAudio {
            attachment: A.attachment,
            profile: AudioProfile::Opus10,
        },
    );

    let mut legacy = connected(10);
    legacy.app_audio_opus10 = false;
    let mut legacy_output = Output::new(Arc::new(|| {}));
    select(&mut legacy, A.attachment);
    only(&mut legacy_output, &mut legacy, start(A.attachment));
}

#[test]
fn audio_reorder_reassembles_out_of_order_uni_streams_and_advances_past_real_loss() {
    use anyremote_session::audio::{PcmFrame, PcmHeader};
    let pkt = |seq: u64| {
        AudioPacket::Pcm(PcmFrame {
            header: PcmHeader {
                attachment: 1,
                generation: 1,
                sequence: seq,
                frames: 1,
                device_position: 0,
                qpc_100ns: seq * 100_000,
                timestamp_valid: true,
                discontinuity: false,
                silent: false,
            },
            pcm: vec![seq as u8, 0, seq as u8, 0],
        })
    };
    let seqs =
        |v: Vec<AudioPacket>| -> Vec<u64> { v.into_iter().map(|p| p.header().sequence).collect() };

    let mut reorder = AudioReorder::default();
    assert_eq!(seqs(reorder.push(pkt(1))), vec![1]);
    // Packet 3 overtakes packet 2 on separate QUIC uni streams.
    assert!(reorder.push(pkt(3)).is_empty());
    assert!(reorder.push(pkt(4)).is_empty());
    // Packet 2 arrives slightly later -> emits 2, 3, 4 in exact order with zero drops.
    assert_eq!(seqs(reorder.push(pkt(2))), vec![2, 3, 4]);
    // Late duplicate is ignored.
    assert!(reorder.push(pkt(2)).is_empty());
    // Genuine loss of packet 5: once packet 13 exceeds the 8-packet window, advance cleanly.
    for s in 6..=12 {
        assert!(reorder.push(pkt(s)).is_empty());
    }
    assert_eq!(
        seqs(reorder.push(pkt(13))),
        vec![6, 7, 8, 9, 10, 11, 12, 13]
    );
    // Stale packet 5 arriving afterward is ignored.
    assert!(reorder.push(pkt(5)).is_empty());
    assert_eq!(reorder.skipped_packets(), 1);

    // Unreliable Opus datagrams hold a 4-packet (40 ms) reorder window matching
    // `ARO2` `N-3` redundant burst recovery so 1-to-3 packet Wi-Fi bursts
    // recover bit-exactly before advancing past a genuine >= 4-packet loss.
    let mut opus_reorder = AudioReorder::for_profile(AudioProfile::Opus10);
    assert_eq!(seqs(opus_reorder.push(pkt(10))), vec![10]);
    // 3-packet burst gap (11, 12, 13) recovers cleanly when redundant copies arrive.
    assert!(opus_reorder.push(pkt(14)).is_empty());
    assert_eq!(seqs(opus_reorder.push(pkt(11))), vec![11]);
    assert!(opus_reorder.push(pkt(13)).is_empty());
    assert_eq!(seqs(opus_reorder.push(pkt(12))), vec![12, 13, 14]);
    assert_eq!(opus_reorder.skipped_packets(), 0);
    // Genuine lost packet 15: once packet 19 arrives (40 ms later), emit 16..=19.
    assert!(opus_reorder.push(pkt(16)).is_empty());
    assert!(opus_reorder.push(pkt(17)).is_empty());
    assert!(opus_reorder.push(pkt(18)).is_empty());
    assert_eq!(seqs(opus_reorder.push(pkt(19))), vec![16, 17, 18, 19]);
    assert_eq!(opus_reorder.skipped_packets(), 1);

    // Discontinuity after a dropped pre-silence packet (20) releases immediately
    // without stalling 40 ms waiting for the dropped packet.
    let mut resumed = pkt(21);
    resumed.mark_discontinuity();
    assert_eq!(seqs(opus_reorder.push(resumed)), vec![21]);
    assert_eq!(opus_reorder.skipped_packets(), 2);
}

#[test]
fn early_audio_packets_before_stream_insert_are_buffered_and_replayed() {
    use anyremote_session::audio::{PcmFrame, PcmHeader};
    let receiver = Receiver::default();
    let pkt = |seq: u64| {
        AudioPacket::Pcm(PcmFrame {
            header: PcmHeader {
                attachment: A.attachment,
                generation: A.generation,
                sequence: seq,
                frames: 4,
                device_position: seq * 4,
                qpc_100ns: seq * 100_000,
                timestamp_valid: true,
                discontinuity: seq == 1,
                silent: false,
            },
            pcm: vec![0x22; 16],
        })
    };
    receiver.packet(pkt(1));
    receiver.packet(pkt(2));

    let stream = Arc::new(Stream {
        binding: A,
        output: Playback::new().unwrap(),
        profile: AudioProfile::Pcm,
        decoder: Mutex::new((
            AudioReorder::default(),
            AppDecoder::new(A.attachment, A.generation, AudioProfile::Pcm).unwrap(),
        )),
        wake: Arc::new(|| {}),
        error: Default::default(),
        endpoint_changed: AtomicBool::new(false),
    });
    receiver.insert(stream.clone());
    assert_eq!(stream.decoder.lock().unwrap().1.sequence(), 2);
}

#[test]
fn transient_start_errors_schedule_bounded_backoff_retry_and_recover() {
    let mut core = connected(1);
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);

    let first = only(&mut output, &mut core, start(A.attachment));
    output.server(&ServerEvent::Error {
        request_id: first,
        attachment: Some(A.attachment),
        error: Failure {
            code: ErrorCode::StaleGeometry,
            message: "window catalog did not settle before the audio start deadline".into(),
        },
    });

    // Does not spin immediately before the backoff deadline expires.
    assert!(output.deadline().is_some());
    assert!(sync(&mut output, &mut core).is_empty());

    // Once the backoff deadline arrives, sync issues one fresh StartAppAudio.
    output.routes.get_mut(&A.attachment).unwrap().retry_after =
        Some(Instant::now() - Duration::from_millis(1));
    let retry = only(&mut output, &mut core, start(A.attachment));
    assert_ne!(retry, first);
    assert!(output.deadline().is_none());

    // Exhausting all bounded retries stops retrying until the attachment changes.
    let mut current = retry;
    for _ in 1..RETRY_BACKOFF_MS.len() {
        output.server(&ServerEvent::Error {
            request_id: current,
            attachment: Some(A.attachment),
            error: Failure {
                code: ErrorCode::Busy,
                message: "still settling".into(),
            },
        });
        assert!(output.deadline().is_some());
        output.routes.get_mut(&A.attachment).unwrap().retry_after =
            Some(Instant::now() - Duration::from_millis(1));
        current = only(&mut output, &mut core, start(A.attachment));
    }
    output.server(&ServerEvent::Error {
        request_id: current,
        attachment: Some(A.attachment),
        error: Failure {
            code: ErrorCode::StaleGeometry,
            message: "still settling".into(),
        },
    });
    assert!(output.deadline().is_none());
    assert!(sync(&mut output, &mut core).is_empty());
}

#[test]
fn local_render_endpoint_error_stops_and_schedules_recovery_after_host_stop() {
    let mut core = connected(1);
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);
    only(&mut output, &mut core, start(A.attachment));

    let stream = Arc::new(Stream {
        binding: A,
        output: Playback::new().unwrap(),
        profile: AudioProfile::Pcm,
        decoder: Mutex::new((
            AudioReorder::default(),
            AppDecoder::new(A.attachment, A.generation, AudioProfile::Pcm).unwrap(),
        )),
        wake: Arc::new(|| {}),
        error: Mutex::new(Some("render endpoint changed".into())),
        endpoint_changed: AtomicBool::new(false),
    });
    output.receiver.insert(stream);
    output.routes.get_mut(&A.attachment).unwrap().route = Route::Active(A);

    let stopping = only(&mut output, &mut core, stop(A));
    assert!(output.deadline().is_none());
    output.server(&stopped(Some(stopping), A));
    assert!(output.deadline().is_some());
    assert!(sync(&mut output, &mut core).is_empty());

    output.routes.get_mut(&A.attachment).unwrap().retry_after =
        Some(Instant::now() - Duration::from_millis(1));
    only(&mut output, &mut core, start(A.attachment));
}

#[test]
fn mapped_tray_icon_streams_audio_deduplicates_with_mapped_windows_and_restarts_on_new_pid() {
    use anyremote_session::TrayIconInfo;

    let make_tray = |id: &str, pid: Option<u32>, group: Option<&str>| TrayIconInfo {
        icon_id: id.into(),
        app_name: Some("QQMusic".into()),
        app_group_id: group.map(str::to_owned),
        title: "QQMusic".into(),
        icon_png: None,
        icon_png_unchanged: false,
        process_id: pid,
    };

    let mut core = connected(11);
    core.tray_audio = true;
    core.tray_icons = Some(vec![
        make_tray("qqmusic-main", Some(4200), Some("qqmusic.exe")),
        make_tray("qqmusic-aux", Some(4200), Some("qqmusic.exe")),
        make_tray("unwatched-app", Some(5000), None),
    ]);
    core.watched_tray_icons.insert("qqmusic-main".into());
    core.watched_tray_icons.insert("qqmusic-aux".into());

    let mut output = Output::new(Arc::new(|| {}));
    // Two watched tray icons sharing PID 4200 start only ONE tray audio capture.
    let _req = only(
        &mut output,
        &mut core,
        Command::StartTrayAudio {
            icon_id: "qqmusic-aux".into(),
            profile: AudioProfile::Pcm,
        },
    );
    let tray_binding = Binding {
        attachment: 1u64 << 60,
        generation: 1,
    };
    output
        .tray_routes
        .get_mut(&("qqmusic-aux".into(), 4200))
        .unwrap()
        .route = Route::Active(tray_binding);

    // Mapping and closing a window for the same app (same PID) keeps the
    // continuous tray audio stream alive with ZERO stop/start commands (gapless).
    retain(&mut core, 12, 100, 900);
    let mut qq_win = window_info(900, 100, 4200, WindowRole::Independent, false);
    qq_win.app_group_id = Some("qqmusic.exe".into());
    core.windows.push(qq_win);
    assert!(sync(&mut output, &mut core).is_empty());
    assert_eq!(
        output.tray_routes[&("qqmusic-aux".into(), 4200)].route,
        Route::Active(tray_binding)
    );

    // Closing / minimizing the window back to tray also sends ZERO commands!
    core.retained.remove(&12);
    assert!(sync(&mut output, &mut core).is_empty());
    assert_eq!(
        output.tray_routes[&("qqmusic-aux".into(), 4200)].route,
        Route::Active(tray_binding)
    );

    // App restarts on the remote host with a new PID -> stops old capture and starts new PID.
    core.tray_icons = Some(vec![make_tray(
        "qqmusic-aux",
        Some(4300),
        Some("qqmusic.exe"),
    )]);
    let cmds = sync(&mut output, &mut core);
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].command, stop(tray_binding));
    assert_eq!(
        cmds[1].command,
        Command::StartTrayAudio {
            icon_id: "qqmusic-aux".into(),
            profile: AudioProfile::Pcm,
        }
    );
    output.server(&stopped(Some(cmds[0].id), tray_binding));
    let tray_binding_3 = Binding {
        attachment: (1u64 << 60) + 2,
        generation: 4,
    };
    output
        .tray_routes
        .get_mut(&("qqmusic-aux".into(), 4300))
        .unwrap()
        .route = Route::Active(tray_binding_3);

    // Unwatching the tray icon while a window of the same app is mapped
    // stops tray audio and seamlessly hands over to window audio.
    retain(&mut core, 13, 100, 901);
    let mut qq_win_2 = window_info(901, 100, 4300, WindowRole::Independent, false);
    qq_win_2.app_group_id = Some("qqmusic.exe".into());
    core.windows.push(qq_win_2);
    assert!(sync(&mut output, &mut core).is_empty());

    core.watched_tray_icons.clear();
    let cmds = sync(&mut output, &mut core);
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].command, start(13));
    assert_eq!(cmds[1].command, stop(tray_binding_3));
    output.server(&stopped(Some(cmds[1].id), tray_binding_3));
    output.routes.get_mut(&13).unwrap().route = Route::Active(Binding {
        attachment: 13,
        generation: 5,
    });
    assert!(sync(&mut output, &mut core).is_empty());
    assert!(output.tray_routes.is_empty());
}

#[test]
fn session_audio_is_scoped_to_desktop_mode_and_stops_on_exit() {
    let mut core = connected(15);
    core.session_audio = true;
    core.app_audio = true;
    core.tray_audio = true;
    let mut output = Output::new(Arc::new(|| {}));

    // Connected with 0 open views must NOT start global session audio.
    assert!(sync(&mut output, &mut core).is_empty());

    // Entering Desktop mode starts SESSION_AUDIO_ATTACHMENT.
    core.attachment = Some(Attachment {
        id: 50,
        connection_id: 15,
        target: ViewTarget::Desktop { display_id: 1 },
    });
    only(&mut output, &mut core, start(SESSION_AUDIO_ATTACHMENT));
    let desktop_audio = Binding {
        attachment: SESSION_AUDIO_ATTACHMENT,
        generation: 3,
    };
    output
        .routes
        .get_mut(&SESSION_AUDIO_ATTACHMENT)
        .unwrap()
        .route = Route::Active(desktop_audio);

    // Exiting Desktop mode (0 views) immediately stops SESSION_AUDIO_ATTACHMENT.
    core.attachment = None;
    let stopping = only(&mut output, &mut core, stop(desktop_audio));
    output.server(&stopped(Some(stopping), desktop_audio));
    assert!(sync(&mut output, &mut core).is_empty());

    // Window mode uses per-window ProcessTree audio (not SESSION_AUDIO_ATTACHMENT).
    retain(&mut core, 60, 10, 600);
    core.windows
        .push(window_info(600, 10, 7777, WindowRole::Independent, false));
    core.attachment = Some(core.retained[&60].clone());
    only(&mut output, &mut core, start(60));
}
