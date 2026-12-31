#!/usr/bin/env bash
set -euo pipefail

# Installs and starts the macOS Virtual HID input stack for AnyRemote:
# 1. Karabiner-DriverKit-VirtualHIDDevice v8.0.0 (official signed .pkg)
# 2. AnyRemote privileged input broker (/Library/Application Support/AnyRemote/anyremote-macos-input-broker)
# 3. LaunchDaemons for automatic startup across reboots.
#
# Usage:
#   sudo ./scripts/Install-MacOsInputBroker.sh [--broker <path>] [--pkg <path>]
#   sudo ./scripts/Install-MacOsInputBroker.sh --uninstall

ACTION="install"
BROKER_SRC=""
PKG_SRC=""
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

KARABINER_VERSION="8.0.0"
KARABINER_PKG_NAME="Karabiner-DriverKit-VirtualHIDDevice-${KARABINER_VERSION}.pkg"
KARABINER_PKG_URL="https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice/releases/download/v${KARABINER_VERSION}/${KARABINER_PKG_NAME}"
KARABINER_MANAGER="/Applications/.Karabiner-VirtualHIDDevice-Manager.app/Contents/MacOS/Karabiner-VirtualHIDDevice-Manager"
KARABINER_DAEMON="/Library/Application Support/org.pqrs/Karabiner-DriverKit-VirtualHIDDevice/Applications/Karabiner-VirtualHIDDevice-Daemon.app/Contents/MacOS/Karabiner-VirtualHIDDevice-Daemon"
KARABINER_PLIST="/Library/LaunchDaemons/dev.anyremote.karabiner-vhidd.plist"

BROKER_DIR="/Library/Application Support/AnyRemote"
BROKER_DST="${BROKER_DIR}/anyremote-macos-input-broker"
BROKER_PLIST="/Library/LaunchDaemons/dev.anyremote.macos-input-broker.plist"
BROKER_SOCK="/tmp/anyremote-macos-hid.sock"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install) ACTION="install"; shift ;;
    --uninstall) ACTION="uninstall"; shift ;;
    --broker) BROKER_SRC="${2:-}"; shift 2 ;;
    --pkg) PKG_SRC="${2:-}"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ "$(id -u)" -ne 0 ]]; then
  echo "This script must run as root (use sudo or administrator privileges)." >&2
  exit 1
fi

if [[ "$ACTION" == "uninstall" ]]; then
  /bin/launchctl bootout "system/dev.anyremote.macos-input-broker" 2>/dev/null || true
  /bin/launchctl bootout "system/dev.anyremote.karabiner-vhidd" 2>/dev/null || true
  rm -f "$BROKER_PLIST" "$KARABINER_PLIST" "$BROKER_DST" "$BROKER_SOCK"
  echo "AnyRemote macOS Virtual HID broker uninstalled."
  exit 0
fi

# Locate broker binary (bundled inside AnyRemote.app/Contents/Helpers or local release build)
if [[ -z "$BROKER_SRC" ]]; then
  for candidate in \
    "${SCRIPT_DIR}/../Helpers/anyremote-macos-input-broker" \
    "${SCRIPT_DIR}/../apps/macos-input-broker/target/release/anyremote-macos-input-broker"; do
    if [[ -x "$candidate" ]]; then
      BROKER_SRC="$candidate"
      break
    fi
  done
fi

if [[ -z "$BROKER_SRC" || ! -x "$BROKER_SRC" ]]; then
  echo "Error: anyremote-macos-input-broker binary not found. Pass --broker <path> or rebuild AnyRemote." >&2
  exit 1
fi

