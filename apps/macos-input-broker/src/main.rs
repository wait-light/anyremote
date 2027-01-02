//! Privileged macOS Virtual HID input broker (`anyremote-macos-input-broker`).
//!
//! Bridges unprivileged `AnyRemote.app` (via a local Unix-domain socket) to
//! `Karabiner-DriverKit-VirtualHIDDevice` (`Karabiner-VirtualHIDDevice-Daemon`,
//! which requires root privileges), allowing macOS full-desktop sessions to inject
//! genuine hardware-level mouse clicks, drags, and scroll events into Dock,
//! Menu Bar, Control Center, and system dialogs on macOS 15–27.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const DEFAULT_SOCKET_PATH: &str = "/tmp/anyremote-macos-hid.sock";
const SOCKET_ENV: &str = "ANYREMOTE_MACOS_HID_SOCKET";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HidMouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl HidMouseButton {
    /// 1-indexed HID pointing button number expected by `karabiner-driverkit`.
    const fn hid_index(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 3,
            Self::X1 => 4,
            Self::X2 => 5,
        }
    }

    const fn mask(self) -> u8 {
        1 << (self.hid_index() - 1)
    }

    const ALL: [Self; 5] = [Self::Left, Self::Right, Self::Middle, Self::X1, Self::X2];
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum HidBrokerCommand {
    Ping,
    SetButton { button: HidMouseButton, down: bool },
    SetKey { usage_page: u16, usage: u16, down: bool },
    MoveRelative { dx: i8, dy: i8 },
    Scroll { vertical: i8, horizontal: i8 },
    ReleaseAll,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum HidBrokerReply {
    Ok,
    Pong { backend: String, ready: bool },
    Err { message: String },
}

trait VirtualPointerDevice: Send {
    fn backend_name(&self) -> &'static str;
    fn is_ready(&self) -> bool;
    fn is_keyboard_ready(&self) -> bool;
    fn button_press(&mut self, button: HidMouseButton);
    fn button_release(&mut self, button: HidMouseButton);
    fn send_key(&mut self, usage_page: u16, usage: u16, down: bool) -> bool;
    fn post_motion(&mut self, dx: i8, dy: i8, vertical_wheel: i8, horizontal_wheel: i8);
}

#[cfg(target_os = "macos")]
struct KarabinerVirtualPointer {
    initialized: bool,
}

#[cfg(target_os = "macos")]
impl KarabinerVirtualPointer {
    fn connect() -> Result<Self> {
        if !karabiner_driverkit::driver_activated() {
            bail!(
                "Karabiner-DriverKit-VirtualHIDDevice is not activated. \
                 Install Karabiner-DriverKit-VirtualHIDDevice v8.0.0 and activate its \
                 system extension first."
            );
        }
        // Register a non-matching dummy VID:PID so `grab()` initializes the virtual
        // HID output sink without seizing any physical keyboard on the Mac.
        let _ = karabiner_driverkit::register_device_vidpid(0x0000, 0x0000);
        if !karabiner_driverkit::grab() {
            bail!(
                "Failed to connect to Karabiner-VirtualHIDDevice-Daemon \
                 (ensure this broker runs as root and the daemon is active)."
            );
        }
        // Give the listener thread a moment to enter its runloop, then release input
        // seizure so only the virtual HID output sink remains active.
        std::thread::sleep(Duration::from_millis(150));
        karabiner_driverkit::release_input_only();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !karabiner_driverkit::is_pointing_ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Self { initialized: true })
    }
}

#[cfg(target_os = "macos")]
impl VirtualPointerDevice for KarabinerVirtualPointer {
    fn backend_name(&self) -> &'static str {
        "karabiner-driverkit"
    }

    fn is_ready(&self) -> bool {
        self.initialized && karabiner_driverkit::is_pointing_ready()
    }

    fn is_keyboard_ready(&self) -> bool {
        self.initialized && karabiner_driverkit::is_sink_ready()
    }

    fn button_press(&mut self, button: HidMouseButton) {
        karabiner_driverkit::pointing_button_press(button.hid_index());
    }

    fn button_release(&mut self, button: HidMouseButton) {
        karabiner_driverkit::pointing_button_release(button.hid_index());
    }

    fn send_key(&mut self, usage_page: u16, usage: u16, down: bool) -> bool {
        if !self.is_keyboard_ready() {
            return false;
        }
        let mut ev = karabiner_driverkit::DKEvent {
            value: u64::from(down),
            page: u32::from(usage_page),
            code: u32::from(usage),
            device_hash: 0,
        };
        karabiner_driverkit::send_key(&mut ev) == 0
    }

    fn post_motion(&mut self, dx: i8, dy: i8, vertical_wheel: i8, horizontal_wheel: i8) {
        karabiner_driverkit::pointing_post_motion(dx, dy, vertical_wheel, horizontal_wheel);
    }
}

