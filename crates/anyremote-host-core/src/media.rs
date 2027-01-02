//! Zero-copy host capture/compose/encode pipeline traits, cross-process
//! serializable capture descriptors, and progressive static refinement scheduling.

use crate::HostError;
use anyremote_session::media::{VideoCodec, VideoHeader};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const ACTIVE_SETTLE_DELAYS_MS: &[u64] = &[90, 90, 110, 130, 160, 200];
const BACKGROUND_SETTLE_DELAYS_MS: &[u64] = &[180, 220, 260, 300];
const SETTLE_CONVERGED_BYTES: usize = 1024;

/// Quality and pacing tier for an attached remote view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoTier {
    #[default]
    Active,
    Background,
    Occluded,
}

/// Pure-data, cross-process serializable capture target specification.
///
/// Carrying verified identity facts instead of raw OS handles allows the same
/// [`HostMediaPipeline`] trait to back both an isolated supervised media child
/// process (Windows WGC deadlock isolation) and an in-process pipeline (macOS/Linux).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureTargetDescriptor {
    WindowFamily {
        attachment: u64,
        root_window_id: u64,
        member_window_ids: Vec<u64>,
        codec: VideoCodec,
        tier: VideoTier,
    },
    Display {
        attachment: u64,
        display_id: u64,
        topology_revision: u64,
        bounds: [i32; 4],
        dpi: u32,
        codec: VideoCodec,
        tier: VideoTier,
    },
}

/// One encoded access unit ready for wire transmission over QUIC.
#[derive(Clone, Debug)]
pub struct EncodedFramePacket {
    pub header: VideoHeader,
    pub bitstream: Bytes,
    pub alpha: Option<Bytes>,
}

/// Zero-copy capture -> GPU composition -> hardware encode pipeline.
///
/// The associated `CapturedFrame` stays inside the pipeline implementation
/// (D3D11 texture on Windows, `IOSurface`/`CVPixelBuffer` on macOS, DMA-BUF on Linux).
pub trait HostMediaPipeline: Send + 'static {
    type CapturedFrame;

    fn configure_target(&mut self, target: &CaptureTargetDescriptor) -> Result<(), HostError>;

    /// Encodes the next available frame synchronously with explicit backpressure
    /// and a caller-supplied deadline.
    fn encode_next_frame(
        &mut self,
        force_keyframe: bool,
        deadline: Instant,
    ) -> Result<Option<EncodedFramePacket>, HostError>;
}

/// Bounded progressive static refinement scheduler shared across host platforms.
///
/// Emits a short sequence of low-QP refinement P-frames only while the wire is
/// idle, cancels immediately on new motion, and leaves zero standing timers once
/// converged or finished.
#[derive(Clone, Debug, Default)]
pub struct StaticRefinement {
    last_motion_at: Option<Instant>,
    next_at: Option<Instant>,
    stage: usize,
}

impl StaticRefinement {
    fn schedule_for(tier: VideoTier) -> &'static [u64] {
        match tier {
            VideoTier::Active => ACTIVE_SETTLE_DELAYS_MS,
            VideoTier::Background => BACKGROUND_SETTLE_DELAYS_MS,
            VideoTier::Occluded => &[],
        }
    }

    pub fn cancel(&mut self) {
        self.next_at = None;
        self.stage = 0;
    }

    pub fn on_motion(&mut self) {
        self.next_at = None;
        self.stage = 0;
    }

    pub fn arm(&mut self, tier: VideoTier, now: Instant) {
        self.last_motion_at = Some(now);
        let schedule = Self::schedule_for(tier);
        if let Some(&delay_ms) = schedule.first() {
            self.stage = 0;
            self.next_at = Some(now + Duration::from_millis(delay_ms));
        } else {
            self.cancel();
        }
    }

    pub fn on_settle_completed(&mut self, tier: VideoTier, encoded_bytes: usize, now: Instant) {
        let next_stage = self.stage.saturating_add(1);
        let schedule = Self::schedule_for(tier);
        if (next_stage >= 3 && encoded_bytes < SETTLE_CONVERGED_BYTES)
            || next_stage >= schedule.len()
        {
            self.cancel();
            return;
        }
        self.stage = next_stage;
        self.next_at = Some(now + Duration::from_millis(schedule[next_stage]));
    }

    pub const fn next_deadline(&self) -> Option<Instant> {
        self.next_at
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.next_at.is_some_and(|deadline| now >= deadline)
    }

    /// Consumes and returns `true` if a refinement pass is due and the wire is
    /// idle on a visible tier.
    pub fn take_due(&mut self, tier: VideoTier, delivery_idle: bool, now: Instant) -> bool {
        if tier == VideoTier::Occluded || !delivery_idle {
            return false;
        }
        if self.next_at.is_some_and(|at| now >= at) {
            self.next_at = None;
            true
        } else {
            false
        }
    }

    /// Milliseconds to wait before the next refinement pass becomes due, or
    /// `None` if occluded, busy, or unarmed.
    pub fn wait_ms(&self, tier: VideoTier, delivery_idle: bool, now: Instant) -> Option<u32> {
        if tier == VideoTier::Occluded || !delivery_idle {
            return None;
        }
        self.next_at.map(|at| {
            at.saturating_duration_since(now)
                .as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u32::MAX - 1)) as u32
        })
    }

    /// Elapsed time since the last motion event in 100 ns units (clamped to 1 s)
    /// for monotonically advancing refinement frame timestamps.
    pub fn timestamp_advance_100ns(&self) -> i64 {
        self.last_motion_at.map_or(0, |at| {
            (at.elapsed().as_nanos() / 100).min(10_000_000) as i64
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_refinement_converges_early_on_small_p_frames_and_cancels_on_motion() {
        let mut refine = StaticRefinement::default();
        let t0 = Instant::now();
        refine.arm(VideoTier::Active, t0);
        assert!(!refine.is_due(t0));
        let t1 = refine.next_deadline().unwrap();
        assert!(refine.is_due(t1));

        refine.on_settle_completed(VideoTier::Active, 4096, t1);
        let t2 = refine.next_deadline().unwrap();
        refine.on_settle_completed(VideoTier::Active, 2048, t2);
        let t3 = refine.next_deadline().unwrap();
        // Stage 3 with < 1 KiB converges cleanly and leaves no standing timer.
        refine.on_settle_completed(VideoTier::Active, 512, t3);
        assert!(refine.next_deadline().is_none());

        refine.arm(VideoTier::Background, t3);
        assert!(refine.next_deadline().is_some());
        refine.on_motion();
        assert!(refine.next_deadline().is_none());

        // Occluded tier never arms refinement timers.
        refine.arm(VideoTier::Occluded, t3);
        assert!(refine.next_deadline().is_none());
    }
}
