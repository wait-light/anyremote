use super::*;

/// User-initiated operations on an authorized host catalog or current grant.
#[derive(Clone, Debug)]
pub enum DesktopAction {
    Launch(String),
    LaunchExecutable(String),
    CloseApp(u64),
    CloseWindow(u64),
    ReturnLocal(u64),
    SetTrayIconWatch(Vec<String>),
    ActivateTrayIcon {
        icon_id: String,
        action: anyremote_session::TrayIconAction,
    },
    ActivateNotification(u32),
    DismissNotification(u32),
    InvokeMediaControl {
        window_id: u64,
        action: anyremote_session::MediaControlAction,
    },
}

impl DesktopAction {
    pub fn is_launch(&self) -> bool {
        matches!(self, Self::Launch(_) | Self::LaunchExecutable(_))
    }

    pub(super) fn complete(&self, core: &ClientCore, id: u64, event: &ServerEvent) -> Effect {
        match (self.result(event), event) {
            (Ok(()), ServerEvent::AppLaunched { app, .. }) => {
                match core.connection_id.filter(|_| core.remote_allowed()) {
                    Some(connection_id) => Effect::AppLaunched {
                        id,
                        connection_id,
                        app: app.clone(),
                    },
                    None => {
                        Effect::SelectionResult(id, Err("remote launch authority changed".into()))
                    }
                }
            }
            (
                Ok(()),
                ServerEvent::NotificationActivated {
                    notification_id,
                    window_id,
                    ..
                },
            ) => match core.connection_id.filter(|_| core.remote_allowed()) {
                Some(connection_id) => Effect::NotificationActivated {
                    id,
                    connection_id,
                    notification_id: *notification_id,
                    window_id: *window_id,
                },
                None => Effect::SelectionResult(id, Err("remote session authority changed".into())),
            },
            (result, _) => Effect::SelectionResult(id, result),
        }
    }

    pub(super) fn result(&self, event: &ServerEvent) -> Result<(), String> {
        let acknowledged = match (self, event) {
            (Self::Launch(expected), ServerEvent::AppLaunched { app, .. }) => {
                app.launcher_id.as_ref() == Some(expected)
            }
            (Self::LaunchExecutable(_), ServerEvent::AppLaunched { app, .. }) => {
                app.launcher_id.is_none()
            }
            (Self::CloseApp(id), ServerEvent::AppCloseRequested { app, .. }) => id == &app.app_id,
            (
                Self::CloseWindow(expected),
                ServerEvent::CatalogWindowCloseRequested { window_id, .. },
            ) => expected == window_id,
            (Self::ReturnLocal(_), ServerEvent::LocalReturnRequested { .. }) => true,
            (Self::SetTrayIconWatch(_), ServerEvent::TrayIcons { .. }) => true,
            (
                Self::ActivateTrayIcon { icon_id, .. },
                ServerEvent::TrayIconActivated { icon_id: ack, .. },
            ) => icon_id == ack,
            (
                Self::ActivateNotification(expected),
                ServerEvent::NotificationActivated {
                    notification_id, ..
                },
            ) => expected == notification_id,
            (
                Self::DismissNotification(expected),
                ServerEvent::NotificationDismissed {
                    notification_id, ..
                },
            ) => expected == notification_id,
            (
                Self::InvokeMediaControl { window_id, action },
                ServerEvent::MediaControlInvoked {
                    window_id: ack_window,
                    action: ack_action,
                    ..
                },
            ) => window_id == ack_window && action == ack_action,
            (_, ServerEvent::Error { error, .. }) => return Err(error.message.clone()),
            _ => false,
        };
        acknowledged
            .then_some(())
            .ok_or_else(|| "Remote action acknowledgment did not match its request".into())
    }
}

impl ClientCore {
    pub fn desktop_action(
        &mut self,
        id: u64,
        connection: u64,
        action: DesktopAction,
        workspace: Option<anyremote_session::ViewerWorkspace>,
        now: Instant,
    ) -> Result<()> {
        ensure!(
            id != 0 && !self.duplicate(id) && self.connection_id == Some(connection),
            "remote session or operation changed"
        );
        let wire = match &action {
            DesktopAction::Launch(launcher) => {
                ensure!(
                    self.launchers
                        .iter()
                        .chain(&self.search_results)
                        .any(|l| l.id == *launcher),
                    "remote launcher is unavailable"
                );
                self.control(
                    id,
                    Command::LaunchApp {
                        launcher_id: launcher.clone(),
                        workspace,
                    },
                    now,
                )?
            }
            DesktopAction::LaunchExecutable(path) => self.control(
                id,
                Command::LaunchExecutable {
                    path: path.clone(),
                    workspace,
                },
                now,
            )?,
            DesktopAction::CloseApp(app_id) => {
                ensure!(
                    self.apps.iter().any(|a| a.app_id == *app_id
                        && a.state != anyremote_session::AppState::CloseRequested),
                    "managed application is no longer available"
                );
                self.control(id, Command::CloseApp { app_id: *app_id }, now)?
            }
            DesktopAction::CloseWindow(window_id) => {
                ensure!(
                    self.windows.iter().any(|w| {
                        w.window_id == *window_id
                            && w.role == anyremote_session::WindowRole::Independent
                            && (w.visible || w.minimized)
                    }),
                    "remote window is no longer available"
                );
                self.control(
                    id,
                    Command::CloseWindow {
                        window_id: *window_id,
                    },
                    now,
                )?
            }
            DesktopAction::ReturnLocal(revision) => self.return_local(id, *revision, now)?,
            DesktopAction::SetTrayIconWatch(icon_ids) => self.control(
                id,
                Command::SetTrayIconWatch {
                    icon_ids: icon_ids.clone(),
                },
                now,
            )?,
            DesktopAction::ActivateTrayIcon {
                icon_id,
                action: tray_action,
            } => self.control(
                id,
                Command::ActivateTrayIcon {
                    icon_id: icon_id.clone(),
                    action: *tray_action,
                },
                now,
            )?,
            DesktopAction::ActivateNotification(notification_id) => self.control(
                id,
                Command::ActivateNotification {
                    notification_id: *notification_id,
                },
                now,
            )?,
            DesktopAction::DismissNotification(notification_id) => self.control(
                id,
                Command::DismissNotification {
                    notification_id: *notification_id,
                },
                now,
            )?,
            DesktopAction::InvokeMediaControl { window_id, action } => self.control(
                id,
                Command::InvokeMediaControl {
                    window_id: *window_id,
                    action: *action,
                },
                now,
            )?,
        };
        self.pending
            .get_mut(&wire)
            .expect("new control request")
            .action = Some(action);
        Ok(())
    }
}
