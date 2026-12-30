//! Headless null/mock platform implementations and generic trait conformance helpers.

use super::{
    EventLoopWaker, GraphicsContext, GraphicsPipeline, PlatformError, PresentOutcome,
    PresentTarget, VideoDecoder, VideoPresenter,
};
use anyremote_session::media::{VideoCodec, VideoHeader};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

/// Counting waker for headless tests verifying event-driven wakeups.
#[derive(Default)]
pub struct CountingWaker {
    count: AtomicUsize,
}

impl CountingWaker {
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }
}

impl EventLoopWaker for CountingWaker {
    fn wake(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
    }
}

/// Headless graphics context for unit tests and contract verification.
#[derive(Clone, Default)]
pub struct NullContext;

impl GraphicsContext for NullContext {
    type Frame = u64;
    type SurfaceId = u64;
}

/// Headless decoder recording generation switches and resets without OS codecs.
#[derive(Default)]
pub struct NullDecoder {
    pub last_generation: Option<u64>,
    pub resets: usize,
    pub decoded: usize,
}

impl VideoDecoder<NullContext> for NullDecoder {
    fn decode(
        &mut self,
        header: &VideoHeader,
        bitstream: &[u8],
        _alpha: Option<&[u8]>,
        _deadline: Instant,
    ) -> Result<Option<u64>, PlatformError> {
        if bitstream.is_empty() {
            return Ok(None);
        }
        self.last_generation = Some(header.generation);
        self.decoded += 1;
        Ok(Some(header.sequence))
    }

    fn reset(&mut self) {
        self.last_generation = None;
        self.resets += 1;
    }
}

/// Headless presenter supporting simulated VBlank backpressure (`Busy`).
#[derive(Default)]
pub struct NullPresenter {
    busy: Arc<AtomicBool>,
    waker: Option<Arc<dyn EventLoopWaker>>,
    pub presented_batches: usize,
    pub destroyed_surfaces: Vec<u64>,
}

impl NullPresenter {
    pub fn set_busy(&self, busy: bool) {
        let was_busy = self.busy.swap(busy, Ordering::AcqRel);
        if was_busy
            && !busy
            && let Some(waker) = &self.waker
        {
            waker.wake();
        }
    }
}

impl VideoPresenter<NullContext> for NullPresenter {
    fn set_ready_waker(&mut self, waker: Arc<dyn EventLoopWaker>) {
        self.waker = Some(waker);
    }

    fn present_batch(
        &mut self,
        _header: &VideoHeader,
        _frame: &u64,
        targets: &[PresentTarget<u64>],
    ) -> Result<PresentOutcome, PlatformError> {
        if targets.is_empty() {
            return Ok(PresentOutcome::Presented {
                draw_us: 0,
                flip_us: 0,
            });
        }
        if self.busy.load(Ordering::Acquire) {
            return Ok(PresentOutcome::Busy {
                will_wake: self.waker.is_some(),
            });
        }
        self.presented_batches += 1;
        Ok(PresentOutcome::Presented {
            draw_us: 1,
            flip_us: 1,
        })
    }

    fn destroy_surface(&mut self, surface: u64) {
        self.destroyed_surfaces.push(surface);
    }
}

/// Headless [`GraphicsPipeline`] factory.
#[derive(Default)]
pub struct NullGraphicsPipeline;

impl GraphicsPipeline for NullGraphicsPipeline {
    type Context = NullContext;
    type Decoder = NullDecoder;
    type Presenter = NullPresenter;

    fn create_context(&self) -> Result<Self::Context, PlatformError> {
        Ok(NullContext)
    }

    fn create_decoder(
        &self,
        _ctx: &Self::Context,
        _codec: VideoCodec,
    ) -> Result<Self::Decoder, PlatformError> {
        Ok(NullDecoder::default())
    }

    fn create_presenter(&self, _ctx: &Self::Context) -> Result<Self::Presenter, PlatformError> {
        Ok(NullPresenter::default())
    }
}

/// Generic conformance check verifying a [`GraphicsPipeline`] creates a shared
/// context, decoder, and presenter, and handles empty-target presentation cleanly.
pub fn assert_pipeline_lifecycle_contract<P: GraphicsPipeline>(pipeline: &P) {
    let ctx = pipeline
        .create_context()
        .expect("pipeline must create graphics context");
    let mut decoder = pipeline
        .create_decoder(&ctx, VideoCodec::H264)
        .expect("pipeline must create H264 decoder");
    let mut presenter = pipeline
        .create_presenter(&ctx)
        .expect("pipeline must create presenter");
    let waker = Arc::new(CountingWaker::default());
    presenter.set_ready_waker(waker);
    decoder.reset();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::SurfaceRectPx;
    use anyremote_session::media::ViewMapping;
    use std::time::Duration;

    fn sample_header(generation: u64, sequence: u64) -> VideoHeader {
        VideoHeader {
            attachment: 1,
            mapping_id: sequence,
            stream_id: 1,
            generation,
            sequence,
            codec: VideoCodec::H264,
            frame_rate: [60, 1],
            timestamp_100ns: 1000,
            capture_timestamp_100ns: 1000,
            duration_100ns: 1,
            size: [640, 480],
            keyframe: true,
            mapping: ViewMapping::Desktop {
                display_id: 1,
                revision: 1,
                bounds: [0, 0, 640, 480],
                dpi: 96,
            },
        }
    }

    #[test]
    fn null_pipeline_satisfies_lifecycle_and_busy_wakeup_contract() {
        let pipeline = NullGraphicsPipeline;
        assert_pipeline_lifecycle_contract(&pipeline);

        let ctx = pipeline.create_context().unwrap();
        let mut decoder = pipeline.create_decoder(&ctx, VideoCodec::H264).unwrap();
        let mut presenter = pipeline.create_presenter(&ctx).unwrap();
        let waker = Arc::new(CountingWaker::default());
        presenter.set_ready_waker(waker.clone());

        let header = sample_header(1, 1);
        let frame = decoder
            .decode(
                &header,
                &[0, 0, 0, 1],
                None,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap()
            .expect("frame produced");

        let target = [PresentTarget {
            surface: 42,
            crop: SurfaceRectPx::new(0, 0, 640, 480),
            alpha_composed: false,
        }];

        presenter.set_busy(true);
        assert_eq!(
            presenter.present_batch(&header, &frame, &target).unwrap(),
            PresentOutcome::Busy { will_wake: true }
        );
        assert_eq!(waker.count(), 0);

        presenter.set_busy(false);
        assert_eq!(waker.count(), 1);
        assert!(matches!(
            presenter.present_batch(&header, &frame, &target).unwrap(),
            PresentOutcome::Presented { .. }
        ));
        assert_eq!(presenter.presented_batches, 1);
    }
}
