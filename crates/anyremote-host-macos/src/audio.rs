//! macOS `AudioCaptureBackend` powered by `ScreenCaptureKit` (`SCStreamOutputTypeAudio`,
//! 48 kHz stereo PCM16) and a 10 ms Opus encoder producing `anyremote-session` audio packets.

use anyremote_host_core::{AudioCaptureBackend, HostError, HostPcmSink};
use anyremote_session::audio::{
    AudioPacket, AudioProfile, OPUS_BYTES, OPUS_FRAMES, PcmFrame, PcmHeader,
};
use std::collections::VecDeque;

#[cfg(target_os = "macos")]
mod sck_audio {
    use super::*;
    use std::{ffi::c_void, ptr::NonNull, sync::Mutex};

    unsafe extern "C" {
        fn anyremote_sck_audio_start(
            target_pid: u32,
            ctx: *mut c_void,
            audio_cb: unsafe extern "C" fn(*mut c_void, *const i16, u32, u64, bool),
            error_cb: unsafe extern "C" fn(*mut c_void, i32),
        ) -> *mut c_void;
        fn anyremote_sck_audio_stop_and_destroy(raw_handle: *mut c_void);
    }

    struct AudioCallbackCtx {
        sink: Mutex<Box<dyn HostPcmSink>>,
    }

    unsafe extern "C" fn audio_trampoline(
        ctx: *mut c_void,
        pcm_ptr: *const i16,
        frame_count: u32,
        pts_100ns: u64,
        silent: bool,
    ) {
        if ctx.is_null() || pcm_ptr.is_null() || frame_count == 0 {
            return;
        }
        // SAFETY: `ctx` points to the heap-pinned `Box<AudioCallbackCtx>` outliving `SCStream`.
        let holder = unsafe { &*(ctx as *const AudioCallbackCtx) };
        let sample_count = (frame_count as usize).saturating_mul(2);
        // SAFETY: `objc/sck_capture.m` passes a valid buffer of `frame_count * 2` interleaved `i16` samples.
        let samples = unsafe { std::slice::from_raw_parts(pcm_ptr, sample_count) };
        if let Ok(mut sink) = holder.sink.lock() {
            sink.on_pcm_48k_stereo(samples, pts_100ns, silent);
        }
    }

