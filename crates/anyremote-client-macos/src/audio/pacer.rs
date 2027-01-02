//! Adaptive jitter buffer, pitch-preserving WSOLA time-scale regulation, and
//! zero-click underrun recovery for 48 kHz stereo S16LE CoreAudio playback.
//!
//! Keeps CoreAudio's `AudioQueue` hardware cushion modest (~30 ms in flight)
//! while dynamically managing total end-to-end playback cushion
//! (`audio_queue_padding + queue_frames`) between 85 ms (normal LAN/Wi-Fi,
//! lip-sync friendly) and 185 ms (congested Wi-Fi bursts). Inside the wide
//! hysteresis deadband PCM passes through bit-exact untouched; when cushion
//! must expand or compress due to clock skew or network bursts, pitch-preserving
//! Waveform Similarity Overlap-Add (WSOLA) splices at the stereo pitch period
//! so musical pitch stays locked at exact `0 cents` with zero audible clicks.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(super) const FRAMES_PER_MS: u32 = 48;
/// 320 ms of stereo PCM gives the adaptive jitter buffer (85–185 ms target)
/// ample headroom for Wi-Fi/Tailscale arrival bursts without hard-dropping audio.
pub(super) const CAPACITY_FRAMES: usize = 48 * 320;
/// Default steady-state total cushion (AudioQueue in-flight + queue). 85 ms
/// stays well within lip-sync tolerance while absorbing routine Wi-Fi contention
/// spikes without a first-spike underrun.
pub(super) const MIN_TARGET_MS: u32 = 85;
/// Adaptive ceiling under heavy Wi-Fi / Tailscale jitter bursts.
pub(super) const MAX_TARGET_MS: u32 = 185;
const TARGET_STEP_UP_MS: u32 = 30;
const TARGET_STEP_DOWN_MS: u32 = 10;
/// 30 seconds of clean rendered audio before stepping target back down.
const DECAY_CLEAN_FRAMES: u64 = 48_000 * 30;
/// 3 seconds cooldown between proactive low-water target bumps.
const PROACTIVE_BUMP_COOLDOWN_FRAMES: u64 = 48_000 * 3;
/// Low-water mark that triggers a proactive cushion increase before underrun.
const LOW_WATER_MS: u32 = 30;

/// Hysteresis band around `target_ms`: steady-state Wi-Fi arrival jitter stays
/// bit-exact (`1.0x`) without triggering any time-scale modification.
const EXPAND_BELOW_MS: u32 = 18;
const COMPRESS_ABOVE_MS: u32 = 50;
const COMPRESS_EXIT_ABOVE_MS: u32 = 15;
const URGENT_COMPRESS_ABOVE_MS: u32 = 110;

/// WSOLA pitch-period search and Hann crossfade parameters at 48 kHz.
/// `OVERLAP_FRAMES = 216` (4.5 ms) and `MIN_LAG..=MAX_LAG = 216..=672`
/// (4.5..14.0 ms, 71..222 Hz fundamental and integer harmonics of higher notes).
const OVERLAP_FRAMES: usize = 216;
const MIN_LAG_FRAMES: usize = OVERLAP_FRAMES;
const MAX_LAG_FRAMES: usize = 672;
const HISTORY_CAPACITY_FRAMES: usize = MAX_LAG_FRAMES + OVERLAP_FRAMES;
const SILENCE_SPLICE_FRAMES: usize = 384; // 8 ms
const COARSE_STEP: usize = 4;
const SPLICE_COOLDOWN_FRAMES: usize = FRAMES_PER_MS as usize * 25;
const URGENT_SPLICE_COOLDOWN_FRAMES: usize = FRAMES_PER_MS as usize * 10;
const TRANSIENT_NCC_FLOOR: f64 = 0.50;
const MAX_TRANSIENT_DEFERS: u8 = 3;
const QUIET_SPLICE_PEAK: u16 = 24;

