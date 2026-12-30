use super::*;
use anyremote_session::{RequestId, media::ViewMapping};
use anyremote_text::{Failure, FailureKind, Reply, Terminal};

const TARGET: Target = Target {
    attachment: 10,
    keyboard_epoch: 2,
    window: 20,
    desktop_revision: None,
};
const AUTH: Option<(u64, u64)> = Some((10, 2));

fn operation(ime: &mut Ime, id: u64) -> Operation {
    let next = ime.next(Some(TARGET), AUTH, None).unwrap();
    ime.sent(id, &next);
    let TextCommand::Apply { operation, .. } = next else {
        panic!("expected edit")
    };
    operation
}
fn snapshot(native: bool) -> Context {
    Context {
        epoch: 3,
        revision: 1,
        hwnd: 42,
        can_insert: true,
        supported: native,
        ..Context::default()
    }
}
fn reply(id: u64, context: Context) -> ServerEvent {
    ServerEvent::TextResult {
        request_id: RequestId::new(id).unwrap(),
        attachment: 10,
        generation: Some(9),
        outcome: Ok(Reply::accepted(context)),
        cleanup: None,
    }
}
fn open(native: bool) -> (Ime, Editor) {
    let mut ime = Ime::default();
    let open = ime.next(Some(TARGET), AUTH, None).unwrap();
    assert!(matches!(open, TextCommand::Open { window_id: 20 }));
    ime.sent(1, &open);
    assert!(ime.editor().is_none());
    ime.server(&reply(1, snapshot(native)));
    let editor = ime.editor().unwrap();
    (ime, editor)
}
fn preedit(text: &str) -> Edit {
    let text = text.encode_utf16().collect::<Vec<_>>();
    Edit::Update(Preedit {
        cursor: text.len() as u32,
        attributes: vec![0; text.len()],
        text,
    })
}
#[test]
fn local_ime_needs_a_writable_current_target_and_desktop_placement() {
    let caret = Some(ImePlacement {
        caret: [8, 8, 8, 24],
        document: [0, 0, 100, 100],
    });
    for desktop_revision in [None, Some(7)] {
        let target = Target {
            desktop_revision,
            ..TARGET
        };
        let mut ime = Ime::default();
        let cmd = ime.next(Some(target), AUTH, Some(1)).unwrap();
        ime.sent(1, &cmd);
        assert!(ime.local_editor(Some(target), caret).is_none());
        ime.server(&reply(
            1,
            Context {
                can_insert: false,
                ..snapshot(false)
            },
        ));
        assert!(ime.local_editor(Some(target), caret).is_none());
        // The same HWND can gain a writable, insert-only field.
        ime.observe(
            &Context {
                revision: 2,
                ..snapshot(false)
            },
            None,
        );
        let editor = ime.local_editor(Some(target), caret).unwrap();
        assert!(!editor.native_composition);
        // Both window and desktop modes remain writable when caret placement is
        // temporarily unavailable, letting native_ime fall back to last_click.
        assert!(ime.local_editor(Some(target), None).is_some());
        assert!(ime.local_editor(None, caret).is_none());
        let other = Target {
            window: target.window + 1,
            ..target
        };
        assert!(ime.local_editor(Some(other), caret).is_none());
    }
}

