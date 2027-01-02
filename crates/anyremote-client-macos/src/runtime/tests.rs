use super::*;

#[test]
fn embedded_client_spawns_snapshots_and_shuts_down_cleanly() {
    let cfg = MacClientConfig {
        address: "127.0.0.1:24946".parse().unwrap(),
        identity_path: PathBuf::from("/nonexistent/identity.json"),
        device_name: Some("MacBook-Test".into()),
        modifier_policy: ModifierPolicy::SwapCommandAndControl,
        auto_reconnect: false,
        microphone_device_id: None,
    };
    let client = MacEmbeddedClient::spawn(cfg, |_| {}).unwrap();
    assert!(client.is_alive());
    let snap = client.snapshot();
    assert!(!snap.connected);
    assert!(snap.windows.is_empty());
    drop(client);
}

#[test]
fn desktop_to_window_and_reopen_desktop_switch_cleanly_in_client_core() {
    use anyremote_client_core::core::Effect;
    use anyremote_session::{
        CleanupResult, DisplayInfo, InputDesktopState, RequestId, ServerEvent, ViewInfo,
        ViewTarget, WindowInfo, WindowsSessionInfo, WindowsSessionState,
    };

    let mut core = ClientCore::new(None);
    let now = Instant::now();
    core.connect(1).unwrap();
    core.on_connected();
    let _ = core.take_effects();

    let display = DisplayInfo {
        display_id: 1,
        name: "Primary".into(),
        revision: 1,
        bounds: [0, 0, 1920, 1080],
        dpi: 96,
        primary: true,
    };
    let window = WindowInfo {
        window_id: 77,
        app_id: 10,
        role: anyremote_session::WindowRole::Independent,
        parent_window_id: None,
        title: "Notepad".into(),
        app_name: Some("Notepad".into()),
        app_group_id: None,
        process_id: 1000,
        process_start_time: None,
        dpi: 96,
        monitor_dpi: 96,
        geometry: anyremote_session::Geometry {
            window: [100, 100, 900, 700],
            client: [100, 132, 900, 700],
            capture_origin: [100, 100],
            layout_revision: 1,
            position_revision: 1,
            input_revision: 1,
        },
        visible: true,
        enabled: true,
        minimized: false,
        foreground: true,
        frame: None,
        mode: None,
        transient_popup: false,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
    };

    // Simulate connected Windows host with Desktop display 1 and Window 77.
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
        now,
    )
    .unwrap();
    core.server(
        ServerEvent::InputDesktopChanged {
            revision: 1,
            state: InputDesktopState::DefaultActive,
        },
        now,
    )
    .unwrap();
    core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
        .unwrap();
    core.displays.push(display.clone());
    core.windows.push(window.clone());
    core.connection_id = Some(1);
    let _ = core.take_effects();

    // 1. Open Desktop mode -> emits AttachDesktop(1).
    core.select_target(100, Some(SelectionTarget::Desktop(1)), now)
        .unwrap();
    let req = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(r) => Some(r),
            _ => None,
        })
        .expect("AttachDesktop emitted");
    assert!(matches!(
        req.command,
        Command::AttachDesktop { display_id: 1 }
    ));
    let desktop_att = Attachment {
        id: 11,
        connection_id: 1,
        target: ViewTarget::Desktop { display_id: 1 },
    };
    core.server(
        ServerEvent::Attached {
            request_id: req.id,
            attachment: desktop_att.clone(),
            view: ViewInfo::Desktop(display.clone()),
            selected: true,
        },
        now,
    )
    .unwrap();
    let _ = core.take_effects();
    assert!(core.is_desktop());

    // 2. While Desktop mode is open, switching directly to Window 77 via select_target
    // detaches Desktop(11) first, then attaches Window(77).
    core.select_target(101, Some(SelectionTarget::Window(77)), now)
        .unwrap();
    let detach_req = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(r) => Some(r),
            _ => None,
        })
        .expect("Detach Desktop emitted");
    assert!(matches!(
        detach_req.command,
        Command::Detach { attachment: 11 }
    ));
    core.server(
        ServerEvent::Detached {
            request_id: detach_req.id,
            attachment: 11,
            cleanup: CleanupResult::Complete,
        },
        now,
    )
    .unwrap();
    let attach_win_req = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(r) => Some(r),
            _ => None,
        })
        .expect("Attach Window emitted after Desktop detach");
    assert!(matches!(
        attach_win_req.command,
        Command::Attach { window_id: 77 }
    ));
    let win_att = Attachment {
        id: 12,
        connection_id: 1,
        target: ViewTarget::Window {
            window_id: 77,
            app_id: 10,
        },
    };
    core.server(
        ServerEvent::Attached {
            request_id: attach_win_req.id,
            attachment: win_att,
            view: ViewInfo::Window(window),
            selected: true,
        },
        now,
    )
    .unwrap();
    let _ = core.take_effects();
    assert!(!core.is_desktop());
    assert_eq!(core.attachment.as_ref().map(|a| a.id), Some(12));

    // 3. Detach Window(12) via select_target(None), then re-open Desktop(1).
    core.select_target(102, None, now).unwrap();
    let detach_win = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(r) => Some(r),
            _ => None,
        })
        .expect("Detach Window emitted");
    core.server(
        ServerEvent::Detached {
            request_id: detach_win.id,
            attachment: 12,
            cleanup: CleanupResult::Complete,
        },
        now,
    )
    .unwrap();
    let _ = core.take_effects();
    assert!(core.attachment.is_none());
    assert!(core.retained.is_empty());

    core.select_target(103, Some(SelectionTarget::Desktop(1)), now)
        .unwrap();
    let reopen_req = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(r) => Some(r),
            _ => None,
        })
        .expect("Re-open AttachDesktop emitted");
    assert!(matches!(
        reopen_req.command,
        Command::AttachDesktop { display_id: 1 }
    ));
    assert_ne!(reopen_req.id, RequestId::new(1).unwrap());
}

#[test]
fn reconnect_backoff_grows_exponentially_and_caps_at_30_seconds() {
    assert_eq!(reconnect_backoff_delay(0), Duration::from_secs(1));
    assert_eq!(reconnect_backoff_delay(1), Duration::from_secs(2));
    assert_eq!(reconnect_backoff_delay(2), Duration::from_secs(4));
    assert_eq!(reconnect_backoff_delay(3), Duration::from_secs(8));
    assert_eq!(reconnect_backoff_delay(4), Duration::from_secs(15));
    assert_eq!(reconnect_backoff_delay(5), Duration::from_secs(30));
    assert_eq!(reconnect_backoff_delay(99), Duration::from_secs(30));
}
