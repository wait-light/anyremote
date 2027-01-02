//! Adaptive jitter buffer, pitch-preserving WSOLA time-scale regulation, and
//! zero-click underrun recovery for 48 kHz stereo PCM16 playback, backed by the
//! shared cross-platform `anyremote-audio-pipeline::AdaptivePacer`.

use crate::queue::{FRAME_BYTES, Queue};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(super) use anyremote_audio_pipeline::{FRAMES_PER_MS, MIN_TARGET_MS};

/// Thin WASAPI-oriented wrapper around `anyremote_audio_pipeline::AdaptivePacer`.
#[derive(Default)]
pub(super) struct AdaptivePacer {
    inner: anyremote_audio_pipeline::AdaptivePacer,
}

impl AdaptivePacer {
    pub fn observe_arrival(&mut self, now: Instant) {
        self.inner.observe_arrival(now);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn observe_gap_ms(&mut self, gap_ms: u32) {
        self.inner.observe_gap_ms(gap_ms);
    }

    pub fn target_ms(&self) -> u32 {
        self.inner.target_ms()
    }

    pub fn underruns(&self) -> u64 {
        self.inner.underruns()
    }

    pub fn is_rebuffering(&self) -> bool {
        self.inner.is_rebuffering()
    }

    pub fn pending_frames(&self) -> usize {
        self.inner.pending_frames()
    }

    pub fn check_prebuffer(
        &mut self,
        queued_frames: usize,
        max_queue_frames: usize,
        now: Instant,
    ) -> Result<(), Option<Duration>> {
        self.inner
            .check_prebuffer(queued_frames, max_queue_frames, now)
    }

    pub fn on_empty_ring(&mut self) -> bool {
        self.inner.on_empty_ring()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn on_idle_stop(&mut self) {
        self.inner.on_idle_stop();
    }

    pub fn pull_into(
        &mut self,
        queue: &mut Queue,
        desired_frames: usize,
        hardware_padding_frames: u32,
        dst: &mut Vec<u8>,
    ) -> usize {
        self.inner.pull_into_le_bytes(
            queue.inner_mut(),
            desired_frames,
            hardware_padding_frames,
            dst,
        )
    }
}

/// Deterministic headless model of the production WASAPI render loop
/// (`Queue` + `AdaptivePacer` + 40 ms hardware ring) for automated network
/// benchmarks and audio-glitch regression testing.
pub struct SoftwareSink {
    queue: Queue,
    pacer: AdaptivePacer,
    ring_capacity: u32,
    target_padding: u32,
    ring_pcm: VecDeque<u8>,
    started: bool,
    rendered_frames: u64,
    silence_fill_frames: u64,
    overrun_dropped_frames: u64,
    scratch: Vec<u8>,
}

/// Telemetry emitted by one 10 ms render tick of [`SoftwareSink`].
#[derive(Clone, Copy, Debug)]
pub struct SinkTick {
    /// Total buffered depth (`wasapi_padding + queue_frames`) in milliseconds.
    pub buffered_ms: u32,
    /// Current adaptive jitter-buffer target in milliseconds.
    pub target_ms: u32,
    /// Cumulative active-audio underruns observed so far.
    pub underruns: u64,
    /// Whether this tick output zero-filled silence while active playback was starved.
    pub starved: bool,
}

impl Default for SoftwareSink {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftwareSink {
    /// Create a fresh headless sink mirroring `Playback::render` (150 ms ring,
    /// 40 ms target hardware padding, 320 ms queue capacity).
    pub fn new() -> Self {
        let ring_capacity = FRAMES_PER_MS * 150;
        let target_padding = FRAMES_PER_MS * 40;
        Self {
            queue: Queue::default(),
            pacer: AdaptivePacer::default(),
            ring_capacity,
            target_padding,
            ring_pcm: VecDeque::with_capacity(ring_capacity as usize * FRAME_BYTES),
            started: false,
            rendered_frames: 0,
            silence_fill_frames: 0,
            overrun_dropped_frames: 0,
            scratch: Vec::new(),
        }
    }

    /// Push decoded 48 kHz stereo PCM16 bytes into the jitter queue.
    pub fn push(&mut self, pcm: &[u8]) -> anyhow::Result<()> {
        self.pacer.observe_arrival(Instant::now());
        let incoming_frames = pcm.len() / FRAME_BYTES;
        let before = self.queue.frames();
        self.queue.push(pcm)?;
        let after = self.queue.frames();
        let expected = before.saturating_add(incoming_frames);
        if expected > after {
            self.overrun_dropped_frames = self
                .overrun_dropped_frames
                .saturating_add((expected - after) as u64);
        }
        Ok(())
    }

    /// Advance the simulated WASAPI device clock by `tick_frames` (typically
    /// 480 frames = 10 ms at 48 kHz), pulling paced PCM into the hardware ring
    /// and emitting the exact `tick_frames` stereo PCM16 frames heard at the speaker.
    pub fn render_tick(
        &mut self,
        now: Instant,
        tick_frames: usize,
        speaker_out: &mut Vec<i16>,
    ) -> SinkTick {
        let padding = (self.ring_pcm.len() / FRAME_BYTES) as u32;
        let free = self.ring_capacity.saturating_sub(padding);
        let queued = self
            .queue
            .frames()
            .saturating_add(self.pacer.pending_frames());

        if self.started && padding == 0 && queued == 0 {
            let _ = self.pacer.on_empty_ring();
        }

        let ready_to_pull = (self.started && !self.pacer.is_rebuffering())
            || self
                .pacer
                .check_prebuffer(queued, crate::queue::CAPACITY_FRAMES, now)
                .is_ok();
        let desired_fill = if ready_to_pull {
            self.target_padding.saturating_sub(padding).min(free)
        } else {
            0
        };

        if desired_fill > 0 {
            let produced = self.pacer.pull_into(
                &mut self.queue,
                desired_fill as usize,
                padding,
                &mut self.scratch,
            );
            if produced > 0 {
                self.ring_pcm.extend(&self.scratch);
                self.rendered_frames = self.rendered_frames.saturating_add(produced as u64);
                self.started = true;
            }
        }

        let buffered_after = ((self.ring_pcm.len() / FRAME_BYTES) as u32)
            .saturating_add(self.queue.frames() as u32)
            .saturating_add(self.pacer.pending_frames() as u32);
        let mut starved = false;

        if self.started {
            let available_frames = self.ring_pcm.len() / FRAME_BYTES;
            let take_frames = available_frames.min(tick_frames);
            for _ in 0..take_frames {
                let l = i16::from_le_bytes([
                    self.ring_pcm.pop_front().unwrap(),
                    self.ring_pcm.pop_front().unwrap(),
                ]);
                let r = i16::from_le_bytes([
                    self.ring_pcm.pop_front().unwrap(),
                    self.ring_pcm.pop_front().unwrap(),
                ]);
                speaker_out.push(l);
                speaker_out.push(r);
            }
            if take_frames < tick_frames {
                let missing = tick_frames - take_frames;
                starved = true;
                self.silence_fill_frames = self.silence_fill_frames.saturating_add(missing as u64);
                for _ in 0..missing {
                    speaker_out.push(0);
                    speaker_out.push(0);
                }
            }
        }

        SinkTick {
            buffered_ms: buffered_after / FRAMES_PER_MS,
            target_ms: self.pacer.target_ms(),
            underruns: self.pacer.underruns(),
            starved,
        }
    }

    /// Total frames submitted to the simulated hardware ring.
    pub fn rendered_frames(&self) -> u64 {
        self.rendered_frames
    }

    /// Total zero-filled frames emitted due to hardware ring starvation after start.
    pub fn silence_fill_frames(&self) -> u64 {
        self.silence_fill_frames
    }

    /// Total frames dropped due to jitter-queue capacity overrun.
    pub fn overrun_dropped_frames(&self) -> u64 {
        self.overrun_dropped_frames
    }

    /// Total active-audio underruns recorded by `AdaptivePacer`.
    pub fn underruns(&self) -> u64 {
        self.pacer.underruns()
    }

    /// Current adaptive target depth in milliseconds.
    pub fn target_ms(&self) -> u32 {
        self.pacer.target_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET_STEP_UP_MS: u32 = 30;

    fn dual_tone_bytes(start: usize, frames: usize, amplitude: i16) -> Vec<u8> {
        (start..start + frames)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let l = ((t * 440.0 * std::f64::consts::TAU).sin() * f64::from(amplitude)).round()
                    as i16;
                let r = ((t * 660.0 * std::f64::consts::TAU).sin() * f64::from(amplitude)).round()
                    as i16;
                [l, r].into_iter().flat_map(i16::to_le_bytes)
            })
            .collect()
    }

    /// Estimate max pitch error in cents over 100 ms sliding windows on a 440 Hz channel.
    fn max_pitch_error_cents_440(interleaved_stereo: &[i16]) -> f64 {
        let left: Vec<i16> = interleaved_stereo.iter().step_by(2).copied().collect();
        let win = 4_800usize; // 100 ms
        let hop = 2_400usize; // 50 ms
        let mut max_cents = 0.0f64;
        let mut start = 0usize;
        while start + win <= left.len() {
            let slice = &left[start..start + win];
            let mut crossings = Vec::new();
            for i in 1..slice.len() {
                let a = f64::from(slice[i - 1]);
                let b = f64::from(slice[i]);
                if a <= 0.0 && b > 0.0 {
                    let frac = -a / (b - a);
                    crossings.push((i - 1) as f64 + frac);
                }
            }
            if crossings.len() >= 10 {
                let span = crossings[crossings.len() - 1] - crossings[0];
                let cycles = (crossings.len() - 1) as f64;
                let est_hz = cycles * 48_000.0 / span;
                let cents = (1200.0 * (est_hz / 440.0).log2()).abs();
                if cents > max_cents {
                    max_cents = cents;
                }
            }
            start += hop;
        }
        max_cents
    }

    #[test]
    fn deadband_passes_through_bit_exact_and_wsola_preserves_pitch_during_expand_and_compress() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let pcm = dual_tone_bytes(0, 480 * 4, 12_000);
        queue.push(&pcm).unwrap();

        // Total buffered = 45 ms padding + 40 ms queue = 85 ms (inside deadband).
        let mut out = Vec::new();
        let n = pacer.pull_into(&mut queue, 480, 48 * 45, &mut out);
        assert_eq!(n, 480);
        assert_eq!(out, &pcm[..480 * FRAME_BYTES]);

        // Feed a 2-second continuous 440/660 Hz tone while forcing WSOLA expansion
        // (simulating buffer refill from 40 ms -> 85 ms) and then compression
        // (simulating draining 160 ms -> 100 ms). Pitch must stay locked within 3 cents
        // with zero audible waveform clicks!
        let mut pacer = AdaptivePacer::default();
        let mut q = Queue::default();
        let mut rendered_i16 = Vec::new();
        let mut pos = 0usize;
        let mut total_consumed = 0usize;
        let mut total_produced_expand = 0usize;

        // Warm history with 20 ms bit-exact.
        q.push(&dual_tone_bytes(pos, 960, 12_000)).unwrap();
        pos += 960;
        pacer.pull_into(&mut q, 960, 48 * 85, &mut out);
        for c in out.as_chunks::<2>().0 {
            rendered_i16.push(i16::from_le_bytes(*c));
        }

        // Expand phase: 600 ms of output while reported padding stays low (30 ms).
        for _ in 0..60 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            let before = q.frames();
            let produced = pacer.pull_into(&mut q, 480, 48 * 20, &mut out);
            total_consumed += before - q.frames();
            total_produced_expand += produced;
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert!(
            total_produced_expand > total_consumed + 48 * 25,
            "WSOLA expand must insert >= 25 ms cushion (produced={total_produced_expand}, consumed={total_consumed})"
        );

        // Compress phase: 600 ms of output while reported padding is high (155 ms).
        let mut compress_consumed = 0usize;
        let mut compress_produced = 0usize;
        for _ in 0..60 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            let before = q.frames();
            let produced = pacer.pull_into(&mut q, 480, 48 * 155, &mut out);
            compress_consumed += before - q.frames();
            compress_produced += produced;
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert!(
            compress_consumed > compress_produced + 48 * 25,
            "WSOLA compress must drain >= 25 ms excess (consumed={compress_consumed}, produced={compress_produced})"
        );

        let max_cents = max_pitch_error_cents_440(&rendered_i16);
        assert!(
            max_cents <= 3.0,
            "WSOLA must preserve musical pitch within 3 cents (measured {max_cents:.2} cents)"
        );

        // Verify zero clicks/pops (adjacent delta stays far below click threshold).
        let mut max_delta = 0i32;
        for frame in 1..(rendered_i16.len() / 2) {
            let dl = (i32::from(rendered_i16[frame * 2])
                - i32::from(rendered_i16[(frame - 1) * 2]))
            .abs();
            let dr = (i32::from(rendered_i16[frame * 2 + 1])
                - i32::from(rendered_i16[(frame - 1) * 2 + 1]))
            .abs();
            max_delta = max_delta.max(dl).max(dr);
        }
        assert!(
            max_delta < 1_600,
            "WSOLA splice must remain click-free (max adjacent delta={max_delta})"
        );
    }

    #[test]
    fn active_underrun_steps_up_target_rebuffers_and_fades_in_while_silence_does_not() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();

        // Pure silence tail hitting empty ring is NOT a network underrun.
        queue.push(&vec![0u8; 480 * 12 * FRAME_BYTES]).unwrap();
        pacer.pull_into(&mut queue, 480 * 12, 48 * 40, &mut out);
        assert!(!pacer.on_empty_ring());
        assert_eq!(pacer.underruns(), 0);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);

