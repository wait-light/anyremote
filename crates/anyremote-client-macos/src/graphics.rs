//! macOS zero-copy graphics pipeline contract (`GraphicsContext`, `VideoDecoder`,
//! `VideoPresenter`, `GraphicsPipeline`) targeting VideoToolbox + Metal (`CVMetalTextureCache`).

use crate::window::MacSurfaceId;
use anyremote_client_core::platform::{
    EventLoopWaker, GraphicsContext, GraphicsPipeline, PlatformError, PresentOutcome,
    PresentTarget, VideoDecoder, VideoPresenter,
};
use anyremote_session::media::{VideoCodec, VideoHeader};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

static NEXT_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Shared macOS graphics device context owning the Metal device, command queue,
/// `CVMetalTextureCache`, and compiled BT.709 NV12 shader pipeline.
#[derive(Clone, Debug)]
pub struct MacGraphicsContext {
    device_id: u64,
    #[cfg(target_os = "macos")]
    renderer: Option<crate::metal::MetalRenderer>,
}

impl MacGraphicsContext {
    /// Creates a real Metal-backed graphics context on macOS (falling back to a
    /// headless context on non-macOS targets for cross-platform contract tests).
    pub fn new() -> Self {
        Self {
            device_id: NEXT_CONTEXT_ID.fetch_add(1, Ordering::Relaxed),
            #[cfg(target_os = "macos")]
            renderer: crate::metal::MetalRenderer::new().ok(),
        }
    }

    /// Returns a process-wide shared [`MacGraphicsContext`] so VideoToolbox decode
    /// workers and the main-thread Metal presenter share one `device_id`, Metal
    /// device, and `CVMetalTextureCache`.
    pub fn shared() -> Self {
        static SHARED: std::sync::OnceLock<MacGraphicsContext> = std::sync::OnceLock::new();
        SHARED.get_or_init(Self::new).clone()
    }

    pub const fn device_id(&self) -> u64 {
        self.device_id
    }

    #[cfg(target_os = "macos")]
    pub fn metal_renderer(&self) -> Option<&crate::metal::MetalRenderer> {
        self.renderer.as_ref()
    }
}

impl Default for MacGraphicsContext {
    fn default() -> Self {
        Self::new()
    }
}

/// Decoded GPU frame handle owned by the macOS pipeline.
/// Carries a zero-copy retained `CvPixelBuffer` when decoded by VideoToolbox,
/// plus an optional R8 alpha plane for premultiplied transparent compositing.
#[derive(Debug)]
pub struct MacFrame {
    pub device_id: u64,
    pub generation: u64,
    pub sequence: u64,
    pub size: [u32; 2],
    pub has_alpha: bool,
    pub alpha_plane: Option<Vec<u8>>,
    #[cfg(target_os = "macos")]
    pub pixel_buffer: Option<crate::videotoolbox::CvPixelBuffer>,
}

impl GraphicsContext for MacGraphicsContext {
    type Frame = MacFrame;
    type SurfaceId = MacSurfaceId;
}

/// macOS H.264 / HEVC decoder adapter backed by VideoToolbox (`VtH264Decoder`
/// and `VtHevcDecoder`) with single-frame synchronous backpressure.
pub struct MacVideoDecoder {
    ctx: MacGraphicsContext,
    codec: VideoCodec,
    active_generation: Option<u64>,
    #[cfg(target_os = "macos")]
    vt_h264: crate::videotoolbox::VtH264Decoder,
    #[cfg(target_os = "macos")]
    vt_hevc: crate::videotoolbox::VtHevcDecoder,
}

impl MacVideoDecoder {
    pub fn new(ctx: MacGraphicsContext, codec: VideoCodec) -> Self {
        Self {
            ctx,
            codec,
            active_generation: None,
            #[cfg(target_os = "macos")]
            vt_h264: crate::videotoolbox::VtH264Decoder::new(),
            #[cfg(target_os = "macos")]
            vt_hevc: crate::videotoolbox::VtHevcDecoder::new(),
        }
    }

