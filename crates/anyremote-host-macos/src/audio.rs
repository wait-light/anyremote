//! macOS `AudioCaptureBackend` powered by `ScreenCaptureKit` (`SCStreamOutputTypeAudio`,
//! 48 kHz stereo PCM16) and a 10 ms Opus encoder producing `anyremote-session` audio packets.

use anyremote_audio_pipeline::{AudioReorder, AudioStreamDecoder, Opus10Packetizer};
use anyremote_host_core::{AudioCaptureBackend, HostError, HostPcmSink};
use anyremote_session::audio::{
    AudioPacket, AudioProfile, OPUS_FRAMES, SESSION_MICROPHONE_ATTACHMENT,
};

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

/// Packetizer + 10 ms Opus10 CBR / PCM16 encoder turning arbitrary 48 kHz stereo
/// PCM16 callback chunks into strictly validated `anyremote-session::audio::AudioPacket`s
/// with silence suppression (`SilenceGate`) via `anyremote-audio-pipeline`.
pub struct MacAudioPacketizer {
    inner: Opus10Packetizer,
}

impl MacAudioPacketizer {
    pub fn new(attachment: u64, generation: u64, profile: AudioProfile) -> Result<Self, HostError> {
        let inner = Opus10Packetizer::new(attachment, generation, profile)
            .map_err(|e| HostError::Native(format!("audio packetizer init: {e:#}").into()))?;
        Ok(Self { inner })
    }

    /// Pushes interleaved 48 kHz stereo PCM16 samples and emits zero or more
    /// 10 ms (480-frame) `AudioPacket`s ready for QUIC datagram or stream send.
    pub fn push_pcm_48k_stereo(
        &mut self,
        interleaved_s16: &[i16],
        qpc_100ns: u64,
        silent: bool,
    ) -> Result<Vec<AudioPacket>, HostError> {
        self.inner
            .push_pcm_48k_stereo(interleaved_s16, qpc_100ns, silent)
            .map_err(|e| HostError::Native(format!("audio packetize: {e:#}").into()))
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
                    assert_eq!(
                        payload.len(),
                        anyremote_session::audio::OPUS_BYTES,
                        "macOS host Opus10 payload must be strict 240B CBR"
                    );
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

    #[test]
    fn virtual_mic_device_probe_and_matcher_work_safely() {
        assert!(is_virtual_audio_device_name("BlackHole 2ch"));
        assert!(is_virtual_audio_device_name("AnyRemote Virtual Audio"));
        assert!(is_virtual_audio_device_name("VB-Cable"));
        assert!(!is_virtual_audio_device_name("MacBook Pro Speakers"));
        let _ = detect_virtual_mic_device();
    }

    #[test]
    fn virtual_mic_pipeline_rejects_stale_generation_before_reorder_and_deduplicates_aro2() {
        let mut stale_enc =
            Opus10Packetizer::new(SESSION_MICROPHONE_ATTACHMENT, 1, AudioProfile::Opus10).unwrap();
        let mut fresh_enc =
            Opus10Packetizer::new(SESSION_MICROPHONE_ATTACHMENT, 2, AudioProfile::Opus10).unwrap();
        let tone: Vec<i16> = (0..OPUS_FRAMES as usize)
            .flat_map(|i| {
                let s =
                    ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16;
                [s, s]
            })
            .collect();

        // Advance stale generation 1 to a high sequence number (50).
        let mut stale_pkt = None;
        for step in 1..=50u64 {
            let pkts = stale_enc
                .push_pcm_48k_stereo(&tone, step * 100_000, false)
                .unwrap();
            stale_pkt = pkts.into_iter().last();
        }
        let stale_pkt = stale_pkt.expect("stale gen 1 packet");
        assert_eq!(stale_pkt.header().generation, 1);
        assert_eq!(stale_pkt.header().sequence, 50);

        let mut pipeline = VirtualMicPipeline::new(2, AudioProfile::Opus10).unwrap();
        // Late stale gen=1 seq=50 must NOT poison gen=2's reorder window.
        assert!(pipeline.push_packet(&stale_pkt).unwrap().is_empty());

        let gen2_p1 = fresh_enc
            .push_pcm_48k_stereo(&tone, 100_000, false)
            .unwrap()
            .pop()
            .unwrap();
        let gen2_p2 = fresh_enc
            .push_pcm_48k_stereo(&tone, 200_000, false)
            .unwrap()
            .pop()
            .unwrap();
        let gen2_p3 = fresh_enc
            .push_pcm_48k_stereo(&tone, 300_000, false)
            .unwrap()
            .pop()
            .unwrap();
        // First gen=2 packet succeeds despite earlier stale gen=1 seq=50.
        assert_eq!(pipeline.push_packet(&gen2_p1).unwrap().len(), 1);
        // Deliver out-of-order + duplicate ARO2 copy: seq=3, then seq=2, then duplicates.
        assert!(pipeline.push_packet(&gen2_p3).unwrap().is_empty());
        let decoded = pipeline.push_packet(&gen2_p2).unwrap();
        assert_eq!(decoded.len(), 2, "seq=2 unlocks both seq=2 and seq=3");
        assert!(
            pipeline.push_packet(&gen2_p2).unwrap().is_empty(),
            "duplicate ARO2 seq=2 packet must be dropped"
        );
        assert!(
            pipeline.push_packet(&gen2_p3).unwrap().is_empty(),
            "duplicate ARO2 seq=3 packet must be dropped"
        );
        assert_eq!(pipeline.decoder.sequence(), 3);
    }
}

/// Returns `true` if a CoreAudio device name looks like a virtual audio loopback driver.
pub fn is_virtual_audio_device_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("blackhole")
        || lower.contains("vb-cable")
        || lower.contains("anyremote virtual")
        || lower.contains("loopback")
        || lower.contains("soundflower")
}