#[cfg(target_os = "macos")]
impl Drop for KarabinerVirtualPointer {
    fn drop(&mut self) {
        if self.initialized {
            for btn in HidMouseButton::ALL {
                karabiner_driverkit::pointing_button_release(btn.hid_index());
            }
            karabiner_driverkit::release();
            self.initialized = false;
        }
    }
}

struct BrokerState<D: VirtualPointerDevice> {
    device: D,
    held_buttons: u8,
    held_keys: HashSet<(u16, u16)>,
}

impl<D: VirtualPointerDevice> BrokerState<D> {
    fn new(device: D) -> Self {
        Self {
            device,
            held_buttons: 0,
            held_keys: HashSet::new(),
        }
    }

    fn apply(&mut self, cmd: HidBrokerCommand) -> HidBrokerReply {
        match cmd {
            HidBrokerCommand::Ping => HidBrokerReply::Pong {
                backend: self.device.backend_name().to_owned(),
                ready: self.device.is_ready(),
            },
            HidBrokerCommand::SetButton { button, down } => {
                if !self.device.is_ready() {
                    return HidBrokerReply::Err {
                        message: "virtual pointing device not ready".into(),
                    };
                }
                if down {
                    self.held_buttons |= button.mask();
                    self.device.button_press(button);
                } else {
                    self.held_buttons &= !button.mask();
                    self.device.button_release(button);
                }
                HidBrokerReply::Ok
            }
            HidBrokerCommand::SetKey {
                usage_page,
                usage,
                down,
            } => {
                if !self.device.is_keyboard_ready() {
                    return HidBrokerReply::Err {
                        message: "virtual keyboard sink not ready".into(),
                    };
                }
                if !self.device.send_key(usage_page, usage, down) {
                    return HidBrokerReply::Err {
                        message: "virtual keyboard send_key failed".into(),
                    };
                }
                if down {
                    self.held_keys.insert((usage_page, usage));
                } else {
                    self.held_keys.remove(&(usage_page, usage));
                }
                HidBrokerReply::Ok
            }
            HidBrokerCommand::MoveRelative { dx, dy } => {
                if !self.device.is_ready() {
                    return HidBrokerReply::Err {
                        message: "virtual pointing device not ready".into(),
                    };
                }
                self.device.post_motion(dx, dy, 0, 0);
                HidBrokerReply::Ok
            }
            HidBrokerCommand::Scroll {
                vertical,
                horizontal,
            } => {
                if !self.device.is_ready() {
                    return HidBrokerReply::Err {
                        message: "virtual pointing device not ready".into(),
                    };
                }
                self.device.post_motion(0, 0, vertical, horizontal);
                HidBrokerReply::Ok
            }
            HidBrokerCommand::ReleaseAll => {
                self.release_all();
                HidBrokerReply::Ok
            }
        }
    }

    fn release_all(&mut self) {
        if self.held_buttons != 0 {
            for btn in HidMouseButton::ALL {
                if (self.held_buttons & btn.mask()) != 0 {
                    self.device.button_release(btn);
                }
            }
            self.held_buttons = 0;
        }
        if !self.held_keys.is_empty() {
            let keys: Vec<(u16, u16)> = self.held_keys.drain().collect();
            for (page, usage) in keys {
                let _ = self.device.send_key(page, usage, false);
            }
        }
    }
}

fn handle_client<D: VirtualPointerDevice>(
    mut stream: UnixStream,
    state: &Arc<Mutex<BrokerState<D>>>,
) {
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let reply = match serde_json::from_str::<HidBrokerCommand>(line.trim()) {
            Ok(cmd) => state.lock().unwrap_or_else(|e| e.into_inner()).apply(cmd),
            Err(err) => HidBrokerReply::Err {
                message: format!("invalid command: {err}"),
            },
        };
        line.clear();
        let Ok(mut out) = serde_json::to_vec(&reply) else {
            break;
        };
        out.push(b'\n');
        if stream.write_all(&out).is_err() {
            break;
        }
    }
    // Never leave virtual mouse buttons stuck down when a client disconnects.
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .release_all();
}

