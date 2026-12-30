use super::*;

fn search(core: &mut ClientCore, id: u64, now: Instant) -> Result<RequestId> {
    let wire = core.control(
        id,
        Command::SearchApplications {
            query: "Desk".into(),
        },
        now,
    )?;
    Ok(RequestId::new(wire).unwrap())
}

fn results(request_id: RequestId, name: &str) -> ServerEvent {
    ServerEvent::ApplicationSearchResults {
        request_id,
        applications: vec![LauncherInfo {
            id: name.into(),
            label: "Desk".into(),
        }],
        truncated: false,
    }
}

fn launched(request_id: RequestId, launcher: Option<&str>) -> ServerEvent {
    ServerEvent::AppLaunched {
        request_id,
        app: AppInfo {
            app_id: 17,
            launcher_id: launcher.map(str::to_owned),
            label: "Desk".into(),
            process_id: None,
            state: anyremote_session::AppState::Running,
        },
        workspace_origin: [0, 0],
    }
}

#[test]
fn app_exit_retains_the_host_instance_connection_and_exit_status() {
    let mut core = tests::active();
    core.server(
        ServerEvent::AppExited {
            app_id: 17,
            exit_code: Some(23),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.take_effects().iter().any(|effect| matches!(
        effect,
        Effect::AppExited {
            connection_id: 1,
            app_id: 17,
            exit_code: Some(23)
        }
    )));
}

#[test]
fn a_search_only_authorizes_the_latest_matching_reply_on_its_grant() {
    let mut core = tests::active();
    let now = Instant::now();
    let icon = || Command::ReadLauncherIcon {
        launcher_id: "Desk.b".into(),
    };
    let launch = || DesktopAction::Launch("Desk.b".into());
    assert!(search(&mut core, 1, now).is_err());
    core.app_search = true;
    let older = search(&mut core, 1, now).unwrap();
    let newer = search(&mut core, 2, now).unwrap();
    core.server(results(older, "Desk.a"), now).unwrap();
    assert!(core.desktop_action(3, 1, launch(), None, now).is_err());
    core.server(results(newer, "Desk.b"), now).unwrap();
    assert!(core.take_effects().iter().any(|e| matches!(
        e,
        Effect::ApplicationSearchResults {
            id: 2,
            connection_id: 1,
            ..
        }
    )));
    assert!(core.control(3, icon(), now).is_err());
    core.launcher_icons = true;
    let request = RequestId::new(core.control(3, icon(), now).unwrap()).unwrap();
    core.server(
        ServerEvent::LauncherIcon {
            request_id: request,
            launcher_id: "Desk.a".into(),
            image: None,
        },
        now,
    )
    .unwrap();
    assert!(
        core.take_effects()
            .iter()
            .any(|e| matches!(e, Effect::SelectionResult(3, Err(_))))
    );
    core.desktop_action(4, 1, launch(), None, now).unwrap();
    let wire = RequestId::new(core.wire).unwrap();
    core.server(launched(wire, Some("Desk.b")), now).unwrap();
    assert!(
        core.take_effects()
            .iter()
            .any(|e| matches!(e, Effect::AppLaunched {
        id: 4, connection_id: 1, app } if app.app_id == 17))
    );
    core.revoke_intent().unwrap();
    assert!(core.control(5, icon(), now).is_err());
    assert!(core.desktop_action(5, 1, launch(), None, now).is_err());
}

#[test]
fn subsequent_search_queries_do_not_abort_disclosed_launcher_icon_reads() {
    let mut core = tests::active();
    let now = Instant::now();
    core.app_search = true;
    core.launcher_icons = true;

    let first_search = search(&mut core, 1, now).unwrap();
    core.server(results(first_search, "Desk.a"), now).unwrap();
    let _ = core.take_effects();

    // Start reading Desk.a's icon, then immediately type the next search character.
    let icon_wire = RequestId::new(
        core.control(
            2,
            Command::ReadLauncherIcon {
                launcher_id: "Desk.a".into(),
            },
            now,
        )
        .unwrap(),
    )
    .unwrap();
    let second_search = search(&mut core, 3, now).unwrap();
    core.server(results(second_search, "Desk.b"), now).unwrap();

    // The in-flight Desk.a icon reply must complete instead of being aborted.
    core.server(
        ServerEvent::LauncherIcon {
            request_id: icon_wire,
            launcher_id: "Desk.a".into(),
            image: None,
        },
        now,
    )
    .unwrap();
    assert!(core.take_effects().iter().any(|e| matches!(
        e,
        Effect::LauncherIcon {
            id: 2,
            connection_id: 1,
            launcher_id,
            ..
        } if launcher_id == "Desk.a"
    )));

    // Desk.a can still have its icon read on Backspace before a new reply lands,
    // while launching still requires the latest confirmed search grant.
    assert!(
        core.control(
            4,
            Command::ReadLauncherIcon {
                launcher_id: "Desk.a".into(),
            },
            now,
        )
        .is_ok()
    );
    assert!(
        core.desktop_action(5, 1, DesktopAction::Launch("Desk.a".into()), None, now)
            .is_err()
    );
}

#[test]
fn path_launch_validates_permissions_target_and_grant_lifetime() {
    let mut core = tests::active();
    let now = Instant::now();
    let launch = || DesktopAction::LaunchExecutable(r"C:\Apps\项目\Writer.exe".into());
    assert!(core.desktop_action(1, 1, launch(), None, now).is_err());
    core.launch_by_path = true;
    assert!(core.desktop_action(1, 2, launch(), None, now).is_err());
    assert!(
        core.desktop_action(
            1,
            1,
            DesktopAction::LaunchExecutable("Writer.exe".into()),
            None,
            now
        )
        .is_err()
    );
    core.desktop_action(1, 1, launch(), None, now).unwrap();
    core.server(
        launched(RequestId::new(core.wire).unwrap(), Some("Other")),
        now,
    )
    .unwrap();
    assert!(core.apps.is_empty());
    assert!(
        core.take_effects()
            .iter()
            .any(|e| matches!(e, Effect::SelectionResult(1, Err(_))))
    );
    core.desktop_action(2, 1, launch(), None, now).unwrap();
    let wire = RequestId::new(core.wire).unwrap();
    core.revoke_intent().unwrap();
    core.server(launched(wire, None), now).unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::AppLaunched { .. }))
    );
    core.desktop_action(3, 1, launch(), None, now).unwrap();
    core.server(launched(RequestId::new(core.wire).unwrap(), None), now)
        .unwrap();
    assert!(
        core.take_effects()
            .iter()
            .any(|e| matches!(e, Effect::AppLaunched { id: 3, .. }))
    );
    core.desktop_action(4, 1, DesktopAction::CloseApp(17), None, now)
        .unwrap();
    // The attached external window is not a Host-managed process.
    assert!(
        core.desktop_action(5, 1, DesktopAction::CloseApp(1), None, now)
            .is_err()
    );
}

