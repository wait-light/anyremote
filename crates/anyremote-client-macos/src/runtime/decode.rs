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
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);

pub(super) enum DecodeSignal {
    Frame(VideoHeader),
    RequestKeyframe {
        attachment: u64,
        downgrade_hevc: bool,
    },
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
            let mut active_codec = VideoCodec::H264;
            let Ok(mut decoder) = pipeline.create_decoder(&ctx, active_codec) else {
                return;
            };
            let mut last_stream: Option<(u64, u64, u64)> = None;
            let mut last_kf_req: Option<(u64, Instant)> = None;
            let mut consecutive_hevc_errors: u32 = 0;

            let mut maybe_request_keyframe = |attachment: u64, downgrade_hevc: bool| {
                let now = Instant::now();
                let should_send = downgrade_hevc
                    || last_kf_req.is_none_or(|(att, ts)| {
                        att != attachment || now.duration_since(ts) >= KEYFRAME_REQUEST_COOLDOWN
                    });
                if should_send {
                    last_kf_req = Some((attachment, now));
                    let _ = signal_tx.try_send(DecodeSignal::RequestKeyframe {
                        attachment,
                        downgrade_hevc,
                    });
                }
            };

            while let Some(frame) = rx.blocking_recv() {
                if frame.header.codec != active_codec {
                    if let Ok(next_dec) = pipeline.create_decoder(&ctx, frame.header.codec) {
                        decoder = next_dec;
                        active_codec = frame.header.codec;
                        last_stream = None;
                        consecutive_hevc_errors = 0;
                    } else {
                        continue;
                    }
                }
                let att = frame.header.attachment;
                let gen_id = frame.header.generation;
                let seq = frame.header.sequence;

                // Detect dropped/missing delta frames within the same generation so we
                // never feed broken P-frames into VideoToolbox without requesting an IDR.
                if let Some((last_att, last_gen, last_seq)) = last_stream {
                    if last_att != att || last_gen != gen_id {
                        if !frame.header.keyframe {
                            decoder.reset();
                            last_stream = None;
                            maybe_request_keyframe(att, false);
                            continue;
                        }
                    } else if !frame.header.keyframe && seq != last_seq.saturating_add(1) {
                        decoder.reset();
                        last_stream = None;
                        maybe_request_keyframe(att, false);
                        continue;
                    }
                }

                let deadline = Instant::now() + Duration::from_secs(2);
                let alpha = frame.alpha.as_deref();
                match decoder.decode(&frame.header, &frame.h264, alpha, deadline) {
                    Ok(Some(decoded)) => {
                        if decoded.pixel_buffer.is_some() {
                            consecutive_hevc_errors = 0;
                            last_stream = Some((att, gen_id, seq));
                            let _ = signal_tx.try_send(DecodeSignal::Frame(frame.header.clone()));
                            on_event(MacEmbeddedEvent::DecodedFrame(Box::new(MacDecodedFrame {
                                header: frame.header,
                                frame: decoded,
                            })));
                        } else {
                            decoder.reset();
                            last_stream = None;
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
                        decoder.reset();
                        last_stream = None;
                        let downgrade_hevc = if frame.header.codec == VideoCodec::Hevc {
                            consecutive_hevc_errors = consecutive_hevc_errors.saturating_add(1);
                            consecutive_hevc_errors >= 2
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