    unsafe extern "C" fn error_trampoline(ctx: *mut c_void, code: i32) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` points to the heap-pinned `Box<AudioCallbackCtx>` outliving `SCStream`.
        let holder = unsafe { &*(ctx as *const AudioCallbackCtx) };
        if let Ok(mut sink) = holder.sink.lock() {
            sink.on_capture_error(HostError::Native(
                format!("SCStream audio stopped with code {code}").into(),
            ));
        }
    }

    pub(super) struct ActiveSckAudio {
        handle: Option<NonNull<c_void>>,
        _ctx: Box<AudioCallbackCtx>,
    }

    // SAFETY: `ActiveSckAudio` owns its opaque Objective-C stream handle and mutex-protected sink.
    unsafe impl Send for ActiveSckAudio {}

    impl ActiveSckAudio {
        pub(super) fn start(target_pid: u32, sink: Box<dyn HostPcmSink>) -> Self {
            let mut ctx = Box::new(AudioCallbackCtx {
                sink: Mutex::new(sink),
            });
            // SAFETY: `ctx` is heap-pinned by `Box` and is dropped AFTER
            // `anyremote_sck_audio_stop_and_destroy` completes in `Drop`.
            let raw = unsafe {
                anyremote_sck_audio_start(
                    target_pid,
                    (ctx.as_mut() as *mut AudioCallbackCtx).cast(),
                    audio_trampoline,
                    error_trampoline,
                )
            };
            Self {
                handle: NonNull::new(raw),
                _ctx: ctx,
            }
        }

        pub(super) fn is_live(&self) -> bool {
            self.handle.is_some()
        }
    }

    impl Drop for ActiveSckAudio {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // SAFETY: Stops `SCStream` and clears callbacks before `self._ctx` is dropped.
                unsafe {
                    anyremote_sck_audio_stop_and_destroy(handle.as_ptr());
                }
            }
        }
    }
}

/// macOS host audio loopback capture backend backed by `ScreenCaptureKit`
/// (`SCStreamOutputTypeAudio`, 48 kHz stereo PCM16, excluding current process).
#[derive(Default)]
pub struct MacAudioCaptureBackend {
    active_pid: Option<u32>,
    session_active: bool,
    #[cfg(target_os = "macos")]
    active_stream: Option<sck_audio::ActiveSckAudio>,
    #[cfg(not(target_os = "macos"))]
    sink: Option<Box<dyn HostPcmSink>>,
}

impl MacAudioCaptureBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_capturing(&self) -> bool {
        self.session_active || self.active_pid.is_some()
    }

    /// Returns `true` when `ScreenCaptureKit` audio capture is live and delivering
    /// real 48 kHz stereo PCM frames from macOS.
    pub fn is_live_sck_audio_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.active_stream
                .as_ref()
                .is_some_and(sck_audio::ActiveSckAudio::is_live)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

impl AudioCaptureBackend for MacAudioCaptureBackend {
    fn start_app_loopback(
        &mut self,
        process_id: u32,
        sink: Box<dyn HostPcmSink>,
    ) -> Result<(), HostError> {
        self.stop();
        self.active_pid = Some(process_id);
        self.session_active = false;
        #[cfg(target_os = "macos")]
        {
            self.active_stream = Some(sck_audio::ActiveSckAudio::start(process_id, sink));
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.sink = Some(sink);
        }
        Ok(())
    }

    fn start_session_loopback(&mut self, sink: Box<dyn HostPcmSink>) -> Result<(), HostError> {
        self.stop();
        self.active_pid = None;
        self.session_active = true;
        #[cfg(target_os = "macos")]
        {
            self.active_stream = Some(sck_audio::ActiveSckAudio::start(0, sink));
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.sink = Some(sink);
        }
        Ok(())
    }

    fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.active_stream = None;
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.sink = None;
        }
        self.active_pid = None;
        self.session_active = false;
    }
}

/// Packetizer + 10 ms Opus / PCM16 encoder turning arbitrary 48 kHz stereo PCM16
/// callback chunks into validated `anyremote-session::audio::AudioPacket`s.
pub struct MacAudioPacketizer {
    attachment: u64,
    generation: u64,
    profile: AudioProfile,
    sequence: u64,
    device_position: u64,
    pending: VecDeque<i16>,
    opus: Option<opus::Encoder>,
}

impl MacAudioPacketizer {
    pub fn new(attachment: u64, generation: u64, profile: AudioProfile) -> Result<Self, HostError> {
        let opus = match profile {
            AudioProfile::Opus10 => {
                let mut enc =
                    opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio)
                        .map_err(|e| HostError::Native(format!("opus encoder init: {e}").into()))?;
                enc.set_bitrate(opus::Bitrate::Bits(192_000))
                    .map_err(|e| HostError::Native(format!("opus bitrate: {e}").into()))?;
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
        })
    }

    /// Pushes interleaved 48 kHz stereo PCM16 samples and emits zero or more
    /// 10 ms (480-frame) `AudioPacket`s ready for QUIC datagram or stream send.
    pub fn push_pcm_48k_stereo(
        &mut self,
        interleaved_s16: &[i16],
        qpc_100ns: u64,
        _silent: bool,
    ) -> Result<Vec<AudioPacket>, HostError> {
        self.pending.extend(interleaved_s16.iter().copied());
        let chunk_samples = OPUS_FRAMES as usize * 2;
        let mut out = Vec::new();
        let mut frame_buf = [0i16; OPUS_FRAMES as usize * 2];

        while self.pending.len() >= chunk_samples {
            let mut all_zero = true;
            for dst in &mut frame_buf {
                let s = self.pending.pop_front().unwrap_or(0);
                if s != 0 {
                    all_zero = false;
                }
                *dst = s;
            }
            self.sequence += 1;
            let header = PcmHeader {
                attachment: self.attachment,
                generation: self.generation,
                sequence: self.sequence,
                frames: OPUS_FRAMES,
                device_position: self.device_position,
                qpc_100ns,
                timestamp_valid: qpc_100ns > 0,
                discontinuity: self.sequence == 1,
                silent: all_zero,
            };
            self.device_position = self.device_position.saturating_add(u64::from(OPUS_FRAMES));

            match self.profile {
                AudioProfile::Opus10 => {
                    let Some(enc) = self.opus.as_mut() else {
                        return Err(HostError::Native("missing opus encoder".into()));
                    };
                    let mut encoded = vec![0u8; OPUS_BYTES * 2];
                    let n = enc
                        .encode(&frame_buf, &mut encoded)
                        .map_err(|e| HostError::Native(format!("opus encode: {e}").into()))?;
                    encoded.truncate(n);
                    out.push(AudioPacket::Opus {
                        header,
                        payload: encoded,
                    });
                }
                AudioProfile::Pcm => {
                    let mut pcm_bytes = Vec::with_capacity(chunk_samples * 2);
                    for s in frame_buf {
                        pcm_bytes.extend_from_slice(&s.to_le_bytes());
                    }
                    out.push(AudioPacket::Pcm(PcmFrame {
                        header,
                        pcm: pcm_bytes,
                    }));
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::audio::SESSION_AUDIO_ATTACHMENT;

    struct CountingSink;

    impl HostPcmSink for CountingSink {
        fn on_pcm_48k_stereo(&mut self, _interleaved_s16: &[i16], _qpc_100ns: u64, _silent: bool) {}
        fn on_capture_error(&mut self, _err: HostError) {}
    }

    #[test]
    fn opus_packetizer_encodes_48k_stereo_sine_into_valid_10ms_packets() {
        let mut pack =
            MacAudioPacketizer::new(SESSION_AUDIO_ATTACHMENT, 1, AudioProfile::Opus10).unwrap();
        // 20 ms of 440 Hz stereo sine wave (960 frames = 1920 i16 samples).
        let mut pcm = Vec::with_capacity(960 * 2);
        for i in 0..960 {
            let t = i as f32 / 48_000.0;
            let sample = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 12_000.0) as i16;
            pcm.push(sample);
            pcm.push(sample);
        }
        let packets = pack.push_pcm_48k_stereo(&pcm, 100_000, false).unwrap();
        assert_eq!(packets.len(), 2);
        for (idx, pkt) in packets.iter().enumerate() {
            match pkt {
                AudioPacket::Opus { header, payload } => {
                    header.validate().expect("valid Opus PcmHeader");
                    assert_eq!(header.sequence, (idx + 1) as u64);
                    assert_eq!(header.frames, OPUS_FRAMES);
                    assert!(!header.silent);
                    assert!(!payload.is_empty());
                }
                AudioPacket::Pcm(_) => panic!("expected Opus packet"),
            }
        }
    }

    #[test]
    fn audio_capture_backend_session_and_app_lifecycle_is_safe() {
        let mut backend = MacAudioCaptureBackend::new();
        assert!(!backend.is_capturing());
        backend
            .start_session_loopback(Box::new(CountingSink))
            .expect("start session loopback");
        assert!(backend.is_capturing());
        backend.stop();
        assert!(!backend.is_capturing());

        backend
            .start_app_loopback(std::process::id(), Box::new(CountingSink))
            .expect("start app loopback");
        assert!(backend.is_capturing());
        backend.stop();
        assert!(!backend.is_capturing());
    }
}
