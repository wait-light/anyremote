//! In-process desktop adapter to the Windows session client. A dedicated GUI thread owns input and
//! presentation. The Media Foundation decoder runs on a separate MTA worker.
use crate::{
    attachment_switch::SelectionTarget,
    client,
    network::{Events, Incoming},
};
use anyhow::{Result, anyhow, ensure};
use anyremote_session::{
    AppInfo, Attachment, DisplayInfo, WindowInfo, WindowRole,
    media::{VideoHeader, ViewMapping},
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

#[derive(Clone, Debug)]
pub struct EmbeddedDirectory {
    pub input_desktop: Option<(u64, anyremote_session::InputDesktopState)>,
    /// Host confirmation that the preceding desktop's native resources have retired.
    pub desktop_ready_revision: Option<u64>,
    pub launchers: Vec<anyremote_session::LauncherInfo>,
    /// This peer supports lazy icon reads for authorized launchers.
    pub launcher_icons: bool,
    pub app_search: bool,
    pub launch_by_path: bool,
    pub windows_session: Option<anyremote_session::WindowsSessionInfo>,
    pub attachments: Vec<Attachment>,
    pub selected_attachment: Option<u64>,
    pub session_id: Option<u64>,
    pub connection_id: Option<u64>,
    pub connected: bool,
    pub remote_allowed: bool,
    pub apps: Vec<AppInfo>,
    pub windows: Vec<WindowInfo>,
    pub displays: Vec<DisplayInfo>,
    pub mapped_window: Option<u64>,
    pub mapped_display: Option<u64>,
    /// Stable current attachment for an explicitly authorized clipboard exchange.
    pub exchange_attachment: Option<u64>,
    /// Currently eligible input owner. A new capture always requires explicit consent.
    pub microphone_attachment: Option<u64>,
    /// Both the remote endpoint and the local communications microphone are ready.
    pub microphone_enabled: bool,
    /// Host supports global or per-app speaker audio streaming.
    pub audio_session_supported: bool,
    /// Host supports session-scoped demand-driven microphone passthrough (`AUDIO_INPUT`).
    pub microphone_session_supported: bool,
    /// A remote application currently has the session's virtual microphone open.
    pub microphone_demanded: bool,
    /// Local microphone is actively capturing and streaming to the remote session.
    pub microphone_capturing: bool,
    /// Non-fatal local capture error while remote microphone demand is active.
    pub microphone_error: Option<String>,
    /// Host supports remote tray icon observation and opt-in activation.
    pub tray_icons_supported: bool,
    /// `None` while observation has not completed yet; `Some(vec![])` when
    /// verified empty on the active remote desktop.
    pub tray_icons: Option<Vec<anyremote_session::TrayIconInfo>>,
    /// Host protocol version announced in `ServerEvent::Welcome`.
    pub host_protocol_version: Option<u32>,
    /// Semantic version announced by the host (if supported by host build).
    pub host_version: Option<String>,
    /// Build identifier announced by the host (if supported by host build).
    pub host_build: Option<String>,
}

pub use anyremote_client_core::platform::{MappedWindowPlacement, WindowPresentation};

/// Callbacks run synchronously on the viewer thread. Return promptly, and
/// never wait for a request or destroy the client from inside a callback.
#[derive(Debug)]
pub enum EmbeddedEvent {
    /// A source Shell attention request observed during this connection.
    WindowAttention {
        connection_id: u64,
        window_id: u64,
    },
    Directory(Box<EmbeddedDirectory>),
    ApplicationSearchResults {
        id: u64,
        connection_id: u64,
        applications: Vec<anyremote_session::LauncherInfo>,
        truncated: bool,
    },
    AppLaunched {
        id: u64,
        connection_id: u64,
        app: anyremote_session::AppInfo,
    },
    /// The Host observed the end of this managed application instance.
    AppExited {
        connection_id: u64,
        app_id: u64,
        exit_code: Option<u32>,
    },
    LauncherIcon {
        id: u64,
        connection_id: u64,
        launcher_id: String,
        icon: Option<anyremote_session::WindowBitmap>,
    },
    WindowAsset {
        id: u64,
        connection_id: u64,
        window_id: u64,
        asset: anyremote_session::WindowAsset,
    },
    WindowAssetChanged {
        connection_id: u64,
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
    },
    /// New remote Windows Toast notification received while watching.
    NotificationPosted {
        connection_id: u64,
        notification: anyremote_session::SystemNotification,
    },
    /// Previously forwarded remote Toast notification disappeared on the host.
    NotificationRemoved {
        connection_id: u64,
        notification_id: u32,
    },
    /// Completion of `DesktopAction::ActivateNotification`, with optional activated window ID.
    NotificationActivated {
        id: u64,
        connection_id: u64,
        notification_id: u32,
        window_id: Option<u64>,
    },
    /// Authoritative snapshot of remote windows exposing SMTC playback controls.
    MediaControlsChanged {
        connection_id: u64,
        controls: Vec<anyremote_session::WindowMediaControls>,
    },
    Reply {
        id: u64,
        result: Result<(), String>,
    },
    /// A change in actual picture availability. Generations are local to this
    /// exact attachment. An existing mapped HWND can renegotiate its viewport.
    WindowPresentation {
        session_id: u64,
        connection_id: u64,
        attachment: u64,
        window_id: u64,
        generation: u64,
        state: WindowPresentation,
    },
    /// Picture availability for this monitor's exact catalog geometry. `revision`
    /// identifies the Host geometry. `generation` identifies this local readiness
    /// interval, including if a stale frame replaced a picture at the same revision.
    DisplayPresentation {
        session_id: u64,
        connection_id: u64,
        attachment: u64,
        display_id: u64,
        revision: u64,
        generation: u64,
        state: WindowPresentation,
    },
    /// Borrowed HWND, valid only during this callback, before showing its APP.
    Presenting {
        app_id: u64,
        app_group_id: Option<String>,
        window_id: u64,
        hwnd: isize,
    },
    /// Borrowed HWND on its owner thread, just before showing the selected monitor.
    PresentingDisplay {
        display_id: u64,
        hwnd: isize,
    },
    /// Settled client-side placement change for an ordinary mapped APP window.
    WindowPositionChanged {
        connection_id: u64,
        window_id: u64,
        placement: MappedWindowPlacement,
    },
    /// Client monitor topology changed (`WM_DISPLAYCHANGE`) and has settled.
    DisplayTopologyChanged {
        connection_id: u64,
    },
    /// Local monitor `rcMonitor` bounds where Full Desktop mode just entered fullscreen.
    DesktopMonitorChanged {
        display_id: u64,
        monitor_bounds: [i32; 4],
    },
    Disconnected(String),
    Stopped(Option<String>),
}

#[derive(Debug, Clone, Copy)]
pub enum EmbeddedIntent {
    Open(u64),
    Close(u64),
    OpenDisplay(u64),
    CloseDisplay(u64),
}

impl EmbeddedIntent {
    pub(crate) fn resolve(
        self,
        current: Option<SelectionTarget>,
        switching: bool,
        windows: &[WindowInfo],
        displays: &[DisplayInfo],
    ) -> Result<Option<SelectionTarget>> {
        let (target, open) = match self {
            Self::Open(id) => (SelectionTarget::Window(id), true),
            Self::Close(id) => (SelectionTarget::Window(id), false),
            Self::OpenDisplay(id) => (SelectionTarget::Desktop(id), true),
            Self::CloseDisplay(id) => (SelectionTarget::Desktop(id), false),
        };
        if !open {
            ensure!(current == Some(target) && !switching, "mapping has changed");
            return Ok(None);
        }
        match target {
            SelectionTarget::Window(id) => ensure!(
                windows.iter().any(|w| w.window_id == id
                    && w.role == WindowRole::Independent
                    && (w.visible || w.minimized)),
                "remote window is no longer available"
            ),
            SelectionTarget::Desktop(id) => ensure!(
                displays.iter().any(|d| d.display_id == id),
                "remote display is no longer available"
            ),
        }
        Ok(Some(target))
    }
}

/// Desktop coordinates may start outside the primary screen. Accept input only
/// once the selected display's current geometry has actually been presented.
pub(crate) fn desktop_picture(
    attachment: &Attachment,
    header: Option<&VideoHeader>,
    displays: &[DisplayInfo],
) -> Option<(u64, u64)> {
    let header = header?;
    let ViewMapping::Desktop {
        display_id,
        revision,
        bounds,
        dpi,
    } = &header.mapping
    else {
        return None;
    };
    (header.attachment == attachment.id
        && header.mapping.matches_target(attachment.target)
        && displays.iter().any(|d| {
            (d.display_id, d.revision, d.bounds, d.dpi) == (*display_id, *revision, *bounds, *dpi)
        }))
    .then_some((attachment.id, *revision))
}

pub(crate) struct Startup {
    pub ready: mpsc::SyncSender<Events>,
    pub stop: Arc<AtomicBool>,
    pub defer_window_focus: bool,
}

pub struct EmbeddedClient {
    events: Events,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

/// Local Shell handoff for an explicitly selected remote display. The callback
/// runs on the viewer's GUI thread with a borrowed HWND, after frame validation.
pub struct DisplayFocus {
    /// Borrowed launcher HWND on the local monitor selected for fullscreen, or
    /// `None` when invoked from a shell/Jump List action without a launcher window.
    pub anchor: Option<isize>,
    /// Remembered local monitor `rcMonitor` used when `anchor` is `None` and the
    /// monitor is still attached.
    pub preferred_monitor: Option<[i32; 4]>,
    pub is_current: Box<dyn Fn() -> bool + Send>,
    pub enter: EnterDisplay,
}

/// Returns false when the user leaves during the handoff. The predicate can be
/// checked again before asking the local shell to change desktops.
pub type EnterDisplay = Box<dyn FnOnce(isize, &dyn Fn() -> bool) -> Result<bool, String> + Send>;

pub(crate) enum FocusAction {
    Window(Box<dyn FnOnce(isize) -> bool + Send>),
    Display(DisplayFocus),
}

impl FocusAction {
    pub(crate) fn activate(self, ready: bool, hwnd: isize) -> Result<bool, String> {
        match self {
            Self::Window(check) => {
                if !ready {
                    focus_current(check(0), false)
                } else {
                    Ok(check(hwnd))
                }
            }
            Self::Display(display) => {
                if focus_current((display.is_current)(), ready)? {
                    (display.enter)(hwnd, display.is_current.as_ref())
                } else {
                    Ok(false)
                }
            }
        }
    }
}

fn focus_current(current: bool, ready: bool) -> Result<bool, String> {
    if current && !ready {
        Err("窗口或画面已变化，请重新选择。".into())
    } else {
        Ok(current)
    }
}

impl EmbeddedClient {
    /// Bring a presented APP window forward if the initiating interaction is still current.
    /// The predicate runs on the viewer's GUI thread immediately before activation.
    /// An obsolete user interaction is a successful no-op; stale view identities are rejected.
    pub fn focus_presented(
        &self,
        id: u64,
        connection_id: u64,
        window_id: u64,
        attachment: u64,
        generation: u64,
        should_focus: impl FnOnce(isize) -> bool + Send + 'static,
    ) -> Result<()> {
        self.focus_target(
            id,
            (None, connection_id),
            SelectionTarget::Window(window_id),
            attachment,
            generation,
            FocusAction::Window(Box::new(should_focus)),
        )
    }

    /// Activate the selected monitor only if its current geometry is still on
    /// screen and the caller still owns the initiating interaction.
    /// Pass the `(session_id, connection_id)` and `generation` from its Ready event.
    pub fn focus_presented_display(
        &self,
        id: u64,
        session: (u64, u64),
        display_id: u64,
        attachment: u64,
        generation: u64,
        focus: DisplayFocus,
    ) -> Result<()> {
        self.focus_target(
            id,
            (Some(session.0), session.1),
            SelectionTarget::Desktop(display_id),
            attachment,
            generation,
            FocusAction::Display(focus),
        )
    }

    fn focus_target(
        &self,
        id: u64,
        session: (Option<u64>, u64),
        target: SelectionTarget,
        attachment: u64,
        generation: u64,
        focus: FocusAction,
    ) -> Result<()> {
        let (session_id, connection_id) = session;
        ensure!(
            id != 0
                && session_id != Some(0)
                && connection_id != 0
                && attachment != 0
                && generation != 0
                && !matches!(
                    target,
                    SelectionTarget::Desktop(0) | SelectionTarget::Window(0)
                ),
            "invalid presentation identity"
        );
        self.events
            .sender
            .try_send(Incoming::FocusPresented {
                id,
                session_id,
                connection_id,
                target,
                attachment,
                generation,
                focus,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    /// Enable or mute remote speaker audio playback for this connection.
    /// Safe to call before or after connect; muting stops remote loopback capture.
    pub fn configure_session_audio(&self, allowed: bool) -> Result<()> {
        self.events
            .sender
            .try_send(Incoming::ConfigureSessionAudio { allowed })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    /// Configure session-scoped demand-driven microphone passthrough for this connection.
    /// Safe to call before or after connect; takes effect immediately when the remote
    /// host demands audio input.
    pub fn configure_session_microphone(
        &self,
        allowed: bool,
        device_id: Option<String>,
    ) -> Result<()> {
        self.events
            .sender
            .try_send(Incoming::ConfigureSessionMicrophone { allowed, device_id })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    /// Explicitly start or stop microphone capture for the current input owner.
    /// The terminal reply covers native readiness or completion of teardown.
    pub fn set_microphone(
        &self,
        id: u64,
        connection_id: u64,
        attachment: u64,
        enabled: bool,
    ) -> Result<()> {
        ensure!(
            id != 0 && connection_id != 0 && attachment != 0,
            "invalid microphone request identity"
        );
        self.events
            .sender
            .try_send(Incoming::Microphone {
                id,
                connection_id,
                attachment,
                enabled,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
    /// Run one catalog operation under the current Windows session grant.
    pub fn desktop_action(
        &self,
        id: u64,
        connection_id: u64,
        action: crate::DesktopAction,
    ) -> Result<()> {
        ensure!(
            id != 0 && connection_id != 0,
            "invalid remote action identity"
        );
        self.events
            .sender
            .try_send(Incoming::DesktopAction {
                id,
                connection_id,
                action,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    /// Pre-stage a remembered client placement before opening `window_id`.
    /// Queued FIFO on the viewer channel ahead of the subsequent open command.
    pub fn hint_window_placement(
        &self,
        window_id: u64,
        placement: MappedWindowPlacement,
    ) -> Result<()> {
        ensure!(window_id != 0, "invalid window identity");
        self.events
            .sender
            .try_send(Incoming::HintWindowPlacement {
                window_id,
                placement,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    /// Re-apply remembered per-topology placements to already-open mapped
    /// windows after a live display topology switch (e.g. unplugging VR).
    pub fn apply_window_placements(
        &self,
        connection_id: u64,
        placements: Vec<(u64, MappedWindowPlacement)>,
    ) -> Result<()> {
        ensure!(connection_id != 0, "invalid connection identity");
        self.events
            .sender
            .try_send(Incoming::ApplyWindowPlacements {
                connection_id,
                placements,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    /// Open another real APP stream without changing an existing input selection.
    pub fn open_window_view(&self, id: u64, connection_id: u64, window_id: u64) -> Result<()> {
        self.request_view(
            id,
            connection_id,
            crate::core::ViewAction::OpenWindow(window_id),
            false,
        )
    }

    /// Reopen a previously mapped APP window passively in the background below
    /// the selected foreground view without changing input selection or focus.
    pub fn reopen_background_window_view(
        &self,
        id: u64,
        connection_id: u64,
        window_id: u64,
    ) -> Result<()> {
        self.request_view(
            id,
            connection_id,
            crate::core::ViewAction::OpenWindow(window_id),
            true,
        )
    }

    /// Select a retained view once the Host has released the previous input owner.
    pub fn select_view(&self, id: u64, connection_id: u64, attachment: u64) -> Result<()> {
        self.request_view(
            id,
            connection_id,
            crate::core::ViewAction::Select(attachment),
            false,
        )
    }
    /// Retire one mapping. Closing the selected mapping leaves selection vacant.
    pub fn close_view(&self, id: u64, connection_id: u64, attachment: u64) -> Result<()> {
        self.request_view(
            id,
            connection_id,
            crate::core::ViewAction::Close(attachment),
            false,
        )
    }
    fn request_view(
        &self,
        id: u64,
        connection_id: u64,
        action: crate::core::ViewAction,
        background_restore: bool,
    ) -> Result<()> {
        ensure!(
            id != 0 && connection_id != 0,
            "invalid view request identity"
        );
        self.events
            .sender
            .try_send(Incoming::View {
                id,
                connection_id,
                action,
                background_restore,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
    pub fn exchange(
        &self,
        id: u64,
        connection_id: u64,
        attachment: u64,
        action: crate::EmbeddedExchange,
    ) -> Result<()> {
        ensure!(
            id != 0 && connection_id != 0 && attachment != 0,
            "invalid clipboard exchange identity"
        );
        self.events
            .sender
            .try_send(Incoming::Exchange {
                id,
                connection_id,
                attachment,
                action,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
    /// Cancel the original operation ID. A publication already committed at
    /// the recipient keeps its ordinary clipboard semantics.
    pub fn cancel_exchange(&self, id: u64, connection_id: u64, attachment: u64) -> Result<()> {
        self.events
            .sender
            .try_send(Incoming::CancelExchange {
                id,
                connection_id,
                attachment,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
    /// Fetch pixels or a progress value for one authorized directory entry.
    /// Completion is a WindowAsset event or an error Reply for this ID.
    pub fn read_window_asset(
        &self,
        id: u64,
        connection_id: u64,
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
    ) -> Result<()> {
        ensure!(window_id != 0, "invalid window identity");
        self.read_asset(
            id,
            connection_id,
            crate::core::AssetRead::Window(window_id, kind),
        )
    }

    /// Fetch the registered application's icon from a peer advertising launcher icons.
    pub fn read_launcher_icon(
        &self,
        id: u64,
        connection_id: u64,
        launcher_id: String,
    ) -> Result<()> {
        self.read_asset(
            id,
            connection_id,
            crate::core::AssetRead::LauncherIcon(launcher_id),
        )
    }

    /// Search one connected peer's application catalog. A newer query supersedes the previous one.
    pub fn search_applications(&self, id: u64, connection_id: u64, query: String) -> Result<()> {
        ensure!(id != 0 && connection_id != 0, "invalid search identity");
        self.events
            .sender
            .try_send(Incoming::CatalogRead {
                id,
                connection_id,
                command: anyremote_session::Command::SearchApplications { query },
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }

    fn read_asset(
        &self,
        id: u64,
        connection_id: u64,
        target: crate::core::AssetRead,
    ) -> Result<()> {
        ensure!(
            id != 0 && connection_id != 0,
            "invalid asset request identity"
        );
        self.events
            .sender
            .try_send(Incoming::CatalogRead {
                id,
                connection_id,
                command: target.into_command(),
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
    /// Wait for local viewer initialization. Authentication and remote
    /// directory discovery complete asynchronously through the observer.
    pub fn start(
        address: SocketAddr,
        identity: PathBuf,
        software: bool,
        observer: impl Fn(EmbeddedEvent) + Send + 'static,
    ) -> Result<Self> {
        Self::start_viewer(address, identity, software, false, observer)
    }

    /// Start an embedded viewer whose explicitly opened APPs and displays first
    /// appear in the background. The launcher transfers focus after presentation.
    pub fn start_for_launcher(
        address: SocketAddr,
        identity: PathBuf,
        software: bool,
        observer: impl Fn(EmbeddedEvent) + Send + 'static,
    ) -> Result<Self> {
        Self::start_viewer(address, identity, software, true, observer)
    }

    fn start_viewer(
        address: SocketAddr,
        identity: PathBuf,
        software: bool,
        defer_window_focus: bool,
        observer: impl Fn(EmbeddedEvent) + Send + 'static,
    ) -> Result<Self> {
        let (ready, initialized) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let startup = Startup {
            ready,
            stop: stop.clone(),
            defer_window_focus,
        };
        let worker = thread::Builder::new()
            .name("desktop-mapped-viewer".into())
            .spawn(move || {
                let observer = std::rc::Rc::new(observer);
                let result =
                    client::embedded(address, identity, software, startup, observer.clone());
                observer(EmbeddedEvent::Stopped(
                    result.as_ref().err().map(|e| format!("{e:#}")),
                ));
                result
            })?;
        match initialized.recv() {
            Ok(events) => Ok(Self {
                events,
                stop,
                worker: Some(worker),
            }),
            Err(_) => Err(worker
                .join()
                .map_err(|_| anyhow!("viewer initialization panicked"))?
                .err()
                .unwrap_or_else(|| anyhow!("viewer stopped during initialization"))),
        }
    }

    /// Queue an intent for this authenticated connection. Its terminal Reply
    /// reports attach/detach confirmation or a specific failure.
    pub fn select(&self, id: u64, connection_id: u64, intent: EmbeddedIntent) -> Result<()> {
        ensure!(id != 0, "request id must be nonzero");
        self.events
            .sender
            .try_send(Incoming::Select {
                id,
                connection_id,
                intent,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
}

impl Drop for EmbeddedClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        (self.events.wake)();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_handoff_requires_the_selected_picture_and_a_current_click() {
        let focus = |current: bool, expect_enter: bool| {
            FocusAction::Display(DisplayFocus {
                anchor: Some(40),
                preferred_monitor: None,
                is_current: Box::new(move || current),
                enter: Box::new(move |hwnd, still_current| {
                    assert!(expect_enter && still_current());
                    assert_eq!(hwnd, 70);
                    Ok(true)
                }),
            })
        };
        assert_eq!(focus(false, false).activate(true, 70), Ok(false));
        assert_eq!(focus(false, false).activate(false, 70), Ok(false));
        assert!(focus(true, false).activate(false, 70).is_err());
        assert_eq!(focus(true, true).activate(true, 70), Ok(true));
    }
    use crate::test_support::{header, window};
    use crate::viewport_state::ViewportState;
    use anyremote_session::ViewTarget;

    fn monitor(id: u64) -> DisplayInfo {
        DisplayInfo {
            display_id: id,
            name: format!("Display {id}"),
            revision: 3,
            bounds: [-100, 0, 0, 100],
            dpi: 144,
            primary: false,
        }
    }

    #[test]
    fn choose_and_close_only_the_authorized_kind_and_lifetime() {
        let windows = [window(true, 1)];
        let displays = [monitor(20), monitor(21)];
        let app = Some(SelectionTarget::Window(20));
        let desktop = Some(SelectionTarget::Desktop(20));
        let resolve = |intent: EmbeddedIntent, current, busy| {
            intent.resolve(current, busy, &windows, &displays)
        };
        assert_eq!(
            resolve(EmbeddedIntent::OpenDisplay(20), app, false).unwrap(),
            desktop
        );
        assert_eq!(
            resolve(EmbeddedIntent::Open(20), desktop, false).unwrap(),
            app
        );
        assert_eq!(
            resolve(EmbeddedIntent::OpenDisplay(21), desktop, false).unwrap(),
            Some(SelectionTarget::Desktop(21))
        );
        assert!(resolve(EmbeddedIntent::OpenDisplay(22), app, false).is_err());
        assert!(
            EmbeddedIntent::OpenDisplay(20)
                .resolve(app, false, &windows, &[])
                .is_err()
        );
        assert!(resolve(EmbeddedIntent::CloseDisplay(20), app, false).is_err());
        assert!(resolve(EmbeddedIntent::Close(20), desktop, false).is_err());
        assert!(resolve(EmbeddedIntent::CloseDisplay(20), desktop, true).is_err());
        assert_eq!(
            resolve(EmbeddedIntent::CloseDisplay(20), desktop, false).unwrap(),
            None
        );
    }

    #[test]
    fn desktop_first_frame_needs_no_app_viewport_and_input_requires_current_monitor_geometry() {
        let d = monitor(20);
        let displays = [d.clone()];
        let target = ViewTarget::Desktop {
            display_id: d.display_id,
        };
        let attachment = Attachment {
            id: 10,
            connection_id: 1,
            target,
        };
        let mut image = header(1, 1);
        assert!(desktop_picture(&attachment, Some(&image), &displays).is_none());
        image.mapping = ViewMapping::Desktop {
            display_id: d.display_id,
            revision: d.revision,
            bounds: d.bounds,
            dpi: d.dpi,
        };
        let mut decoded = Some(image);
        let presented = ViewportState::default()
            .presentation_for(Some(target), false)
            .take_ready(&mut decoded, |frame| frame)
            .unwrap();
        assert_eq!(
            desktop_picture(&attachment, Some(&presented), &displays),
            Some((10, 3))
        );
        assert!(desktop_picture(&attachment, None, &displays).is_none());
        assert!(desktop_picture(&attachment, Some(&presented), &[monitor(21)]).is_none());
        assert!(
            desktop_picture(
                &attachment,
                Some(&presented),
                &[DisplayInfo { revision: 4, ..d }]
            )
            .is_none()
        );
        assert!(
            desktop_picture(
                &Attachment {
                    id: 11,
                    ..attachment
                },
                Some(&presented),
                &displays
            )
            .is_none()
        );
        let app = ViewTarget::Window {
            window_id: 20,
            app_id: 1,
        };
        assert!(
            ViewportState::default()
                .presentation_for(Some(app), false)
                .take_ready(&mut Some(presented), |frame| frame)
                .is_none()
        );
    }
}
