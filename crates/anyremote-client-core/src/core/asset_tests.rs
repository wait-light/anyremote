use super::*;
use anyremote_session::{WindowAsset, WindowAssetKind, WindowRole};

fn catalog() -> ClientCore {
    let mut core = tests::active();
    core.connection_id = Some(1);
    core.attachment = None;
    core
}

fn read(core: &mut ClientCore, id: u64, now: Instant) -> RequestId {
    let wire = core
        .control(
            id,
            Command::ReadWindowAsset {
                window_id: 20,
                kind: WindowAssetKind::Icon,
            },
            now,
        )
        .unwrap();
    RequestId::new(wire).unwrap()
}

fn reply(request_id: RequestId, window_id: u64) -> ServerEvent {
    ServerEvent::WindowAsset {
        request_id,
        window_id,
        asset: WindowAsset::Unavailable(WindowAssetKind::Icon),
    }
}

#[test]
fn attention_reaches_authorized_catalog_windows_once_and_respects_authority() {
    let mut core = catalog();
    let window = Attachment {
        id: 7,
        connection_id: 1,
        target: ViewTarget::Window {
            app_id: 1,
            window_id: 20,
        },
    };
    let flash = |core: &mut ClientCore, window_id: u64| {
        core.server(ServerEvent::WindowAttention { window_id }, Instant::now())
            .unwrap();
        core.take_effects()
            .into_iter()
            .filter(|effect| {
                matches!(
                    effect,
                    Effect::WindowAttention {
                        connection_id: 1,
                        window_id: wid
                    } if *wid == window_id
                )
            })
            .count()
    };
    // Authorized unmapped catalog roots also emit attention so the taskbar
    // launcher icon and preview strip can reflect remote flashing.
    assert_eq!(flash(&mut core, 20), 1);
    // Unknown window IDs outside the authorized catalog are ignored.
    assert_eq!(flash(&mut core, 999), 0);
    // Mapped catalog roots continue to emit attention once.
    core.retained.insert(7, window);
    assert_eq!(flash(&mut core, 20), 1);
    // Dropping input-desktop authority suppresses all attention events.
    core.input_desktop = None;
    assert_eq!(flash(&mut core, 20), 0);
    assert!(core.take_effects().is_empty());
}

#[test]
fn directory_read_without_attachment_requires_matching_window_and_kind() {
    let mut core = catalog();
    let now = Instant::now();
    let wire = read(&mut core, 1, now);
    core.server(reply(wire, 21), now).unwrap();
    assert!(
        core.take_effects()
            .into_iter()
            .any(|e| matches!(e, Effect::SelectionResult(1, Err(_))))
    );
    let wire = read(&mut core, 2, now);
    core.server(reply(wire, 20), now).unwrap();
    assert!(core.take_effects().into_iter().any(|e| matches!(
        e,
        Effect::WindowAsset {
            id: 2,
            connection_id: 1,
            window_id: 20,
            ..
        }
    )));
    assert!(core.attachment.is_none());
}

#[test]
fn losing_a_directory_root_invalidates_pending_read_even_if_it_returns() {
    let mut core = catalog();
    let now = Instant::now();
    let wire = read(&mut core, 3, now);
    let mut member = core.windows[0].clone();
    member.role = WindowRole::Owned;
    member.parent_window_id = Some(21);
    core.update_window(&member);
    core.update_window(&crate::test_support::window(false, 2));
    core.server(reply(wire, 20), now).unwrap();
    let effects = core.take_effects();
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::SelectionResult(3, Err(_))))
            .count(),
        1
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::WindowAsset { .. }))
    );
}

#[test]
fn asset_timeout_is_local_and_late_observation_cannot_consume_control_request() {
    let mut core = catalog();
    let now = Instant::now();
    let expired = read(&mut core, 4, now);
    let later = now + Duration::from_secs(10);
    core.timeout(later).unwrap();
    assert!(core.connected());
    assert_eq!(
        core.take_effects()
            .iter()
            .filter(|e| matches!(e, Effect::SelectionResult(4, Err(_))))
            .count(),
        1
    );
    let status = RequestId::new(core.control(5, Command::Status, later).unwrap()).unwrap();
    core.server(reply(expired, 20), later).unwrap();
    core.server(reply(status, 20), later).unwrap();
    assert_eq!(core.pending_count(), 1);
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::WindowAsset { .. }))
    );
}

#[test]
fn control_timeout_terminates_younger_asset_exactly_once() {
    let mut core = catalog();
    let now = Instant::now();
    core.control(1, Command::Status, now).unwrap();
    read(&mut core, 2, now + Duration::from_secs(2));
    core.timeout(now + Duration::from_secs(10)).unwrap();
    core.on_disconnected("reset").unwrap();
    assert_eq!(
        core.take_effects()
            .iter()
            .filter(|e| matches!(e, Effect::SelectionResult(2, Err(_))))
            .count(),
        1
    );
    assert_eq!(core.pending_count(), 0);
}
