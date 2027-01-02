//! Shared bounded encoding and publication credit for window and monitor views.
use crate::{
    encoder_worker::{Completion, EncoderWorker, Job},
    media_ipc::VideoTier,
};
use anyhow::{Context, Result};
use anyremote_session::media::{VideoFrame, VideoHeader, ViewMapping};
use anyremote_windows_graphics::Image;
use anyremote_windows_video::{AlphaPlane, Cancellation};
use std::time::Instant;

pub(crate) use anyremote_windows_host::media_policy::{
    ACTIVE_MAX_IN_FLIGHT, BACKGROUND_MAX_IN_FLIGHT, in_flight_limit,
};

fn to_core_tier(tier: VideoTier) -> anyremote_host_core::VideoTier {
    match tier {
        VideoTier::Active => anyremote_host_core::VideoTier::Active,
        VideoTier::Background => anyremote_host_core::VideoTier::Background,
        VideoTier::Occluded => anyremote_host_core::VideoTier::Occluded,
    }
}

/// Bounded progressive static refinement scheduler shared by window and monitor
/// streams, delegating all schedule/convergence state to
/// `anyremote-host-core::StaticRefinement`.
#[derive(Default)]
pub(crate) struct StaticRefinement {
    inner: anyremote_host_core::StaticRefinement,
}

impl StaticRefinement {
    pub fn cancel(&mut self) {
        self.inner.cancel();
    }

    pub fn on_motion(&mut self) {
        self.inner.on_motion();
    }

    pub fn arm(&mut self, tier: VideoTier, now: Instant) {
        self.inner.arm(to_core_tier(tier), now);
    }

    pub fn on_settle_completed(&mut self, tier: VideoTier, encoded_bytes: usize, now: Instant) {
        self.inner
            .on_settle_completed(to_core_tier(tier), encoded_bytes, now);
    }

    pub fn take_due(&mut self, tier: VideoTier, delivery_idle: bool, now: Instant) -> bool {
        self.inner.take_due(to_core_tier(tier), delivery_idle, now)
    }

    pub fn wait_ms(&self, tier: VideoTier, delivery_idle: bool, now: Instant) -> Option<u32> {
        self.inner.wait_ms(to_core_tier(tier), delivery_idle, now)
    }

    pub fn timestamp_advance_100ns(&self) -> i64 {
        self.inner.timestamp_advance_100ns()
    }
}

struct Delivery {
    dirty: bool,
    force_keyframe: bool,
    encoding: bool,
    sending: u8,
    max_in_flight: u8,
    /// While an IDR is in flight on the wire, wait for it to finish before
    /// starting a smaller P-frame on a competing QUIC uni stream so the IDR
    /// receives full pacing bandwidth and cannot be overtaken by `IDR+1`.
    keyframe_in_flight: bool,
}

impl Default for Delivery {
    fn default() -> Self {
        Self {
            dirty: false,
            force_keyframe: false,
            encoding: false,
            sending: 0,
            max_in_flight: ACTIVE_MAX_IN_FLIGHT,
            keyframe_in_flight: false,
        }
    }
}

impl Delivery {
    fn set_max_in_flight(&mut self, limit: u8) {
        self.max_in_flight = limit.clamp(BACKGROUND_MAX_IN_FLIGHT, ACTIVE_MAX_IN_FLIGHT);
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
        self.dirty = true;
    }

    fn ready(&self) -> bool {
        let limit = if self.keyframe_in_flight {
            0
        } else {
            self.max_in_flight
        };
        self.dirty && !self.encoding && self.sending < limit
    }

    fn submitted(&mut self) {
        self.dirty = false;
        self.force_keyframe = false;
        self.encoding = true;
    }

    fn encoded(&mut self, usable: bool, keyframe: bool) {
        self.encoding = false;
        if usable {
            self.sending = self.sending.saturating_add(1);
            if keyframe {
                self.keyframe_in_flight = true;
            }
        } else {
            self.request_keyframe();
        }
    }

    fn complete_revision(&mut self, submitted: u64, current: u64) -> bool {
        if submitted != current {
            self.encoded(false, false);
            false
        } else {
            true
        }
    }

    fn sent(&mut self, delivered: bool) {
        if self.sending == 0 {
            return;
        }
        self.sending -= 1;
        if self.sending == 0 {
            self.keyframe_in_flight = false;
        }
        if !delivered {
            self.request_keyframe();
        }
    }
}

