//! Local Unix-domain IPC client for the privileged `macos-input-broker` helper.
//!
//! When `macos-input-broker` is running (backed by DriverKit Virtual HID such as
//! Karabiner-DriverKit-VirtualHIDDevice, or a future native CoreHID `HIDVirtualDevice`),
//! `MacInputInjector` routes mouse button clicks, drags, and scroll wheel events through
//! this broker so macOS WindowServer processes them as genuine physical HID events
//! (enabling full Dock, Menu Bar, Control Center, and system dialog interaction).
//!
//! When the broker socket is unavailable, [`HidBrokerClient`] stays idle with a short
//! reconnect backoff and lets [`crate::MacInputInjector`] fall back to `CGEventPost`.

use anyremote_input::Button;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// Default Unix-domain socket path exposed by `macos-input-broker`.
pub const DEFAULT_HID_BROKER_SOCKET: &str = "/tmp/anyremote-macos-hid.sock";

/// Environment variable overriding [`DEFAULT_HID_BROKER_SOCKET`].
pub const HID_BROKER_SOCKET_ENV: &str = "ANYREMOTE_MACOS_HID_SOCKET";

const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
#[cfg(unix)]
const IO_TIMEOUT: Duration = Duration::from_millis(150);

/// Mouse button identifier for the `macos-input-broker` IPC protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HidMouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl From<Button> for HidMouseButton {
    fn from(value: Button) -> Self {
        match value {
            Button::Left => Self::Left,
            Button::Right => Self::Right,
            Button::Middle => Self::Middle,
            Button::X1 => Self::X1,
            Button::X2 => Self::X2,
        }
    }
}

/// Request frame sent as a single newline-delimited JSON line to `macos-input-broker`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HidBrokerCommand {
    /// Checks whether the broker and its virtual HID device are ready.
    Ping,
    /// Updates a single mouse button state and posts a virtual HID pointing report.
    SetButton { button: HidMouseButton, down: bool },
    /// Updates a single USB HID keyboard key state (`usage_page = 0x07` for Keyboard/Keypad).
    SetKey {
        usage_page: u16,
        usage: u16,
        down: bool,
    },
    /// Posts a relative pointer motion report (`dx`, `dy` in `i8` HID units).
    MoveRelative { dx: i8, dy: i8 },
    /// Posts a vertical/horizontal scroll wheel report.
    Scroll { vertical: i8, horizontal: i8 },
    /// Releases all currently held virtual mouse buttons.
    ReleaseAll,
}

/// Reply frame returned as a single newline-delimited JSON line from `macos-input-broker`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HidBrokerReply {
    Ok,
    Pong { backend: String, ready: bool },
    Err { message: String },
}

/// Resolves the configured broker socket path from [`HID_BROKER_SOCKET_ENV`] or the default.
pub fn resolve_broker_socket_path() -> PathBuf {
    std::env::var_os(HID_BROKER_SOCKET_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_HID_BROKER_SOCKET))
}

/// Auto-reconnecting client for `macos-input-broker`.
pub struct HidBrokerClient {
    socket_path: PathBuf,
    #[cfg(unix)]
    stream: Option<std::os::unix::net::UnixStream>,
    last_attempt: Option<Instant>,
    any_button_down: bool,
    any_key_down: bool,
}

impl Default for HidBrokerClient {
    fn default() -> Self {
        Self::new(resolve_broker_socket_path())
    }
}