    pub const fn codec(&self) -> VideoCodec {
        self.codec
    }
}

impl VideoDecoder<MacGraphicsContext> for MacVideoDecoder {
    fn decode(
        &mut self,
        header: &VideoHeader,
        bitstream: &[u8],
        alpha: Option<&[u8]>,
        _deadline: Instant,
    ) -> Result<Option<MacFrame>, PlatformError> {
        if bitstream.is_empty() {
            return Ok(None);
        }
        if header.codec != self.codec {
            self.codec = header.codec;
            self.active_generation = None;
            #[cfg(target_os = "macos")]
            {
                self.vt_h264.reset();
                self.vt_hevc.reset();
            }
        }
        if self.active_generation != Some(header.generation) {
            if !header.keyframe {
                return Ok(None);
            }
            self.active_generation = Some(header.generation);
        }
        #[cfg(target_os = "macos")]
        let pixel_buffer = match self.codec {
            VideoCodec::H264 => {
                let parsed = crate::nal::parse_h264_annex_b(bitstream);
                if parsed.sps.is_some() && parsed.pps.is_some() {
                    self.vt_h264.decode_annex_b(bitstream)?
                } else {
                    None
                }
            }
            VideoCodec::Hevc => {
                let parsed = crate::nal::parse_hevc_annex_b(bitstream);
                if parsed.vps.is_some() && parsed.sps.is_some() && parsed.pps.is_some() {
                    self.vt_hevc.decode_annex_b(bitstream)?
                } else {
                    None
                }
            }
        };
        let alpha_plane = alpha
            .filter(|plane| !plane.is_empty())
            .map(|plane| plane.to_vec());
        Ok(Some(MacFrame {
            device_id: self.ctx.device_id(),
            generation: header.generation,
            sequence: header.sequence,
            size: header.size,
            has_alpha: alpha_plane.is_some(),
            alpha_plane,
            #[cfg(target_os = "macos")]
            pixel_buffer,
        }))
    }

    fn reset(&mut self) {
        self.active_generation = None;
        #[cfg(target_os = "macos")]
        {
            self.vt_h264.reset();
            self.vt_hevc.reset();
        }
    }
}

struct SurfaceSlot {
    busy: Arc<AtomicBool>,
    presented_frames: u64,
    #[cfg(target_os = "macos")]
    layer: Option<crate::metal::MetalLayerSurface>,
}

/// Multi-surface Metal presenter running exclusively on the macOS main thread (`!Send`).
pub struct MacVideoPresenter {
    ctx: MacGraphicsContext,
    waker: Option<Arc<dyn EventLoopWaker>>,
    surfaces: HashMap<MacSurfaceId, SurfaceSlot>,
}

impl MacVideoPresenter {
    pub fn new(ctx: MacGraphicsContext) -> Self {
        Self {
            ctx,
            waker: None,
            surfaces: HashMap::new(),
        }
    }

    /// Attaches a real `CAMetalLayer` swapchain to `surface` so `present_batch`
    /// renders zero-copy VideoToolbox `CvPixelBuffer` frames directly to Metal.
    #[cfg(target_os = "macos")]
    pub fn attach_metal_layer(
        &mut self,
        surface: MacSurfaceId,
        layer: crate::metal::MetalLayerSurface,
    ) {
        let slot = self.surfaces.entry(surface).or_insert_with(|| SurfaceSlot {
            busy: Arc::new(AtomicBool::new(false)),
            presented_frames: 0,
            layer: None,
        });
        slot.layer = Some(layer);
    }

    /// Signals VBlank/drawable completion for `surface`, waking the GUI thread
    /// if a previous `present_batch` returned `Busy`.
    pub fn notify_drawable_ready(&self, surface: MacSurfaceId) {
        if let Some(slot) = self.surfaces.get(&surface)
            && slot.busy.swap(false, Ordering::AcqRel)
            && let Some(waker) = &self.waker
        {
            waker.wake();
        }
    }