/// 2 ms linear ramp on underrun fade-out / resume fade-in to eliminate clicks.
pub(super) const FADE_FRAMES: u32 = FRAMES_PER_MS * 2;
/// Matches host `SilenceGate::SILENCE_PEAK_THRESHOLD` (~-78 dBFS).
const SILENCE_PEAK_THRESHOLD: u16 = 4;
/// 100 ms of trailing silence distinguishes legitimate pause/stop from underrun.
const SILENT_TAIL_FRAMES: u32 = FRAMES_PER_MS * 100;
/// Initial pre-roll on cold start from idle/silence (40 ms, matching `ARO2`
/// `N-3` burst-recovery window) so playback begins promptly while WSOLA expands
/// cushion to `MIN_TARGET_MS` seamlessly during steady audio.
const INITIAL_PREBUFFER_MS: u32 = 40;
/// Fast resume cushion after an unavoidable extreme spike underrun.
const REBUFFER_RESUME_MS: u32 = 35;
/// Flush a short UI burst (e.g. a 20 ms notification sound) once no new audio
/// has entered the prebuffer for 30 ms.
const COLD_START_QUIET_FLUSH_MS: u64 = 30;
const COLD_START_MAX_WAIT_MS: u64 = 80;

/// Stereo-frame aligned bounded ring buffer (`[left, right]` pairs at 48 kHz).
/// Enforces stereo frame alignment so overflow drops can never swap L/R channels.
pub(super) struct PcmQueue {
    frames: VecDeque<[i16; 2]>,
}

impl Default for PcmQueue {
    fn default() -> Self {
        Self {
            frames: VecDeque::with_capacity(CAPACITY_FRAMES),
        }
    }
}

impl PcmQueue {
    /// Pushes interleaved stereo S16LE samples. Trailing odd sample (if any) is
    /// ignored to preserve strict stereo L/R alignment.
    pub(super) fn push_interleaved(&mut self, interleaved_s16: &[i16]) {
        let pair_count = interleaved_s16.len() / 2;
        if pair_count == 0 {
            return;
        }
        let start_pair = pair_count.saturating_sub(CAPACITY_FRAMES);
        let incoming = pair_count - start_pair;
        let overflow = self
            .frames
            .len()
            .saturating_add(incoming)
            .saturating_sub(CAPACITY_FRAMES);
        if overflow > 0 {
            let drop_count = overflow.min(self.frames.len());
            self.frames.drain(..drop_count);
        }
        let slice = &interleaved_s16[start_pair * 2..pair_count * 2];
        for pair in slice.chunks_exact(2) {
            self.frames.push_back([pair[0], pair[1]]);
        }
    }

    pub(super) fn frames(&self) -> usize {
        self.frames.len()
    }

    pub(super) fn peek_frame(&self, index: usize) -> Option<[i16; 2]> {
        self.frames.get(index).copied()
    }

    pub(super) fn pop_frame(&mut self) -> Option<[i16; 2]> {
        self.frames.pop_front()
    }

    pub(super) fn peek_frames_into(&self, count: usize, dst: &mut Vec<[i16; 2]>) -> usize {
        let available = self.frames.len().min(count);
        dst.reserve(available);
        for i in 0..available {
            if let Some(&frame) = self.frames.get(i) {
                dst.push(frame);
            }
        }
        available
    }

    pub(super) fn discard_frames(&mut self, count: usize) -> usize {
        let drop_frames = self.frames.len().min(count);
        self.frames.drain(..drop_frames);
        drop_frames
    }

    pub(super) fn pop_into_slice(&mut self, dst: &mut [[i16; 2]]) -> usize {
        let count = dst.len().min(self.frames.len());
        let (head, tail) = self.frames.as_slices();
        let n = head.len().min(count);
        dst[..n].copy_from_slice(&head[..n]);
        if count > n {
            dst[n..count].copy_from_slice(&tail[..count - n]);
        }
        self.frames.drain(..count);
        count
    }

