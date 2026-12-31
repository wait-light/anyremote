# anyremote-host-macos

macOS host (controlled-side) backend implementing the `anyremote-host-core` traits:

- `authority`: `SessionAuthority` via `CGPreflightScreenCaptureAccess`, `AXIsProcessTrusted`, and `CGSessionCopyCurrentDictionary`.
- `observer`: `DesktopObserver` enumerating live macOS displays (`CGGetActiveDisplayList`) and visible on-screen windows (`CGWindowListCopyWindowInfo`).
- `input`: `KeyboardBackend` & `ButtonBackend` driven by `anyremote-input` ownership state machines and `CGEventPost`.
- `media`: Low-latency real-time VideoToolbox H.264 hardware encoder (`HostMediaPipeline`) with `StaticRefinement` scheduling.
- `runtime`: Authenticated QUIC mTLS host server (`MacHostServer`) accepting paired clients.