#[test]
fn serializes_preedit_coalescing_and_partial_commits_without_replaying_text() {
    let (mut ime, editor) = open(true);
    ime.enqueue(editor, Edit::Start);
    assert!(matches!(
        operation(&mut ime, 2),
        Operation::Begin {
            context: 3,
            composition: 1
        }
    ));
    ime.enqueue(editor, preedit("n"));
    ime.enqueue(editor, preedit("ni"));
    ime.enqueue(editor, Edit::Result(vec![0x4f60]));
    ime.enqueue(editor, preedit("h"));
    ime.enqueue(editor, Edit::End);
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
    ime.server(&reply(77, snapshot(true)));
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
    ime.server(&reply(2, snapshot(true)));
    let Operation::Update {
        composition: 1,
        serial: 1,
        preedit,
    } = operation(&mut ime, 3)
    else {
        panic!()
    };
    assert_eq!(preedit.text, vec![110, 105]);
    ime.server(&reply(3, snapshot(true)));
    assert!(
        matches!(operation(&mut ime,4),Operation::Commit{composition:1,serial:2,text} if text==[0x4f60])
    );
    ime.server(&reply(4, snapshot(true)));
    assert!(matches!(
        operation(&mut ime, 5),
        Operation::Begin { composition: 2, .. }
    ));
    ime.server(&reply(5, snapshot(true)));
    assert!(matches!(
        operation(&mut ime, 6),
        Operation::Update {
            composition: 2,
            serial: 1,
            ..
        }
    ));
    ime.server(&reply(6, snapshot(true)));
    assert!(matches!(
        operation(&mut ime, 7),
        Operation::Cancel {
            composition: 2,
            serial: 2
        }
    ));
    ime.server(&reply(7, snapshot(true)));
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
}
#[test]
fn legacy_edit_receives_only_the_committed_string_and_unknown_outcome_is_never_retried() {
    let (mut ime, editor) = open(false);
    ime.enqueue(editor, Edit::Start);
    ime.enqueue(editor, preedit("ni"));
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
    ime.enqueue(editor, Edit::Result(vec![0x4f60]));
    ime.enqueue(editor, Edit::End);
    assert!(
        matches!(operation(&mut ime,2),Operation::Insert{transaction:1,context:3,text} if text==[0x4f60])
    );
    let failure = ServerEvent::TextResult {
        request_id: RequestId::new(2).unwrap(),
        attachment: 10,
        generation: Some(9),
        outcome: Err(Failure::new(FailureKind::OutcomeUnknown, "unknown")),
        cleanup: None,
    };
    assert!(ime.rejected_write(&failure));
    ime.server(&failure);
    assert!(ime.editor().is_none());
    ime.enqueue(editor, Edit::Result(vec![0x4f60]));
    assert!(matches!(
        ime.next(Some(TARGET), AUTH, None),
        Some(TextCommand::Close { generation: 9 })
    ));
    ime.server(&ServerEvent::TextState {
        attachment: 10,
        generation: 9,
        cleanup: CleanupResult::Complete,
    });
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
}
#[test]
fn retired_editor_and_locally_queued_result_cannot_edit_a_new_context() {
    let (mut ime, editor) = open(true);
    ime.enqueue(editor, Edit::Start);
    operation(&mut ime, 2);
    let mut ctx = snapshot(true);
    ctx.terminal = Some(Terminal {
        composition: 1,
        reason: "app_ended".into(),
    });
    ctx.revision += 1;
    ime.enqueue(editor, Edit::Result(vec![65]));
    ime.server(&reply(2, ctx));
    assert_ne!(ime.editor(), Some(editor));
    ime.enqueue(editor, Edit::Result(vec![65]));
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
    assert!(ime.next(None, None, None).is_none());
    let next = Target {
        attachment: 12,
        ..TARGET
    };
    let command = ime.next(Some(next), Some((12, 2)), None).unwrap();
    ime.sent(3, &command);
    ime.server(&reply(3, snapshot(true))); // wrong attachment
    assert!(ime.editor().is_none());
}
#[test]
fn same_lease_surface_switch_waits_for_exact_close_and_cannot_use_old_ack() {
    let (mut ime, editor) = open(true);
    let next = Target {
        window: 21,
        ..TARGET
    };
    let close = ime.next(Some(next), AUTH, None).unwrap();
    assert!(matches!(close, TextCommand::Close { generation: 9 }));
    ime.sent(2, &close);
    assert!(ime.editor().is_none());
    ime.enqueue(editor, Edit::Start);
    ime.server(&ServerEvent::TextState {
        attachment: 10,
        generation: 8,
        cleanup: CleanupResult::Complete,
    });
    assert!(ime.next(Some(next), AUTH, None).is_none());
    ime.server(&ServerEvent::TextState {
        attachment: 10,
        generation: 9,
        cleanup: CleanupResult::Complete,
    });
    let open = ime.next(Some(next), AUTH, None).unwrap();
    assert!(matches!(open, TextCommand::Open { window_id: 21 }));
    ime.sent(3, &open);
    ime.server(&reply(2, snapshot(true)));
    assert!(ime.editor().is_none());
}
#[test]
fn only_matching_presentation_can_position_candidates() {
    let (mut ime, _) = open(true);
    let mut frame = crate::test_support::header(21, 2);
    let ViewMapping::Window {
        geometry, surfaces, ..
    } = &mut frame.mapping
    else {
        panic!()
    };
    geometry.capture_origin = [-200, -100];
    let source = &mut surfaces[0].geometry;
    source.capture_origin = geometry.capture_origin;
    source.window = [-200, -100, -100, 0];
    source.client = [-196, -90, -105, -3];
    let g = TextGeometry {
        position_revision: source.position_revision,
        layout_revision: source.layout_revision,
        input_revision: source.input_revision,
        client: source.client,
        window: source.window,
        dpi: 144,
    };
    let mut ctx = snapshot(true);
    ctx.caret = Some([-188, -80, -188, -56]);
    let observe = |ctx: Context| ServerEvent::TextContext {
        attachment: 10,
        generation: 9,
        window_id: 20,
        geometry: g.clone(),
        context: ctx,
    };
    ime.server(&observe(ctx.clone()));
    assert_eq!(
        ime.placement_in_image(&frame, &[]),
        Some(ImePlacement {
            caret: [12, 20, 12, 44],
            document: [4, 10, 95, 97]
        })
    );
    // Non-geometric WinEvents (such as Notepad updating its window title on
    // the first composition character) advance input_revision before the next
    // video frame arrives; Window-mode caret placement stays valid while
    // position, layout, and bounds still match.
    let mut title_only = g.clone();
    title_only.input_revision += 3;
    ime.server(&ServerEvent::TextContext {
        attachment: 10,
        generation: 9,
        window_id: 20,
        geometry: title_only,
        context: ctx.clone(),
    });
    assert_eq!(
        ime.placement_in_image(&frame, &[]),
        Some(ImePlacement {
            caret: [12, 20, 12, 44],
            document: [4, 10, 95, 97]
        })
    );
    ctx.clipped = true;
    ime.server(&observe(ctx.clone()));
    assert_eq!(ime.placement_in_image(&frame, &[]), None);
    ctx.clipped = false;
    ime.server(&observe(ctx));
    crate::test_support::surfaces(&mut frame)[0]
        .geometry
        .position_revision += 1;
    assert_eq!(ime.placement_in_image(&frame, &[]), None);
}

