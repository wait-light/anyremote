use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewAction {
    OpenWindow(u64),
    Select(u64),
    Close(u64),
}

#[derive(Clone, Copy)]
pub(super) struct ViewRequest {
    action: ViewAction,
    generation: u64,
    desktop_revision: u64,
}

impl ClientCore {
    pub fn releasing_view(&self) -> bool {
        matches!(self.lease, LeaseState::Releasing { .. })
    }
    pub fn closing_view(&self, attachment: u64) -> bool {
        self.pending.values().any(|p| {
            p.view
                .is_some_and(|v| v.action == ViewAction::Close(attachment))
        })
    }
    pub fn view_transition(&self) -> bool {
        self.pending.values().any(|pending| pending.view.is_some())
    }
    pub fn input_view_changing(&self) -> bool {
        self.pending
            .values()
            .any(|p| match p.view.map(|view| view.action) {
                Some(ViewAction::Select(_)) => true,
                Some(ViewAction::Close(id)) => self.attachment.as_ref().is_some_and(|a| a.id == id),
                _ => false,
            })
    }

    pub fn accepts_view_frame(&self, header: &anyremote_session::media::VideoHeader) -> bool {
        self.remote_allowed()
            && self.retained.get(&header.attachment).is_some_and(|a| {
                Some(a.connection_id) == self.connection_id
                    && header.mapping.matches_target(a.target)
            })
    }

    pub fn request_view_keyframe(&mut self, attachment: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        ensure!(self.retained.contains_key(&attachment), "view has retired");
        self.control(0, Command::RequestKeyframe { attachment }, now)?;
        Ok(())
    }

    pub fn request_view(
        &mut self,
        id: u64,
        connection: u64,
        action: ViewAction,
        now: Instant,
    ) -> Result<()> {
        ensure!(id != 0, "view request ID must be nonzero");
        self.submit_view(id, connection, action, now)
    }

    pub fn request_native_view(&mut self, action: ViewAction, now: Instant) -> Result<()> {
        let connection = self.connection_id.context("remote connection ended")?;
        self.submit_view(0, connection, action, now)
    }

    pub fn pending_native_open(&self, request_id: u64) -> Option<u64> {
        let pending = self.pending.get(&request_id)?;
        if !pending.ids.contains(&0) {
            return None;
        }
        match pending.view?.action {
            ViewAction::OpenWindow(window_id) => Some(window_id),
            ViewAction::Select(_) | ViewAction::Close(_) => None,
        }
    }

    fn submit_view(
        &mut self,
        id: u64,
        connection: u64,
        action: ViewAction,
        now: Instant,
    ) -> Result<()> {
        self.require_remote()?;
        ensure!(
            self.connection_id == Some(connection),
            "remote connection changed"
        );
        ensure!(!self.duplicate(id), "duplicate view request ID");
        if let ViewAction::OpenWindow(window) = action {
            // A user can select the new directory row while its automatic
            // Attach is in flight. Both callers await the same actual view.
            if let Some(pending) = self
                .pending
                .values_mut()
                .find(|p| p.view.is_some_and(|view| view.action == action))
            {
                ensure!(
                    pending.ids.len() < 16,
                    "too many requests for the same view"
                );
                pending.ids.push(id);
                return Ok(());
            }
            if !self.view_transition()
                && !self.switching.busy()
                && self
                    .retained
                    .values()
                    .any(|a| a.connection_id == connection && a.target.window_id() == Some(window))
            {
                self.effects.push(Effect::SelectionResult(id, Ok(())));
                return Ok(());
            }
        }
        ensure!(
            !self.switching.busy() && !self.view_transition(),
            "another view operation is in progress"
        );
        let generation = self
            .windows_session()
            .context("Windows session grant missing")?
            .generation;
        let command = match action {
            ViewAction::OpenWindow(window_id) => {
                ensure!(
                    Self::has_asset_window(&self.windows, window_id),
                    "APP window is no longer available"
                );
                ensure!(
                    self.retained.len() < MAX_WINDOW_VIEWS
                        && self
                            .retained
                            .values()
                            .all(|a| { a.target.window_id().is_some_and(|w| w != window_id) }),
                    "window is already mapped, desktop is mapped, or view limit reached"
                );
                Command::Attach { window_id }
            }
            ViewAction::Select(attachment) | ViewAction::Close(attachment) => {
                ensure!(self.retained.contains_key(&attachment), "view has retired");
                if self.attachment.as_ref().is_some_and(|a| a.id == attachment)
                    && matches!(action, ViewAction::Select(_))
                {
                    self.select_effect(self.retained[&attachment].target.into());
                    self.effects.push(Effect::SelectionResult(id, Ok(())));
                    return Ok(());
                }
                if matches!(action, ViewAction::Select(_))
                    || self.attachment.as_ref().is_some_and(|a| a.id == attachment)
                {
                    self.invalidate()?;
                }
                match action {
                    ViewAction::Select(_) => Command::SelectView { attachment },
                    _ => Command::Detach { attachment },
                }
            }
        };
        let wire = self.control(id, command, now)?;
        self.pending.get_mut(&wire).expect("inserted request").view = Some(ViewRequest {
            action,
            generation,
            desktop_revision: self.input_desktop.context("missing input desktop")?.0,
        });
        Ok(())
    }