        // Active tone hitting empty ring IS a real underrun -> bump target & rebuffer.
        queue.push(&dual_tone_bytes(0, 480 * 2, 12_000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.underruns(), 1);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS + TARGET_STEP_UP_MS);
        assert!(pacer.is_rebuffering());

        // Rebuffering resumes promptly once 35 ms is queued while WSOLA
        // rebuilds the full target cushion without a 100 ms dead-silence blackout.
        let now = Instant::now();
        assert!(pacer.check_prebuffer(48 * 20, 48 * 320, now).is_err());
        assert!(pacer.check_prebuffer(48 * 40, 48 * 320, now).is_ok());
        assert!(!pacer.is_rebuffering());

        // First frame after underrun starts at zero gain (smooth 2 ms fade-in).
        queue.push(&vec![0x7f; 480 * FRAME_BYTES]).unwrap();
        let produced = pacer.pull_into(&mut queue, 480, 48 * 40, &mut out);
        assert_eq!(produced, 480);
        let first_l = i16::from_le_bytes([out[0], out[1]]);
        let later_l = i16::from_le_bytes([out[200 * 4], out[200 * 4 + 1]]);
        assert_eq!(first_l, 0);
        assert!(later_l > 10_000);
    }

    #[test]
    fn short_cold_start_burst_flushes_after_bounded_delay() {
        let mut pacer = AdaptivePacer::default();
        let t0 = Instant::now();
        // A 20 ms UI click sits below 40 ms cold-start prebuffer, then flushes after 30 ms quiet.
        assert!(pacer.check_prebuffer(48 * 20, 48 * 320, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(15))
                .is_err()
        );
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(35))
                .is_ok()
        );
    }

    #[test]
    fn sustained_clean_playback_decays_target_back_down() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        queue.push(&dual_tone_bytes(0, 480 * 2, 8_000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.target_ms(), 115);
        pacer
            .check_prebuffer(48 * 40, crate::queue::CAPACITY_FRAMES, Instant::now())
            .unwrap();

        // 30 seconds of clean 10 ms pulls decays target from 115 ms -> 105 ms.
        let chunk = dual_tone_bytes(0, 480, 8_000);
        for _ in 0..3_000 {
            queue.push(&chunk).unwrap();
            pacer.pull_into(&mut queue, 480, 48 * 105, &mut out);
        }
        assert_eq!(pacer.target_ms(), 105);
    }
}
