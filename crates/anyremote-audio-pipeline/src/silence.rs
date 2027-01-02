//! Silence suppression with hangover tail and low-level dither rejection.

use anyremote_session::audio::SAMPLE_RATE;

/// Peak sample magnitude (`i16`) treated as silence (~-78 dBFS).
///
/// Handles deterministic ±1 LSB TPDF dither injected by OS audio conversion
/// filters (such as WASAPI `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`) that would
/// otherwise defeat an exact all-zero silence check and flood QUIC with idle
/// audio packets.
pub const SILENCE_PEAK_THRESHOLD: u16 = 4;

/// 200 ms of trailing silence frames (9,600 stereo frames at 48 kHz) emitted
/// after active sound ends so receivers drain cleanly into their silent-tail
/// state without triggering an underrun.
pub const SILENCE_HANGOVER_FRAMES: u32 = SAMPLE_RATE / 5;

/// Returns `true` when every interleaved `i16` sample is within
/// [`SILENCE_PEAK_THRESHOLD`].
pub fn pcm_i16_is_silent(interleaved_s16: &[i16]) -> bool {
    interleaved_s16
        .iter()
        .all(|&sample| sample.unsigned_abs() <= SILENCE_PEAK_THRESHOLD)
}

/// Returns `true` when every little-endian `i16` sample in `pcm` is within
/// [`SILENCE_PEAK_THRESHOLD`].
pub fn pcm_le_bytes_is_silent(pcm: &[u8]) -> bool {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .all(|&chunk| i16::from_le_bytes(chunk).unsigned_abs() <= SILENCE_PEAK_THRESHOLD)
}

/// Stateful silence gate that suppresses prolonged idle silence while allowing
/// a smooth 200 ms zero-amplitude hangover tail after sound ends.
#[derive(Clone, Debug)]
pub struct SilenceGate {
    hangover_remaining: u32,
    suppressed: bool,
}

impl Default for SilenceGate {
    fn default() -> Self {
        Self {
            hangover_remaining: 0,
            suppressed: true,
        }
    }
}

impl SilenceGate {
    /// Creates a new silence gate starting in the suppressed idle state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates a chunk of `frames` stereo frames with precomputed `is_silent`.
    ///
    /// Returns:
    /// - `Some(true)` when audio resumes after suppressed silence (caller must
    ///   mark `discontinuity = true` and reset stateful codec prediction).
    /// - `Some(false)` when audio is active or inside the 200 ms hangover tail.
    /// - `None` when audio is silent beyond the hangover tail and should not
    ///   be encoded or transmitted.
    pub fn admit(&mut self, frames: u32, is_silent: bool) -> Option<bool> {
        if !is_silent {
            let resumed = self.suppressed;
            self.suppressed = false;
            self.hangover_remaining = SILENCE_HANGOVER_FRAMES;
            return Some(resumed);
        }
        if self.hangover_remaining > 0 {
            self.hangover_remaining = self.hangover_remaining.saturating_sub(frames.max(1));
            return Some(false);
        }
        self.suppressed = true;
        None
    }

    /// Evaluates interleaved 48 kHz stereo `i16` samples directly.
    pub fn admit_i16(&mut self, interleaved_s16: &[i16], hint_silent: bool) -> Option<bool> {
        let frames = (interleaved_s16.len() / 2) as u32;
        let is_silent = hint_silent || pcm_i16_is_silent(interleaved_s16);
        self.admit(frames, is_silent)
    }

    /// Resets the gate back to the suppressed idle state.
    pub fn reset(&mut self) {
        self.hangover_remaining = 0;
        self.suppressed = true;
    }

    /// Returns `true` while the gate is actively suppressing idle silence.
    pub const fn is_suppressed(&self) -> bool {
        self.suppressed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::audio::OPUS_FRAMES;

    #[test]
    fn suppresses_initial_silence_and_dither_then_admits_hangover_on_sound() {
        let mut gate = SilenceGate::new();
        assert!(gate.is_suppressed());

        // ±2 LSB dither must stay suppressed.
        let dither = vec![2i16; OPUS_FRAMES as usize * 2];
        assert_eq!(gate.admit_i16(&dither, false), None);
        assert!(gate.is_suppressed());

        // Real audio resumes with discontinuity = true.
        let tone = vec![1000i16; OPUS_FRAMES as usize * 2];
        assert_eq!(gate.admit_i16(&tone, false), Some(true));
        assert!(!gate.is_suppressed());
        assert_eq!(gate.admit_i16(&tone, false), Some(false));

        // 200 ms = 20 frames of 10 ms hangover must pass through.
        let silence = vec![0i16; OPUS_FRAMES as usize * 2];
        for i in 0..20 {
            assert_eq!(
                gate.admit_i16(&silence, true),
                Some(false),
                "hangover frame {i} must be admitted"
            );
        }
        // Frame 21 is suppressed.
        assert_eq!(gate.admit_i16(&silence, true), None);
        assert!(gate.is_suppressed());

        // Next real audio resumes with discontinuity = true again.
        assert_eq!(gate.admit_i16(&tone, false), Some(true));
    }
}
