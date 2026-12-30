//! Structured platform errors, coordinate primitives, and OS adapter traits.
//!
//! Hot-path graphics traits (`GraphicsContext`, `VideoDecoder`, `VideoPresenter`,
//! `GraphicsPipeline`) use associated types for zero-copy static dispatch.
//! Cold-path and optional shell traits (`AudioOutputBackend`, `AudioInputBackend`,
//! `ClipboardBackend`, `VirtualDesktopExt`, `ShellIntegrationExt`,
//! `GlobalHotkeyExt`, `PasskeyBridgeExt`) are object-safe and assembled through
//! [`ClientServices`].

pub mod error;
pub mod geometry;
pub mod graphics;
pub mod input;
pub mod services;
pub mod testing;
pub mod window;

pub use error::{BoxError, PlatformError};
pub use geometry::{DisplayScale, SurfaceRectPx, VirtualRectPx};
pub use graphics::{
    EventLoopWaker, GraphicsContext, GraphicsPipeline, PresentOutcome, PresentTarget, VideoDecoder,
    VideoPresenter,
};
pub use input::{GesturePhase, PhysicalKey, ScrollDelta};
pub use services::{
    AudioDeviceInfo, AudioInputBackend, AudioOutputBackend, ClientServices, ClipboardBackend,
    ClipboardChunkReader, GlobalHotkeyExt, MediaPlaybackState, PasskeyBridgeExt, PcmCaptureSink,
    ShellIntegrationExt, VirtualDesktopExt,
};
pub use window::{
    CursorShape, LocalImeBridge, LocalInputAdapter, MappedWindowHost, MappedWindowPlacement,
    SurfaceKind, SurfacePatch, SurfaceSpec, WindowPresentation,
};
