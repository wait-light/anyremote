use crate::{
    audio::{MacAudioCaptureBackend, MacAudioPacketizer},
    media::{MacHostMediaPipeline, WindowOutputOverride},
};
use anyremote_host_core::{
    AudioCaptureBackend, CaptureTargetDescriptor, HostError, HostMediaPipeline, HostPcmSink,
};
use anyremote_session::{
    AudioSender, VideoStreamSender,
    audio::{AudioPacket, AudioProfile, SESSION_AUDIO_ATTACHMENT},
    media::VideoFrame,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) struct ActiveStream {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) force_keyframe: Arc<AtomicBool>,
    pub(super) force_frame: Arc<AtomicBool>,
    pub(super) force_reconfigure: Arc<AtomicBool>,
    pub(super) output_override: Arc<Mutex<Option<WindowOutputOverride>>>,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveStream {
    pub(super) fn shutdown(self) {
        self.stop.store(true, Ordering::Release);
        self.task.abort();
    }
}

pub(super) struct ActiveAudioStream {
    pub(super) attachment: u64,
    pub(super) generation: u64,
    backend: MacAudioCaptureBackend,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveAudioStream {
    pub(super) fn shutdown(mut self) {
        self.backend.stop();
        self.task.abort();
    }
}

struct QuicAudioPcmSink {
    packetizer: MacAudioPacketizer,
    tx: tokio::sync::mpsc::Sender<AudioPacket>,
}

impl HostPcmSink for QuicAudioPcmSink {
    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16], qpc_100ns: u64, silent: bool) {
        if let Ok(packets) = self
            .packetizer
            .push_pcm_48k_stereo(interleaved_s16, qpc_100ns, silent)
        {
            for pkt in packets {
                // Non-blocking bounded handoff: drop newest if transport is congested.
                let _ = self.tx.try_send(pkt);
            }
        }
    }

    fn on_capture_error(&mut self, _err: HostError) {}
}

pub(super) fn start_audio_stream(
    attachment: u64,
    generation: u64,
    profile: AudioProfile,
    target_pid: Option<u32>,
    mut audio_sender: AudioSender,
) -> Result<ActiveAudioStream, HostError> {
    let packetizer = MacAudioPacketizer::new(attachment, generation, profile)?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioPacket>(16);
    let sink = Box::new(QuicAudioPcmSink { packetizer, tx });
    let mut backend = MacAudioCaptureBackend::new();
    if attachment != SESSION_AUDIO_ATTACHMENT
        && let Some(pid) = target_pid
    {
        backend.start_app_loopback(pid, sink)?;
    } else {
        backend.start_session_loopback(sink)?;
    }

    let task = tokio::spawn(async move {
        while let Some(pkt) = rx.recv().await {
            if matches!(audio_sender.try_send_datagram(&pkt), Ok(true)) {
                continue;
            }
            let deadline = Instant::now() + Duration::from_millis(200);
            let _ = audio_sender.start_app(&pkt, deadline).await;
        }
    });

    Ok(ActiveAudioStream {
        attachment,
        generation,
        backend,
        task,
    })
}

pub(super) fn spawn_stream_task(
    attachment_id: u64,
    target: CaptureTargetDescriptor,
    mut media_sender: anyremote_session::MediaSender,
    connection: quinn::Connection,
    persistent_stream: bool,
) -> ActiveStream {
    let stop = Arc::new(AtomicBool::new(false));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let force_frame = Arc::new(AtomicBool::new(false));
    let force_reconfigure = Arc::new(AtomicBool::new(false));
    let output_override: Arc<Mutex<Option<WindowOutputOverride>>> = Arc::new(Mutex::new(None));
    let stop_flag = stop.clone();
    let kf_flag = force_keyframe.clone();
    let frame_flag = force_frame.clone();
    let reconfig_flag = force_reconfigure.clone();
    let override_handle = output_override.clone();
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<VideoFrame>(2);

    // Run blocking ScreenCaptureKit Condvar waits + VideoToolbox hardware encoding
    // on a dedicated OS thread so QUIC async I/O is never stalled.
    let _encoder_thread = std::thread::Builder::new()
        .name(format!("anyremote-macos-enc-{attachment_id}"))
        .spawn(move || {
            let mut pipeline = MacHostMediaPipeline::new();
            if pipeline.configure_target(&target).is_err() {
                return;
            }
            let fallback_interval = Duration::from_millis(16);
            let mut consecutive_errors = 0u32;
            while !stop_flag.load(Ordering::Acquire) {
                if reconfig_flag.swap(false, Ordering::AcqRel) {
                    let next_ov = *override_handle.lock().unwrap_or_else(|e| e.into_inner());
                    pipeline.set_window_output_override(next_ov);
                    let _ = pipeline.configure_target(&target);
                }
                let need_kf = kf_flag.swap(false, Ordering::AcqRel);
                let need_frame = frame_flag.swap(false, Ordering::AcqRel);
                let deadline = Instant::now() + Duration::from_millis(250);
                match pipeline.encode_next_frame_with_options(need_kf, need_frame, deadline) {
                    Ok(Some(packet)) => {
                        consecutive_errors = 0;
                        let frame = VideoFrame {
                            header: packet.header,
                            h264: packet.bitstream.to_vec(),
                            alpha: packet.alpha.map(|a| a.to_vec()),
                        };
                        if frame_tx.blocking_send(frame).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        consecutive_errors = 0;
                    }
                    Err(HostError::SourceClosed) => break,
                    Err(err) => {
                        consecutive_errors += 1;
                        eprintln!(
                            "[anyremote-host-macos] encode error on attachment {attachment_id} (#{consecutive_errors}): {err}"
                        );
                        if consecutive_errors >= 5 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                if !pipeline.is_zero_copy_sck_active() {
                    std::thread::sleep(fallback_interval);
                }
            }
        });

    let send_stop = stop.clone();
    let task = tokio::spawn(async move {
        if persistent_stream
            && let Ok(stream) =
                VideoStreamSender::open(&connection, true, Instant::now() + Duration::from_secs(2))
                    .await
        {
            let (mut writer, mut acks) = stream.split();
            let ack_task = tokio::spawn(async move {
                while matches!(acks.recv_ack().await, Ok(Some(_))) {}
                acks.finish();
            });
            while !send_stop.load(Ordering::Acquire) {
                let Some(frame) = frame_rx.recv().await else {
                    break;
                };
                let deadline = Instant::now() + Duration::from_secs(2);
                if writer.write_frame(frame, deadline).await.is_err() {
                    send_stop.store(true, Ordering::Release);
                    break;
                }
            }
            writer.finish();
            ack_task.abort();
            return;
        }

        while !send_stop.load(Ordering::Acquire) {
            let Some(frame) = frame_rx.recv().await else {
                break;
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            if media_sender.send(&frame, deadline).await.is_err() {
                send_stop.store(true, Ordering::Release);
                break;
            }
        }
    });

    ActiveStream {
        stop,
        force_keyframe,
        force_frame,
        force_reconfigure,
        output_override,
        task,
    }
}
