use super::{MacDecodedFrame, MacEmbeddedEvent};
use crate::{
    audio::{MacAudioOutput, MacOpusDecoder},
    graphics::MacGraphicsPipeline,
};
use anyremote_client_core::{
    frame_queue::FrameQueue,
    platform::{AudioOutputBackend, GraphicsPipeline, VideoDecoder},
};
use anyremote_session::{
    audio::AudioPacket,
    media::{VideoCodec, VideoFrame, VideoHeader},
};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_DECODER_STREAMS: usize = 16;

pub(super) enum VideoIngress {
    Frame {
        frame: Box<VideoFrame>,
        ack: Option<oneshot::Sender<u64>>,
    },
    RetireAttachment(u64),
    ResetAll,
}

pub(super) enum DecodeSignal {
    Frame(VideoHeader),
    RequestKeyframe {
        attachment: u64,
        downgrade_hevc: bool,
    },
}

struct AttachmentDecoder {
    codec: VideoCodec,
    decoder: crate::graphics::MacVideoDecoder,
    queue: FrameQueue,
    pending_acks: HashMap<(u64, u64), oneshot::Sender<u64>>,
    consecutive_hevc_idr_errors: u32,
    last_used: Instant,
}

impl AttachmentDecoder {
    fn complete_ack(&mut self, gen_id: u64, seq: u64, mapping_id: u64) {
        if let Some(ack) = self.pending_acks.remove(&(gen_id, seq)) {
            let _ = ack.send(mapping_id);
        }
    }

    fn complete_all_acks(&mut self) {
        for (_, ack) in self.pending_acks.drain() {
            let _ = ack.send(0);
        }
    }

    fn prune_dropped_acks(&mut self) {
        let evicted: Vec<(u64, u64)> = self
            .pending_acks
            .keys()
            .copied()
            .filter(|&(g, s)| !self.queue.contains(g, s))
            .collect();
        for key in evicted {
            if let Some(ack) = self.pending_acks.remove(&key) {
                let _ = ack.send(0);
            }
        }
    }

    fn complete_superseded_acks(&mut self, active_gen: u64, active_seq: u64) {
        let stale: Vec<(u64, u64)> = self
            .pending_acks
            .keys()
            .copied()
            .filter(|&(g, s)| g < active_gen || (g == active_gen && s < active_seq))
            .collect();
        for key in stale {
            if let Some(ack) = self.pending_acks.remove(&key) {
                let _ = ack.send(0);
            }
        }
    }
}