    pub(super) fn remember_view(&mut self, attachment: &Attachment) -> Result<()> {
        ensure!(
            self.connection_id == Some(attachment.connection_id),
            "attached view belongs to a different connection"
        );
        ensure!(
            self.retained.len() < MAX_WINDOW_VIEWS && !self.retained.contains_key(&attachment.id),
            "duplicate attachment or view limit exceeded"
        );
        self.retained.insert(attachment.id, attachment.clone());
        self.effects.push(Effect::WindowsChanged);
        Ok(())
    }

    pub(super) fn forget_view(&mut self, id: u64) {
        if self.retained.remove(&id).is_some() {
            self.effects.push(Effect::WindowsChanged);
        }
    }

    pub(super) fn select_retained(&mut self, attachment: u64) -> Result<()> {
        let selected = self
            .retained
            .get(&attachment)
            .context("selected view already retired")?
            .clone();
        self.clear_attachment(false)?;
        self.text_observation = None;
        self.remembered = None;
        self.attachment = Some(selected.clone());
        self.select_effect(selected.target.into());
        self.effects.push(Effect::WindowsChanged);
        Ok(())
    }

    pub(super) fn finish_view(
        &mut self,
        ids: &[u64],
        view: ViewRequest,
        event: &ServerEvent,
    ) -> Result<()> {
        if !self.remote_allowed()
            || self
                .windows_session()
                .is_none_or(|s| s.generation != view.generation)
            || self
                .input_desktop
                .is_none_or(|(r, _)| r != view.desktop_revision)
        {
            for &id in ids {
                self.error(
                    id,
                    "view_retired",
                    "Windows session authority changed during view operation",
                );
            }
            return Ok(());
        }
        match (view.action, event) {
            (
                ViewAction::OpenWindow(window_id),
                ServerEvent::Attached {
                    attachment,
                    view: ViewInfo::Window(window),
                    selected,
                    ..
                },
            ) if attachment.target.window_id() == Some(window_id)
                && window.window_id == window_id =>
            {
                self.remember_view(attachment)?;
                self.update_window(window);
                if *selected {
                    self.select_retained(attachment.id)?;
                }
            }
            (ViewAction::Select(expected), ServerEvent::ViewSelected { attachment, .. })
                if expected == *attachment =>
            {
                self.select_retained(*attachment)?;
            }
            (ViewAction::Close(expected), ServerEvent::Detached { attachment, .. })
                if expected == *attachment =>
            {
                self.forget_view(*attachment);
                if self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.id == *attachment)
                {
                    self.clear_attachment(true)?;
                    self.text_observation = None;
                    self.remembered = None;
                }
            }
            (_, ServerEvent::Error { error, .. }) => {
                for &id in ids {
                    self.reject_view(id, error);
                    self.log(json!({"event":"error","id":id,"code":"view_request","message":error.message,"remote_code":error.code}));
                }
                return Ok(());
            }
            _ => {
                for &id in ids {
                    self.error(id, "view_reply", "invalid view operation reply");
                }
                return self.disconnect(0);
            }
        }
        for &id in ids {
            self.log(json!({"event":"reply","id":id,"message":event.diagnostic()}));
            self.effects.push(Effect::SelectionResult(id, Ok(())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::related_windows::RelatedWindows;
    use anyremote_session::media::ViewMapping;

    fn following() -> (ClientCore, RelatedWindows) {
        let mut core = super::super::tests::active();
        core.windows[0].process_start_time = Some(134404018808283962);
        let source = core.attachment.clone().unwrap();
        core.retained.insert(source.id, source);
        let mut follow = RelatedWindows::default();
        follow.attached(&core, &core.windows[0]);
        (core, follow)
    }

    fn deliver(core: &mut ClientCore, follow: &mut RelatedWindows, event: ServerEvent) {
        let now = Instant::now();
        follow.observe(core, &event);
        core.server(event, now).unwrap();
        follow.advance(core, now).unwrap();
    }

    #[test]
    fn auto_attach_uses_process_lifetime_or_grant_and_coalesces_explicit_open() {
        let (mut core, mut follow) = following();
        let source = &core.windows[0];
        follow.remember_anchor(
            source,
            crate::related_windows::Anchor {
                source: [100, 60, 900, 660],
                origin: [50, 40],
                size: [800, 600],
            },
        );
        let mut next = core.windows[0].clone();
        next.window_id = 21;
        next.app_id = 2;
        next.process_start_time = Some(next.process_start_time.unwrap() + 1);
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: next.clone(),
            },
        );
        assert!(!core.view_transition(), "recycled PID");
        next.window_id = 22;
        next.process_start_time = core.windows[0].process_start_time;
        next.role = anyremote_session::WindowRole::Owned;
        next.parent_window_id = Some(20);
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: next.clone(),
            },
        );
        assert!(!core.view_transition(), "popup");
        next.window_id = 23;
        next.geometry.client = [180, 120, 980, 720];
        next.role = anyremote_session::WindowRole::Independent;
        next.parent_window_id = None;
        next.visible = false;
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: next.clone(),
            },
        );
        assert!(!core.view_transition(), "hidden at birth");
        next.visible = true;
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowChanged {
                window: next.clone(),
                root_translation: None,
            },
        );
        assert!(follow.is_opening(Some(23)));
        assert_eq!(follow.opening_origin(&next), Some([130, 100]));
        assert!(follow.expects(23));
        let wire = core.wire;
        core.request_view(77, 1, ViewAction::OpenWindow(23), Instant::now())
            .unwrap();
        assert_eq!(core.wire, wire);
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::Attached {
                request_id: RequestId::new(wire).unwrap(),
                attachment: Attachment {
                    id: 11,
                    connection_id: 1,
                    target: ViewTarget::Window {
                        app_id: 2,
                        window_id: 23,
                    },
                },
                view: ViewInfo::Window(next.clone()),
                selected: false,
            },
        );
        assert!(
            core.take_effects()
                .iter()
                .any(|e| matches!(e, Effect::SelectionResult(77, Ok(()))))
        );
        assert_eq!(core.attachment.as_ref().unwrap().id, 10);
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened { window: next },
        );
        assert_eq!(core.wire, wire);
    }

    #[test]
    fn source_retirement_follows_only_fresh_roots_in_the_replacement_directory() {
        let (mut core, mut follow) = following();
        let old = core.windows[0].clone();
        let sibling = WindowInfo {
            window_id: 22,
            ..old.clone()
        };
        core.update_window(&sibling);
        follow.attached(&core, &old);
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::AttachmentRetired {
                attachment: 10,
                reason: anyremote_session::RetirementReason::SourceClosed,
                cleanup: CleanupResult::Complete,
                retained_press: None,
            },
        );
        let query = RequestId::new(99).unwrap();
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowClosed { window_id: 20 },
        );
        let replacement = WindowInfo {
            window_id: 23,
            app_id: 3,
            ..old.clone()
        };
        let unrelated = WindowInfo {
            window_id: 24,
            app_id: 4,
            process_start_time: None,
            ..old
        };
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::Windows {
                request_id: query,
                windows: vec![sibling, unrelated],
            },
        );
        assert!(!core.view_transition(), "old sibling in a later snapshot");
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: replacement,
            },
        );
        assert!(follow.is_opening(Some(23)));
        assert!(
            core.take_effects().iter().any(
                |e| matches!(e,Effect::Control(c) if c.command == Command::Attach{window_id:23})
            )
        );
    }

    #[test]
    fn explicit_close_or_grant_loss_cancels_pending_hidden_roots() {
        for revoke in [false, true] {
            let (mut core, mut follow) = following();
            let mut w = WindowInfo {
                window_id: 21,
                visible: false,
                ..core.windows[0].clone()
            };
            deliver(
                &mut core,
                &mut follow,
                ServerEvent::WindowOpened { window: w.clone() },
            );
            if revoke {
                core.desktop_ready_revision = None;
                follow.advance(&mut core, Instant::now()).unwrap();
                core.desktop_ready_revision = Some(1);
            } else {
                follow.closing(&core, 10);
                core.retained.clear();
                core.attachment = None;
            }
            w.visible = true;
            deliver(
                &mut core,
                &mut follow,
                ServerEvent::WindowChanged {
                    window: w,
                    root_translation: None,
                },
            );
            assert!(!core.view_transition());
        }
    }

    fn opened(core: &mut ClientCore, window_id: u64, attachment_id: u64, selected: bool) {
        let mut window = crate::test_support::window(false, 1);
        window.window_id = window_id;
        core.update_window(&window);
        let now = Instant::now();
        core.request_view(window_id, 1, ViewAction::OpenWindow(window_id), now)
            .unwrap();
        let event = ServerEvent::Attached {
            request_id: RequestId::new(core.wire).unwrap(),
            attachment: Attachment {
                id: attachment_id,
                connection_id: 1,
                target: ViewTarget::Window {
                    app_id: window.app_id,
                    window_id,
                },
            },
            view: ViewInfo::Window(window),
            selected,
        };
        core.server(event, now).unwrap();
        assert!(
            core.take_effects()
                .iter()
                .any(|e| matches!(e, Effect::SelectionResult(id, Ok(())) if *id == window_id))
        );
    }

    #[test]
    fn closed_sources_stop_accepting_parked_video_before_retirement_arrives() {
        for event in [
            ServerEvent::WindowClosed { window_id: 21 },
            ServerEvent::AppClosed { app_id: 1 },
        ] {
            let mut core = super::super::tests::active();
            core.attachment = None;
            opened(&mut core, 20, 10, true);
            opened(&mut core, 21, 11, false);
            let mut header = crate::test_support::header(1, 1);
            header.attachment = 11;
            let ViewMapping::Window { window_id, .. } = &mut header.mapping else {
                unreachable!()
            };
            *window_id = 21;
            assert!(core.accepts_view_frame(&header));
            core.server(event, Instant::now()).unwrap();
            assert!(!core.accepts_view_frame(&header));
            assert!(core.request_view_keyframe(11, Instant::now()).is_err());
        }
    }

    #[test]
    fn second_app_retains_live_pixels_and_selection_waits_for_correlated_ack() {
        let mut core = super::super::tests::active();
        core.attachment = None;
        opened(&mut core, 20, 10, true);
        opened(&mut core, 21, 11, false);
        let first = crate::test_support::header(1, 1);
        let mut second = first.clone();
        second.attachment = 11;
        if let ViewMapping::Window { window_id, .. } = &mut second.mapping {
            *window_id = 21;
        }
        assert!(core.accepts_view_frame(&first));
        assert!(core.accepts_view_frame(&second));
        let now = Instant::now();
        assert!(
            core.request_view(31, 2, ViewAction::Select(11), now)
                .is_err()
        );
        core.request_view(31, 1, ViewAction::Select(11), now)
            .unwrap();
        assert!(core.input_view_changing());
        assert_eq!(core.attachment.as_ref().unwrap().id, 10);
        core.server(
            ServerEvent::ViewSelected {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: 11,
            },
            now,
        )
        .unwrap();
        assert_eq!(core.attachment.as_ref().unwrap().id, 11);
        assert!(!core.input.synchronized());
        assert!(core.accepts_view_frame(&first));
        core.request_view_keyframe(10, now).unwrap();
        core.request_view(32, 1, ViewAction::Close(10), now)
            .unwrap();
        core.server(
            ServerEvent::Detached {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: 10,
                cleanup: CleanupResult::Complete,
            },
            now,
        )
        .unwrap();
        assert_eq!(core.attachment.as_ref().unwrap().id, 11);
        assert!(!core.accepts_view_frame(&first));
        core.on_disconnected("session ended").unwrap();
        assert!(core.retained.is_empty());
        assert!(!core.accepts_view_frame(&second));
    }

    #[test]
    fn pending_or_denied_selection_keeps_old_owner_and_parked_view() {
        let mut core = super::super::tests::active();
        core.attachment = None;
        opened(&mut core, 20, 10, true);
        opened(&mut core, 21, 11, false);
        let now = Instant::now();
        core.request_view(33, 1, ViewAction::Select(11), now)
            .unwrap();
        core.server(
            ServerEvent::Error {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: Some(11),
                error: anyremote_session::Failure {
                    code: anyremote_session::ErrorCode::CleanupPending,
                    message: "cleanup pending".into(),
                },
            },
            now,
        )
        .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(
            |effect| matches!(effect, Effect::SelectionResult(33, Err(message))
            if message == "远端尚未完成上一次窗口操作，请稍后重试。")
        ));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Log(value)
            if value["message"] == "cleanup pending" && value["remote_code"] == "CleanupPending"))
        );
        assert_eq!(core.retained.len(), 2);
        assert_eq!(core.attachment.as_ref().unwrap().id, 10);
        assert!(!core.input_view_changing());

        core.request_view(34, 1, ViewAction::Select(11), now)
            .unwrap();
        core.server(
            ServerEvent::ViewSelected {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: 11,
            },
            now,
        )
        .unwrap();
        assert_eq!(core.attachment.as_ref().unwrap().id, 11);
    }

    #[test]
    fn retains_up_to_max_window_views_and_uses_exact_twin_coordinates_for_tear_outs() {
        let mut core = super::super::tests::active();
        core.workspace_displays = true;
        core.attachment = None;
        for index in 0..(MAX_WINDOW_VIEWS as u64) {
            opened(&mut core, 100 + index, 10 + index, index == 0);
        }
        assert_eq!(core.retained.len(), MAX_WINDOW_VIEWS);
        assert!(
            core.request_view(999, 1, ViewAction::OpenWindow(500), Instant::now())
                .is_err()
        );

        let (mut twin_core, mut follow) = following();
        twin_core.workspace_displays = true;
        follow.remember_anchor(
            &twin_core.windows[0],
            crate::related_windows::Anchor {
                source: [0, 0, 800, 600],
                origin: [100, 100],
                size: [400, 300],
            },
        );
        let mut torn_out = twin_core.windows[0].clone();
        torn_out.window_id = 88;
        torn_out.geometry.client = [-1640, 220, -840, 820];
        deliver(
            &mut twin_core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: torn_out.clone(),
            },
        );
        assert!(follow.is_opening(Some(88)));
        assert_eq!(follow.opening_origin(&torn_out), Some([-1640, 220]));
    }

    #[test]
    fn desktop_authorized_standalone_session_auto_attaches_cross_app_and_activated_windows() {
        let mut core = super::super::tests::active();
        core.workspace_displays = true;
        core.exclusive_session = true;
        core.displays.push(DisplayInfo {
            display_id: 1,
            revision: 1,
            name: "DISPLAY1".into(),
            primary: true,
            dpi: 96,
            bounds: [0, 0, 1920, 1080],
        });
        let preexisting = WindowInfo {
            window_id: 40,
            app_id: 8,
            process_id: 800,
            process_start_time: Some(888),
            foreground: false,
            ..core.windows[0].clone()
        };
        core.update_window(&preexisting);
        let source = core.attachment.clone().unwrap();
        core.retained.insert(source.id, source);

        let mut follow = RelatedWindows::default();
        follow.attached(&core, &core.windows[0]);

        // Pre-existing unmapped background window stays unmapped on directory refresh.
        let snapshot = core.windows.clone();
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::Windows {
                request_id: RequestId::new(90).unwrap(),
                windows: snapshot,
            },
        );
        assert!(!core.view_transition(), "pre-existing background window");

        // Brand-new cross-app window (e.g. Notepad opened from File Explorer) auto-attaches.
        let mut notepad = WindowInfo {
            window_id: 55,
            app_id: 9,
            process_id: 900,
            process_start_time: Some(999),
            geometry: anyremote_session::Geometry {
                client: [240, 160, 1140, 760],
                ..core.windows[0].geometry.clone()
            },
            visible: false,
            ..core.windows[0].clone()
        };
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: notepad.clone(),
            },
        );
        assert!(!core.view_transition(), "hidden at birth");

        notepad.visible = true;
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowChanged {
                window: notepad.clone(),
                root_translation: None,
            },
        );
        assert!(follow.is_opening(Some(55)));
        assert_eq!(follow.opening_origin(&notepad), Some([240, 160]));
        let wire = core.wire;
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::Attached {
                request_id: RequestId::new(wire).unwrap(),
                attachment: Attachment {
                    id: 11,
                    connection_id: 1,
                    target: ViewTarget::Window {
                        app_id: 9,
                        window_id: 55,
                    },
                },
                view: ViewInfo::Window(notepad),
                selected: false,
            },
        );
        let _ = core.take_effects();

        // Single-instance handoff to the pre-existing unmapped window queues OpenWindow.
        let now = Instant::now();
        let mut activated = preexisting;
        activated.foreground = true;
        core.update_window(&activated);
        assert!(follow.queue_activated(&core, &activated, now));
        follow.advance(&mut core, now).unwrap();
        assert!(follow.is_opening(Some(40)));

        // Transient attach failure on a live window retries at most once.
        let first_attempt = core.wire;
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::Error {
                request_id: RequestId::new(first_attempt).unwrap(),
                attachment: None,
                error: anyremote_session::Failure {
                    code: anyremote_session::ErrorCode::CleanupPending,
                    message: "media worker configuration timed out".into(),
                },
            },
        );
        assert!(
            follow.is_opening(Some(40)),
            "queued one automatic retry for live window"
        );
        let second_attempt = core.wire;
        assert_ne!(first_attempt, second_attempt);
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::Error {
                request_id: RequestId::new(second_attempt).unwrap(),
                attachment: None,
                error: anyremote_session::Failure {
                    code: anyremote_session::ErrorCode::CleanupPending,
                    message: "persistent failure".into(),
                },
            },
        );
        assert!(
            !follow.is_opening(Some(40)) && !follow.expects(40),
            "bounded to one retry"
        );
    }

    #[test]
    fn shared_desktop_session_never_auto_attaches_unrelated_host_windows_or_focus_switches() {
        let mut core = super::super::tests::active();
        core.workspace_displays = false;
        core.exclusive_session = false;
        core.displays.push(DisplayInfo {
            display_id: 1,
            revision: 1,
            name: "DISPLAY1".into(),
            primary: true,
            dpi: 192,
            bounds: [0, 0, 3840, 2160],
        });
        let unrelated_existing = WindowInfo {
            window_id: 40,
            app_id: 8,
            process_id: 800,
            process_start_time: Some(888),
            foreground: false,
            ..core.windows[0].clone()
        };
        core.update_window(&unrelated_existing);
        let source = core.attachment.clone().unwrap();
        core.retained.insert(source.id, source);

        let mut follow = RelatedWindows::default();
        follow.attached(&core, &core.windows[0]);

        // Unrelated host window gaining foreground (e.g. local host user clicking
        // or PowerToys/shell activating another window) must NEVER auto-map.
        let mut activated = unrelated_existing;
        activated.foreground = true;
        core.update_window(&activated);
        assert!(!follow.queue_activated(&core, &activated, Instant::now()));
        follow.advance(&mut core, Instant::now()).unwrap();
        assert!(!follow.is_opening(Some(40)));

        // Unrelated brand-new window on the shared host desktop must NEVER auto-map.
        let unrelated_new = WindowInfo {
            window_id: 55,
            app_id: 9,
            process_id: 900,
            process_start_time: Some(999),
            visible: true,
            foreground: true,
            ..core.windows[0].clone()
        };
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: unrelated_new,
            },
        );
        assert!(!follow.is_opening(Some(55)));
        assert!(!core.view_transition());

        // Same-app sibling window (e.g. tab tear-out or Ctrl+N) STILL auto-maps.
        let mut same_app_sibling = core.windows[0].clone();
        same_app_sibling.window_id = 77;
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: same_app_sibling,
            },
        );
        assert!(follow.is_opening(Some(77)));
    }

    #[test]
    fn console_twin_session_translates_workspace_origin_and_only_auto_maps_twin_born_windows() {
        let mut core = super::super::tests::active();
        core.workspace_displays = true;
        core.exclusive_session = false;
        core.workspace_origin = [7680, 0];
        core.client_workspace_monitors = vec![anyremote_session::WorkspaceMonitor {
            bounds: [0, 0, 2880, 1920],
            work: [0, 0, 2880, 1824],
            dpi: 192,
        }];
        let source = core.attachment.clone().unwrap();
        core.retained.insert(source.id, source);

        let mut follow = RelatedWindows::default();
        follow.attached(&core, &core.windows[0]);

        // Unrelated window born on the host's physical monitor ([200, 200]) must NOT auto-map.
        let mut physical_new = core.windows[0].clone();
        physical_new.window_id = 61;
        physical_new.app_id = 61;
        physical_new.process_id = 6100;
        physical_new.process_start_time = Some(6100);
        physical_new.geometry.window = [200, 200, 1200, 900];
        physical_new.geometry.client = [208, 232, 1192, 892];
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: physical_new,
            },
        );
        assert!(!follow.is_opening(Some(61)));

        // Brand-new window born INSIDE the coexisting twin monitor ([7680+300, 200])
        // auto-maps AND projects back into client coordinates ([300, 200])!
        let mut twin_new = core.windows[0].clone();
        twin_new.window_id = 62;
        twin_new.app_id = 62;
        twin_new.process_id = 6200;
        twin_new.process_start_time = Some(6200);
        twin_new.geometry.window = [7680 + 300, 200, 7680 + 1300, 900];
        twin_new.geometry.client = [7680 + 308, 232, 7680 + 1292, 892];
        deliver(
            &mut core,
            &mut follow,
            ServerEvent::WindowOpened {
                window: twin_new.clone(),
            },
        );
        assert!(follow.is_opening(Some(62)));
        assert_eq!(follow.project_origin(&twin_new), Some([308, 232]));
        assert_eq!(
            follow.project_client_rect(62, twin_new.geometry.client),
            Some([308, 232, 1292, 892])
        );
    }
}