    pub(super) fn clear(&mut self) {
        self.frames.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegulationMode {
    Normal,
    Expand,
    Compress,
}

pub(super) struct AdaptivePacer {
    target_ms: u32,
    mode: RegulationMode,
    rebuffering: bool,
    prebuffer_since: Option<Instant>,
    prebuffer_last_growth: Option<(usize, Instant)>,
    underruns: u64,
    clean_frames: u64,
    since_last_bump_frames: u64,
    silent_tail_frames: u32,
    fade_in_pos: u32,
    last_arrival: Option<Instant>,
    history: VecDeque<[i16; 2]>,
    pending_splice: VecDeque<[i16; 2]>,
    splice_cooldown: usize,
    transient_defers: u8,
    tail_bridge_used: bool,
    wsola_buf: Vec<[i16; 2]>,
    hann: Vec<f64>,
}

impl Default for AdaptivePacer {
    fn default() -> Self {
        let hann = (0..OVERLAP_FRAMES)
            .map(|i| {
                let phase = std::f64::consts::PI * (i as f64 + 0.5) / OVERLAP_FRAMES as f64;
                0.5 * (1.0 - phase.cos())
            })
            .collect();
        Self {
            target_ms: MIN_TARGET_MS,
            mode: RegulationMode::Normal,
            rebuffering: false,
            prebuffer_since: None,
            prebuffer_last_growth: None,
            underruns: 0,
            clean_frames: 0,
            since_last_bump_frames: PROACTIVE_BUMP_COOLDOWN_FRAMES,
            silent_tail_frames: SILENT_TAIL_FRAMES,
            fade_in_pos: FADE_FRAMES,
            last_arrival: None,
            history: VecDeque::with_capacity(HISTORY_CAPACITY_FRAMES + 64),
            pending_splice: VecDeque::with_capacity(MAX_LAG_FRAMES + 64),
            splice_cooldown: 0,
            transient_defers: 0,
            tail_bridge_used: false,
            wsola_buf: Vec::with_capacity(HISTORY_CAPACITY_FRAMES),
            hann,
        }
    }
}

impl AdaptivePacer {
    /// Observe an incoming packet arrival timestamp so sudden Wi-Fi/Tailscale
    /// burst pauses proactively widen `target_ms` before underrun.
    pub(super) fn observe_arrival(&mut self, now: Instant) {
        if let Some(prev) = self.last_arrival {
            let gap_ms = now.saturating_duration_since(prev).as_millis() as u32;
            self.observe_gap_ms(gap_ms);
        }
        self.last_arrival = Some(now);
    }

    pub(super) fn observe_gap_ms(&mut self, gap_ms: u32) {
        if (35..=280).contains(&gap_ms) {
            let desired = gap_ms
                .saturating_add(35)
                .clamp(MIN_TARGET_MS, MAX_TARGET_MS);
            if desired > self.target_ms {
                self.target_ms = desired;
                self.clean_frames = 0;
                self.since_last_bump_frames = 0;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn target_ms(&self) -> u32 {
        self.target_ms
    }

    #[cfg(test)]
    pub(super) fn underruns(&self) -> u64 {
        self.underruns
    }

    pub(super) fn is_rebuffering(&self) -> bool {
        self.rebuffering
    }

    pub(super) fn is_in_silent_tail(&self) -> bool {
        self.silent_tail_frames >= SILENT_TAIL_FRAMES
    }

    pub(super) fn pending_frames(&self) -> usize {
        self.pending_splice.len()
    }

    pub(super) fn prebuffer_frames(&self, max_queue_frames: usize) -> usize {
        let ms = if self.rebuffering {
            REBUFFER_RESUME_MS
        } else {
            INITIAL_PREBUFFER_MS
        };
        let desired = (ms * FRAMES_PER_MS) as usize;
        let cap = max_queue_frames.saturating_sub((FRAMES_PER_MS * 20) as usize);
        desired.min(cap.max(1)).max(1)
    }

    pub(super) fn check_prebuffer(
        &mut self,
        queued_frames: usize,
        max_queue_frames: usize,
        now: Instant,
    ) -> Result<(), Option<Duration>> {
        if queued_frames == 0 {
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Err(None);
        }
        let needed = self.prebuffer_frames(max_queue_frames);
        if queued_frames >= needed {
            self.rebuffering = false;
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Ok(());
        }
        let since = *self.prebuffer_since.get_or_insert(now);
        let last_growth = match self.prebuffer_last_growth {
            Some((prev_frames, at)) if prev_frames == queued_frames => at,
            _ => {
                self.prebuffer_last_growth = Some((queued_frames, now));
                now
            }
        };
        let quiet_for = now.saturating_duration_since(last_growth);
        let quiet_limit = Duration::from_millis(COLD_START_QUIET_FLUSH_MS);
        let total_limit = Duration::from_millis(if self.rebuffering {
            u64::from(REBUFFER_RESUME_MS) + COLD_START_QUIET_FLUSH_MS
        } else {
            COLD_START_MAX_WAIT_MS
        });
        let total_elapsed = now.saturating_duration_since(since);
        if quiet_for >= quiet_limit || total_elapsed >= total_limit {
            self.rebuffering = false;
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Ok(());
        }
        let rem_quiet = quiet_limit.saturating_sub(quiet_for);
        let rem_total = total_limit.saturating_sub(total_elapsed);
        Err(Some(rem_quiet.min(rem_total)))
    }

    /// Called when the playback queue drains while active audio was playing.
    /// Returns `true` if this was an active underrun (and enters brief
    /// rebuffering with fade-in), or `false` if the stream had faded to silence.
    pub(super) fn on_empty_ring(&mut self) -> bool {
        if self.rebuffering {
            return false;
        }
        if self.silent_tail_frames >= SILENT_TAIL_FRAMES {
            return false;
        }
        self.underruns = self.underruns.saturating_add(1);
        self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
        self.clean_frames = 0;
        self.since_last_bump_frames = 0;
        self.rebuffering = true;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.fade_in_pos = 0;
        self.mode = RegulationMode::Normal;
        self.history.clear();
        self.pending_splice.clear();
        self.splice_cooldown = 0;
        self.transient_defers = 0;
        self.tail_bridge_used = false;
        true
    }

    /// Reset transient state on stream stop, generation change, mute, or disconnect.
    pub(super) fn reset(&mut self) {
        self.target_ms = MIN_TARGET_MS;
        self.clean_frames = 0;
        self.rebuffering = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.mode = RegulationMode::Normal;
        self.fade_in_pos = FADE_FRAMES;
        self.silent_tail_frames = SILENT_TAIL_FRAMES;
        self.last_arrival = None;
        self.history.clear();
        self.pending_splice.clear();
        self.splice_cooldown = 0;
        self.transient_defers = 0;
        self.tail_bridge_used = false;
    }

    fn update_mode(&mut self, level_ms: u32) -> RegulationMode {
        self.mode = match self.mode {
            RegulationMode::Normal => {
                if level_ms < self.target_ms.saturating_sub(EXPAND_BELOW_MS)
                    || level_ms < LOW_WATER_MS
                {
                    RegulationMode::Expand
                } else if level_ms > self.target_ms.saturating_add(COMPRESS_ABOVE_MS) {
                    RegulationMode::Compress
                } else {
                    RegulationMode::Normal
                }
            }
            RegulationMode::Expand => {
                if level_ms >= self.target_ms {
                    RegulationMode::Normal
                } else {
                    RegulationMode::Expand
                }
            }
            RegulationMode::Compress => {
                if level_ms <= self.target_ms.saturating_add(COMPRESS_EXIT_ABOVE_MS) {
                    RegulationMode::Normal
                } else {
                    RegulationMode::Compress
                }
            }
        };
        self.mode
    }

    /// Pull up to `out.len()` stereo frames from `queue` (and any staged WSOLA
    /// splice buffer) into `out`, applying pitch-preserving WSOLA expansion or
    /// compression only when outside the hysteresis deadband.
    pub(super) fn pull_into(
        &mut self,
        queue: &mut PcmQueue,
        hardware_padding_frames: u32,
        out: &mut [[i16; 2]],
    ) -> usize {
        let max_out_frames = out.len();
        if max_out_frames == 0 || (queue.frames() == 0 && self.pending_splice.is_empty()) {
            return 0;
        }
        let total_frames = hardware_padding_frames
            .saturating_add(queue.frames() as u32)
            .saturating_add(self.pending_splice.len() as u32);
        let level_ms = total_frames / FRAMES_PER_MS;

        if total_frames < LOW_WATER_MS * FRAMES_PER_MS
            && self.silent_tail_frames < SILENT_TAIL_FRAMES
            && self.since_last_bump_frames >= PROACTIVE_BUMP_COOLDOWN_FRAMES
        {
            self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
            self.clean_frames = 0;
            self.since_last_bump_frames = 0;
        }

        let mode = self.update_mode(level_ms);
        let urgent_expand = level_ms < LOW_WATER_MS.saturating_add(10);
        let urgent_compress = level_ms > self.target_ms.saturating_add(URGENT_COMPRESS_ABOVE_MS);

        if self.pending_splice.is_empty() && self.splice_cooldown == 0 {
            match mode {
                RegulationMode::Expand => {
                    self.try_stage_expand(queue, urgent_expand);
                }
                RegulationMode::Compress => {
                    self.try_stage_compress(queue, urgent_compress);
                }
                RegulationMode::Normal => {
                    self.transient_defers = 0;
                }
            }
        }

        let fast_path = self.pending_splice.is_empty() && self.fade_in_pos >= FADE_FRAMES;
        let mut produced = if fast_path {
            let frames = queue.pop_into_slice(out);
            for &frame in &out[..frames] {
                self.push_history_frame(frame);
                self.observe_silence_frame(frame);
            }
            if frames > 0 {
                self.tail_bridge_used = false;
            }
            self.splice_cooldown = self.splice_cooldown.saturating_sub(frames);
            frames
        } else {
            let mut written = 0usize;
            while written < max_out_frames {
                let (frame, from_source) = if let Some(f) = self.pending_splice.pop_front() {
                    (f, false)
                } else if let Some(f) = queue.pop_frame() {
                    self.tail_bridge_used = false;
                    (f, true)
                } else {
                    break;
                };
                let frame = if self.fade_in_pos < FADE_FRAMES {
                    let gain = f64::from(self.fade_in_pos) / f64::from(FADE_FRAMES);
                    self.fade_in_pos += 1;
                    [
                        (f64::from(frame[0]) * gain).round() as i16,
                        (f64::from(frame[1]) * gain).round() as i16,
                    ]
                } else {
                    frame
                };
                self.push_history_frame(frame);
                self.observe_silence_frame(frame);
                out[written] = frame;
                written += 1;
                if from_source {
                    self.splice_cooldown = self.splice_cooldown.saturating_sub(1);
                }
            }
            written
        };

        // Emergency one-shot full pitch-cycle bridge when queue hits empty
        // during active audio so brief late-packet dips stay click-free.
        if produced < max_out_frames
            && queue.frames() == 0
            && self.pending_splice.is_empty()
            && !self.tail_bridge_used
            && self.silent_tail_frames < SILENT_TAIL_FRAMES
            && self.try_stage_tail_bridge()
        {
            self.tail_bridge_used = true;
            while produced < max_out_frames {
                let Some(frame) = self.pending_splice.pop_front() else {
                    break;
                };
                self.push_history_frame(frame);
                self.observe_silence_frame(frame);
                out[produced] = frame;
                produced += 1;
            }
        }

        if produced > 0 {
            self.since_last_bump_frames =
                self.since_last_bump_frames.saturating_add(produced as u64);
            self.clean_frames = self.clean_frames.saturating_add(produced as u64);
            if self.clean_frames >= DECAY_CLEAN_FRAMES {
                self.clean_frames = 0;
                if self.target_ms > MIN_TARGET_MS {
                    self.target_ms = self
                        .target_ms
                        .saturating_sub(TARGET_STEP_DOWN_MS)
                        .max(MIN_TARGET_MS);
                }
            }
        }
        produced
    }

    fn try_stage_expand(&mut self, queue: &PcmQueue, urgent: bool) {
        if queue.frames() < OVERLAP_FRAMES {
            return;
        }
        if self.history.len() >= OVERLAP_FRAMES {
            let hist_start = self.history.len() - OVERLAP_FRAMES;
            let hist_quiet = (hist_start..self.history.len()).all(|i| {
                let f = self.history[i];
                f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
            });
            let queue_quiet = (0..OVERLAP_FRAMES).all(|i| {
                queue.peek_frame(i).is_some_and(|f| {
                    f[0].unsigned_abs() <= QUIET_SPLICE_PEAK
                        && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
                })
            });
            if hist_quiet && queue_quiet {
                self.pending_splice
                    .extend(std::iter::repeat_n([0i16, 0i16], SILENCE_SPLICE_FRAMES));
                self.transient_defers = 0;
                self.splice_cooldown = 0;
                return;
            }
        }
        if self.history.len() < MAX_LAG_FRAMES {
            return;
        }
        self.wsola_buf.clear();
        let skip = self.history.len() - MAX_LAG_FRAMES;
        self.wsola_buf
            .extend(self.history.iter().skip(skip).copied());
        queue.peek_frames_into(OVERLAP_FRAMES, &mut self.wsola_buf);
        if self.wsola_buf.len() < MAX_LAG_FRAMES + OVERLAP_FRAMES {
            return;
        }

        let template = &self.wsola_buf[MAX_LAG_FRAMES..MAX_LAG_FRAMES + OVERLAP_FRAMES];
        let (best_lag, best_ncc) = find_best_expand_lag(&self.wsola_buf, template);
        if best_ncc < TRANSIENT_NCC_FLOOR && !urgent && self.transient_defers < MAX_TRANSIENT_DEFERS
        {
            self.transient_defers += 1;
            self.splice_cooldown = FRAMES_PER_MS as usize * 8;
            return;
        }
        self.transient_defers = 0;

        let src_start = MAX_LAG_FRAMES - best_lag;
        for i in 0..OVERLAP_FRAMES {
            let w = self.hann[i];
            let a = self.wsola_buf[MAX_LAG_FRAMES + i];
            let b = self.wsola_buf[src_start + i];
            self.pending_splice.push_back(crossfade(a, b, w));
        }
        for i in OVERLAP_FRAMES..best_lag {
            self.pending_splice.push_back(self.wsola_buf[src_start + i]);
        }
        self.splice_cooldown = if urgent {
            URGENT_SPLICE_COOLDOWN_FRAMES
        } else {
            SPLICE_COOLDOWN_FRAMES
        };
    }

    fn try_stage_compress(&mut self, queue: &mut PcmQueue, urgent: bool) {
        if queue.frames() < MAX_LAG_FRAMES + OVERLAP_FRAMES {
            return;
        }
        self.wsola_buf.clear();
        queue.peek_frames_into(MAX_LAG_FRAMES + OVERLAP_FRAMES, &mut self.wsola_buf);
        if self.wsola_buf.len() < MAX_LAG_FRAMES + OVERLAP_FRAMES {
            return;
        }

        let head_quiet = self.wsola_buf[..SILENCE_SPLICE_FRAMES + OVERLAP_FRAMES]
            .iter()
            .all(|f| {
                f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
            });
        if head_quiet {
            queue.discard_frames(SILENCE_SPLICE_FRAMES);
            self.transient_defers = 0;
            self.splice_cooldown = 0;
            return;
        }

        let template = &self.wsola_buf[..OVERLAP_FRAMES];
        let (best_lag, best_ncc) = find_best_compress_lag(&self.wsola_buf, template);
        if best_ncc < TRANSIENT_NCC_FLOOR && !urgent && self.transient_defers < MAX_TRANSIENT_DEFERS
        {
            self.transient_defers += 1;
            self.splice_cooldown = FRAMES_PER_MS as usize * 8;
            return;
        }
        self.transient_defers = 0;

        for i in 0..OVERLAP_FRAMES {
            let w = self.hann[i];
            let a = self.wsola_buf[i];
            let b = self.wsola_buf[best_lag + i];
            self.pending_splice.push_back(crossfade(a, b, w));
        }
        queue.discard_frames(best_lag + OVERLAP_FRAMES);
        self.splice_cooldown = if urgent {
            URGENT_SPLICE_COOLDOWN_FRAMES
        } else {
            SPLICE_COOLDOWN_FRAMES
        };
    }

    fn try_stage_tail_bridge(&mut self) -> bool {
        if self.history.len() < HISTORY_CAPACITY_FRAMES {
            return false;
        }
        self.wsola_buf.clear();
        let skip = self.history.len() - HISTORY_CAPACITY_FRAMES;
        self.wsola_buf
            .extend(self.history.iter().skip(skip).copied());
        let tail_start = HISTORY_CAPACITY_FRAMES - OVERLAP_FRAMES;
        let template = &self.wsola_buf[tail_start..HISTORY_CAPACITY_FRAMES];
        let quiet = template.iter().all(|f| {
            f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
        });
        if quiet {
            return false;
        }
        let mut best_lag = MIN_LAG_FRAMES;
        let mut best_ncc = f64::NEG_INFINITY;
        let mut lag = MIN_LAG_FRAMES;
        while lag <= MAX_LAG_FRAMES {
            let start = tail_start - lag;
            let ncc = stereo_ncc(
                template,
                &self.wsola_buf[start..start + OVERLAP_FRAMES],
                COARSE_STEP,
            );
            if ncc > best_ncc {
                best_ncc = ncc;
                best_lag = lag;
            }
            lag += COARSE_STEP;
        }
        let lo = best_lag.saturating_sub(COARSE_STEP).max(MIN_LAG_FRAMES);
        let hi = (best_lag + COARSE_STEP).min(MAX_LAG_FRAMES);
        best_ncc = f64::NEG_INFINITY;
        for cand in lo..=hi {
            let start = tail_start - cand;
            let ncc = stereo_ncc(template, &self.wsola_buf[start..start + OVERLAP_FRAMES], 1);
            if ncc > best_ncc {
                best_ncc = ncc;
                best_lag = cand;
            }
        }
        let cont_start = HISTORY_CAPACITY_FRAMES - best_lag;
        for i in 0..best_lag {
            self.pending_splice
                .push_back(self.wsola_buf[cont_start + i]);
        }
        true
    }

    fn push_history_frame(&mut self, frame: [i16; 2]) {
        if self.history.len() == HISTORY_CAPACITY_FRAMES {
            self.history.pop_front();
        }
        self.history.push_back(frame);
    }

    fn observe_silence_frame(&mut self, frame: [i16; 2]) {
        if frame[0].unsigned_abs() <= SILENCE_PEAK_THRESHOLD
            && frame[1].unsigned_abs() <= SILENCE_PEAK_THRESHOLD
        {
            self.silent_tail_frames = self
                .silent_tail_frames
                .saturating_add(1)
                .min(SILENT_TAIL_FRAMES);
        } else {
            self.silent_tail_frames = 0;
        }
    }
}

/// Apply a short linear fade-out on the tail of a partially filled active buffer
/// before zero-padding to eliminate step clicks on an extreme underrun.
pub(super) fn apply_tail_fade_out(frames: &mut [[i16; 2]]) {
    let fade_len = frames.len().min(FADE_FRAMES as usize);
    if fade_len == 0 {
        return;
    }
    let start = frames.len() - fade_len;
    for (i, frame) in frames[start..].iter_mut().enumerate() {
        let gain = 1.0 - (i as f64 + 1.0) / fade_len as f64;
        frame[0] = (f64::from(frame[0]) * gain).round() as i16;
        frame[1] = (f64::from(frame[1]) * gain).round() as i16;
    }
}

fn crossfade(a: [i16; 2], b: [i16; 2], weight_b: f64) -> [i16; 2] {
    let wa = 1.0 - weight_b;
    [
        (f64::from(a[0]) * wa + f64::from(b[0]) * weight_b)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
        (f64::from(a[1]) * wa + f64::from(b[1]) * weight_b)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
    ]
}

fn stereo_ncc(template: &[[i16; 2]], candidate: &[[i16; 2]], stride: usize) -> f64 {
    let mut dot = 0.0f64;
    let mut et = 0.0f64;
    let mut ec = 0.0f64;
    let mut i = 0usize;
    while i < template.len() {
        let tl = f64::from(template[i][0]);
        let tr = f64::from(template[i][1]);
        let cl = f64::from(candidate[i][0]);
        let cr = f64::from(candidate[i][1]);
        dot += tl * cl + tr * cr;
        et += tl * tl + tr * tr;
        ec += cl * cl + cr * cr;
        i += stride;
    }
    let denom = (et * ec).sqrt();
    if denom <= 1e-6 { 0.0 } else { dot / denom }
}

fn find_best_expand_lag(buf: &[[i16; 2]], template: &[[i16; 2]]) -> (usize, f64) {
    let mut best_coarse = MIN_LAG_FRAMES;
    let mut best_score = f64::NEG_INFINITY;
    let mut lag = MIN_LAG_FRAMES;
    while lag <= MAX_LAG_FRAMES {
        let start = MAX_LAG_FRAMES - lag;
        let score = stereo_ncc(template, &buf[start..start + OVERLAP_FRAMES], 2);
        if score > best_score {
            best_score = score;
            best_coarse = lag;
        }
        lag += COARSE_STEP;
    }
    let lo = best_coarse.saturating_sub(COARSE_STEP).max(MIN_LAG_FRAMES);
    let hi = (best_coarse + COARSE_STEP).min(MAX_LAG_FRAMES);
    let mut best_lag = best_coarse;
    let mut exact_score = f64::NEG_INFINITY;
    for candidate_lag in lo..=hi {
        let start = MAX_LAG_FRAMES - candidate_lag;
        let score = stereo_ncc(template, &buf[start..start + OVERLAP_FRAMES], 1);
        if score > exact_score {
            exact_score = score;
            best_lag = candidate_lag;
        }
    }
    (best_lag, exact_score)
}

fn find_best_compress_lag(buf: &[[i16; 2]], template: &[[i16; 2]]) -> (usize, f64) {
    let mut best_coarse = MIN_LAG_FRAMES;
    let mut best_score = f64::NEG_INFINITY;
    let mut lag = MIN_LAG_FRAMES;
    while lag <= MAX_LAG_FRAMES {
        let score = stereo_ncc(template, &buf[lag..lag + OVERLAP_FRAMES], 2);
        if score > best_score {
            best_score = score;
            best_coarse = lag;
        }
        lag += COARSE_STEP;
    }
    let lo = best_coarse.saturating_sub(COARSE_STEP).max(MIN_LAG_FRAMES);
    let hi = (best_coarse + COARSE_STEP).min(MAX_LAG_FRAMES);
    let mut best_lag = best_coarse;
    let mut exact_score = f64::NEG_INFINITY;
    for candidate_lag in lo..=hi {
        let score = stereo_ncc(
            template,
            &buf[candidate_lag..candidate_lag + OVERLAP_FRAMES],
            1,
        );
        if score > exact_score {
            exact_score = score;
            best_lag = candidate_lag;
        }
    }
    (best_lag, exact_score)
}
