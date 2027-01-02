//! Real macOS end-to-end integration test connecting `MacEmbeddedClient` to
//! `MacHostServer` over QUIC mTLS, verifying automatic HEVC negotiation,
//! VideoToolbox hardware encode -> QUIC -> VideoToolbox hardware HEVC decode,
//! and live `MacViewEvent` input forwarding.

#![cfg(target_os = "macos")]

use anyremote_client_macos::{
    MacClientConfig, MacEmbeddedClient, MacEmbeddedEvent, MacSurfaceId, MacViewEvent,
    ModifierPolicy,
};
use anyremote_host_macos::MacHostServer;
use anyremote_session::{Identity, ServerTrust, generate_identity_pair, media::VideoCodec};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
struct E2eState {
    connected_display: Option<u64>,
    decoded_codec: Option<VideoCodec>,
    decoded_size: Option<[u32; 2]>,
    error: Option<String>,
}

#[test]
fn macos_embedded_client_connects_to_mac_host_server_and_decodes_real_hevc_over_quic() {
    let dir = std::env::temp_dir().join(format!(
        "anyremote-macos-e2e-client-host-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    generate_identity_pair(&dir).expect("generate mTLS identity pair");

    let server_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("server.json")).unwrap()).unwrap();
    let client_id_path = dir.join("client.json");

    let stop = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let next_conn_id = Arc::new(AtomicU64::new(1));
    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);

    let stop_srv = stop.clone();
    let shutdown_srv = shutdown.clone();
    let conn_srv = next_conn_id.clone();
    let server_thread = std::thread::Builder::new()
        .name("anyremote-e2e-host".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("build server tokio runtime");
            rt.block_on(async move {
                let trust = ServerTrust::legacy_identity(server_id);
                let mut host = MacHostServer::bind("127.0.0.1:0".parse().unwrap(), trust)
                    .expect("bind MacHostServer");
                let addr = host.local_addr().expect("host local_addr");
                addr_tx.send(addr).expect("send host addr");
                host.serve_until_shutdown(stop_srv, shutdown_srv, conn_srv)
                    .await;
            });
        })
        .expect("spawn host thread");

    let server_addr = addr_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("receive host addr");

    let shared = Arc::new((Mutex::new(E2eState::default()), Condvar::new()));
    let shared_cb = shared.clone();

    let client = MacEmbeddedClient::spawn(
        MacClientConfig {
            address: server_addr,
            identity_path: client_id_path,
            device_name: Some("MacBook-E2E".into()),
            modifier_policy: ModifierPolicy::SwapCommandAndControl,
            auto_reconnect: false,
            microphone_device_id: None,
        },
        move |event| {
            let (lock, cvar) = &*shared_cb;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            match event {
                MacEmbeddedEvent::Directory(dir) => {
                    if dir.connected
                        && dir.remote_allowed
                        && st.connected_display.is_none()
                        && let Some(disp) = dir.displays.first()
                    {
                        st.connected_display = Some(disp.display_id);
                        cvar.notify_all();
                    }
                }
                MacEmbeddedEvent::DecodedFrame(decoded) => {
                    st.decoded_codec = Some(decoded.header.codec);
                    st.decoded_size = Some(decoded.frame.size);
                    cvar.notify_all();
                }
                MacEmbeddedEvent::Disconnected(reason) => {
                    st.error = Some(reason);
                    cvar.notify_all();
                }
                MacEmbeddedEvent::AttachmentClosed(_)
                | MacEmbeddedEvent::FocusAttachment(_)
                | MacEmbeddedEvent::ClipboardOffer(_)
                | MacEmbeddedEvent::CursorChanged(_)
                | MacEmbeddedEvent::DragFeedback { .. }
                | MacEmbeddedEvent::ImeContextChanged { .. }
                | MacEmbeddedEvent::DisplayChanged => {}
            }
        },
    )
    .expect("spawn MacEmbeddedClient");

    client.connect().expect("start connect");

    // 1. Wait for mTLS handshake + Welcome + live display discovery.
    let display_id = {
        let (lock, cvar) = &*shared;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut st = lock.lock().unwrap();
        while st.connected_display.is_none() && st.error.is_none() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (next, _) = cvar.wait_timeout(st, rem).unwrap();
            st = next;
        }
        assert!(st.error.is_none(), "unexpected disconnect: {:?}", st.error);
        st.connected_display
            .expect("client must discover macOS host display")
    };

    // 2. Attach desktop and wait for real VideoToolbox HEVC encode -> QUIC -> VideoToolbox HEVC decode.
    client.open_display(display_id).expect("open display");

    let (codec, size) = {
        let (lock, cvar) = &*shared;
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut st = lock.lock().unwrap();
        while st.decoded_codec.is_none() && st.error.is_none() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (next, _) = cvar.wait_timeout(st, rem).unwrap();
            st = next;
        }
        assert!(st.error.is_none(), "unexpected disconnect: {:?}", st.error);
        (
            st.decoded_codec
                .expect("client must receive decoded video frame from host"),
            st.decoded_size.expect("decoded frame dimensions"),
        )
    };

    assert_eq!(
        codec,
        VideoCodec::Hevc,
        "client and macOS host must auto-negotiate HEVC"
    );
    assert!(size[0] >= 16 && size[1] >= 16, "valid decoded frame extent");

    // 3. Exercise client -> host input forwarding path (pointer move + IME commit).
    client
        .send_view_event(MacViewEvent::PointerMove {
            surface: MacSurfaceId::new(1),
            surface_px: [64, 64],
            surface_size_px: [0, 0],
        })
        .expect("send pointer move");
    client
        .send_view_event(MacViewEvent::ImeCommit {
            surface: MacSurfaceId::new(1),
            text_utf16: "你好".encode_utf16().collect(),
        })
        .expect("send IME commit");

    // 4. Clean shutdown of both client and host.
    let _ = client.disconnect();
    drop(client);
    stop.store(true, Ordering::Release);
    shutdown.notify_waiters();
    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn macos_host_protocol_launchers_cursor_hittest_and_assets_e2e() {
    use anyremote_session::{
        Command, ControlRequest, RequestId, ServerEvent, WindowAssetKind, WindowHit, connect,
        read_message, write_message,
    };

    let dir =
        std::env::temp_dir().join(format!("anyremote-macos-e2e-proto-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    generate_identity_pair(&dir).expect("generate mTLS identity pair");

    let server_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("server.json")).unwrap()).unwrap();
    let client_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("client.json")).unwrap()).unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let trust = ServerTrust::legacy_identity(server_id);
        let mut host =
            MacHostServer::bind("127.0.0.1:0".parse().unwrap(), trust).expect("bind MacHostServer");
        let addr = host.local_addr().expect("host local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let next_conn_id = Arc::new(AtomicU64::new(1));

        let stop_bg = stop.clone();
        let shutdown_bg = shutdown.clone();
        let srv = tokio::spawn(async move {
            host.serve_until_shutdown(stop_bg, shutdown_bg, next_conn_id)
                .await;
        });

        let link = connect(addr, &client_id).await.expect("QUIC connect");
        let mut ctrl_send = link.control.send;
        let mut ctrl_recv = link.control.recv;

        // 1. Welcome flags
        let welcome: ServerEvent = read_message(&mut ctrl_recv).await.expect("read Welcome");
        welcome.validate().expect("Welcome valid");
        let ServerEvent::Welcome {
            cursor_shape,
            window_mode_control,
            window_close,
            clipboard_sync,
            ..
        } = welcome
        else {
            panic!("expected Welcome");
        };
        assert!(cursor_shape);
        assert!(window_mode_control);
        assert!(window_close);
        assert!(clipboard_sync);

        // Drain initial session/desktop/display events
        for _ in 0..4 {
            let ev: ServerEvent = read_message(&mut ctrl_recv).await.expect("initial event");
            ev.validate().expect("initial event valid");
        }

        async fn send_and_wait_reply(
            ctrl_send: &mut quinn::SendStream,
            ctrl_recv: &mut quinn::RecvStream,
            id: u64,
            command: Command,
        ) -> ServerEvent {
            write_message(
                ctrl_send,
                &ControlRequest {
                    id: RequestId::new(id).unwrap(),
                    command,
                },
            )
            .await
            .expect("write command");
            loop {
                let ev: ServerEvent = read_message(ctrl_recv).await.expect("read event");
                ev.validate().expect("event valid");
                if ev.request_id().map(RequestId::get) == Some(id) {
                    return ev;
                }
            }
        }

        // 2. ListLaunchers -> SearchApplications -> ReadLauncherIcon
        let launchers_ev =
            send_and_wait_reply(&mut ctrl_send, &mut ctrl_recv, 10, Command::ListLaunchers).await;
        let ServerEvent::Launchers {
            launchers,
            launcher_icons,
            app_search,
            ..
        } = launchers_ev
        else {
            panic!("expected Launchers");
        };
        assert!(launcher_icons);
        assert!(app_search);
        if let Some(first) = launchers.first() {
            let search_ev = send_and_wait_reply(
                &mut ctrl_send,
                &mut ctrl_recv,
                11,
                Command::SearchApplications {
                    query: first.label.chars().take(4).collect(),
                },
            )
            .await;
            assert!(matches!(
                search_ev,
                ServerEvent::ApplicationSearchResults { .. }
            ));

            let icon_ev = send_and_wait_reply(
                &mut ctrl_send,
                &mut ctrl_recv,
                12,
                Command::ReadLauncherIcon {
                    launcher_id: first.id.clone(),
                },
            )
            .await;
            let ServerEvent::LauncherIcon { image, .. } = icon_ev else {
                panic!("expected LauncherIcon");
            };
            if let Some(bmp) = image {
                assert!(bmp.width <= 48 && bmp.height <= 48);
                assert_eq!(bmp.rgba.len(), (bmp.width * bmp.height * 4) as usize);
            }
        }

        // 3. SetCursorWatch -> correlated CursorChanged
        let cur_ev = send_and_wait_reply(
            &mut ctrl_send,
            &mut ctrl_recv,
            13,
            Command::SetCursorWatch { enabled: true },
        )
        .await;
        assert!(matches!(cur_ev, ServerEvent::CursorChanged { .. }));

        // 4. WindowHitTest: caption area vs client area
        let cap_ev = send_and_wait_reply(
            &mut ctrl_send,
            &mut ctrl_recv,
            14,
            Command::WindowHitTest {
                detached_feedback: false,
                layout_generation: None,
                presented_landings: false,
                attachment: 1,
                mapping_id: 1,
                window_id: 1,
                point: [200, 12],
            },
        )
        .await;
        let ServerEvent::WindowHitTest {
            hit: cap_hit,
            caption_menu,
            ..
        } = cap_ev
        else {
            panic!("expected WindowHitTest");
        };
        assert_eq!(cap_hit, WindowHit::Caption);
        assert!(caption_menu);

        let cli_ev = send_and_wait_reply(
            &mut ctrl_send,
            &mut ctrl_recv,
            15,
            Command::WindowHitTest {
                detached_feedback: false,
                layout_generation: None,
                presented_landings: false,
                attachment: 1,
                mapping_id: 1,
                window_id: 1,
                point: [200, 200],
            },
        )
        .await;
        let ServerEvent::WindowHitTest {
            hit: cli_hit,
            caption_menu: cli_cap,
            ..
        } = cli_ev
        else {
            panic!("expected WindowHitTest");
        };
        assert_eq!(cli_hit, WindowHit::Client);
        assert!(!cli_cap);

        // 5. ReadWindowAsset on a real discovered window (if any)
        let wins_ev =
            send_and_wait_reply(&mut ctrl_send, &mut ctrl_recv, 16, Command::ListWindows).await;
        if let ServerEvent::Windows { windows, .. } = wins_ev
            && let Some(first_win) = windows.first()
        {
            let asset_ev = send_and_wait_reply(
                &mut ctrl_send,
                &mut ctrl_recv,
                17,
                Command::ReadWindowAsset {
                    window_id: first_win.window_id,
                    kind: WindowAssetKind::Icon,
                },
            )
            .await;
            assert!(matches!(asset_ev, ServerEvent::WindowAsset { .. }));
        }

        drop((ctrl_send, ctrl_recv, link.connection));
        stop.store(true, Ordering::Release);
        shutdown.notify_waiters();
        let _ = srv.await;
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn arc1_clipboard_file_streaming_roundtrips_over_real_quic() {
    use anyremote_session::{
        Server,
        clipboard_sync::{
            ClientStream, StreamOpen, build_virtual_file_entries, serve_local_file,
            stream_remote_file_to_path,
        },
        connect,
    };

    let dir = std::env::temp_dir().join(format!(
        "anyremote-macos-e2e-arc1-file-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    generate_identity_pair(&dir).expect("generate mTLS identity pair");

    let server_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("server.json")).unwrap()).unwrap();
    let client_id: Identity =
        serde_json::from_str(&std::fs::read_to_string(dir.join("client.json")).unwrap()).unwrap();

    // 200 KiB multi-chunk payload (> 3 x 64 KiB chunks)
    let src_file = dir.join("payload.bin");
    let payload: Vec<u8> = (0..200_000usize).map(|i| ((i * 31) & 0xFF) as u8).collect();
    std::fs::write(&src_file, &payload).expect("write source file");
    let (entries, paths) = build_virtual_file_entries(std::slice::from_ref(&src_file));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].size, payload.len() as u64);

    let dest_file = dir.join("received/payload.bin");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let server = Server::bind("127.0.0.1:0".parse().unwrap(), &server_id).expect("bind");
        let addr = server.local_addr().expect("local_addr");
        let src_paths = paths.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let srv = tokio::spawn(async move {
            let link = server.accept().await.expect("accept client");
            let ClientStream::ClipboardSync(mut stream) = ClientStream::accept(&link.connection)
                .await
                .expect("accept ARC1 stream")
            else {
                panic!("expected ARC1 clipboard stream");
            };
            let StreamOpen::FetchFile {
                generation,
                index,
                offset,
            } = stream.read_open().await.expect("read FetchFile open")
            else {
                panic!("expected FetchFile");
            };
            assert_eq!(generation, 7);
            assert_eq!(index, 0);
            serve_local_file(&mut stream, &src_paths[index as usize], offset)
                .await
                .expect("serve file");
            stream.complete();
            // Keep the QUIC server connection alive until the client finishes reading all chunks.
            let _ = done_rx.await;
            drop(link);
            drop(server);
        });

        let link = connect(addr, &client_id).await.expect("connect");
        stream_remote_file_to_path(&link.connection, 7, 0, &dest_file)
            .await
            .expect("stream remote file");
        let received = std::fs::read(&dest_file).expect("read received file");
        assert_eq!(received, payload);

        let _ = done_tx.send(());
        drop(link);
        srv.await.expect("server join");
    });

    let _ = std::fs::remove_dir_all(&dir);
}