pub(crate) struct EncodeParams {
    pub preserve_alpha: bool,
    pub idle_settle: bool,
    pub high_quality_background: bool,
    pub video_tier: VideoTier,
    pub video_codec: anyremote_session::media::VideoCodec,
    pub rate_scale_pct: u8,
}

pub(crate) struct Picture<S> {
    pub revision: u64,
    pub snapshot: S,
    pub mapping: ViewMapping,
    pub captured: i64,
}

pub(crate) struct MediaDelivery<S> {
    attachment: u64,
    cancellation: Cancellation,
    pending: Option<Picture<S>>,
    next_mapping: u64,
    state: Delivery,
}

impl<S> MediaDelivery<S> {
    pub fn new(attachment: u64) -> Result<Self> {
        Ok(Self {
            attachment,
            cancellation: Cancellation::new()?,
            pending: None,
            next_mapping: 1,
            state: Delivery {
                force_keyframe: true,
                ..Default::default()
            },
        })
    }

    pub fn cancel(&self) {
        let _ = self.cancellation.cancel();
    }

    pub fn dirty(&mut self, changed: bool) {
        self.state.dirty |= changed;
    }

    pub fn request_keyframe(&mut self) {
        self.state.request_keyframe();
    }
    pub fn set_max_in_flight(&mut self, limit: u8) {
        self.state.set_max_in_flight(limit);
    }
    pub fn ready(&self) -> bool {
        self.state.ready()
    }
    pub fn idle(&self) -> bool {
        !self.state.dirty && !self.state.encoding && self.state.sending == 0
    }
    pub fn sent(&mut self, delivered: bool) {
        self.state.sent(delivered);
    }
    pub fn summary(&self) -> String {
        format!(
            "dirty={} fk={} enc={} send={}/{} idr_if={}",
            self.state.dirty,
            self.state.force_keyframe,
            self.state.encoding,
            self.state.sending,
            self.state.max_in_flight,
            self.state.keyframe_in_flight,
        )
    }

    pub fn submit(
        &mut self,
        worker: &EncoderWorker,
        image: Image,
        picture: Picture<S>,
        params: EncodeParams,
    ) -> Result<()> {
        if worker.submit(Job {
            attachment: self.attachment,
            image,
            captured: picture.captured,
            keyframe: self.state.force_keyframe,
            idle_settle: params.idle_settle,
            high_quality_background: params.high_quality_background,
            preserve_alpha: params.preserve_alpha,
            video_tier: params.video_tier,
            video_codec: params.video_codec,
            rate_scale_pct: params.rate_scale_pct,
            cancellation: self.cancellation.clone(),
        })? {
            self.pending = Some(picture);
            self.state.submitted();
        }
        Ok(())
    }

    pub fn discard_completion(&mut self, completion: Completion) {
        if completion.attachment == self.attachment && self.pending.take().is_some() {
            self.state.encoded(false, false);
        }
    }

    pub fn complete(
        &mut self,
        completion: Completion,
        revision: u64,
        current: impl FnOnce(&S) -> Result<bool>,
    ) -> Result<Option<(u64, VideoFrame)>> {
        if completion.attachment != self.attachment {
            return Ok(None);
        }
        let picture = self
            .pending
            .take()
            .context("encoder result without a picture")?;
        // A retired scene's pixels and errors cannot affect its replacement.
        if !self.state.complete_revision(picture.revision, revision) {
            return Ok(None);
        }
        // Codec errors terminate the worker; this delivery cannot be reused.
        let packet = completion.packet?;
        match current(&picture.snapshot) {
            Ok(true) => {}
            result => {
                self.state.encoded(false, false);
                // Preserve typed topology/source errors for scene invalidation.
                // Returning credit also permits a surviving window scene to be
                // reconfigured after its parent supplies a newer revision.
                return result.map(|_| None);
            }
        }
        let mapping_id = self.next_mapping;
        self.next_mapping = self
            .next_mapping
            .checked_add(1)
            .context("mapping identity exhausted")?;
        let description = packet.description();
        let sequence = packet.sequence();
        let frame_rate = packet.frame_rate();
        let timing = packet.timing();
        let keyframe = packet.is_keyframe();
        let codec = match packet.codec() {
            anyremote_windows_video::VideoCodec::H264 => anyremote_session::media::VideoCodec::H264,
            anyremote_windows_video::VideoCodec::Hevc => anyremote_session::media::VideoCodec::Hevc,
        };
        let (h264, alpha_plane) = packet.into_parts();
        let frame = VideoFrame {
            header: VideoHeader {
                attachment: self.attachment,
                mapping_id,
                mapping: picture.mapping,
                stream_id: description.stream_id,
                generation: description.generation,
                sequence,
                size: description.size,
                frame_rate,
                timestamp_100ns: timing.timestamp_100ns,
                duration_100ns: timing.duration_100ns,
                capture_timestamp_100ns: picture.captured,
                keyframe,
                codec,
            },
            h264,
            alpha: match alpha_plane {
                AlphaPlane::Opaque => None,
                AlphaPlane::Full(bytes) => Some(bytes),
            },
        };
        frame.validate_envelope()?;
        self.state.encoded(true, frame.header.keyframe);
        Ok(Some((picture.revision, frame)))
    }
}