pub(super) fn spawn_decode_worker(
    mut rx: mpsc::Receiver<VideoIngress>,
    signal_tx: mpsc::Sender<DecodeSignal>,
    on_event: Arc<dyn Fn(MacEmbeddedEvent) + Send + Sync>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("anyremote-macos-vt-decode".into())
        .spawn(move || {
            let pipeline = MacGraphicsPipeline;
            let ctx = crate::MacGraphicsContext::shared();
            let mut decoders: HashMap<u64, AttachmentDecoder> = HashMap::new();
            let mut last_kf_req: HashMap<u64, Instant> = HashMap::new();

            let mut maybe_request_keyframe = |attachment: u64, downgrade_hevc: bool| {
                let now = Instant::now();
                let should_send = downgrade_hevc
                    || last_kf_req
                        .get(&attachment)
                        .is_none_or(|ts| now.duration_since(*ts) >= KEYFRAME_REQUEST_COOLDOWN);
                if should_send {
                    last_kf_req.insert(attachment, now);
                    if last_kf_req.len() > MAX_DECODER_STREAMS * 2 {
                        last_kf_req
                            .retain(|_, ts| now.duration_since(*ts) < Duration::from_secs(10));
                    }
                    let _ = signal_tx.try_send(DecodeSignal::RequestKeyframe {
                        attachment,
                        downgrade_hevc,
                    });
                }
            };

            let mut ready_attachments: VecDeque<u64> = VecDeque::new();

            let ingest_item =
                |item: VideoIngress,
                 decoders: &mut HashMap<u64, AttachmentDecoder>,
                 ready_attachments: &mut VecDeque<u64>,
                 maybe_req_kf: &mut dyn FnMut(u64, bool)| {
                    match item {
                        VideoIngress::RetireAttachment(att) => {
                            decoders.remove(&att);
                        }
                        VideoIngress::ResetAll => {
                            decoders.clear();
                            ready_attachments.clear();
                        }
                        VideoIngress::Frame { frame, ack } => {
                            let att = frame.header.attachment;
                            let gen_id = frame.header.generation;
                            let seq = frame.header.sequence;
                            let mapping_id = frame.header.mapping_id;
                            let codec = frame.header.codec;
                            let now = Instant::now();

                            if !decoders.contains_key(&att) {
                                if decoders.len() >= MAX_DECODER_STREAMS
                                    && let Some((&oldest_att, _)) =
                                        decoders.iter().min_by_key(|(_, state)| state.last_used)
                                {
                                    decoders.remove(&oldest_att);
                                }
                                let Ok(decoder) = pipeline.create_decoder(&ctx, codec) else {
                                    if let Some(ack) = ack {
                                        let _ = ack.send(mapping_id);
                                    }
                                    return;
                                };
                                decoders.insert(
                                    att,
                                    AttachmentDecoder {
                                        codec,
                                        decoder,
                                        queue: FrameQueue::new(),
                                        pending_acks: HashMap::new(),
                                        consecutive_hevc_idr_errors: 0,
                                        last_used: now,
                                    },
                                );
                            }

                            let Some(state) = decoders.get_mut(&att) else {
                                if let Some(ack) = ack {
                                    let _ = ack.send(mapping_id);
                                }
                                return;
                            };
                            state.last_used = now;
                            if codec != state.codec {
                                if let Ok(next_dec) = pipeline.create_decoder(&ctx, codec) {
                                    state.decoder = next_dec;
                                    state.codec = codec;
                                    state.queue.clear();
                                    state.complete_all_acks();
                                    state.consecutive_hevc_idr_errors = 0;
                                } else {
                                    if let Some(ack) = ack {
                                        let _ = ack.send(mapping_id);
                                    }
                                    return;
                                }
                            }

                            state.queue.push(*frame);
                            // Maintain strict invariant: `pending_acks` holds an entry
                            // iff its frame is currently retained in `state.queue`.
                            if let Some(ack) = ack {
                                if state.queue.contains(gen_id, seq) {
                                    if let Some(prev) =
                                        state.pending_acks.insert((gen_id, seq), ack)
                                    {
                                        let _ = prev.send(0);
                                    }
                                } else {
                                    let _ = ack.send(mapping_id);
                                }
                            }
                            state.prune_dropped_acks();
                            if state.queue.has_pending_notice() {
                                maybe_req_kf(att, false);
                            }
                            if !ready_attachments.contains(&att) {
                                ready_attachments.push_back(att);
                            }
                        }
                    }
                };

            while let Some(first) = rx.blocking_recv() {
                ingest_item(
                    first,
                    &mut decoders,
                    &mut ready_attachments,
                    &mut maybe_request_keyframe,
                );
                // Coalesce any already-buffered frames so `FrameQueue` can
                // preempt stale delta chains with a newer IDR immediately.
                while let Ok(more) = rx.try_recv() {
                    ingest_item(
                        more,
                        &mut decoders,
                        &mut ready_attachments,
                        &mut maybe_request_keyframe,
                    );
                }

                while let Some(att) = ready_attachments.pop_front() {
                    let Some(state) = decoders.get_mut(&att) else {
                        continue;
                    };
                    // Drain all queued frames for this attachment. When >= 3
                    // frames back up, decode intermediate delta frames to keep
                    // reference state intact but only present the newest frame.
                    let mut batch = Vec::new();
                    while let Some(queued) = state.queue.pop_next() {
                        batch.push(queued);
                    }
                    if batch.len() == 2 && !batch[1].frame.header.keyframe {
                        // Normal 2-frame wireless burst: decode/present 1st now
                        // and keep 2nd queued for smooth 60 FPS pacing.
                        let second = batch.pop().expect("two queued frames");
                        state.queue.push_front_unchecked(second);
                        ready_attachments.push_back(att);
                    }
                    if batch.is_empty() {
                        continue;
                    }

                    let batch_len = batch.len();
                    for (idx, queued) in batch.into_iter().enumerate() {
                        let is_last = idx + 1 == batch_len;
                        let frame = queued.frame;
                        let gen_id = frame.header.generation;
                        let seq = frame.header.sequence;
                        let mapping_id = frame.header.mapping_id;

                        if queued.reset_decoder {
                            state.decoder.reset();
                        }
                        state.complete_superseded_acks(gen_id, seq);

                        let deadline = Instant::now() + Duration::from_secs(2);
                        let alpha = if is_last {
                            frame.alpha.as_deref()
                        } else {
                            None
                        };
                        let decode_res =
                            state
                                .decoder
                                .decode(&frame.header, &frame.h264, alpha, deadline);
                        state.complete_ack(gen_id, seq, mapping_id);

                        match decode_res {
                            Ok(Some(decoded)) => {
                                if decoded.pixel_buffer.is_some() {
                                    state.consecutive_hevc_idr_errors = 0;
                                    if is_last {
                                        let _ = signal_tx
                                            .try_send(DecodeSignal::Frame(frame.header.clone()));
                                        on_event(MacEmbeddedEvent::DecodedFrame(Box::new(
                                            MacDecodedFrame {
                                                header: frame.header,
                                                frame: decoded,
                                            },
                                        )));
                                    }
                                } else {
                                    state.decoder.reset();
                                    state.queue.recover();
                                    state.complete_all_acks();
                                    maybe_request_keyframe(att, false);
                                    break;
                                }
                            }
                            Ok(None) => {
                                if !frame.header.keyframe {
                                    state.queue.recover();
                                    state.complete_all_acks();
                                    maybe_request_keyframe(att, false);
                                    break;
                                }
                            }
                            Err(err) => {
                                eprintln!(
                                    "[anyremote-client-macos] VideoToolbox decode error: {err:?}"
                                );
                                state.decoder.reset();
                                state.queue.recover();
                                state.complete_all_acks();
                                // Only trigger permanent HEVC -> H.264 downgrade when consecutive
                                // HEVC keyframes themselves fail, not on transient delta loss.
                                let downgrade_hevc = if frame.header.codec == VideoCodec::Hevc
                                    && frame.header.keyframe
                                {
                                    state.consecutive_hevc_idr_errors =
                                        state.consecutive_hevc_idr_errors.saturating_add(1);
                                    state.consecutive_hevc_idr_errors >= 2
                                } else {
                                    false
                                };
                                maybe_request_keyframe(att, downgrade_hevc);
                                break;
                            }
                        }
                    }
                }
            }
        })
        .expect("spawn VideoToolbox decode worker")
}

pub fn play_audio_packet(
    audio: &mut MacAudioOutput,
    opus_dec: Option<&mut MacOpusDecoder>,
    packet: &AudioPacket,
) {
    match packet {
        AudioPacket::Pcm(frame) => {
            let mut samples = Vec::with_capacity(frame.pcm.len() / 2);
            if frame.header.silent {
                samples.resize(frame.pcm.len() / 2, 0);
            } else {
                for chunk in frame.pcm.chunks_exact(2) {
                    samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                }
            }
            let _ = audio.write_pcm(&samples);
        }
        AudioPacket::Opus { header, payload } => {
            if let Some(dec) = opus_dec {
                if header.discontinuity {
                    let _ = dec.reset_state();
                }
                if let Ok(pcm) = dec.decode_packet(payload) {
                    if header.silent {
                        let silence = vec![0i16; pcm.len()];
                        let _ = audio.write_pcm(&silence);
                    } else {
                        let _ = audio.write_pcm(pcm);
                    }
                }
            }
        }
    }
}
