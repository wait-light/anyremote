//! Strict 10 ms Opus10 CBR (`LowDelay`, 192 kbps, 240-byte payload) packetizer
//! and in-order PLC / fade-in decoder shared across platforms.

use crate::silence::{SilenceGate, pcm_i16_is_silent};
use anyhow::{Context, Result, ensure};
use anyremote_session::audio::{
    AudioPacket, AudioProfile, OPUS_BYTES, OPUS_FRAMES, PcmFrame, PcmHeader, SAMPLE_RATE,
};
use std::collections::VecDeque;

/// Maximum consecutive lost 10 ms Opus packets concealed via libopus PLC
/// before treating the gap as a full blackout and resetting decoder state.
const MAX_PLC_PACKETS: u64 = 5;

/// 2 ms linear fade-in (96 stereo frames at 48 kHz) applied after a decoder
/// state reset to eliminate boundary clicks.
const RESET_FADE_IN_FRAMES: usize = 96;

/// Packetizer + 10 ms Opus10 CBR / PCM16 encoder turning arbitrary 48 kHz stereo
/// PCM16 capture chunks into validated `anyremote-session::audio::AudioPacket`s.
///
/// Guarantees strict `anyremote-session` `Opus10` wire compliance:
/// `opus::Application::LowDelay`, 48 kHz stereo, 192 kbps CBR (`vbr = false`),
/// exact `OPUS_BYTES` (240-byte) payloads.
pub struct Opus10Packetizer {
    attachment: u64,
    generation: u64,
    profile: AudioProfile,
    sequence: u64,
    device_position: u64,
    pending: VecDeque<i16>,
    opus: Option<opus::Encoder>,
    silence_gate: Option<SilenceGate>,
}

impl Opus10Packetizer {
    /// Creates a new packetizer with [`SilenceGate`] enabled by default.
    pub fn new(attachment: u64, generation: u64, profile: AudioProfile) -> Result<Self> {
        ensure!(
            attachment != 0 && generation != 0,
            "invalid audio stream identity"
        );
        let opus = match profile {
            AudioProfile::Opus10 => {
                let mut enc = opus::Encoder::new(
                    SAMPLE_RATE,
                    opus::Channels::Stereo,
                    opus::Application::LowDelay,
                )
                .context("opus LowDelay encoder init")?;
                enc.set_bitrate(opus::Bitrate::Bits(192_000))
                    .context("opus set_bitrate 192000")?;
                enc.set_vbr(false).context("opus set_vbr(false) CBR")?;
                Some(enc)
            }
            AudioProfile::Pcm => None,
        };
        Ok(Self {
            attachment,
            generation,
            profile,
            sequence: 0,
            device_position: 0,
            pending: VecDeque::with_capacity(OPUS_FRAMES as usize * 4),
            opus,
            silence_gate: Some(SilenceGate::new()),
        })
    }

    /// Enables or disables silence suppression (enabled by default).
    pub fn with_silence_gate(mut self, enabled: bool) -> Self {
        self.silence_gate = enabled.then(SilenceGate::new);
        self
    }

    /// Returns the attachment ID this packetizer is bound to.
    pub const fn attachment(&self) -> u64 {
        self.attachment
    }

    /// Returns the generation ID this packetizer is bound to.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the last emitted sequence number (0 if none emitted yet).
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Drops buffered partial samples and resets encoder/silence-gate state.
    pub fn reset(&mut self) -> Result<()> {
        self.pending.clear();
        if let Some(enc) = self.opus.as_mut() {
            enc.reset_state().context("opus encoder reset_state")?;
        }
        if let Some(gate) = self.silence_gate.as_mut() {
            gate.reset();
        }
        Ok(())
    }