    #[cfg(test)]
    fn set_surface_busy_for_test(&mut self, surface: MacSurfaceId, busy: bool) {
        let slot = self.surfaces.entry(surface).or_insert_with(|| SurfaceSlot {
            busy: Arc::new(AtomicBool::new(false)),
            presented_frames: 0,
            #[cfg(target_os = "macos")]
            layer: None,
        });
        slot.busy.store(busy, Ordering::Release);
    }
}

impl VideoPresenter<MacGraphicsContext> for MacVideoPresenter {
    fn set_ready_waker(&mut self, waker: Arc<dyn EventLoopWaker>) {
        self.waker = Some(waker);
    }

    fn present_batch(
        &mut self,
        _header: &VideoHeader,
        frame: &MacFrame,
        targets: &[PresentTarget<MacSurfaceId>],
    ) -> Result<PresentOutcome, PlatformError> {
        if frame.device_id != self.ctx.device_id() {
            return Err(PlatformError::DeviceLost(
                "frame originated from a retired macOS graphics context".into(),
            ));
        }
        if targets.is_empty() {
            return Ok(PresentOutcome::Presented {
                draw_us: 0,
                flip_us: 0,
            });
        }
        // Check all targets before drawing so multi-surface batches (root + popup)
        // never partially present or block the AppKit main thread.
        for target in targets {
            let slot = self
                .surfaces
                .entry(target.surface)
                .or_insert_with(|| SurfaceSlot {
                    busy: Arc::new(AtomicBool::new(false)),
                    presented_frames: 0,
                    #[cfg(target_os = "macos")]
                    layer: None,
                });
            if slot.busy.load(Ordering::Acquire) {
                return Ok(PresentOutcome::Busy {
                    will_wake: self.waker.is_some(),
                });
            }
        }
        let mut total_draw_us = 0u128;
        let mut total_flip_us = 0u128;
        for target in targets {
            if let Some(slot) = self.surfaces.get_mut(&target.surface) {
                #[cfg(target_os = "macos")]
                if let (Some(layer), Some(pb)) = (&slot.layer, &frame.pixel_buffer) {
                    let alpha = if target.alpha_composed {
                        frame.alpha_plane.as_deref()
                    } else {
                        None
                    };
                    match layer.present_nv12(pb, alpha, target.crop)? {
                        PresentOutcome::Presented { draw_us, flip_us } => {
                            total_draw_us += draw_us;
                            total_flip_us += flip_us;
                        }
                        PresentOutcome::Busy { .. } => {
                            return Ok(PresentOutcome::Busy {
                                will_wake: self.waker.is_some(),
                            });
                        }
                    }
                }
                slot.presented_frames += 1;
            }
        }
        Ok(PresentOutcome::Presented {
            draw_us: total_draw_us,
            flip_us: total_flip_us,
        })
    }

    fn destroy_surface(&mut self, surface: MacSurfaceId) {
        self.surfaces.remove(&surface);
    }
}

/// macOS [`GraphicsPipeline`] factory binding `MacGraphicsContext`,
/// `MacVideoDecoder`, and `MacVideoPresenter` to the same GPU device.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacGraphicsPipeline;

impl GraphicsPipeline for MacGraphicsPipeline {
    type Context = MacGraphicsContext;
    type Decoder = MacVideoDecoder;
    type Presenter = MacVideoPresenter;

    fn create_context(&self) -> Result<Self::Context, PlatformError> {
        Ok(MacGraphicsContext::new())
    }

    fn create_decoder(
        &self,
        ctx: &Self::Context,
        codec: VideoCodec,
    ) -> Result<Self::Decoder, PlatformError> {
        Ok(MacVideoDecoder::new(ctx.clone(), codec))
    }

