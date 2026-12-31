# AnyRemote macOS Virtual HID Input Broker

`anyremote-macos-input-broker` is an optional privileged helper on macOS (parallel to `apps/windows-input-broker` on Windows) that bridges `AnyRemote.app` to **Karabiner-DriverKit-VirtualHIDDevice** (`Karabiner-VirtualHIDDevice-Daemon`).

When running, `anyremote-host-macos` automatically upgrades mouse clicks, drags, and scroll wheel events to real DriverKit hardware HID pointing reports while keeping `CGWarpMouseCursorPosition` for exact absolute cursor positioning—enabling native interaction with the macOS **Dock**, **Menu Bar**, **Control Center**, and system dialogs on macOS 15–27 without disabling SIP or needing a custom Apple `com.apple.developer.hid.virtual.device` entitlement.

## Prerequisites

1. Install **Karabiner-DriverKit-VirtualHIDDevice v8.0.0** (`client_protocol_version: 7`, matching `karabiner-driverkit 0.4.x`):
   - Download `Karabiner-DriverKit-VirtualHIDDevice-8.0.0.pkg` from <https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice/releases>.
2. Activate the DriverKit system extension and start the daemon:
   ```bash
   /Applications/.Karabiner-VirtualHIDDevice-Manager.app/Contents/MacOS/Karabiner-VirtualHIDDevice-Manager activate
   ```
   Allow the system extension in **System Settings → Privacy & Security** when prompted, and start `Karabiner-VirtualHIDDevice-Daemon`:
   ```bash
   sudo /Library/Application\ Support/org.pqrs/Karabiner-DriverKit-VirtualHIDDevice/Applications/Karabiner-VirtualHIDDevice-Daemon.app/Contents/MacOS/Karabiner-VirtualHIDDevice-Daemon &
   ```

## Build & Run

```bash
cargo build --release --manifest-path apps/macos-input-broker/Cargo.toml
```

Verify the virtual pointing device is ready:

```bash
sudo apps/macos-input-broker/target/release/anyremote-macos-input-broker --check
```

Start the broker (listens on `/tmp/anyremote-macos-hid.sock` by default):

```bash
sudo apps/macos-input-broker/target/release/anyremote-macos-input-broker
```

Once running, `AnyRemote.app` automatically detects `/tmp/anyremote-macos-hid.sock` and routes mouse clicks, drags, and scroll events through the virtual HID pointing device. Stopping the broker cleanly falls back to `CGEventPost`.