/// Probes macOS CoreAudio for an installed virtual audio loopback device
/// (e.g. `BlackHole 2ch`, `VB-Cable`, `AnyRemote Virtual Audio`) and returns
/// its `(name, uid)` pair if found.
pub fn detect_virtual_mic_device() -> Option<(String, String)> {
    #[cfg(target_os = "macos")]
    {
        virtual_mic::detect_virtual_device()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Pure reorder + Opus/PCM decode pipeline used by [`MacVirtualMicSink`].
/// Separated from CoreAudio device I/O so generation-gating and `ARO2`
/// deduplication are deterministically unit-testable without BlackHole installed.
struct VirtualMicPipeline {
    reorder: AudioReorder,
    decoder: AudioStreamDecoder,
}

impl VirtualMicPipeline {
    fn new(generation: u64, profile: AudioProfile) -> Result<Self, HostError> {
        let decoder =
            AudioStreamDecoder::new(SESSION_MICROPHONE_ATTACHMENT, generation.max(1), profile)
                .map_err(|e| {
                    HostError::Native(format!("virtual mic decoder init: {e:#}").into())
                })?;
        let reorder = AudioReorder::for_profile(profile);
        Ok(Self { reorder, decoder })
    }

    fn push_packet(&mut self, packet: &AudioPacket) -> Result<Vec<Vec<i16>>, HostError> {
        let header = packet.header();
        // Reject mismatched attachment/generation BEFORE `AudioReorder::push` so a
        // late high-sequence packet from a retired generation cannot advance
        // `next_expected` and silently drop the new generation's packets.
        if (header.attachment, header.generation)
            != (self.decoder.attachment(), self.decoder.generation())
        {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for pkt in self.reorder.push(packet.clone()) {
            match self.decoder.decode(pkt) {
                Ok(Some(pcm)) => out.push(pcm),
                Ok(None) => {}
                Err(err) => {
                    return Err(HostError::Native(
                        format!("virtual mic decode: {err:#}").into(),
                    ));
                }
            }
        }
        Ok(out)
    }
}

/// Renders remote client microphone uplink audio (`Opus` or `Pcm`) into an
/// installed macOS virtual audio device so macOS apps can select it as a mic,
/// with `ARO2` deduplication/reordering and Opus PLC decoding.
pub struct MacVirtualMicSink {
    pipeline: VirtualMicPipeline,
    #[cfg(target_os = "macos")]
    queue: virtual_mic::VirtualMicAudioQueue,
    device_name: String,
}

impl MacVirtualMicSink {
    /// Opens a virtual microphone audio sink bound to the first detected virtual
    /// audio loopback device (e.g. `BlackHole 2ch`) using default `Opus10` / gen 1.
    pub fn open_detected() -> Result<Self, HostError> {
        Self::open_detected_for(1, AudioProfile::Opus10)
    }

    /// Opens a virtual microphone audio sink scoped to a specific negotiated
    /// `(generation, profile)`.
    pub fn open_detected_for(generation: u64, profile: AudioProfile) -> Result<Self, HostError> {
        let (device_name, device_uid) = detect_virtual_mic_device()
            .ok_or(HostError::Unsupported("macos_virtual_microphone_driver"))?;
        let pipeline = VirtualMicPipeline::new(generation, profile)?;
        #[cfg(target_os = "macos")]
        let queue = virtual_mic::VirtualMicAudioQueue::open(&device_uid)?;
        #[cfg(not(target_os = "macos"))]
        let _ = device_uid;
        Ok(Self {
            pipeline,
            #[cfg(target_os = "macos")]
            queue,
            device_name,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Deduplicates, reorders, and decodes an incoming client microphone
    /// `AudioPacket` (including `ARO2` redundant bursts) and pushes PCM16 to
    /// the virtual audio device.
    pub fn push_packet(&mut self, packet: &AudioPacket) -> Result<(), HostError> {
        for pcm in self.pipeline.push_packet(packet)? {
            self.write_pcm(&pcm)?;
        }
        Ok(())
    }

    fn write_pcm(&mut self, pcm: &[i16]) -> Result<(), HostError> {
        if pcm.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            self.queue.write_pcm(pcm)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pcm;
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod virtual_mic {
    use super::*;
    use std::{
        ffi::{CStr, CString, c_char, c_void},
        ptr,
        sync::{Arc, Mutex},
    };

    type OSStatus = i32;
    type AudioObjectID = u32;
    type AudioQueueRef = *mut c_void;
    type AudioQueueBufferRef = *mut AudioQueueBuffer;
    type CFStringRef = *const c_void;

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
    const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
    const K_AUDIO_DEVICE_PROPERTY_DEVICE_NAME_CFSTRING: u32 = u32::from_be_bytes(*b"lnam");
    const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = u32::from_be_bytes(*b"uid ");
    const K_AUDIO_DEVICE_PROPERTY_STREAMS: u32 = u32::from_be_bytes(*b"stm#");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
    const K_LINEAR_PCM_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
    const K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
    const K_AUDIO_QUEUE_PROPERTY_CURRENT_DEVICE: u32 = u32::from_be_bytes(*b"aqcd");
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    const BUFFER_COUNT: usize = 6;
    const BUFFER_BYTES: u32 = OPUS_FRAMES * 2 * 2 * 2;

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct AudioQueueBuffer {
        audio_data_bytes_capacity: u32,
        audio_data: *mut c_void,
        audio_data_byte_size: u32,
        user_data: *mut c_void,
        packet_description_capacity: u32,
        packet_descriptions: *mut c_void,
        packet_description_count: u32,
    }

    type AudioQueueOutputCallback = unsafe extern "C" fn(
        in_user_data: *mut c_void,
        in_aq: AudioQueueRef,
        in_buf: AudioQueueBufferRef,
    );

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;
        fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OSStatus;
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioQueueNewOutput(
            in_format: *const AudioStreamBasicDescription,
            in_callback_proc: AudioQueueOutputCallback,
            in_user_data: *mut c_void,
            in_callback_run_loop: *const c_void,
            in_callback_run_loop_mode: *const c_void,
            in_flags: u32,
            out_aq: *mut AudioQueueRef,
        ) -> OSStatus;
        fn AudioQueueSetProperty(
            in_aq: AudioQueueRef,
            in_id: u32,
            in_data: *const c_void,
            in_data_size: u32,
        ) -> OSStatus;
        fn AudioQueueAllocateBuffer(
            in_aq: AudioQueueRef,
            in_buffer_byte_size: u32,
            out_buffer: *mut AudioQueueBufferRef,
        ) -> OSStatus;
        fn AudioQueueEnqueueBuffer(
            in_aq: AudioQueueRef,
            in_buffer: AudioQueueBufferRef,
            in_num_packet_descs: u32,
            in_packet_descs: *const c_void,
        ) -> OSStatus;
        fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
        fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
        fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    fn get_cf_string_prop(device: AudioObjectID, selector: u32) -> Option<String> {
        let addr = AudioObjectPropertyAddress {
            selector,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut cf_str: CFStringRef = ptr::null();
        let mut size = std::mem::size_of::<CFStringRef>() as u32;
        // SAFETY: Standard CoreAudio CFString property lookup.
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut cf_str as *mut CFStringRef).cast(),
            )
        };
        if status != 0 || cf_str.is_null() {
            return None;
        }
        let mut buf = [0u8; 256];
        // SAFETY: Copies UTF-8 bytes from valid CFString and releases it.
        let ok = unsafe {
            let res = CFStringGetCString(
                cf_str,
                buf.as_mut_ptr().cast(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            );
            CFRelease(cf_str);
            res
        };
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        CStr::from_bytes_with_nul(&buf[..=nul.min(buf.len() - 1)])
            .ok()
            .and_then(|s| s.to_str().ok())
            .map(ToOwned::to_owned)
    }

    fn has_output_streams(device: AudioObjectID) -> bool {
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_DEVICE_PROPERTY_STREAMS,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut size = 0u32;
        // SAFETY: Read-only CoreAudio output stream count check.
        let status =
            unsafe { AudioObjectGetPropertyDataSize(device, &addr, 0, ptr::null(), &mut size) };
        status == 0 && size > 0
    }

    pub(super) fn detect_virtual_device() -> Option<(String, String)> {
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut size = 0u32;
        // SAFETY: Read-only CoreAudio device enumeration size query.
        if unsafe {
            AudioObjectGetPropertyDataSize(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
            )
        } != 0
            || size == 0
        {
            return None;
        }
        let count = (size as usize) / std::mem::size_of::<AudioObjectID>();
        let mut devices = vec![0 as AudioObjectID; count];
        // SAFETY: `devices` holds `count` `AudioObjectID` elements matching `size`.
        if unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
                devices.as_mut_ptr().cast(),
            )
        } != 0
        {
            return None;
        }
        for dev in devices {
            if !has_output_streams(dev) {
                continue;
            }
            if let Some(name) =
                get_cf_string_prop(dev, K_AUDIO_DEVICE_PROPERTY_DEVICE_NAME_CFSTRING)
                && is_virtual_audio_device_name(&name)
                && let Some(uid) = get_cf_string_prop(dev, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID)
            {
                return Some((name, uid));
            }
        }
        None
    }

    struct SendBuf(AudioQueueBufferRef);
    // SAFETY: Ownership of free buffers moves exclusively between callback and producer via Mutex.
    unsafe impl Send for SendBuf {}

    struct QueuePool {
        free: Mutex<Vec<SendBuf>>,
    }

    unsafe extern "C" fn output_callback(
        user_data: *mut c_void,
        _aq: AudioQueueRef,
        buf: AudioQueueBufferRef,
    ) {
        if user_data.is_null() || buf.is_null() {
            return;
        }
        // SAFETY: `user_data` points to the pinned `Arc<QueuePool>` alive until `AudioQueueDispose`.
        let pool = unsafe { &*(user_data as *const QueuePool) };
        if let Ok(mut guard) = pool.free.lock() {
            guard.push(SendBuf(buf));
        }
    }

    pub(super) struct VirtualMicAudioQueue {
        queue: AudioQueueRef,
        pool: Arc<QueuePool>,
    }

    // SAFETY: `AudioQueueRef` is accessed exclusively via `&mut self` and disposed on `Drop`.
    unsafe impl Send for VirtualMicAudioQueue {}

    impl VirtualMicAudioQueue {
        pub(super) fn open(device_uid: &str) -> Result<Self, HostError> {
            let fmt = AudioStreamBasicDescription {
                sample_rate: 48_000.0,
                format_id: K_AUDIO_FORMAT_LINEAR_PCM,
                format_flags: K_LINEAR_PCM_FORMAT_FLAG_IS_SIGNED_INTEGER
                    | K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED,
                bytes_per_packet: 4,
                frames_per_packet: 1,
                bytes_per_frame: 4,
                channels_per_frame: 2,
                bits_per_channel: 16,
                reserved: 0,
            };
            let pool = Arc::new(QueuePool {
                free: Mutex::new(Vec::with_capacity(BUFFER_COUNT)),
            });
            let mut queue: AudioQueueRef = ptr::null_mut();
            // SAFETY: Creates an AudioQueue output with our callback and pinned `Arc` pointer.
            let status = unsafe {
                AudioQueueNewOutput(
                    &fmt,
                    output_callback,
                    Arc::as_ptr(&pool) as *mut c_void,
                    ptr::null(),
                    ptr::null(),
                    0,
                    &mut queue,
                )
            };
            if status != 0 || queue.is_null() {
                return Err(HostError::Native(
                    format!("AudioQueueNewOutput failed with OSStatus {status}").into(),
                ));
            }
            let c_uid = CString::new(device_uid)
                .map_err(|e| HostError::Native(format!("invalid device uid: {e}").into()))?;
            // SAFETY: Binds the AudioQueue strictly to the virtual loopback device UID.
            let bind_status = unsafe {
                let cf_uid = CFStringCreateWithCString(
                    ptr::null(),
                    c_uid.as_ptr(),
                    K_CF_STRING_ENCODING_UTF8,
                );
                let s = AudioQueueSetProperty(
                    queue,
                    K_AUDIO_QUEUE_PROPERTY_CURRENT_DEVICE,
                    (&cf_uid as *const CFStringRef).cast(),
                    std::mem::size_of::<CFStringRef>() as u32,
                );
                if !cf_uid.is_null() {
                    CFRelease(cf_uid);
                }
                s
            };
            if bind_status != 0 {
                // SAFETY: Clean up created queue on device bind failure.
                unsafe { AudioQueueDispose(queue, 1) };
                return Err(HostError::Native(
                    format!("AudioQueueSetProperty(CurrentDevice) failed: {bind_status}").into(),
                ));
            }
            for _ in 0..BUFFER_COUNT {
                let mut buf: AudioQueueBufferRef = ptr::null_mut();
                // SAFETY: Allocates bounded buffer owned by `queue`.
                let alloc_status =
                    unsafe { AudioQueueAllocateBuffer(queue, BUFFER_BYTES, &mut buf) };
                if alloc_status != 0 || buf.is_null() {
                    // SAFETY: Clean up queue on allocation failure.
                    unsafe { AudioQueueDispose(queue, 1) };
                    return Err(HostError::Native(
                        format!("AudioQueueAllocateBuffer failed: {alloc_status}").into(),
                    ));
                }
                pool.free
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(SendBuf(buf));
            }
            // SAFETY: Starts playback into the virtual audio device.
            let start_status = unsafe { AudioQueueStart(queue, ptr::null()) };
            if start_status != 0 {
                // SAFETY: Clean up queue on start failure.
                unsafe { AudioQueueDispose(queue, 1) };
                return Err(HostError::Native(
                    format!("AudioQueueStart failed: {start_status}").into(),
                ));
            }
            Ok(Self { queue, pool })
        }

        pub(super) fn write_pcm(&mut self, pcm: &[i16]) -> Result<(), HostError> {
            let byte_len = std::mem::size_of_val(pcm).min(BUFFER_BYTES as usize);
            let Some(SendBuf(buf)) = self
                .pool
                .free
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop()
            else {
                return Ok(());
            };
            // SAFETY: `buf` is popped from our free pool and `byte_len <= BUFFER_BYTES`.
            unsafe {
                ptr::copy_nonoverlapping(
                    pcm.as_ptr().cast::<u8>(),
                    (*buf).audio_data.cast::<u8>(),
                    byte_len,
                );
                (*buf).audio_data_byte_size = byte_len as u32;
                let status = AudioQueueEnqueueBuffer(self.queue, buf, 0, ptr::null());
                if status != 0 {
                    self.pool
                        .free
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(SendBuf(buf));
                }
            }
            Ok(())
        }
    }

    impl Drop for VirtualMicAudioQueue {
        fn drop(&mut self) {
            if !self.queue.is_null() {
                // SAFETY: Stops and disposes the queue synchronously before `self.pool` drops.
                unsafe {
                    AudioQueueStop(self.queue, 1);
                    AudioQueueDispose(self.queue, 1);
                }
                self.queue = ptr::null_mut();
            }
        }
    }
}