#[test]
fn desktop_caret_stays_on_the_presented_monitor_and_original_foreground_editor() {
    let mut w = crate::test_support::window(true, 7);
    w.geometry.client = [-1800, -160, -1400, 120];
    w.geometry.window = [-1808, -190, -1392, 128];
    w.dpi = 144;
    let mut frame = crate::test_support::header(5, 7);
    frame.size = [1920, 1080];
    frame.mapping = ViewMapping::Desktop {
        display_id: 4,
        revision: 9,
        bounds: [-1920, -200, 0, 880],
        dpi: 144,
    };
    let target = Target {
        desktop_revision: Some(7),
        ..TARGET
    };
    let mut ime = Ime::default();
    ime.next(Some(target), AUTH, Some(5)).unwrap();
    let open = TextCommand::OpenDesktop {
        window_id: 20,
        mapping_id: 5,
        input_revision: 7,
    };
    ime.sent(1, &open);
    ime.server(&reply(1, snapshot(true)));
    let mut ctx = snapshot(true);
    ctx.caret = Some([-1775, -124, -1775, -103]);
    let event = ServerEvent::TextContext {
        attachment: 10,
        generation: 9,
        window_id: 20,
        geometry: TextGeometry {
            position_revision: w.geometry.position_revision,
            layout_revision: w.geometry.layout_revision,
            input_revision: 7,
            window: w.geometry.window,
            client: w.geometry.client,
            dpi: 144,
        },
        context: ctx,
    };
    ime.server(&event);
    let expected = Some(ImePlacement {
        caret: [145, 76, 145, 97],
        document: [120, 40, 520, 320],
    });
    let placement = |windows: &[WindowInfo]| ime.placement_in_image(&frame, windows);
    assert_eq!(placement(std::slice::from_ref(&w)), expected);
    assert_eq!(placement(&[w.clone(), w.clone()]), None);
    w.foreground = false;
    assert_eq!(placement(std::slice::from_ref(&w)), None);
    w.foreground = true;
    // Title-only input_revision drift keeps desktop placement valid without
    // tearing down an active IME composition.
    w.geometry.input_revision += 1;
    assert_eq!(placement(std::slice::from_ref(&w)), expected);
    // Moving off-display invalidates desktop placement.
    w.geometry.client = [100, 100, 500, 400];
    assert_eq!(placement(std::slice::from_ref(&w)), None);
    // Maximized/partially overflowing window intersecting the display stays eligible.
    w.geometry.client = [-1933, -213, 13, 893];
    w.geometry.window = [-1933, -213, 13, 893];
    assert!(desktop_window(&frame, std::slice::from_ref(&w)).is_some());
    // Owned dialogs inside desktop mode are also eligible.
    w.role = WindowRole::Owned;
    assert!(desktop_window(&frame, std::slice::from_ref(&w)).is_some());
    // Switching foreground to a different window closes the previous lease.
    let next_target = Target {
        window: target.window + 1,
        ..target
    };
    assert_eq!(
        ime.next(Some(next_target), AUTH, Some(6)),
        Some(TextCommand::Close { generation: 9 })
    );
    assert!(ime.editor().is_none());
}

