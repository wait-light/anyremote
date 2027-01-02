//! Generation-scoped audio stream router for macOS playback, built on the
//! shared cross-platform `anyremote-audio-pipeline` crate (`AudioReorder`,
//! `AudioStreamDecoder` with Opus PLC & click-free fades).

pub use anyremote_audio_pipeline::{AudioReorder, AudioStreamDecoder};

use anyremote_client_core::platform::{AudioOutputBackend, PlatformError};
use anyremote_session::audio::{AudioPacket, AudioProfile};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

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

fn map_pipeline_err(err: anyhow::Error) -> PlatformError {
    PlatformError::native(AudioPipelineError(format!("{err:#}")))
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
        let decoder =
            AudioStreamDecoder::new(attachment, generation, profile).map_err(map_pipeline_err)?;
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
                        "[anyremote-client-macos] audio decode error (att={attachment} gen={generation}): {err:#}"
                    );
                }
            }
        }
    }
}