    /// Pushes interleaved 48 kHz stereo PCM16 samples and emits zero or more
    /// validated 10 ms (480-frame) `AudioPacket`s.
    pub fn push_pcm_48k_stereo(
        &mut self,
        interleaved_s16: &[i16],
        qpc_100ns: u64,
        hint_silent: bool,
    ) -> Result<Vec<AudioPacket>> {
        // Enforce strict stereo pair alignment so an odd trailing sample can
        // never shift L/R channels across calls.
        let aligned_len = interleaved_s16.len() & !1;
        if aligned_len == 0 {
            return Ok(Vec::new());
        }
        if hint_silent {
            self.pending.extend(std::iter::repeat_n(0i16, aligned_len));
        } else {
            self.pending
                .extend(interleaved_s16[..aligned_len].iter().copied());
        }

        let chunk_samples = OPUS_FRAMES as usize * 2;
        let mut out = Vec::new();
        let mut frame_buf = [0i16; OPUS_FRAMES as usize * 2];

        while self.pending.len() >= chunk_samples {
            for dst in &mut frame_buf {
                *dst = self.pending.pop_front().unwrap_or(0);
            }
            let frame_silent = hint_silent || pcm_i16_is_silent(&frame_buf);
            let resumed = if let Some(gate) = self.silence_gate.as_mut() {
                match gate.admit(OPUS_FRAMES, frame_silent) {
                    Some(resumed) => resumed,
                    None => {
                        // Still advance device_position during suppressed silence so
                        // timestamps stay monotonic if the receiver observes them.
                        self.device_position =
                            self.device_position.saturating_add(u64::from(OPUS_FRAMES));
                        continue;
                    }
                }
            } else {
                self.sequence == 0
            };

            if frame_silent {
                // Zero out sub-threshold dither so `PcmFrame::validate()` passes
                // and Opus encodes clean digital silence during the hangover tail.
                frame_buf.fill(0);
            }

            if resumed
                && self.sequence > 0
                && let Some(enc) = self.opus.as_mut()
            {
                enc.reset_state().context("opus encoder resume reset")?;
            }

            self.sequence = self
                .sequence
                .checked_add(1)
                .context("audio sequence exhausted")?;
            let header = PcmHeader {
                attachment: self.attachment,
                generation: self.generation,
                sequence: self.sequence,
                frames: OPUS_FRAMES,
                device_position: self.device_position,
                qpc_100ns,
                timestamp_valid: qpc_100ns > 0,
                discontinuity: self.sequence == 1 || resumed,
                silent: frame_silent,
            };
            self.device_position = self.device_position.saturating_add(u64::from(OPUS_FRAMES));

            match self.profile {
                AudioProfile::Opus10 => {
                    let enc = self.opus.as_mut().context("missing opus encoder")?;
                    let payload = enc
                        .encode_vec(&frame_buf, OPUS_BYTES)
                        .context("opus CBR encode")?;
                    ensure!(
                        payload.len() == OPUS_BYTES,
                        "unexpected Opus CBR payload length: {} (expected {})",
                        payload.len(),
                        OPUS_BYTES
                    );
                    out.push(AudioPacket::Opus { header, payload });
                }
                AudioProfile::Pcm => {
                    let mut pcm_bytes = Vec::with_capacity(chunk_samples * 2);
                    for s in frame_buf {
                        pcm_bytes.extend_from_slice(&s.to_le_bytes());
                    }
                    let frame = PcmFrame {
                        header,
                        pcm: pcm_bytes,
                    };
                    frame.validate()?;
                    out.push(AudioPacket::Pcm(frame));
                }
            }
        }
        Ok(out)
    }
}

/// In-order stereo S16LE decoder bound to one `(attachment, generation, profile)`.
/// Handles stale-packet rejection, Opus PLC for 1–5 lost packets, state resets
/// with 2 ms click-free fade-in on discontinuity/blackout, and explicit silence.
pub struct AudioStreamDecoder {
    attachment: u64,
    generation: u64,
    last_sequence: u64,
    plc_frames: u64,
    gap_resets: u64,
    opus: Option<opus::Decoder>,
}

