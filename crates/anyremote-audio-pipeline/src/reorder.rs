//! Bounded sequence-order reordering and `ARO2` deduplication for incoming
//! remote audio packets.

use anyremote_session::audio::{AudioPacket, AudioProfile};
use std::collections::BTreeMap;

/// Maximum out-of-order packets held for reliable QUIC unidirectional audio
/// streams (~80 ms at 10 ms/packet) where lost packets may be retransmitted.
const STREAM_MAX_REORDER_PACKETS: usize = 8;

/// Maximum out-of-order packets held for unreliable QUIC datagram Opus audio
/// (~40 ms at 10 ms/packet). Matches `ARO2` `N-3` redundant burst recovery so
/// up to 3 consecutive lost Wi-Fi packets recover bit-exactly before advancing.
const DATAGRAM_MAX_REORDER_PACKETS: usize = 4;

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
    /// Creates a reorder buffer with an explicit maximum packet hold window.
    pub fn new(max_reorder_packets: usize) -> Self {
        Self {
            max_reorder_packets: max_reorder_packets.max(1),
            next_expected: None,
            buffered: BTreeMap::new(),
            skipped_packets: 0,
        }
    }

    /// Creates a reorder buffer sized for the negotiated audio transport profile.
    pub fn for_profile(profile: AudioProfile) -> Self {
        match profile {
            AudioProfile::Opus10 => Self::new(DATAGRAM_MAX_REORDER_PACKETS),
            AudioProfile::Pcm => Self::new(STREAM_MAX_REORDER_PACKETS),
        }
    }

    /// Total number of sequence numbers skipped due to gaps exceeding the window.
    pub fn skipped_packets(&self) -> u64 {
        self.skipped_packets
    }

    /// Inserts a received packet and returns all ready packets in strict sequence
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
            // SilenceGate pause). Flush immediately rather than holding new audio
            // waiting on a dropped pre-silence packet.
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
