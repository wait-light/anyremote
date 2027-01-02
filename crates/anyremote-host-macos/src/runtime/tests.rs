use super::*;
use anyremote_session::audio::{AudioProfile, SESSION_AUDIO_ATTACHMENT};
use anyremote_session::{Identity, MediaPacket, RequestId, connect, generate_identity_pair};

#[tokio::test]
async fn macos_host_server_streams_real_videotoolbox_h264_over_quic_loopback() {
    let dir = std::env::temp_dir().join(format!(
        "anyremote-macos-host-quic-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    generate_identity_pair(&dir).expect("mTLS identity pair");
    let server_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("server.json")).unwrap()).unwrap();
    let client_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("client.json")).unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let trust = ServerTrust::legacy_identity(server_id);
    let mut host =
        MacHostServer::bind("127.0.0.1:0".parse().unwrap(), trust).expect("bind MacHostServer");
    let addr = host.local_addr().unwrap();
    let active_clients = host.active_clients_handle();
    let change_events = Arc::new(AtomicU64::new(0));
    let change_events_cb = change_events.clone();
    host.set_on_clients_changed(move || {
        change_events_cb.fetch_add(1, Ordering::AcqRel);
    });

    let server_task = tokio::spawn(async move {
        let _ = host.serve_next_client(1).await;
        host.close();
    });

    let mut link = connect(addr, &client_id).await.expect("QUIC connect");
    let welcome: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    welcome.validate().expect("Welcome valid");
    assert!(matches!(welcome, ServerEvent::Welcome { .. }));
    assert_eq!(active_clients.lock().unwrap().len(), 1);
    assert!(change_events.load(Ordering::Acquire) >= 1);

    let session_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    session_ev.validate().expect("WindowsSessionChanged valid");
    assert!(matches!(
        session_ev,
        ServerEvent::WindowsSessionChanged { .. }
    ));
    let desktop_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    desktop_ev.validate().expect("InputDesktopChanged valid");
    assert!(matches!(
        desktop_ev,
        ServerEvent::InputDesktopChanged { .. }
    ));
    let ready_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    ready_ev.validate().expect("InputDesktopReady valid");
    assert!(matches!(ready_ev, ServerEvent::InputDesktopReady { .. }));

    let displays_ev: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    displays_ev.validate().expect("DisplaysChanged valid");
    let ServerEvent::DisplaysChanged { displays } = displays_ev else {
        panic!("expected DisplaysChanged, got {displays_ev:?}");
    };
    assert!(!displays.is_empty());
    let display_id = displays[0].display_id;

    async fn recv_reply(recv: &mut quinn::RecvStream, expected_id: u64) -> ServerEvent {
        loop {
            let ev: ServerEvent = read_message(recv).await.unwrap();
            ev.validate().expect("ServerEvent valid");
            if ev.request_id().map(RequestId::get) == Some(expected_id) {
                return ev;
            }
        }
    }

    // Verify ListWindows + Attach + SetWindowViewport + Activate all pass `ServerEvent::validate()`.
    write_message(
        &mut link.control.send,
        &ControlRequest {
            id: RequestId::new(11).unwrap(),
            command: Command::ListWindows,
        },
    )
    .await
    .unwrap();
    let list_ev = recv_reply(&mut link.control.recv, 11).await;
    if let ServerEvent::Windows { windows, .. } = list_ev
        && let Some(first_win) = windows.first()
    {
        write_message(
            &mut link.control.send,
            &ControlRequest {
                id: RequestId::new(12).unwrap(),
                command: Command::Attach {
                    window_id: first_win.window_id,
                },
            },
        )
        .await
        .unwrap();
        let win_att = recv_reply(&mut link.control.recv, 12).await;
        let ServerEvent::Attached {
            attachment: win_attachment,
            ..
        } = win_att
        else {
            panic!("expected Window Attached, got {win_att:?}");
        };
        write_message(
            &mut link.control.send,
            &ControlRequest {
                id: RequestId::new(13).unwrap(),
                command: Command::SetWindowViewport {
                    workspace: None,
                    attachment: win_attachment.id,
                    size: [800, 600],
                    dpi: 96,
                },
            },
        )
        .await
        .unwrap();
        let vp_ev = recv_reply(&mut link.control.recv, 13).await;
        assert!(matches!(vp_ev, ServerEvent::WindowViewport { .. }));
        write_message(
            &mut link.control.send,
            &ControlRequest {
                id: RequestId::new(14).unwrap(),
                command: Command::Activate {
                    attachment: win_attachment.id,
                },
            },
        )
        .await
        .unwrap();
        let act_ev = recv_reply(&mut link.control.recv, 14).await;
        assert!(matches!(act_ev, ServerEvent::Activation { .. }));
        write_message(
            &mut link.control.send,
            &ControlRequest {
                id: RequestId::new(15).unwrap(),
                command: Command::Detach {
                    attachment: win_attachment.id,
                },
            },
        )
        .await
        .unwrap();
        let det_ev = recv_reply(&mut link.control.recv, 15).await;
        assert!(matches!(det_ev, ServerEvent::Detached { .. }));
    }

    // Negotiate HEVC downlink video and verify a real VideoToolbox HEVC IRAP arrives over QUIC.
    let cfg_video = ControlRequest {
        id: RequestId::new(10).unwrap(),
        command: Command::ConfigureVideo {
            codec: VideoCodec::Hevc,
            persistent_stream: false,
        },
    };
    write_message(&mut link.control.send, &cfg_video)
        .await
        .unwrap();
    let configured = recv_reply(&mut link.control.recv, 10).await;
    assert!(matches!(
        configured,
        ServerEvent::VideoConfigured {
            codec: VideoCodec::Hevc,
            ..
        }
    ));

    // Attach to the live macOS display and verify a real VideoToolbox HEVC IRAP arrives over QUIC.
    let attach_req = ControlRequest {
        id: RequestId::new(1).unwrap(),
        command: Command::AttachDesktop { display_id },
    };
    write_message(&mut link.control.send, &attach_req)
        .await
        .unwrap();
    let attached = recv_reply(&mut link.control.recv, 1).await;
    let ServerEvent::Attached { attachment, .. } = attached else {
        panic!("expected Attached, got {attached:?}");
    };

    let mut media_recv = link.media_receiver();
    let frame = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let packet = media_recv.recv_packet().await.expect("media packet");
            if let MediaPacket::Video(frame) = packet
                && frame.header.attachment == attachment.id
            {
                return frame;
            }
        }
    })
    .await
    .expect("media frame timeout");
    assert_eq!(frame.header.attachment, attachment.id);
    assert_eq!(frame.header.codec, VideoCodec::Hevc);
    assert!(frame.header.keyframe);
    assert!(!frame.h264.is_empty());
    frame.validate().expect("HEVC frame passes wire validation");

    // Detach cleanly.
    let detach_req = ControlRequest {
        id: RequestId::new(2).unwrap(),
        command: Command::Detach {
            attachment: attachment.id,
        },
    };
    write_message(&mut link.control.send, &detach_req)
        .await
        .unwrap();
    let detached: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    assert!(matches!(detached, ServerEvent::Detached { .. }));

    // Verify session-wide Opus10 audio start/stop control handshake over QUIC.
    let start_audio = ControlRequest {
        id: RequestId::new(3).unwrap(),
        command: Command::StartAppAudio {
            attachment: SESSION_AUDIO_ATTACHMENT,
            profile: AudioProfile::Opus10,
        },
    };
    write_message(&mut link.control.send, &start_audio)
        .await
        .unwrap();
    let audio_started: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    let ServerEvent::AppAudioStarted {
        attachment: audio_att,
        generation: audio_gen,
        profile: audio_profile,
        ..
    } = audio_started
    else {
        panic!("expected AppAudioStarted, got {audio_started:?}");
    };
    assert_eq!(audio_att, SESSION_AUDIO_ATTACHMENT);
    assert_eq!(audio_profile, AudioProfile::Opus10);

    let stop_audio = ControlRequest {
        id: RequestId::new(4).unwrap(),
        command: Command::StopAppAudio {
            attachment: audio_att,
            generation: audio_gen,
        },
    };
    write_message(&mut link.control.send, &stop_audio)
        .await
        .unwrap();
    let audio_stopped: ServerEvent = read_message(&mut link.control.recv).await.unwrap();
    assert!(matches!(audio_stopped, ServerEvent::AppAudioStopped { .. }));

    drop(link);
    let _ = server_task.await;
    assert!(active_clients.lock().unwrap().is_empty());
    assert!(change_events.load(Ordering::Acquire) >= 2);
}