impl AudioStreamDecoder {
    /// Creates a decoder scoped to `(attachment, generation, profile)`.
    pub fn new(attachment: u64, generation: u64, profile: AudioProfile) -> Result<Self> {
        ensure!(
            attachment != 0 && generation != 0,
            "invalid audio stream identity"
        );
        let opus = if profile == AudioProfile::Opus10 {
            Some(
                opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)
                    .context("opus decoder init")?,
            )
        } else {
            None
        };
        Ok(Self {
            attachment,
            generation,
            last_sequence: 0,
            plc_frames: 0,
            gap_resets: 0,
            opus,
        })
    }

    /// Attachment ID this decoder is bound to.
    pub const fn attachment(&self) -> u64 {
        self.attachment
    }

    /// Generation ID this decoder is bound to.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Last successfully decoded sequence number (0 before any packet).
    pub const fn sequence(&self) -> u64 {
        self.last_sequence
    }

    /// Total 10 ms frames synthesized via Opus PLC for lost packets.
    pub const fn plc_frames(&self) -> u64 {
        self.plc_frames
    }

    /// Total decoder state resets caused by gaps exceeding the PLC window.
    pub const fn gap_resets(&self) -> u64 {
        self.gap_resets
    }

    /// Decodes an ordered packet into interleaved 48 kHz stereo `i16` samples.
    /// Returns `Ok(None)` for stale generations or duplicate/late sequences.
    pub fn decode(&mut self, packet: AudioPacket) -> Result<Option<Vec<i16>>> {
        let header = packet.header();
        if (header.attachment, header.generation) != (self.attachment, self.generation)
            || header.sequence <= self.last_sequence
        {
            return Ok(None);
        }
        let sequence = header.sequence;
        let samples = match (packet, &mut self.opus) {
            (AudioPacket::Pcm(frame), None) => {
                frame.validate()?;
                let mut pcm = Vec::with_capacity(frame.pcm.len() / 2);
                if frame.header.silent {
                    pcm.resize(frame.pcm.len() / 2, 0);
                } else {
                    for chunk in frame.pcm.chunks_exact(2) {
                        pcm.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                    }
                    if frame.header.discontinuity && self.last_sequence > 0 {
                        apply_fade_in(&mut pcm);
                    }
                }
                pcm
            }
            (AudioPacket::Opus { header, payload }, Some(decoder)) => {
                header.validate()?;
                let nb_frames = opus::packet::get_nb_frames(&payload)?;
                let nb_samples = decoder.get_nb_samples(&payload)?;
                ensure!(
                    header.frames == OPUS_FRAMES
                        && payload.len() == OPUS_BYTES
                        && nb_frames == 1
                        && nb_samples == OPUS_FRAMES as usize,
                    "invalid negotiated Opus10 packet"
                );

                let mut pcm = Vec::with_capacity(OPUS_FRAMES as usize * 2);
                let mut fade_in_reset = false;
                if header.discontinuity {
                    decoder.reset_state()?;
                    fade_in_reset = self.last_sequence > 0;
                } else if self.last_sequence > 0
                    && self.last_sequence.checked_add(1) != Some(sequence)
                {
                    let gap = sequence
                        .saturating_sub(self.last_sequence)
                        .saturating_sub(1);
                    if (1..=MAX_PLC_PACKETS).contains(&gap) {
                        let mut plc = [0i16; OPUS_FRAMES as usize * 2];
                        for _ in 0..gap {
                            let decoded = decoder.decode(&[], &mut plc, false)?;
                            ensure!(
                                decoded == OPUS_FRAMES as usize,
                                "unexpected Opus PLC duration"
                            );
                            self.plc_frames = self.plc_frames.saturating_add(1);
                            pcm.extend_from_slice(&plc);
                        }
                    } else {
                        decoder.reset_state()?;
                        self.gap_resets = self.gap_resets.saturating_add(1);
                        fade_in_reset = true;
                    }
                }

                let mut decoded_frame = [0i16; OPUS_FRAMES as usize * 2];
                let frames = decoder.decode(&payload, &mut decoded_frame, false)?;
                ensure!(
                    frames == OPUS_FRAMES as usize,
                    "unexpected Opus decode duration"
                );
                if header.silent {
                    decoded_frame.fill(0);
                } else if fade_in_reset {
                    apply_fade_in(&mut decoded_frame);
                }
                pcm.extend_from_slice(&decoded_frame);
                pcm
            }
            _ => anyhow::bail!("unexpected remote audio profile"),
        };
        self.last_sequence = sequence;
        Ok(Some(samples))
    }

    /// Convenience wrapper returning little-endian PCM16 bytes.
    pub fn decode_le_bytes(&mut self, packet: AudioPacket) -> Result<Option<Vec<u8>>> {
        let Some(samples) = self.decode(packet)? else {
            return Ok(None);
        };
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        Ok(Some(bytes))
    }
}

