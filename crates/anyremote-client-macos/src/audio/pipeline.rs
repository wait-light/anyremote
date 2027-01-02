//! Bounded sequence reordering, deduplication, Opus10 PLC / discontinuity
//! decoding, and generation-scoped audio stream routing for macOS playback.

use anyremote_client_core::platform::{AudioOutputBackend, PlatformError};
use anyremote_session::audio::{AudioPacket, AudioProfile, OPUS_BYTES, OPUS_FRAMES, SAMPLE_RATE};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Maximum out-of-order packets held for reliable QUIC unidirectional audio
/// streams (~80 ms at 10 ms/packet).
const STREAM_MAX_REORDER_PACKETS: usize = 8;

/// Maximum out-of-order packets held for unreliable QUIC datagram Opus audio
/// (~40 ms at 10 ms/packet). Matches `ARO2` `N-3` redundant burst recovery so
/// up to 3 consecutive lost Wi-Fi datagrams recover bit-exactly before advancing.
const DATAGRAM_MAX_REORDER_PACKETS: usize = 4;

/// Maximum consecutive lost 10 ms Opus packets concealed via libopus PLC
/// before treating the gap as a full blackout and resetting decoder state.
const MAX_PLC_PACKETS: u64 = 5;

/// 2 ms linear fade-in (96 stereo frames at 48 kHz) applied after a decoder
/// state reset to eliminate boundary clicks.
const RESET_FADE_IN_FRAMES: usize = 96;

const MAX_EARLY_AUDIO_STREAMS: usize = 4;
const MAX_EARLY_AUDIO_PACKETS: usize = 48;
const EARLY_AUDIO_TTL: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct AudioPipelineError(String);

impl std::fmt::Display for AudioPipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AudioPipelineError {}

fn invalid_audio(msg: impl Into<String>) -> PlatformError {
    PlatformError::native(AudioPipelineError(msg.into()))
}

/// Deduplicates redundant copies (such as `ARO2` `N-1`/`N-3` bursts) and
/// reorders out-of-order remote audio packets within a bounded window.
pub struct AudioReorder {
    max_reorder_packets: usize,
    next_expected: Option<u64>,
    buffered: BTreeMap<u64, AudioPacket>,
    skipped_packets: u64,
}

impl Default for AudioReorder {
    fn default() -> Self {
        Self::new(STREAM_MAX_REORDER_PACKETS)
    }
}

impl AudioReorder {
    pub fn new(max_reorder_packets: usize) -> Self {
        Self {
            max_reorder_packets: max_reorder_packets.max(1),
            next_expected: None,
            buffered: BTreeMap::new(),
            skipped_packets: 0,
        }
    }

    pub fn for_profile(profile: AudioProfile) -> Self {
        match profile {
            AudioProfile::Opus10 => Self::new(DATAGRAM_MAX_REORDER_PACKETS),
            AudioProfile::Pcm => Self::new(STREAM_MAX_REORDER_PACKETS),
        }
    }

    pub fn skipped_packets(&self) -> u64 {
        self.skipped_packets
    }