#[test]
fn desktop_open_uses_bounded_backoff_for_transient_stale_context() {
    let start = Instant::now();
    let target = Target {
        desktop_revision: Some(7),
        ..TARGET
    };
    let mut ime = Ime::default();
    let open = ime.next_at(Some(target), AUTH, Some(17), start).unwrap();
    assert_eq!(
        open,
        TextCommand::OpenDesktop {
            window_id: 20,
            mapping_id: 17,
            input_revision: 7
        }
    );
    ime.sent(1, &open);
    ime.server_at(
        &ServerEvent::TextResult {
            request_id: RequestId::new(1).unwrap(),
            attachment: 10,
            generation: None,
            outcome: Err(Failure::new(
                FailureKind::StaleContext,
                "stale presentation",
            )),
            cleanup: None,
        },
        start,
    );
    assert!(ime.next_at(Some(target), AUTH, Some(17), start).is_none());
    let wake = ime.deadline().expect("desktop retry scheduled");
    let retry = ime.next_at(Some(target), AUTH, Some(18), wake).unwrap();
    assert_eq!(
        retry,
        TextCommand::OpenDesktop {
            window_id: 20,
            mapping_id: 18,
            input_revision: 7
        }
    );
    // Title-only input_revision advance keeps the same target identity without
    // forcing a close while the desktop lease is active.
    ime.sent(2, &retry);
    ime.server_at(&reply(2, snapshot(true)), wake);
    let updated_rev = Target {
        desktop_revision: Some(8),
        ..target
    };
    assert!(
        ime.next_at(Some(updated_rev), AUTH, Some(19), wake)
            .is_none()
    );
    assert!(ime.local_editor(Some(updated_rev), None).is_some());
}

#[test]
fn deterministic_pre_mutation_rejection_recovers_without_bricking_lease() {
    let (mut ime, editor) = open(true);
    ime.enqueue(editor, Edit::Start);
    let _ = operation(&mut ime, 2);

    // Focus moved to another editor inside the same window before Begin landed.
    let mut fresh = snapshot(true);
    fresh.epoch = 4;
    fresh.revision = 2;
    let stale_reply = ServerEvent::TextResult {
        request_id: RequestId::new(2).unwrap(),
        attachment: 10,
        generation: Some(9),
        outcome: Ok(Reply::rejected(
            Failure::new(FailureKind::StaleContext, "focus changed before begin"),
            fresh,
        )),
        cleanup: None,
    };
    ime.server(&stale_reply);

    // Lease stays alive (no Close emitted) and immediately adopts epoch 4.
    assert!(ime.next(Some(TARGET), AUTH, None).is_none());
    let recovered = ime.editor().expect("lease stays usable after StaleContext");
    assert_ne!(recovered, editor);
    ime.enqueue(recovered, Edit::Start);
    assert!(matches!(
        operation(&mut ime, 3),
        Operation::Begin {
            context: 4,
            composition: 2
        }
    ));
}

#[test]
fn window_mode_accepts_caret_inside_custom_titlebar_within_outer_bounds() {
    let (mut ime, _) = open(true);
    let mut frame = crate::test_support::header(21, 2);
    frame.size = [800, 600];
    let ViewMapping::Window {
        geometry, surfaces, ..
    } = &mut frame.mapping
    else {
        panic!()
    };
    geometry.capture_origin = [100, 100];
    let source = &mut surfaces[0].geometry;
    source.capture_origin = geometry.capture_origin;
    source.window = [100, 100, 900, 700];
    source.client = [108, 140, 892, 692];
    let g = TextGeometry {
        position_revision: source.position_revision,
        layout_revision: source.layout_revision,
        input_revision: source.input_revision,
        client: source.client,
        window: source.window,
        dpi: 192,
    };
    // Search box inside DWM-extended titlebar above client.top (140) but inside window.top (100).
    let mut ctx = snapshot(true);
    ctx.caret = Some([320, 112, 322, 136]);
    ime.server(&ServerEvent::TextContext {
        attachment: 10,
        generation: 9,
        window_id: 20,
        geometry: g,
        context: ctx,
    });
    assert_eq!(
        ime.placement_in_image(&frame, &[]),
        Some(ImePlacement {
            caret: [220, 12, 222, 36],
            document: [8, 40, 792, 592],
        })
    );
}