fn apply_fade_in(interleaved_s16: &mut [i16]) {
    let total_frames = interleaved_s16.len() / 2;
    let ramp = RESET_FADE_IN_FRAMES.min(total_frames);
    for frame in 0..ramp {
        let gain = frame as f64 / RESET_FADE_IN_FRAMES as f64;
        let idx = frame * 2;
        interleaved_s16[idx] = (f64::from(interleaved_s16[idx]) * gain).round() as i16;
        interleaved_s16[idx + 1] = (f64::from(interleaved_s16[idx + 1]) * gain).round() as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioReorder;
    use anyremote_session::audio::SESSION_AUDIO_ATTACHMENT;

    fn sine_frame(start_frame: u64, frames: usize) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let f = start_frame + i as u64;
            let s = (10_000.0 * (f as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin()) as i16;
            pcm.push(s);
            pcm.push(s);
        }
        pcm
    }

    #[test]
    fn opus10_packetizer_enforces_strict_240_byte_cbr_and_roundtrips_cleanly() {
        let mut enc =
            Opus10Packetizer::new(SESSION_AUDIO_ATTACHMENT, 1, AudioProfile::Opus10).unwrap();
        let mut reorder = AudioReorder::for_profile(AudioProfile::Opus10);
        let mut dec =
            AudioStreamDecoder::new(SESSION_AUDIO_ATTACHMENT, 1, AudioProfile::Opus10).unwrap();

        // Feed irregular chunk sizes to verify accumulation and stereo alignment.
        let total_frames = 480 * 15;
        let pcm = sine_frame(0, total_frames);
        let mut packets = Vec::new();
        let mut offset = 0usize;
        for chunk_frames in [100, 380, 500, 120, 820, 480, 4800] {
            let end = (offset + chunk_frames).min(total_frames);
            if end <= offset {
                break;
            }
            let emitted = enc
                .push_pcm_48k_stereo(&pcm[offset * 2..end * 2], (offset as u64 + 1) * 100, false)
                .unwrap();
            packets.extend(emitted);
            offset = end;
        }
        assert_eq!(packets.len(), 15);
        let mut decoded = Vec::new();
        for pkt in packets {
            let AudioPacket::Opus {
                ref header,
                ref payload,
            } = pkt
            else {
                panic!("expected Opus packet");
            };
            header.validate().unwrap();
            assert_eq!(payload.len(), OPUS_BYTES, "Opus10 must be strict 240B CBR");
            for ordered in reorder.push(pkt) {
                decoded.extend(dec.decode(ordered).unwrap().unwrap());
            }
        }
        assert_eq!(dec.sequence(), 15);
        assert_eq!(decoded.len(), total_frames * 2);

        // Verify high SNR accounting for LowDelay 120-frame lookahead.
        let (mut sig, mut err) = (0.0f64, 0.0f64);
        for f in 480..(total_frames - 240) {
            let ideal = f64::from(pcm[f * 2]);
            let actual = f64::from(decoded[(f + 120) * 2]);
            sig += ideal * ideal;
            err += (actual - ideal).powi(2);
        }
        let snr = 10.0 * (sig / err.max(1e-9)).log10();
        assert!(snr > 20.0, "expected >20 dB SNR, got {snr:.2} dB");
    }

    #[test]
    fn silence_gate_suppresses_idle_and_marks_discontinuity_on_resume() {
        let mut enc =
            Opus10Packetizer::new(SESSION_AUDIO_ATTACHMENT, 2, AudioProfile::Opus10).unwrap();
        let dither = vec![1i16; OPUS_FRAMES as usize * 2];
        assert!(
            enc.push_pcm_48k_stereo(&dither, 1, false)
                .unwrap()
                .is_empty()
        );

        let tone = sine_frame(0, OPUS_FRAMES as usize);
        let p1 = enc.push_pcm_48k_stereo(&tone, 2, false).unwrap();
        assert_eq!(p1.len(), 1);
        assert!(p1[0].header().discontinuity);
        assert_eq!(p1[0].header().sequence, 1);

        // 20 frames of hangover silence pass through, 21st is suppressed.
        let silence = vec![0i16; OPUS_FRAMES as usize * 2];
        for _ in 0..20 {
            let p = enc.push_pcm_48k_stereo(&silence, 3, true).unwrap();
            assert_eq!(p.len(), 1);
            assert!(p[0].header().silent);
        }
        assert!(
            enc.push_pcm_48k_stereo(&silence, 4, true)
                .unwrap()
                .is_empty()
        );

        // Resuming audio keeps sequence contiguous (22) and flags discontinuity.
        let resumed = enc.push_pcm_48k_stereo(&tone, 5, false).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].header().sequence, 22);
        assert!(resumed[0].header().discontinuity);
    }
}
