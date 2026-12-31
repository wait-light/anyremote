#!/usr/bin/env bash
set -euo pipefail

# Build and package the macOS AnyRemote desktop client (.app, optional --dmg)
# Usage: ./scripts/Build-MacOsRelease.sh [--skip-bundle] [--dmg]

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKIP_BUNDLE=0
BUNDLES="app"
for arg in "$@"; do
  case "$arg" in
    --skip-bundle) SKIP_BUNDLE=1 ;;
    --dmg) BUNDLES="app,dmg" ;;
    *) echo "Unknown option: $arg" >&2; exit 2 ;;
  esac
done

if command -v pnpm >/dev/null 2>&1; then
  PNPM=(pnpm)
elif command -v corepack >/dev/null 2>&1; then
  PNPM=(corepack pnpm)
elif command -v npx >/dev/null 2>&1; then
  PNPM=(npx --yes pnpm@10.29.3)
else
  echo "Error: pnpm not found. Install it via 'corepack enable' or 'npm install -g pnpm@10.29.3'." >&2
  exit 1
fi

echo "==> Checking Rust cross-platform & macOS crates"
cargo fmt --all --check
cargo test -p anyremote-input -p anyremote-text -p anyremote-client-core -p anyremote-host-core -p anyremote-client-macos -p anyremote-host-macos --locked
cargo clippy -p anyremote-input -p anyremote-text -p anyremote-session -p anyremote-client-core -p anyremote-host-core -p anyremote-client-macos -p anyremote-host-macos --all-targets --locked -- -D warnings

echo "==> Checking and building Tauri desktop frontend (using: ${PNPM[*]})"
(
  cd "$ROOT_DIR/apps/desktop"
  "${PNPM[@]}" install --frozen-lockfile
  "${PNPM[@]}" run check
  "${PNPM[@]}" run test
  "${PNPM[@]}" run build
)

echo "==> Checking and testing macOS Tauri backend"
cargo fmt --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --check
cargo test --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --locked
cargo clippy --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --all-targets --locked -- -D warnings

echo "==> Building macOS release binary"
cargo build --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" \
  --release \
  --features tauri/custom-protocol \
  --locked

echo "==> Building macOS Virtual HID input broker"
cargo build --manifest-path "$ROOT_DIR/apps/macos-input-broker/Cargo.toml" \
  --release

if [[ "$SKIP_BUNDLE" -eq 0 ]]; then
  echo "==> Bundling macOS Tauri release ($BUNDLES)"
  (
    cd "$ROOT_DIR/apps/desktop"
    "${PNPM[@]}" exec tauri bundle --bundles "$BUNDLES"
  )

  APP_BUNDLE="$ROOT_DIR/apps/desktop/src-tauri/target/release/bundle/macos/AnyRemote.app"
  if [[ -d "$APP_BUNDLE" ]]; then
    BROKER_BIN="$ROOT_DIR/apps/macos-input-broker/target/release/anyremote-macos-input-broker"
    if [[ -x "$BROKER_BIN" ]]; then
      mkdir -p "$APP_BUNDLE/Contents/Helpers"
      cp "$BROKER_BIN" "$APP_BUNDLE/Contents/Helpers/anyremote-macos-input-broker"
      chmod 755 "$APP_BUNDLE/Contents/Helpers/anyremote-macos-input-broker"
    fi
    if [[ -f "$ROOT_DIR/scripts/Install-MacOsInputBroker.sh" ]]; then
      mkdir -p "$APP_BUNDLE/Contents/Resources"
      cp "$ROOT_DIR/scripts/Install-MacOsInputBroker.sh" "$APP_BUNDLE/Contents/Resources/Install-MacOsInputBroker.sh"
      chmod 755 "$APP_BUNDLE/Contents/Resources/Install-MacOsInputBroker.sh"
    fi
    KARABINER_PKG_NAME="Karabiner-DriverKit-VirtualHIDDevice-8.0.0.pkg"
    KARABINER_PKG_URL="https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice/releases/download/v8.0.0/${KARABINER_PKG_NAME}"
    KARABINER_PKG="${ANYREMOTE_KARABINER_PKG:-$ROOT_DIR/artifacts/${KARABINER_PKG_NAME}}"
    if [[ ! -f "$KARABINER_PKG" ]]; then
      echo "==> Downloading ${KARABINER_PKG_NAME} into $(dirname "$KARABINER_PKG")"
      mkdir -p "$(dirname "$KARABINER_PKG")"
      /usr/bin/curl -fsSL --retry 2 -o "${KARABINER_PKG}.part" "$KARABINER_PKG_URL"
      mv "${KARABINER_PKG}.part" "$KARABINER_PKG"
    fi
    if [[ -f "$KARABINER_PKG" ]]; then
      echo "==> Embedding $(basename "$KARABINER_PKG") into AnyRemote.app/Contents/Resources/"
      mkdir -p "$APP_BUNDLE/Contents/Resources"
      cp "$KARABINER_PKG" "$APP_BUNDLE/Contents/Resources/${KARABINER_PKG_NAME}"
    fi

    SIGN_ID="${ANYREMOTE_MACOS_SIGN_IDENTITY:-${APPLE_SIGNING_IDENTITY:-}}"
    if [[ -z "$SIGN_ID" ]]; then
      SIGN_ID="$(security find-identity -v -p codesigning 2>/dev/null \
        | awk -F'"' '/Apple Development:|Developer ID Application:|AnyRemote Local Dev/ { print $2; exit }')"
    fi
    if [[ -n "$SIGN_ID" ]]; then
      echo "==> Signing AnyRemote.app with stable identity '$SIGN_ID' (preserves macOS TCC permissions across rebuilds)"
      codesign --force --deep --sign "$SIGN_ID" --identifier "dev.anyremote.desktop" "$APP_BUNDLE"
      codesign --verify --deep --strict "$APP_BUNDLE"
    else
      echo "Note: No macOS code-signing identity found; ad-hoc builds will reset Screen Recording / Accessibility permissions on rebuild."
    fi
  fi
fi

echo "==> macOS build completed successfully"