    fn create_presenter(&self, ctx: &Self::Context) -> Result<Self::Presenter, PlatformError> {
        Ok(MacVideoPresenter::new(ctx.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_client_core::platform::{
        SurfaceRectPx,
        testing::{CountingWaker, assert_pipeline_lifecycle_contract},
    };
    use anyremote_session::media::ViewMapping;
    use std::time::Duration;

    fn header(generation: u64, sequence: u64, keyframe: bool) -> VideoHeader {
        VideoHeader {
            attachment: 1,
            mapping_id: sequence,
            stream_id: 1,
            generation,
            sequence,
            codec: VideoCodec::H264,
            frame_rate: [60, 1],
            timestamp_100ns: sequence as i64 * 166_667,
            capture_timestamp_100ns: sequence as i64 * 166_667,
            duration_100ns: 166_667,
            size: [1280, 720],
            keyframe,
            mapping: ViewMapping::Desktop {
                display_id: 1,
                revision: 1,
                bounds: [0, 0, 1280, 720],
                dpi: 192,
            },
        }
    }

    #[test]
    fn mac_graphics_pipeline_passes_shared_conformance_and_multi_surface_busy_contract() {
        let pipeline = MacGraphicsPipeline;
        assert_pipeline_lifecycle_contract(&pipeline);

        let ctx = pipeline.create_context().unwrap();
        let mut decoder = pipeline.create_decoder(&ctx, VideoCodec::H264).unwrap();
        let mut presenter = pipeline.create_presenter(&ctx).unwrap();
        let waker = Arc::new(CountingWaker::default());
        presenter.set_ready_waker(waker.clone());

        // Non-keyframe before first IDR on a new generation is skipped cleanly.
        let p_frame = header(1, 1, false);
        assert!(
            decoder
                .decode(
                    &p_frame,
                    &[1, 2, 3],
                    None,
                    Instant::now() + Duration::from_secs(1)
                )
                .unwrap()
                .is_none()
        );

        let idr = header(1, 2, true);
        let frame = decoder
            .decode(
                &idr,
                &[0, 0, 0, 1, 0x65],
                Some(&[255]),
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap()
            .expect("IDR frame decoded");
        assert!(frame.has_alpha);

        let root = MacSurfaceId::new(1);
        let popup = MacSurfaceId::new(2);
        let targets = [
            PresentTarget {
                surface: root,
                crop: SurfaceRectPx::new(0, 0, 1280, 720),
                alpha_composed: true,
            },
            PresentTarget {
                surface: popup,
                crop: SurfaceRectPx::new(100, 100, 400, 300),
                alpha_composed: false,
            },
        ];

        presenter.set_surface_busy_for_test(popup, true);
        assert_eq!(
            presenter.present_batch(&idr, &frame, &targets).unwrap(),
            PresentOutcome::Busy { will_wake: true }
        );
        assert_eq!(waker.count(), 0);

        presenter.notify_drawable_ready(popup);
        assert_eq!(waker.count(), 1);
        assert!(matches!(
            presenter.present_batch(&idr, &frame, &targets).unwrap(),
            PresentOutcome::Presented { .. }
        ));
    }

    #[test]
    fn presenting_frame_from_retired_device_reports_device_lost() {
        let pipeline = MacGraphicsPipeline;
        let old_ctx = pipeline.create_context().unwrap();
        let new_ctx = pipeline.create_context().unwrap();
        let mut decoder = pipeline.create_decoder(&old_ctx, VideoCodec::H264).unwrap();
        let mut presenter = pipeline.create_presenter(&new_ctx).unwrap();

        let idr = header(1, 1, true);
        let frame = decoder
            .decode(
                &idr,
                &[0, 0, 0, 1],
                None,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap()
            .unwrap();
        let target = [PresentTarget {
            surface: MacSurfaceId::new(1),
            crop: SurfaceRectPx::new(0, 0, 1280, 720),
            alpha_composed: false,
        }];
        let err = presenter.present_batch(&idr, &frame, &target).unwrap_err();
        assert!(err.is_device_lost());
    }
}
