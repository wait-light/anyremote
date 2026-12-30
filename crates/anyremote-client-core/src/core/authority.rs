//! Windows logon authority is independent of the QUIC host incarnation and
//! keyboard epoch. A reconnect must confirm it again before sending input.
use anyremote_session::{WindowsSessionInfo, WindowsSessionState};

#[derive(Default)]
pub(super) struct Authority {
    pub status: Option<WindowsSessionInfo>,
    confirmed: bool,
    return_request: Option<u64>,
}

impl Authority {
    pub fn allowed(&self) -> bool {
        self.confirmed
            && self.return_request.is_none()
            && self
                .status
                .as_ref()
                .is_some_and(|status| status.state == WindowsSessionState::RemoteAllowed)
    }

    pub fn disconnected(&mut self) {
        self.confirmed = false;
        self.return_request = None;
    }

    pub fn requested_return(&mut self, wire: u64) {
        self.return_request = Some(wire);
    }

    pub fn completed(&mut self, wire: Option<u64>) {
        if wire.is_some() && self.return_request == wire {
            self.return_request = None;
        }
    }

    /// Ignore older observations. A revoked generation cannot be authorized by
    /// another remote request or a later snapshot of that same generation.
    /// Returns whether current input intent must be cancelled.
    pub fn observe(&mut self, status: &WindowsSessionInfo) -> anyhow::Result<bool> {
        status.validate()?;
        if let Some(old) = &self.status {
            anyhow::ensure!(
                old.session_identity == status.session_identity
                    && old.windows_session_id == status.windows_session_id,
                "host changed its bound Windows logon session"
            );
            if status.generation < old.generation || status.revision < old.revision {
                return Ok(false);
            }
            if old.generation == status.generation {
                if old.state != WindowsSessionState::RemoteAllowed
                    && status.state == WindowsSessionState::RemoteAllowed
                {
                    return Ok(false);
                }
                anyhow::ensure!(
                    old.revision != status.revision || old == status,
                    "Windows session changed without advancing its revision"
                );
            } else {
                anyhow::ensure!(
                    status.revision > old.revision,
                    "new Windows authority generation requires a newer revision"
                );
            }
        }
        let revoke = status.state != WindowsSessionState::RemoteAllowed
            || self
                .status
                .as_ref()
                .is_some_and(|old| old.generation != status.generation);
        self.status = Some(status.clone());
        self.confirmed = true;
        Ok(revoke)
    }
}
