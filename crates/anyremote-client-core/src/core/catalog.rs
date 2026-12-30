use super::*;
use anyremote_session::WindowAssetKind;

#[derive(Debug)]
pub enum AssetRead {
    Window(u64, WindowAssetKind),
    LauncherIcon(String),
}

impl AssetRead {
    pub(super) fn from_command(command: &Command) -> Option<Self> {
        match command {
            Command::ReadWindowAsset { window_id, kind } => Some(Self::Window(*window_id, *kind)),
            Command::ReadLauncherIcon { launcher_id } => {
                Some(Self::LauncherIcon(launcher_id.clone()))
            }
            _ => None,
        }
    }

    pub fn into_command(self) -> Command {
        match self {
            Self::Window(window_id, kind) => Command::ReadWindowAsset { window_id, kind },
            Self::LauncherIcon(launcher_id) => Command::ReadLauncherIcon { launcher_id },
        }
    }

    pub(super) fn authorized(
        &self,
        windows: &[WindowInfo],
        launchers: &[LauncherInfo],
        icon_results: &std::collections::BTreeSet<String>,
        icons: bool,
    ) -> bool {
        match self {
            Self::Window(window, _) => ClientCore::has_asset_window(windows, *window),
            Self::LauncherIcon(id) => {
                icons && (launchers.iter().any(|l| &l.id == id) || icon_results.contains(id))
            }
        }
    }

    pub(super) fn complete(&self, core: &ClientCore, id: u64, event: ServerEvent) -> Effect {
        if let ServerEvent::Error { error, .. } = event {
            return Effect::SelectionResult(id, Err(error.message));
        }
        if let Some(connection_id) = core.connection_id
            && core.remote_allowed()
            && self.authorized(
                &core.windows,
                &core.launchers,
                &core.icon_results,
                core.launcher_icons,
            )
        {
            match (self, event) {
                (
                    Self::Window(window, kind),
                    ServerEvent::WindowAsset {
                        window_id, asset, ..
                    },
                ) if window_id == *window && asset.kind() == *kind => {
                    return Effect::WindowAsset {
                        id,
                        connection_id,
                        window_id,
                        asset,
                    };
                }
                (
                    Self::LauncherIcon(expected),
                    ServerEvent::LauncherIcon {
                        launcher_id, image, ..
                    },
                ) if &launcher_id == expected => {
                    return Effect::LauncherIcon {
                        id,
                        connection_id,
                        launcher_id,
                        icon: image,
                    };
                }
                _ => {}
            }
        }
        Effect::SelectionResult(
            id,
            Err("asset reply no longer matches the authorized target".into()),
        )
    }
}

const MAX_DISCOVERED_ICON_IDS: usize = 2048;

impl ClientCore {
    pub(super) fn supersede_search(&mut self) {
        self.search_results.clear();
        if let Some(wire) = self
            .pending
            .iter()
            .find_map(|(id, p)| p.search.then_some(*id))
            && let Some(pending) = self.pending.remove(&wire)
        {
            self.error(
                pending.ids[0],
                "search_superseded",
                "application search retired",
            );
        }
    }

    pub(super) fn clear_search(&mut self) {
        self.supersede_search();
        self.icon_results.clear();
        self.retire_asset_reads(false);
    }

    pub(super) fn finish_search(&mut self, id: u64, event: ServerEvent) {
        match event {
            ServerEvent::ApplicationSearchResults {
                applications,
                truncated,
                ..
            } if self.app_search && self.remote_allowed() && self.connection_id.is_some() => {
                for app in &applications {
                    if self.icon_results.len() < MAX_DISCOVERED_ICON_IDS
                        || self.icon_results.contains(&app.id)
                    {
                        self.icon_results.insert(app.id.clone());
                    }
                }
                self.search_results.clone_from(&applications);
                self.effects.push(Effect::ApplicationSearchResults {
                    id,
                    connection_id: self.connection_id.expect("connected peer"),
                    applications,
                    truncated,
                });
            }
            ServerEvent::Error { error, .. } => self.error(id, "search_failed", error.message),
            _ => self.error(
                id,
                "search_unavailable",
                "application search reply is no longer valid",
            ),
        }
    }
}