impl HidBrokerClient {
    /// Creates a client targeting `socket_path` (connects lazily on first use).
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            #[cfg(unix)]
            stream: None,
            last_attempt: None,
            any_button_down: false,
            any_key_down: false,
        }
    }

    /// Returns `true` if the broker socket is currently connected (or connects now).
    pub fn is_available(&mut self) -> bool {
        #[cfg(unix)]
        {
            self.ensure_connected().is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Queries the broker for its active backend name and virtual pointing readiness.
    pub fn ping(&mut self) -> Option<(String, bool)> {
        match self.send_command(&HidBrokerCommand::Ping) {
            Ok(HidBrokerReply::Pong { backend, ready }) => Some((backend, ready)),
            _ => None,
        }
    }

    /// Sends a mouse button state change to the virtual HID broker.
    ///
    /// Returns `Ok(true)` if handled by the broker, or `Ok(false)` if the broker is
    /// unavailable so the caller can fall back to `CGEventPost`.
    pub fn try_set_button(&mut self, button: Button, down: bool) -> bool {
        let cmd = HidBrokerCommand::SetButton {
            button: button.into(),
            down,
        };
        if self.send_command(&cmd).is_ok() {
            if down {
                self.any_button_down = true;
            }
            true
        } else {
            false
        }
    }

    /// Sends relative pointer movement in `[-127, 127]` chunks during a virtual HID drag.
    pub fn try_move_relative(&mut self, mut dx: i32, mut dy: i32) -> bool {
        if dx == 0 && dy == 0 {
            return self.is_available();
        }
        while dx != 0 || dy != 0 {
            let step_x = dx.clamp(-127, 127) as i8;
            let step_y = dy.clamp(-127, 127) as i8;
            dx -= i32::from(step_x);
            dy -= i32::from(step_y);
            if self
                .send_command(&HidBrokerCommand::MoveRelative {
                    dx: step_x,
                    dy: step_y,
                })
                .is_err()
            {
                return false;
            }
        }
        true
    }

    /// Sends a scroll wheel report to the virtual HID broker.
    pub fn try_scroll(&mut self, vertical: i8, horizontal: i8) -> bool {
        self.send_command(&HidBrokerCommand::Scroll {
            vertical,
            horizontal,
        })
        .is_ok()
    }

    /// Sends a USB HID keyboard key transition to the virtual HID broker.
    ///
    /// Returns `true` if handled by DriverKit virtual keyboard, or `false` if unavailable
    /// so the caller can fall back to `CGEventPost`.
    pub fn try_set_key(&mut self, usage_page: u16, usage: u16, down: bool) -> bool {
        let cmd = HidBrokerCommand::SetKey {
            usage_page,
            usage,
            down,
        };
        if self.send_command(&cmd).is_ok() {
            if down {
                self.any_key_down = true;
            }
            true
        } else {
            false
        }
    }

    /// Releases all virtual mouse buttons and keys if any were pressed through this client.
    pub fn release_all(&mut self) {
        if self.any_button_down || self.any_key_down {
            let _ = self.send_command(&HidBrokerCommand::ReleaseAll);
            self.any_button_down = false;
            self.any_key_down = false;
        }
    }

    #[cfg(unix)]
    fn ensure_connected(&mut self) -> Option<&mut std::os::unix::net::UnixStream> {
        if self.stream.is_some() {
            return self.stream.as_mut();
        }
        if let Some(last) = self.last_attempt
            && last.elapsed() < RECONNECT_BACKOFF
        {
            return None;
        }
        self.last_attempt = Some(Instant::now());
        let stream = std::os::unix::net::UnixStream::connect(&self.socket_path).ok()?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        self.stream = Some(stream);
        self.stream.as_mut()
    }

    #[cfg(unix)]
    fn send_command(&mut self, cmd: &HidBrokerCommand) -> Result<HidBrokerReply, ()> {
        use std::io::{BufRead, BufReader, Write};

        let mut payload = serde_json::to_vec(cmd).map_err(|_| ())?;
        payload.push(b'\n');

        let stream = self.ensure_connected().ok_or(())?;
        if stream.write_all(&payload).is_err() {
            self.stream = None;
            return Err(());
        }
        let mut line = String::new();
        let mut reader = BufReader::new(&*stream);
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            self.stream = None;
            return Err(());
        }
        match serde_json::from_str::<HidBrokerReply>(line.trim()) {
            Ok(HidBrokerReply::Err { .. }) | Err(_) => Err(()),
            Ok(reply) => Ok(reply),
        }
    }

    #[cfg(not(unix))]
    fn send_command(&mut self, _cmd: &HidBrokerCommand) -> Result<HidBrokerReply, ()> {
        let _ = (&self.socket_path, self.last_attempt, RECONNECT_BACKOFF);
        Err(())
    }
}

impl Drop for HidBrokerClient {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        thread,
    };

    #[test]
    fn broker_client_round_trips_button_drag_scroll_and_release() {
        let path = std::env::temp_dir().join(format!(
            "anyremote-hid-broker-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind temp unix socket");

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept client");
            let mut reader = BufReader::new(conn.try_clone().expect("clone stream"));
            let mut received = Vec::new();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let cmd: HidBrokerCommand =
                    serde_json::from_str(line.trim()).expect("valid command json");
                let reply = match cmd {
                    HidBrokerCommand::Ping => HidBrokerReply::Pong {
                        backend: "test".into(),
                        ready: true,
                    },
                    _ => HidBrokerReply::Ok,
                };
                received.push(cmd);
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                conn.write_all(&bytes).unwrap();
                line.clear();
            }
            received
        });

        let mut client = HidBrokerClient::new(path.clone());
        assert!(client.is_available());
        assert!(client.try_set_button(Button::Left, true));
        assert!(client.try_move_relative(200, -150));
        assert!(client.try_scroll(-3, 0));
        assert!(client.try_set_button(Button::Left, false));
        assert!(client.try_set_key(0x07, 0x04, true));
        assert!(client.try_set_key(0x07, 0x04, false));
        drop(client);

        let received = server.join().expect("server thread");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            received,
            vec![
                HidBrokerCommand::SetButton {
                    button: HidMouseButton::Left,
                    down: true,
                },
                HidBrokerCommand::MoveRelative { dx: 127, dy: -127 },
                HidBrokerCommand::MoveRelative { dx: 73, dy: -23 },
                HidBrokerCommand::Scroll {
                    vertical: -3,
                    horizontal: 0,
                },
                HidBrokerCommand::SetButton {
                    button: HidMouseButton::Left,
                    down: false,
                },
                HidBrokerCommand::SetKey {
                    usage_page: 0x07,
                    usage: 0x04,
                    down: true,
                },
                HidBrokerCommand::SetKey {
                    usage_page: 0x07,
                    usage: 0x04,
                    down: false,
                },
                HidBrokerCommand::ReleaseAll,
            ]
        );
    }

    #[test]
    fn missing_broker_socket_falls_back_cleanly() {
        let path = std::env::temp_dir().join("anyremote-nonexistent-hid-broker.sock");
        let _ = std::fs::remove_file(&path);
        let mut client = HidBrokerClient::new(path);
        assert!(!client.is_available());
        assert!(!client.try_set_button(Button::Left, true));
    }
}
