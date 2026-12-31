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

if [[ "$SKIP_BUNDLE" -eq 0 ]]; then
  echo "==> Bundling macOS Tauri release ($BUNDLES)"
  (
    cd "$ROOT_DIR/apps/desktop"
    "${PNPM[@]}" exec tauri bundle --bundles "$BUNDLES"
  )
fi

echo "==> macOS build completed successfully"
