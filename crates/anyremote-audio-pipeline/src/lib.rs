//! Shared cross-platform audio pipeline primitives for AnyRemote clients and hosts.
//!
//! All components in this crate are strictly OS-independent and operate on
//! AnyRemote's canonical 48 kHz stereo signed 16-bit PCM (`i16`) and
//! `anyremote-session` `AudioPacket` wire representations (`ARA1` / `ARO1` / `ARO2`):
//!
//! - [`SilenceGate`]: suppresses idle silence (including ±1–4 LSB dither noise)
//!   after a 200 ms hangover tail and flags resumption discontinuities.
//! - [`Opus10Packetizer`]: encodes 48 kHz stereo PCM into strictly validated
//!   10 ms `Opus10` CBR packets (`LowDelay`, 192 kbps, exact 240-byte payload)
//!   or `Pcm` packets.
//! - [`AudioReorder`]: deduplicates `ARO2` redundant bursts (`N-1`, `N-3`) and
//!   reorders out-of-order packets within a bounded profile window.
//! - [`AudioStreamDecoder`]: decodes ordered `Opus10` / `Pcm` streams with
//!   Opus PLC (up to 5 lost packets), discontinuity/blackout state resets, and
//!   2 ms click-free linear fade-in ramps.
//! - [`PcmQueue`] & [`AdaptivePacer`]: bounded stereo-aligned jitter queue and
//!   pitch-preserving WSOLA time-scale pacer with zero-click underrun recovery.

mod codec;
mod pacer;
mod reorder;
mod silence;

pub use codec::{AudioStreamDecoder, Opus10Packetizer};
pub use pacer::{
    AdaptivePacer, CAPACITY_FRAMES, FADE_FRAMES, FRAME_BYTES, FRAMES_PER_MS, MAX_TARGET_MS,
    MIN_TARGET_MS, PcmQueue, apply_tail_fade_out,
};
pub use reorder::AudioReorder;
pub use silence::{
    SILENCE_HANGOVER_FRAMES, SILENCE_PEAK_THRESHOLD, SilenceGate, pcm_i16_is_silent,
    pcm_le_bytes_is_silent,
};