#[test]
fn active_target_tracks_open_and_opening_leases_only() {
    let mut ime = Ime::default();
    assert_eq!(ime.active_target(), None);

    let cmd = ime.next(Some(TARGET), AUTH, None).unwrap();
    ime.sent(1, &cmd);
    assert_eq!(ime.active_target(), Some(TARGET));

    ime.server(&reply(1, snapshot(true)));
    assert_eq!(ime.active_target(), Some(TARGET));

    // Closing the lease immediately clears active_target so KeepOpen won't revive it.
    let close = ime.next(None, AUTH, None).unwrap();
    assert!(matches!(close, TextCommand::Close { generation: 9 }));
    assert_eq!(ime.active_target(), None);
}

#[test]
fn transient_window_open_busy_retries_with_bounded_backoff_and_recovers() {
    let start = Instant::now();
    let mut ime = Ime::default();
    let cmd = ime.next_at(Some(TARGET), AUTH, None, start).unwrap();
    assert!(matches!(cmd, TextCommand::Open { window_id: 20 }));
    ime.sent(1, &cmd);
    ime.server_at(
        &ServerEvent::TextResult {
            request_id: RequestId::new(1).unwrap(),
            attachment: 10,
            generation: None,
            outcome: Err(Failure::new(
                FailureKind::Busy,
                "window changed during observation",
            )),
            cleanup: None,
        },
        start,
    );
    // Before backoff elapses, next_at waits and exposes a wake deadline.
    let wake = ime.deadline().expect("transient Busy schedules retry");
    assert!(ime.is_opening_or_retrying());
    assert!(wake > start);
    assert!(ime.next_at(Some(TARGET), AUTH, None, start).is_none());

    // Once the deadline arrives, Open retries and succeeds cleanly.
    let retry = ime.next_at(Some(TARGET), AUTH, None, wake).unwrap();
    assert!(matches!(retry, TextCommand::Open { window_id: 20 }));
    ime.sent(2, &retry);
    assert!(ime.is_opening_or_retrying());
    ime.server_at(&reply(2, snapshot(true)), wake);
    assert!(ime.editor().is_some());
    assert!(!ime.is_opening_or_retrying());
    assert!(ime.deadline().is_none());

    // Pre-mutation Err(Busy) on Apply must not brick the live lease.
    let editor = ime.editor().unwrap();
    ime.enqueue(editor, Edit::Start);
    let apply = ime.next_at(Some(TARGET), AUTH, None, wake).unwrap();
    ime.sent(3, &apply);
    ime.server_at(
        &ServerEvent::TextResult {
            request_id: RequestId::new(3).unwrap(),
            attachment: 10,
            generation: Some(9),
            outcome: Err(Failure::new(
                FailureKind::Busy,
                "window changed during observation",
            )),
            cleanup: None,
        },
        wake,
    );
    assert!(ime.editor().is_some());
    assert!(ime.editor().unwrap() != editor);
}

#[test]
fn text_result_reply_on_same_epoch_preserves_verified_caret_placement() {
    let (mut ime, _) = open(true);
    let mut frame = crate::test_support::header(21, 2);
    let ViewMapping::Window { surfaces, .. } = &mut frame.mapping else {
        panic!()
    };
    let source = &surfaces[0].geometry;
    let g = TextGeometry {
        position_revision: source.position_revision,
        layout_revision: source.layout_revision,
        input_revision: source.input_revision,
        client: source.client,
        window: source.window,
        dpi: 192,
    };
    let mut ctx = snapshot(true);
    ctx.caret = Some([
        source.client[0] + 20,
        source.client[1] + 20,
        source.client[0] + 22,
        source.client[1] + 44,
    ]);
    ime.server(&ServerEvent::TextContext {
        attachment: 10,
        generation: 9,
        window_id: 20,
        geometry: g,
        context: ctx,
    });
    let before = ime
        .placement_in_image(&frame, &[])
        .expect("initial placement");

    // Simulate a TextResult(Apply) reply whose caret was stripped by the host
    // and whose revision advanced before the companion TextContext arrives.
    let mut reply_ctx = snapshot(true);
    reply_ctx.revision = 2;
    reply_ctx.caret = None;
    ime.observe(&reply_ctx, None);
    assert_eq!(ime.placement_in_image(&frame, &[]), Some(before));

    // A new editor epoch clears stale placement until the new TextContext arrives.
    let mut next_epoch = snapshot(true);
    next_epoch.epoch = 4;
    next_epoch.revision = 1;
    ime.observe(&next_epoch, None);
    assert_eq!(ime.placement_in_image(&frame, &[]), None);
}