fn resolve_socket_path(args: &[String]) -> PathBuf {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--socket"
            && let Some(val) = iter.next()
        {
            return PathBuf::from(val);
        }
    }
    std::env::var_os(SOCKET_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH))
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn bind_socket(path: &Path) -> Result<UnixListener> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("bind broker unix socket {}", path.display()))?;
    // Allow the logged-in desktop user running AnyRemote.app to connect to the
    // root-owned broker socket.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))
        .with_context(|| format!("chmod 0666 {}", path.display()))?;
    listener
        .set_nonblocking(true)
        .context("set nonblocking accept on broker socket")?;
    Ok(listener)
}

#[cfg(target_os = "macos")]
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let check_only = args.iter().any(|a| a == "--check");

    let pointer = KarabinerVirtualPointer::connect()?;
    let ready = pointer.is_ready();
    if check_only {
        println!(
            "backend={} driver_activated={} pointing_ready={} keyboard_ready={}",
            pointer.backend_name(),
            karabiner_driverkit::driver_activated(),
            ready,
            pointer.is_keyboard_ready()
        );
        if !ready {
            bail!("virtual pointing device did not become ready within 5s");
        }
        return Ok(());
    }

    let socket_path = resolve_socket_path(&args);
    let listener = bind_socket(&socket_path)?;
    let _cleanup = SocketCleanup(socket_path.clone());

    let running = Arc::new(AtomicBool::new(true));
    let state = Arc::new(Mutex::new(BrokerState::new(pointer)));

    eprintln!(
        "[anyremote-macos-input-broker] listening on {} (pointing_ready={})",
        socket_path.display(),
        ready
    );

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let state = state.clone();
                std::thread::spawn(move || {
                    handle_client(stream, &state);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                eprintln!("[anyremote-macos-input-broker] accept error: {err}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() -> Result<()> {
    let _ = (resolve_socket_path(&[]), DEFAULT_SOCKET_PATH);
    bail!("anyremote-macos-input-broker is only supported on macOS");
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePointer {
        ready: bool,
        events: Vec<String>,
    }

    impl VirtualPointerDevice for FakePointer {
        fn backend_name(&self) -> &'static str {
            "fake"
        }

        fn is_ready(&self) -> bool {
            self.ready
        }

        fn is_keyboard_ready(&self) -> bool {
            self.ready
        }

        fn button_press(&mut self, button: HidMouseButton) {
            self.events.push(format!("down:{button:?}"));
        }

        fn button_release(&mut self, button: HidMouseButton) {
            self.events.push(format!("up:{button:?}"));
        }

        fn send_key(&mut self, usage_page: u16, usage: u16, down: bool) -> bool {
            self.events.push(format!(
                "key:{}:{usage_page:#x}:{usage:#x}",
                if down { "down" } else { "up" }
            ));
            true
        }

        fn post_motion(&mut self, dx: i8, dy: i8, v: i8, h: i8) {
            self.events.push(format!("motion:{dx},{dy},{v},{h}"));
        }
    }

    #[test]
    fn broker_state_tracks_buttons_and_releases_on_cleanup() {
        let mut state = BrokerState::new(FakePointer {
            ready: true,
            events: Vec::new(),
        });
        assert_eq!(
            state.apply(HidBrokerCommand::Ping),
            HidBrokerReply::Pong {
                backend: "fake".into(),
                ready: true,
            }
        );
        assert_eq!(
            state.apply(HidBrokerCommand::SetButton {
                button: HidMouseButton::Left,
                down: true,
            }),
            HidBrokerReply::Ok
        );
        assert_eq!(
            state.apply(HidBrokerCommand::MoveRelative { dx: 10, dy: -5 }),
            HidBrokerReply::Ok
        );
        assert_eq!(
            state.apply(HidBrokerCommand::Scroll {
                vertical: -2,
                horizontal: 0,
            }),
            HidBrokerReply::Ok
        );
        assert_eq!(
            state.apply(HidBrokerCommand::SetKey {
                usage_page: 0x07,
                usage: 0x04,
                down: true,
            }),
            HidBrokerReply::Ok
        );
        state.release_all();
        assert_eq!(
            state.device.events,
            vec![
                "down:Left",
                "motion:10,-5,0,0",
                "motion:0,0,-2,0",
                "key:down:0x7:0x4",
                "up:Left",
                "key:up:0x7:0x4",
            ]
        );
    }
}