impl<S> Drop for MediaDelivery<S> {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn invalidated_encoding_and_failed_send_require_idr() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.submitted();
        delivery.encoded(false, false);
        assert!(delivery.ready() && delivery.force_keyframe);
        delivery.submitted();
        delivery.encoded(true, false);
        assert_eq!(delivery.sending, 1);
        // Pipelining allows up to ACTIVE_MAX_IN_FLIGHT delta frames in flight, then blocks.
        for expected in 2..=ACTIVE_MAX_IN_FLIGHT {
            delivery.dirty = true;
            assert!(delivery.ready());
            delivery.submitted();
            delivery.encoded(true, false);
            assert_eq!(delivery.sending, expected);
        }
        delivery.dirty = true;
        assert!(!delivery.ready());
        delivery.sent(false);
        assert_eq!(delivery.sending, ACTIVE_MAX_IN_FLIGHT - 1);
        assert!(delivery.ready() && delivery.force_keyframe);
    }

    #[test]
    fn in_flight_keyframe_blocks_pipelined_deltas_until_acknowledged() {
        let mut delivery = Delivery {
            dirty: true,
            force_keyframe: true,
            ..Default::default()
        };
        delivery.submitted();
        delivery.encoded(true, true);
        delivery.dirty = true;
        assert!(!delivery.ready(), "delta must wait for in-flight IDR");
        delivery.sent(true);
        assert!(delivery.ready() && !delivery.force_keyframe);
    }

    #[test]
    fn refresh_frame_dirty_schedules_delta_without_blocking_pipeline_as_keyframe() {
        let mut delivery = MediaDelivery::<()>::new(7).unwrap();
        // Complete the initial stream keyframe first.
        delivery.dirty(true);
        assert!(delivery.ready() && delivery.state.force_keyframe);
        delivery.state.submitted();
        delivery.state.encoded(true, true);
        delivery.sent(true);
        assert!(!delivery.state.force_keyframe && !delivery.state.keyframe_in_flight);

        // RefreshFrame only calls dirty(true): it requests a fresh delta P-frame
        // (force_keyframe == false) and leaves pipelining open while in flight.
        delivery.dirty(true);
        assert!(delivery.ready());
        assert!(!delivery.state.force_keyframe);
        delivery.state.submitted();
        delivery.state.encoded(true, false);
        assert!(!delivery.state.keyframe_in_flight);
        assert_eq!(delivery.state.sending, 1);

        // A second RefreshFrame/dirty while the first delta is still in flight
        // stays ready immediately (unlike request_keyframe / IDR).
        delivery.dirty(true);
        assert!(delivery.ready());
        assert!(!delivery.state.force_keyframe);

        // Contrast with request_keyframe: sets force_keyframe and blocks deltas
        // once the IDR is in flight.
        delivery.request_keyframe();
        assert!(delivery.ready() && delivery.state.force_keyframe);
        delivery.state.submitted();
        delivery.state.encoded(true, true);
        assert!(delivery.state.keyframe_in_flight);
        delivery.dirty(true);
        assert!(
            !delivery.ready(),
            "in-flight IDR must block follow-up delta"
        );
    }

    #[test]
    fn background_delivery_bounds_in_flight_to_one_and_restores_pipelining_on_focus() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.set_max_in_flight(BACKGROUND_MAX_IN_FLIGHT);
        delivery.submitted();
        delivery.encoded(true, false);
        delivery.dirty = true;
        assert!(!delivery.ready(), "background view caps in-flight at 1");
        delivery.set_max_in_flight(ACTIVE_MAX_IN_FLIGHT);
        assert!(delivery.ready(), "promoting to active restores pipelining");
        for _ in 1..ACTIVE_MAX_IN_FLIGHT {
            delivery.submitted();
            delivery.encoded(true, false);
            delivery.dirty = true;
            if delivery.sending < ACTIVE_MAX_IN_FLIGHT {
                assert!(delivery.ready());
            }
        }
        assert!(!delivery.ready());
        delivery.sent(true);
        assert!(delivery.ready());
    }

    #[test]
    fn obsolete_scene_completion_returns_credit_and_requires_idr() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.submitted();
        assert!(!delivery.complete_revision(3, 4));
        assert!(delivery.ready() && delivery.force_keyframe);
        delivery.submitted();
        assert!(delivery.complete_revision(4, 4));
        delivery.encoded(true, false);
        delivery.request_keyframe();
        // Second pipeline slot can still submit; once IDR is in flight, deltas wait for drain.
        assert!(delivery.ready());
        delivery.submitted();
        delivery.encoded(true, true);
        delivery.request_keyframe();
        assert!(!delivery.ready());
        delivery.sent(true);
        assert!(!delivery.ready(), "still waiting for the IDR to drain");
        delivery.sent(true);
        assert!(delivery.ready() && delivery.force_keyframe);
    }

    #[test]
    fn credit_before_publication_cannot_start_a_second_encode() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.submitted();
        delivery.request_keyframe();
        delivery.sent(false);
        assert!(delivery.encoding && !delivery.ready());
        delivery.encoded(true, false);
        // Active pipeline allows up to ACTIVE_MAX_IN_FLIGHT frames in flight before waiting for ACKs.
        for _ in 1..ACTIVE_MAX_IN_FLIGHT {
            assert!(delivery.ready() && delivery.force_keyframe);
            delivery.submitted();
            delivery.encoded(true, false);
            delivery.request_keyframe();
        }
        assert!(!delivery.ready());
        delivery.sent(true);
        assert!(delivery.ready() && delivery.force_keyframe);
    }

    #[test]
    fn retired_picture_error_cannot_poison_replacement_or_consume_another_attachment() {
        let mut delivery = MediaDelivery::new(7).unwrap();
        delivery.pending = Some(Picture {
            revision: 3,
            snapshot: (),
            mapping: ViewMapping::Desktop {
                display_id: 9,
                revision: 2,
                bounds: [0, 0, 8, 6],
                dpi: 96,
            },
            captured: 1,
        });
        delivery.state.submitted();
        let unrelated = Completion {
            attachment: 8,
            packet: Err(anyhow::anyhow!("another view")),
        };
        assert!(
            delivery
                .complete(unrelated, 4, |_| panic!("wrong attachment"))
                .unwrap()
                .is_none()
        );
        assert!(delivery.pending.is_some() && delivery.state.encoding);
        let stale = Completion {
            attachment: 7,
            packet: Err(anyhow::anyhow!("retired codec result")),
        };
        assert!(
            delivery
                .complete(stale, 4, |_| panic!("retired picture"))
                .unwrap()
                .is_none()
        );
        assert!(delivery.pending.is_none());
        assert!(delivery.ready() && delivery.state.force_keyframe);
    }

    #[test]
    fn completion_preserves_observation_error_type_and_returns_encoding_credit() {
        use anyremote_windows_control::Error;
        use anyremote_windows_video::{EncodedFrame, FrameTiming, StreamDescription};

        let mut delivery = MediaDelivery::new(7).unwrap();
        delivery.pending = Some(Picture {
            revision: 3,
            snapshot: (),
            mapping: ViewMapping::Desktop {
                display_id: 9,
                revision: 2,
                bounds: [0, 0, 8, 6],
                dpi: 96,
            },
            captured: 1,
        });
        delivery.state.submitted();
        let packet = EncodedFrame::from_parts(
            StreamDescription {
                stream_id: 7,
                generation: 1,
                size: [8, 6],
            },
            1,
            FrameTiming {
                timestamp_100ns: 1,
                duration_100ns: 1,
            },
            [30, 1],
            vec![0, 0, 0, 1, 0x41, 1],
            AlphaPlane::Opaque,
        )
        .unwrap();
        let error = delivery
            .complete(
                Completion {
                    attachment: 7,
                    packet: Ok(packet),
                },
                3,
                |_| Err(anyhow::anyhow!("native display read failed")).context(Error::StateChanged),
            )
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::StateChanged)
        ));
        assert!(format!("{error:#}").contains("native display read failed"));
        assert!(delivery.pending.is_none() && !delivery.state.encoding);
        assert!(delivery.ready() && delivery.state.force_keyframe);
    }

    #[test]
    fn congestion_tightens_active_in_flight_limit_and_keeps_background_at_one() {
        assert_eq!(
            in_flight_limit(VideoTier::Active, 100),
            ACTIVE_MAX_IN_FLIGHT
        );
        assert_eq!(in_flight_limit(VideoTier::Active, 60), ACTIVE_MAX_IN_FLIGHT);
        assert_eq!(in_flight_limit(VideoTier::Active, 59), 4);
        assert_eq!(in_flight_limit(VideoTier::Active, 35), 4);
        assert_eq!(in_flight_limit(VideoTier::Active, 34), 3);
        assert_eq!(in_flight_limit(VideoTier::Active, 15), 3);
        assert_eq!(
            in_flight_limit(VideoTier::Background, 100),
            BACKGROUND_MAX_IN_FLIGHT
        );
        assert_eq!(
            in_flight_limit(VideoTier::Background, 35),
            BACKGROUND_MAX_IN_FLIGHT
        );
        assert_eq!(
            in_flight_limit(VideoTier::Occluded, 100),
            BACKGROUND_MAX_IN_FLIGHT
        );
    }

    #[test]
    fn static_refinement_progresses_converges_and_cancels_on_motion() {
        let mut refine = StaticRefinement::default();
        let t0 = Instant::now();

        // Occluded tier never schedules refinement timers.
        refine.arm(VideoTier::Occluded, t0);
        assert_eq!(refine.wait_ms(VideoTier::Occluded, true, t0), None);
        assert!(!refine.take_due(VideoTier::Occluded, true, t0 + Duration::from_secs(1)));

        // Active tier arms first pass at 90ms and respects delivery_idle gating.
        refine.arm(VideoTier::Active, t0);
        assert_eq!(refine.wait_ms(VideoTier::Active, false, t0), None);
        assert!(!refine.take_due(VideoTier::Active, false, t0 + Duration::from_millis(200)));
        assert_eq!(refine.wait_ms(VideoTier::Active, true, t0), Some(90));
        assert!(!refine.take_due(VideoTier::Active, true, t0 + Duration::from_millis(89)));
        assert!(refine.take_due(VideoTier::Active, true, t0 + Duration::from_millis(90)));

        // First two passes still advance even on small frames (NVENC VBV drain phase).
        let t1 = t0 + Duration::from_millis(90);
        refine.on_settle_completed(VideoTier::Active, 128, t1);
        assert_eq!(refine.wait_ms(VideoTier::Active, true, t1), Some(90));
        assert!(refine.take_due(VideoTier::Active, true, t1 + Duration::from_millis(90)));

        let t2 = t1 + Duration::from_millis(90);
        refine.on_settle_completed(VideoTier::Active, 128, t2);
        assert_eq!(refine.wait_ms(VideoTier::Active, true, t2), Some(110));
        assert!(refine.take_due(VideoTier::Active, true, t2 + Duration::from_millis(110)));

        // From stage 3 onward, a tiny converged residual (< 1 KiB) stops cleanly.
        let t3 = t2 + Duration::from_millis(110);
        refine.on_settle_completed(VideoTier::Active, 512, t3);
        assert_eq!(refine.wait_ms(VideoTier::Active, true, t3), None);

        // New motion cancels any pending pass immediately.
        refine.arm(VideoTier::Active, t3);
        assert!(refine.wait_ms(VideoTier::Active, true, t3).is_some());
        refine.on_motion();
        assert_eq!(refine.wait_ms(VideoTier::Active, true, t3), None);
    }
}