# 1. Install Karabiner-DriverKit-VirtualHIDDevice v8.0.0 if not yet present
if [[ ! -x "$KARABINER_MANAGER" || ! -x "$KARABINER_DAEMON" ]]; then
  if [[ -z "$PKG_SRC" ]]; then
    for candidate in \
      "${SCRIPT_DIR}/${KARABINER_PKG_NAME}" \
      "${SCRIPT_DIR}/../artifacts/${KARABINER_PKG_NAME}"; do
      if [[ -f "$candidate" ]]; then
        PKG_SRC="$candidate"
        break
      fi
    done
  fi

  TMP_PKG=""
  if [[ -z "$PKG_SRC" || ! -f "$PKG_SRC" ]]; then
    TMP_PKG="/tmp/${KARABINER_PKG_NAME}"
    echo "==> Downloading ${KARABINER_PKG_NAME}"
    /usr/bin/curl -fsSL --retry 2 -o "$TMP_PKG" "$KARABINER_PKG_URL"
    PKG_SRC="$TMP_PKG"
  fi

  echo "==> Installing ${PKG_SRC}"
  /usr/sbin/installer -pkg "$PKG_SRC" -target /
  if [[ -n "$TMP_PKG" ]]; then
    rm -f "$TMP_PKG"
  fi
fi

# 2. Trigger Karabiner DriverKit system extension activation without blocking.
# `Karabiner-VirtualHIDDevice-Manager activate` blocks until the user clicks
# "Allow" in System Settings; detaching with closed stdio ensures `osascript`
# returns promptly while the LaunchDaemons are installed and started.
if [[ -x "$KARABINER_MANAGER" ]]; then
  echo "==> Triggering Karabiner VirtualHIDDevice system extension activation"
  CONSOLE_USER="$(/usr/bin/stat -f%Su /dev/console 2>/dev/null || true)"
  if [[ -n "$CONSOLE_USER" && "$CONSOLE_USER" != "root" && "$CONSOLE_USER" != "loginwindow" ]]; then
    /usr/bin/nohup /usr/bin/su -l "$CONSOLE_USER" -c "'$KARABINER_MANAGER' activate" \
      </dev/null >/var/log/anyremote-karabiner-activate.log 2>&1 &
  else
    /usr/bin/nohup "$KARABINER_MANAGER" activate \
      </dev/null >/var/log/anyremote-karabiner-activate.log 2>&1 &
  fi
fi

# 3. Ensure Karabiner-VirtualHIDDevice-Daemon is managed by LaunchDaemon
if ! /usr/bin/pgrep -x "Karabiner-VirtualHIDDevice-Daemon" >/dev/null 2>&1; then
  cat > "$KARABINER_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.anyremote.karabiner-vhidd</string>
  <key>ProgramArguments</key>
  <array>
    <string>${KARABINER_DAEMON}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>/var/log/anyremote-karabiner-vhidd.log</string>
  <key>StandardErrorPath</key>
  <string>/var/log/anyremote-karabiner-vhidd.log</string>
</dict>
</plist>
PLIST
  chmod 644 "$KARABINER_PLIST"
  chown root:wheel "$KARABINER_PLIST"
  /bin/launchctl bootout "system/dev.anyremote.karabiner-vhidd" 2>/dev/null || true
  /bin/launchctl bootstrap system "$KARABINER_PLIST"
  /bin/launchctl kickstart -k "system/dev.anyremote.karabiner-vhidd" || true
fi

# 4. Install anyremote-macos-input-broker binary & LaunchDaemon
mkdir -p "$BROKER_DIR"
cp "$BROKER_SRC" "$BROKER_DST"
chmod 755 "$BROKER_DST"
chown root:wheel "$BROKER_DST"

cat > "$BROKER_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.anyremote.macos-input-broker</string>
  <key>ProgramArguments</key>
  <array>
    <string>${BROKER_DST}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>/var/log/anyremote-macos-input-broker.log</string>
  <key>StandardErrorPath</key>
  <string>/var/log/anyremote-macos-input-broker.log</string>
</dict>
</plist>
PLIST
chmod 644 "$BROKER_PLIST"
chown root:wheel "$BROKER_PLIST"

/bin/launchctl bootout "system/dev.anyremote.macos-input-broker" 2>/dev/null || true
/bin/launchctl bootstrap system "$BROKER_PLIST"
/bin/launchctl kickstart -k "system/dev.anyremote.macos-input-broker" || true

echo "==> AnyRemote macOS Virtual HID broker installed and started."