#[test]
fn timed_out_catalog_operations_do_not_end_an_active_view() {
    let mut core = tests::active();
    let now = Instant::now();
    core.app_search = true;
    core.launch_by_path = true;
    let stale = search(&mut core, 1, now).unwrap();
    core.desktop_action(
        2,
        1,
        DesktopAction::LaunchExecutable(r"C:\apps\desk.exe".into()),
        None,
        now,
    )
    .unwrap();
    core.timeout(now + Duration::from_secs(10)).unwrap();
    assert!(core.connected());
    assert!(core.attachment.is_some());
    let status = RequestId::new(
        core.control(3, Command::Status, now + Duration::from_secs(11))
            .unwrap(),
    )
    .unwrap();
    for misdirected in [
        results(stale, "Desk"),
        results(status, "Desk"),
        launched(status, None),
    ] {
        core.server(misdirected, now + Duration::from_secs(11))
            .unwrap();
    }
    assert_eq!(core.pending_count(), 1);
    assert!(core.search_results.is_empty());
    assert!(core.apps.is_empty());
}

#[test]
fn launch_from_the_directory_sends_workspace_without_an_open_view() {
    let mut core = tests::active();
    core.attachment = None;
    core.launch_by_path = true;
    core.launchers.push(anyremote_session::LauncherInfo {
        id: "native".into(),
        label: "Native".into(),
    });
    let workspace = anyremote_session::ViewerWorkspace {
        anchor_origin: [0, 0],
        monitors: vec![anyremote_session::WorkspaceMonitor {
            bounds: [0, 0, 3840, 2160],
            work: [0, 0, 3840, 2064],
            dpi: 192,
        }],
    };
    for (i, action) in [
        DesktopAction::Launch("native".into()),
        DesktopAction::LaunchExecutable(r"C:\Apps\Writer.exe".into()),
    ]
    .into_iter()
    .enumerate()
    {
        core.desktop_action(
            1 + i as u64,
            1,
            action,
            Some(workspace.clone()),
            Instant::now(),
        )
        .unwrap();
        assert!(core.take_effects().iter().any(|e| matches!(e,
            Effect::Control(ControlRequest { command: Command::LaunchApp { workspace: Some(w), .. } | Command::LaunchExecutable { workspace: Some(w), .. }, .. })
            if w == &workspace)));
        assert!(core.attachment.is_none());
    }
}
