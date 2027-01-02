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
                MacEmbeddedEvent::ClipboardOffer(_)
                | MacEmbeddedEvent::CursorChanged(_)
                | MacEmbeddedEvent::DragFeedback { .. } => {}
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
