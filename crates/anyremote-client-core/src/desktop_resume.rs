//! Reopen only the previous sources after an ordinary-desktop interruption.
//! A fresh local Windows grant, transport connection or source ID cancels the
//! plan. Nothing here stores input, text contexts or microphone permissions.
use crate::{
    attachment_switch::SelectionTarget,
    core::{ClientCore, ViewAction},
};
use anyremote_session::{
    Attachment, RetirementReason, ServerEvent, ViewTarget, WindowsSessionState,
};
use std::{collections::VecDeque, time::Instant};

#[derive(Clone, Copy)]
pub struct WindowPosition {
    pub bounds: [i32; 4],
    pub frame: Option<anyremote_session::WindowFrame>,
    pub maximized: bool,
    pub minimized: bool,
}

struct Saved {
    old: Attachment,
    position: Option<WindowPosition>,
    retired: bool,
}

fn same_resume_target(a: ViewTarget, b: ViewTarget) -> bool {
    match (a, b) {
        (ViewTarget::Window { window_id: a, .. }, ViewTarget::Window { window_id: b, .. }) => {
            a == b
        }
        (ViewTarget::Desktop { display_id: a }, ViewTarget::Desktop { display_id: b }) => a == b,
        _ => false,
    }
}

#[derive(Default)]
pub struct DesktopResume {
    session: Option<(u64, u64, String)>,
    saved: VecDeque<Saved>,
    opening: Option<Saved>,
}

impl DesktopResume {
    pub fn has_pending(&self) -> bool {
        self.opening.is_some() || !self.saved.is_empty()
    }

    pub fn target_for_old_attachment(&self, attachment: u64) -> Option<SelectionTarget> {
        self.opening
            .iter()
            .chain(self.saved.iter())
            .find(|saved| saved.old.id == attachment)
            .map(|saved| SelectionTarget::from(saved.old.target))
    }

    pub fn drop_target(&mut self, target: SelectionTarget) {
        self.saved
            .retain(|s| SelectionTarget::from(s.old.target) != target);
        if self
            .opening
            .as_ref()
            .is_some_and(|s| SelectionTarget::from(s.old.target) == target)
        {
            self.opening = None;
        }
        if self.saved.is_empty() && self.opening.is_none() {
            *self = Self::default();
        }
    }

    pub fn apply_view_action(&mut self, action: ViewAction, core: &ClientCore) {
        match action {
            ViewAction::OpenWindow(window_id) => {
                self.saved.retain(|s| {
                    !matches!(s.old.target, ViewTarget::Desktop { .. })
                        && s.old.target.window_id() != Some(window_id)
                });
            }
            ViewAction::Select(_) => {
                self.saved
                    .retain(|s| !matches!(s.old.target, ViewTarget::Desktop { .. }));
            }
            ViewAction::Close(attachment) => {
                let window_id = core
                    .retained
                    .get(&attachment)
                    .and_then(|a| a.target.window_id());
                self.saved.retain(|s| {
                    s.old.id != attachment
                        && (window_id.is_none() || s.old.target.window_id() != window_id)
                });
            }
        }
        if self.saved.is_empty() && self.opening.is_none() {
            *self = Self::default();
        }
    }

