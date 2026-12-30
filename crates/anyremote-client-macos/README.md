# anyremote-client-macos

macOS platform adapter implementing the `anyremote-client-core::platform` traits:

- `keymap`: Lossless bidirectional macOS virtual keycode (`kVK_*`) <-> USB HID `PhysicalKey` mapping and configurable `ModifierPolicy` (e.g. Command <-> Control swap for controlling Windows hosts).
- `input`: `LocalInputAdapter` using `CoreGraphics` (`CGEventSourceKeyState`) for release-only physical key reconciliation and Accessibility trust checks.
- `geometry`: AppKit bottom-left logical points <-> top-left physical pixel (`SurfaceRectPx` / `VirtualRectPx`) conversions across Retina and multi-display layouts.
- `graphics`: Zero-copy `GraphicsPipeline`, `VideoDecoder`, and multi-surface `VideoPresenter` contract implementations.
- `window` & `ime`: `MappedWindowHost`, `EventLoopWaker`, and `NSTextInputClient`-compatible `LocalImeBridge`.
