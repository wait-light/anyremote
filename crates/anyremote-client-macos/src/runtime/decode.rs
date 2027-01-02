use super::{MacDecodedFrame, MacEmbeddedEvent};
use crate::{
    audio::{MacAudioOutput, MacOpusDecoder},
    graphics::MacGraphicsPipeline,
};
use anyremote_client_core::platform::{AudioOutputBackend, GraphicsPipeline, VideoDecoder};
use anyremote_session::{
    audio::AudioPacket,
    media::{VideoCodec, VideoFrame, VideoHeader},
};
use std::{
    collections::HashMap,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_DECODER_STREAMS: usize = 16;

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
    last_stream: Option<(u64, u64)>,
    consecutive_hevc_errors: u32,
    last_used: Instant,
}

pub(super) fn spawn_decode_worker(
    mut rx: mpsc::Receiver<VideoFrame>,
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

            while let Some(frame) = rx.blocking_recv() {
                let att = frame.header.attachment;
                let gen_id = frame.header.generation;
                let seq = frame.header.sequence;
                let now = Instant::now();

                if !decoders.contains_key(&att) {
                    if decoders.len() >= MAX_DECODER_STREAMS
                        && let Some((&oldest_att, _)) =
                            decoders.iter().min_by_key(|(_, state)| state.last_used)
                    {
                        decoders.remove(&oldest_att);
                    }
                    let Ok(decoder) = pipeline.create_decoder(&ctx, frame.header.codec) else {
                        continue;
                    };
                    decoders.insert(
                        att,
                        AttachmentDecoder {
                            codec: frame.header.codec,
                            decoder,
                            last_stream: None,
                            consecutive_hevc_errors: 0,
                            last_used: now,
                        },
                    );
                }

                let Some(state) = decoders.get_mut(&att) else {
                    continue;
                };
                state.last_used = now;
                if frame.header.codec != state.codec {
                    if let Ok(next_dec) = pipeline.create_decoder(&ctx, frame.header.codec) {
                        state.decoder = next_dec;
                        state.codec = frame.header.codec;
                        state.last_stream = None;
                        state.consecutive_hevc_errors = 0;
                    } else {
                        continue;
                    }
                }

                // Detect dropped/missing delta frames within the same generation so we
                // never feed broken P-frames into VideoToolbox without requesting an IDR.
                if let Some((last_gen, last_seq)) = state.last_stream {
                    if last_gen != gen_id {
                        if !frame.header.keyframe {
                            state.decoder.reset();
                            state.last_stream = None;
                            maybe_request_keyframe(att, false);
                            continue;
                        }
                    } else if !frame.header.keyframe && seq != last_seq.saturating_add(1) {
                        state.decoder.reset();
                        state.last_stream = None;
                        maybe_request_keyframe(att, false);
                        continue;
                    }
                }

                let deadline = Instant::now() + Duration::from_secs(2);
                let alpha = frame.alpha.as_deref();
                match state
                    .decoder
                    .decode(&frame.header, &frame.h264, alpha, deadline)
                {
                    Ok(Some(decoded)) => {
                        if decoded.pixel_buffer.is_some() {
                            state.consecutive_hevc_errors = 0;
                            state.last_stream = Some((gen_id, seq));
                            let _ = signal_tx.try_send(DecodeSignal::Frame(frame.header.clone()));
                            on_event(MacEmbeddedEvent::DecodedFrame(Box::new(MacDecodedFrame {
                                header: frame.header,
                                frame: decoded,
                            })));
                        } else {
                            state.decoder.reset();
                            state.last_stream = None;
                            maybe_request_keyframe(att, false);
                        }
                    }
                    Ok(None) => {
                        if !frame.header.keyframe {
                            maybe_request_keyframe(att, false);
                        }
                    }
                    Err(err) => {
                        eprintln!("[anyremote-client-macos] VideoToolbox decode error: {err:?}");
                        state.decoder.reset();
                        state.last_stream = None;
                        let downgrade_hevc = if frame.header.codec == VideoCodec::Hevc {
                            state.consecutive_hevc_errors =
                                state.consecutive_hevc_errors.saturating_add(1);
                            state.consecutive_hevc_errors >= 2
                        } else {
                            false
                        };
                        maybe_request_keyframe(att, downgrade_hevc);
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