    /// Insert a received packet and return all ready packets in strict sequence
    /// order. Duplicate and already-played sequences (`seq < next_expected`)
    /// are discarded immediately.
    pub fn push(&mut self, packet: AudioPacket) -> Vec<AudioPacket> {
        let seq = packet.header().sequence;
        let discontinuity = packet.header().discontinuity;
        let expected = match self.next_expected {
            Some(expected) => expected,
            None => {
                self.next_expected = seq.checked_add(1);
                return vec![packet];
            }
        };
        if seq < expected {
            return Vec::new();
        }
        let mut ready = Vec::new();
        if seq == expected {
            ready.push(packet);
            self.next_expected = seq.checked_add(1);
        } else if discontinuity {
            // A discontinuity marks a fresh stream segment (e.g. resuming after
            // Windows SilenceGate pause). Flush immediately rather than holding
            // new audio waiting on a dropped pre-silence packet.
            let stale_keys: Vec<u64> = self
                .buffered
                .range(..seq)
                .map(|(&buffered_seq, _)| buffered_seq)
                .collect();
            for buffered_seq in stale_keys {
                if let Some(next) = self.next_expected {
                    self.skipped_packets = self
                        .skipped_packets
                        .saturating_add(buffered_seq.saturating_sub(next));
                }
                if let Some(pkt) = self.buffered.remove(&buffered_seq) {
                    ready.push(pkt);
                    self.next_expected = buffered_seq.checked_add(1);
                }
            }
            if let Some(next) = self.next_expected {
                self.skipped_packets = self
                    .skipped_packets
                    .saturating_add(seq.saturating_sub(next));
            }
            ready.push(packet);
            self.next_expected = seq.checked_add(1);
        } else {
            self.buffered.insert(seq, packet);
            let limit = self.max_reorder_packets;
            while self.buffered.len() > limit
                || self.buffered.keys().next_back().is_some_and(|&max_seq| {
                    self.next_expected
                        .is_some_and(|next| max_seq.saturating_sub(next) >= limit as u64)
                })
            {
                let Some((&first_seq, _)) = self.buffered.first_key_value() else {
                    break;
                };
                if let Some(next) = self.next_expected {
                    self.skipped_packets = self
                        .skipped_packets
                        .saturating_add(first_seq.saturating_sub(next));
                }
                if let Some(pkt) = self.buffered.remove(&first_seq) {
                    ready.push(pkt);
                    self.next_expected = first_seq.checked_add(1);
                }
                if self.buffered.keys().next_back().is_none_or(|&max_seq| {
                    self.next_expected
                        .is_some_and(|next| max_seq.saturating_sub(next) < limit as u64)
                }) {
                    break;
                }
            }
        }
        while let Some(next) = self.next_expected
            && let Some(pkt) = self.buffered.remove(&next)
        {
            ready.push(pkt);
            self.next_expected = next.checked_add(1);
        }
        ready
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
    pub fn new(
        attachment: u64,
        generation: u64,
        profile: AudioProfile,
    ) -> Result<Self, PlatformError> {
        if attachment == 0 || generation == 0 {
            return Err(invalid_audio("invalid audio stream identity"));
        }
        let opus = if profile == AudioProfile::Opus10 {
            Some(
                opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)
                    .map_err(|e| PlatformError::Native(Box::new(e)))?,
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

    pub fn sequence(&self) -> u64 {
        self.last_sequence
    }

    pub fn plc_frames(&self) -> u64 {
        self.plc_frames
    }

    pub fn gap_resets(&self) -> u64 {
        self.gap_resets
    }

    /// Decodes an ordered packet into interleaved 48 kHz stereo `i16` samples.
    /// Returns `Ok(None)` for stale generations or duplicate/late sequences.
    pub fn decode(&mut self, packet: AudioPacket) -> Result<Option<Vec<i16>>, PlatformError> {
        let header = packet.header();
        if (header.attachment, header.generation) != (self.attachment, self.generation)
            || header.sequence <= self.last_sequence
        {
            return Ok(None);
        }
        let sequence = header.sequence;
        let samples = match (packet, &mut self.opus) {
            (AudioPacket::Pcm(frame), None) => {
                frame.validate().map_err(|e| invalid_audio(e.to_string()))?;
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
                header
                    .validate()
                    .map_err(|e| invalid_audio(e.to_string()))?;
                let nb_frames = opus::packet::get_nb_frames(&payload)
                    .map_err(|e| PlatformError::Native(Box::new(e)))?;
                let nb_samples = decoder
                    .get_nb_samples(&payload)
                    .map_err(|e| PlatformError::Native(Box::new(e)))?;
                if header.frames != OPUS_FRAMES
                    || payload.len() != OPUS_BYTES
                    || nb_frames != 1
                    || nb_samples != OPUS_FRAMES as usize
                {
                    return Err(invalid_audio("invalid negotiated Opus10 packet"));
                }

                let mut pcm = Vec::with_capacity(OPUS_FRAMES as usize * 2);
                let mut fade_in_reset = false;
                if header.discontinuity {
                    decoder
                        .reset_state()
                        .map_err(|e| PlatformError::Native(Box::new(e)))?;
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
                            let decoded = decoder
                                .decode(&[], &mut plc, false)
                                .map_err(|e| PlatformError::Native(Box::new(e)))?;
                            if decoded != OPUS_FRAMES as usize {
                                return Err(invalid_audio("unexpected Opus PLC duration"));
                            }
                            self.plc_frames = self.plc_frames.saturating_add(1);
                            pcm.extend_from_slice(&plc);
                        }
                    } else {
                        decoder
                            .reset_state()
                            .map_err(|e| PlatformError::Native(Box::new(e)))?;
                        self.gap_resets = self.gap_resets.saturating_add(1);
                        fade_in_reset = true;
                    }
                }

                let mut decoded_frame = [0i16; OPUS_FRAMES as usize * 2];
                let frames = decoder
                    .decode(&payload, &mut decoded_frame, false)
                    .map_err(|e| PlatformError::Native(Box::new(e)))?;
                if frames != OPUS_FRAMES as usize {
                    return Err(invalid_audio("unexpected Opus decode duration"));
                }
                if header.silent {
                    decoded_frame.fill(0);
                } else if fade_in_reset {
                    apply_fade_in(&mut decoded_frame);
                }
                pcm.extend_from_slice(&decoded_frame);
                pcm
            }
            _ => {
                return Err(invalid_audio("unexpected remote audio profile"));
            }
        };
        self.last_sequence = sequence;
        Ok(Some(samples))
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

/// Sink abstraction used by [`MacAudioReceiver`] so both real CoreAudio
/// (`MacAudioOutput`) and deterministic unit-test sinks share identical logic.
pub trait AudioPlaybackSink: AudioOutputBackend {
    /// Clears buffered PCM and resets jitter/pacer state on stream transitions.
    fn reset_buffer(&mut self) {}
}

struct ActiveStream {
    generation: u64,
    reorder: AudioReorder,
    decoder: AudioStreamDecoder,
}

struct ReceiverState<S> {
    sink: Option<S>,
    muted: bool,
    streams: HashMap<u64, ActiveStream>,
    pending: HashMap<(u64, u64), VecDeque<(Instant, AudioPacket)>>,
}

/// Thread-safe audio receiver invoked directly from the QUIC media task.
/// Deduplicates `ARO2` redundant bursts, reorders packets per stream, decodes
/// Opus/PCM with PLC & click-free fades, and stages datagrams that overtake
/// `ServerEvent::AppAudioStarted`.
pub struct MacAudioReceiver<S: AudioPlaybackSink> {
    state: Mutex<ReceiverState<S>>,
}

impl<S: AudioPlaybackSink> MacAudioReceiver<S> {
    pub fn new(sink: Option<S>) -> Self {
        Self {
            state: Mutex::new(ReceiverState {
                sink,
                muted: false,
                streams: HashMap::new(),
                pending: HashMap::new(),
            }),
        }
    }

    /// Registers an authorized stream upon `ServerEvent::AppAudioStarted` and
    /// replays any early datagrams staged for `(attachment, generation)`.
    pub fn start_stream(
        &self,
        attachment: u64,
        generation: u64,
        profile: AudioProfile,
    ) -> Result<(), PlatformError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let decoder = AudioStreamDecoder::new(attachment, generation, profile)?;
        let reorder = AudioReorder::for_profile(profile);
        let replacing = state
            .streams
            .get(&attachment)
            .is_some_and(|existing| existing.generation != generation);
        if replacing && let Some(sink) = state.sink.as_mut() {
            sink.reset_buffer();
        }
        state.streams.insert(
            attachment,
            ActiveStream {
                generation,
                reorder,
                decoder,
            },
        );
        if let Some(early) = state.pending.remove(&(attachment, generation)) {
            let now = Instant::now();
            for (at, packet) in early {
                if now.saturating_duration_since(at) < EARLY_AUDIO_TTL {
                    Self::deliver_locked(&mut state, packet);
                }
            }
        }
        Ok(())
    }

    /// Retires an authorized stream upon `ServerEvent::AppAudioStopped`.
    pub fn stop_stream(&self, attachment: u64, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .pending
            .retain(|&(att, gen_id), _| att != attachment || gen_id != generation);
        if state
            .streams
            .get(&attachment)
            .is_some_and(|active| active.generation == generation)
        {
            state.streams.remove(&attachment);
            if state.streams.is_empty()
                && let Some(sink) = state.sink.as_mut()
            {
                sink.reset_buffer();
            }
        }
    }

    /// Clears all streams and pending packets (e.g. on disconnect or audio disable).
    pub fn clear_streams(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.streams.clear();
        state.pending.clear();
        if let Some(sink) = state.sink.as_mut() {
            sink.reset_buffer();
        }
    }

    /// Mutes or unmutes playback immediately.
    pub fn set_muted(&self, muted: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.muted = muted;
        if let Some(sink) = state.sink.as_mut() {
            sink.set_muted(muted);
            if muted {
                sink.reset_buffer();
            }
        }
    }

    /// Ingests one incoming `AudioPacket` (e.g. unpacked from `ARO2` or uni-stream).
    pub fn push_packet(&self, packet: AudioPacket) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::deliver_locked(&mut state, packet);
    }

    #[cfg(test)]
    pub(crate) fn with_sink<R>(&self, f: impl FnOnce(Option<&S>) -> R) -> R {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(state.sink.as_ref())
    }

    #[cfg(test)]
    pub(crate) fn stream_stats(&self, attachment: u64) -> Option<(u64, u64, u64, u64)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.streams.get(&attachment).map(|s| {
            (
                s.decoder.sequence(),
                s.decoder.plc_frames(),
                s.decoder.gap_resets(),
                s.reorder.skipped_packets(),
            )
        })
    }

