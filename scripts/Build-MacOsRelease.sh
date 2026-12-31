#!/usr/bin/env bash
set -euo pipefail

# Build and package the macOS AnyRemote desktop client (.app / .dmg)
# Usage: ./scripts/Build-MacOsRelease.sh [--skip-bundle]

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKIP_BUNDLE=0
for arg in "$@"; do
  case "$arg" in
    --skip-bundle) SKIP_BUNDLE=1 ;;
    *) echo "Unknown option: $arg" >&2; exit 2 ;;
  esac
done

echo "==> Checking Rust cross-platform & macOS crates"
cargo fmt --all --check
cargo test -p anyremote-input -p anyremote-text -p anyremote-client-core -p anyremote-host-core -p anyremote-client-macos -p anyremote-host-macos --locked
cargo clippy -p anyremote-input -p anyremote-text -p anyremote-session -p anyremote-client-core -p anyremote-host-core -p anyremote-client-macos -p anyremote-host-macos --all-targets --locked -- -D warnings

echo "==> Checking and building Tauri desktop frontend"
pnpm --dir "$ROOT_DIR/apps/desktop" install --frozen-lockfile
pnpm --dir "$ROOT_DIR/apps/desktop" run check
pnpm --dir "$ROOT_DIR/apps/desktop" run test
pnpm --dir "$ROOT_DIR/apps/desktop" run build

echo "==> Checking and testing macOS Tauri backend"
cargo fmt --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --check
cargo test --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --locked
cargo clippy --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --all-targets --locked -- -D warnings

if [[ "$SKIP_BUNDLE" -eq 0 ]]; then
  echo "==> Building macOS Tauri release bundle (.app / .dmg)"
  pnpm --dir "$ROOT_DIR/apps/desktop" exec tauri build
else
  echo "==> Building macOS release binary (skipping bundle)"
  cargo build --manifest-path "$ROOT_DIR/apps/desktop/src-tauri/Cargo.toml" --release --locked
fi

echo "==> macOS build completed successfully"
