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

pub(super) fn spawn_decode_worker(
    mut rx: mpsc::Receiver<VideoFrame>,
    frame_header_tx: mpsc::Sender<VideoHeader>,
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
            while let Some(frame) = rx.blocking_recv() {
                if frame.header.codec != active_codec {
                    if let Ok(next_dec) = pipeline.create_decoder(&ctx, frame.header.codec) {
                        decoder = next_dec;
                        active_codec = frame.header.codec;
                    } else {
                        continue;
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                let alpha = frame.alpha.as_deref();
                match decoder.decode(&frame.header, &frame.h264, alpha, deadline) {
                    Ok(Some(decoded)) => {
                        let _ = frame_header_tx.try_send(frame.header.clone());
                        on_event(MacEmbeddedEvent::DecodedFrame(Box::new(MacDecodedFrame {
                            header: frame.header,
                            frame: decoded,
                        })));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        eprintln!("[anyremote-client-macos] VideoToolbox decode error: {err:?}");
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
            for chunk in frame.pcm.chunks_exact(2) {
                samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            let _ = audio.write_pcm(&samples);
        }
        AudioPacket::Opus { payload, .. } => {
            if let Some(dec) = opus_dec
                && let Ok(pcm) = dec.decode_packet(payload)
            {
                let _ = audio.write_pcm(pcm);
            }
        }
    }
}
