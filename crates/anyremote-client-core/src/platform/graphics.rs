//! Zero-copy graphics context, video decoder, and multi-surface presenter traits.

use super::{PlatformError, SurfaceRectPx};
use anyremote_session::media::{VideoCodec, VideoHeader};
use std::{hash::Hash, sync::Arc, time::Instant};

/// Thread-safe handle used by background worker threads (network, decoder, VBlank)
/// to wake the GUI main event loop without polling timers.
///
/// - Windows: `PostMessageW` to a hidden dispatch window
/// - macOS: `dispatch_async_f` / `CFRunLoopWakeUp` to the main thread
/// - Linux: `eventfd` or Wayland/X11 wakeup pipe
pub trait EventLoopWaker: Send + Sync + 'static {
    fn wake(&self);
}

/// Shared, thread-safe GPU device context tying decoders and presenters together
/// so decoded frames stay in GPU memory without CPU readback.
///
/// - Windows: `Arc<anyremote_windows_graphics::Device>` (D3D11)
/// - macOS: `MTLDevice` + `CVMetalTextureCache`
/// - Linux: `wgpu::Device` / Vulkan + DMA-BUF
pub trait GraphicsContext: Clone + Send + Sync + 'static {
    /// Platform-native GPU frame handle (D3D11 texture / `CVPixelBuffer` / DMA-BUF).
    type Frame: Send + 'static;
    /// Lightweight opaque identifier for a native mapped surface.
    type SurfaceId: Copy + Eq + Hash + 'static;
}

/// Single-stream video decoder running exclusively on a dedicated worker thread.
pub trait VideoDecoder<G: GraphicsContext>: Send + 'static {
    /// Decodes one access unit synchronously, providing backpressure via `&mut self`.
    ///
    /// - Rebuilds internal codec state when `header.generation` or codec changes;
    /// - Composites or attaches `alpha` on GPU when present;
    /// - `deadline` bounds cancellable waits without faking hard timeouts on blocking driver calls.
    fn decode(
        &mut self,
        header: &VideoHeader,
        bitstream: &[u8],
        alpha: Option<&[u8]>,
        deadline: Instant,
    ) -> Result<Option<G::Frame>, PlatformError>;

    /// Clears reference frame state on packet loss recovery, stream switch, or disconnect.
    fn reset(&mut self);
}

/// One presentation target inside an atomic multi-surface frame submission
/// (e.g. root window + owned popup/menu sharing a single composed video frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentTarget<S> {
    pub surface: S,
    pub crop: SurfaceRectPx,
    pub alpha_composed: bool,
}

/// Result of a non-blocking presentation attempt on the GUI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented {
        draw_us: u128,
        flip_us: u128,
    },
    /// At least one target swapchain/VBlank slot is busy.
    ///
    /// The caller must not block the GUI thread. When `will_wake` is true, the
    /// presenter guarantees it will invoke its registered [`EventLoopWaker`] once
    /// a presentation slot becomes available.
    Busy {
        will_wake: bool,
    },
}

/// Multi-surface GPU presenter running exclusively on the GUI main thread (`!Send`).
pub trait VideoPresenter<G: GraphicsContext> {
    /// Registers the waker invoked when a previously busy swapchain/VBlank slot
    /// becomes ready, eliminating polling timers.
    fn set_ready_waker(&mut self, waker: Arc<dyn EventLoopWaker>);

    /// Atomically presents `frame` to one or more surfaces (such as root + popup).
    ///
    /// Implementations should verify slot availability across all `targets` before
    /// drawing so partial submissions do not block the GUI thread.
    fn present_batch(
        &mut self,
        header: &VideoHeader,
        frame: &G::Frame,
        targets: &[PresentTarget<G::SurfaceId>],
    ) -> Result<PresentOutcome, PlatformError>;

    /// Releases swapchain or layer resources bound to `surface`.
    fn destroy_surface(&mut self, surface: G::SurfaceId);
}

/// Factory binding `GraphicsContext`, `VideoDecoder`, and `VideoPresenter` to the
/// same GPU device type, supporting full pipeline recovery after `DeviceLost`.
pub trait GraphicsPipeline: Send + Sync + 'static {
    type Context: GraphicsContext;
    type Decoder: VideoDecoder<Self::Context>;
    type Presenter: VideoPresenter<Self::Context>;

    fn create_context(&self) -> Result<Self::Context, PlatformError>;

    fn create_decoder(
        &self,
        ctx: &Self::Context,
        codec: VideoCodec,
    ) -> Result<Self::Decoder, PlatformError>;

    /// Called on the GUI main thread to construct the `!Send` presenter.
    fn create_presenter(&self, ctx: &Self::Context) -> Result<Self::Presenter, PlatformError>;
}