#[tokio::test]
async fn online_pairing_succeeds_while_another_client_is_connected() {
    let dir = std::env::temp_dir().join(format!(
        "anyremote-macos-concurrent-pair-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let server_id = Identity::generate_server().unwrap();
    let trust = ServerTrust::open_directory(server_id, "macOS Test Host", dir.clone()).unwrap();
    let (_auth, bundle) = trust
        .issue_pairing_bundle("Existing Client", vec!["127.0.0.1:24946".to_owned()])
        .unwrap();
    let existing_client_id = bundle.identity;

    let mut host = MacHostServer::bind("127.0.0.1:0".parse().unwrap(), trust.clone())
        .expect("bind MacHostServer");
    let addr = host.local_addr().unwrap();
    let active_clients = host.active_clients_handle();

    let stop = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let next_conn_id = Arc::new(AtomicU64::new(1));

    let stop_srv = stop.clone();
    let shutdown_srv = shutdown.clone();
    let next_id_srv = next_conn_id.clone();
    let server_task = tokio::spawn(async move {
        host.serve_until_shutdown(stop_srv, shutdown_srv, next_id_srv)
            .await;
    });

    // 1. Keep an authenticated client connected and active.
    let mut existing_link = connect(addr, &existing_client_id)
        .await
        .expect("existing client connect");
    let welcome: ServerEvent = read_message(&mut existing_link.control.recv)
        .await
        .expect("welcome");
    assert!(matches!(welcome, ServerEvent::Welcome { .. }));
    assert_eq!(active_clients.lock().unwrap().len(), 1);

    // 2. While the existing client remains connected, issue a pairing code and pair a new client.
    let issued = trust
        .issue_pairing_code(std::time::Duration::from_secs(60))
        .expect("issue pairing code");
    let paired = anyremote_session::pair_online(
        addr,
        &issued.code,
        Some(trust.server_fingerprint()),
        "Windows Pairing Client",
    )
    .await
    .expect("online pairing must succeed while another client is connected");
    assert_eq!(paired.server_name, "macOS Test Host");

    // 3. The newly paired client can also connect concurrently.
    let mut second_link = connect(addr, &paired.identity)
        .await
        .expect("second client connect");
    let second_welcome: ServerEvent = read_message(&mut second_link.control.recv)
        .await
        .expect("second welcome");
    assert!(matches!(second_welcome, ServerEvent::Welcome { .. }));
    assert_eq!(active_clients.lock().unwrap().len(), 2);

    stop.store(true, Ordering::Release);
    shutdown.notify_waiters();
    let _ = server_task.await;
    drop(existing_link);
    drop(second_link);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn build_welcome_validates_with_and_without_virtual_microphone() {
    for has_virtual_mic in [false, true] {
        let welcome = build_welcome(1, has_virtual_mic);
        welcome
            .validate()
            .expect("Welcome must pass protocol validation regardless of virtual mic presence");
        assert!(matches!(
            welcome,
            ServerEvent::Welcome {
                microphone,
                microphone_session,
                ..
            } if microphone == has_virtual_mic && microphone_session == has_virtual_mic
        ));
    }
}