    pub fn observe(
        &mut self,
        core: &ClientCore,
        event: &ServerEvent,
        position: impl Fn(u64) -> Option<WindowPosition>,
    ) {
        match event {
            ServerEvent::InputDesktopChanged { revision, .. }
                if core.input_desktop.is_some_and(|(old, _)| *revision > old) =>
            {
                if !core.remote_allowed() {
                    return;
                }
                let Some(grant) = core.windows_session() else {
                    return;
                };
                let Some(connection) = core.connection_id else {
                    return;
                };
                let session = (connection, grant.generation, grant.session_identity.clone());
                // A second interruption may happen midway through a restore.
                // Keep the remaining retired sources, but require new retirement
                // evidence for every attachment that actually reopened. Always
                // snapshot live `core.retained` views even if a focus/view
                // transition happened to be in flight when UAC popped up.
                if self.session.as_ref() != Some(&session) {
                    *self = Self::default();
                }
                self.session = Some(session);
                if let Some(in_flight) = self.opening.take() {
                    // The original attachment was already retired. A grant-wide
                    // Ready barrier also drains a new Attach racing this switch.
                    // An acknowledged replacement below gets its own retirement.
                    self.saved.push_front(in_flight);
                }
                for a in core.retained.values() {
                    self.saved
                        .retain(|saved| !same_resume_target(saved.old.target, a.target));
                    let saved = Saved {
                        old: a.clone(),
                        position: position(a.id),
                        retired: false,
                    };
                    if core
                        .attachment
                        .as_ref()
                        .is_some_and(|selected| selected.id == a.id)
                    {
                        self.saved.push_front(saved);
                    } else {
                        self.saved.push_back(saved);
                    }
                }
            }
            ServerEvent::AttachmentRetired {
                attachment, reason, ..
            } => {
                if let Some(saved) = self.saved.iter_mut().find(|s| s.old.id == *attachment) {
                    if matches!(reason, RetirementReason::Failure(f) if f.code == anyremote_session::ErrorCode::SessionUnavailable)
                    {
                        // InputDesktopReady separately confirms completion of ALL
                        // native cleanup, including a previously pending retirement.
                        saved.retired = true;
                    } else {
                        self.saved.retain(|s| s.old.id != *attachment);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn placement(&self, target: ViewTarget) -> Option<WindowPosition> {
        self.opening
            .as_ref()
            .filter(|saved| same_resume_target(saved.old.target, target))?
            .position
    }

    pub fn is_reopening(&self, target: ViewTarget) -> bool {
        self.opening
            .as_ref()
            .is_some_and(|s| same_resume_target(s.old.target, target))
    }

    /// Called after the GUI has reconciled the preceding reply. One request at
    /// a time shares the same correlated protocol path as an explicit open.
    pub fn advance(&mut self, core: &mut ClientCore, viewport_pending: bool) -> anyhow::Result<()> {
        let Some((connection, generation, identity)) = &self.session else {
            return Ok(());
        };
        if core.connection_id != Some(*connection)
            || !core.windows_session().is_some_and(|s| {
                s.generation == *generation
                    && s.session_identity == *identity
                    && s.state == WindowsSessionState::RemoteAllowed
            })
        {
            *self = Self::default();
            return Ok(());
        }
        if !core.remote_allowed()
            || core.switching.busy()
            || core.view_transition()
            || viewport_pending
            || self.saved.iter().any(|s| !s.retired)
        {
            return Ok(());
        }
        self.opening = None;
        while let Some(saved) = self.saved.pop_front() {
            let target = saved.old.target;
            if core
                .retained
                .values()
                .any(|view| same_resume_target(view.target, target))
            {
                continue;
            }
            let now = Instant::now();
            match target {
                ViewTarget::Window { window_id, .. }
                    if !core.is_desktop()
                        && core.retained.len() < crate::core::MAX_WINDOW_VIEWS
                        && core.windows.iter().any(|w| {
                            w.window_id == window_id
                                && w.role == anyremote_session::WindowRole::Independent
                                && (w.visible || w.minimized)
                        }) =>
                {
                    core.request_native_view(ViewAction::OpenWindow(window_id), now)?;
                }
                ViewTarget::Desktop { display_id }
                    if core.displays.iter().any(|d| d.display_id == display_id) =>
                {
                    core.select_target(0, Some(SelectionTarget::Desktop(display_id)), now)?;
                }
                _ => continue,
            }
            self.opening = Some(saved);
            return Ok(());
        }
        *self = Self::default();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::DesktopResume;
    use crate::{
        attachment_switch::SelectionTarget,
        core::{ClientCore, ViewAction},
    };
    use anyremote_session::{
        Attachment, CleanupResult, InputDesktopState, RequestId, ServerEvent, ViewTarget,
        WindowsSessionInfo, WindowsSessionState,
    };
    use std::time::Instant;

    #[test]
    fn observe_preserves_retained_views_even_when_uac_interrupts_active_view_transition() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: true,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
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
        let mut w1 = crate::test_support::window(true, 1);
        w1.window_id = 101;
        let mut w2 = crate::test_support::window(false, 2);
        w2.window_id = 202;
        core.server(
            ServerEvent::Windows {
                request_id: RequestId::new(1).unwrap(),
                windows: vec![w1, w2],
            },
            now,
        )
        .unwrap();
        let att1 = Attachment {
            id: 10,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 1,
                window_id: 101,
            },
        };
        let att2 = Attachment {
            id: 11,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 2,
                window_id: 202,
            },
        };
        core.retained.insert(att1.id, att1.clone());
        core.retained.insert(att2.id, att2.clone());
        core.attachment = Some(att1.clone());

        // Start a view transition right before UAC arrives.
        core.request_native_view(ViewAction::Select(att2.id), now)
            .unwrap();
        assert!(core.view_transition());

        let mut resume = DesktopResume::default();
        resume.observe(
            &core,
            &ServerEvent::InputDesktopChanged {
                revision: 2,
                state: InputDesktopState::WinlogonDesktop,
            },
            |_| None,
        );

        assert!(resume.has_pending());
        assert_eq!(
            resume.target_for_old_attachment(10),
            Some(SelectionTarget::Window(101))
        );
        assert_eq!(
            resume.target_for_old_attachment(11),
            Some(SelectionTarget::Window(202))
        );
    }
}