    fn deliver_locked(state: &mut ReceiverState<S>, packet: AudioPacket) {
        let header = packet.header();
        let attachment = header.attachment;
        let generation = header.generation;
        if attachment == 0 || generation == 0 {
            return;
        }
        let matches_active = state
            .streams
            .get(&attachment)
            .is_some_and(|s| s.generation == generation);
        if !matches_active {
            // Discard packets from an already superseded generation of an active stream.
            if state
                .streams
                .get(&attachment)
                .is_some_and(|s| generation < s.generation)
            {
                return;
            }
            let now = Instant::now();
            state.pending.retain(|_, queue| {
                while queue
                    .front()
                    .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= EARLY_AUDIO_TTL)
                {
                    queue.pop_front();
                }
                !queue.is_empty()
            });
            let key = (attachment, generation);
            if state.pending.len() >= MAX_EARLY_AUDIO_STREAMS && !state.pending.contains_key(&key) {
                return;
            }
            let queue = state.pending.entry(key).or_default();
            while queue.len() >= MAX_EARLY_AUDIO_PACKETS {
                queue.pop_front();
            }
            queue.push_back((now, packet));
            return;
        }

        let ordered = {
            let Some(stream) = state.streams.get_mut(&attachment) else {
                return;
            };
            stream.reorder.push(packet)
        };
        if ordered.is_empty() {
            return;
        }

        for pkt in ordered {
            let decoded = {
                let Some(stream) = state.streams.get_mut(&attachment) else {
                    return;
                };
                stream.decoder.decode(pkt)
            };
            match decoded {
                Ok(Some(pcm)) => {
                    if !state.muted
                        && let Some(sink) = state.sink.as_mut()
                    {
                        let _ = sink.write_pcm(&pcm);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!(
                        "[anyremote-client-macos] audio decode error (att={attachment} gen={generation}): {err:?}"
                    );
                }
            }
        }
    }
}
