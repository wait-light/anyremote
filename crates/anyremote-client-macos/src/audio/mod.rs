//! macOS `AudioOutputBackend` and `AudioInputBackend` backed by CoreAudio /
//! `AudioToolbox` (`AudioQueue`) with adaptive WSOLA jitter pacing, `ARO2`
//! deduplication/reordering, and Opus10 PLC decoding.

#![cfg(target_os = "macos")]

mod pacer;
pub mod pipeline;

pub use pipeline::{AudioPlaybackSink, AudioReorder, AudioStreamDecoder, MacAudioReceiver};

use anyremote_client_core::platform::{
    AudioDeviceInfo, AudioInputBackend, AudioOutputBackend, PcmCaptureSink, PlatformError,
};
use anyremote_session::audio::{
    AudioPacket, OPUS_BYTES, OPUS_FRAMES, PcmHeader, SESSION_MICROPHONE_ATTACHMENT,
};
use pacer::{AdaptivePacer, CAPACITY_FRAMES, PcmQueue, apply_tail_fade_out};
use std::{
    collections::VecDeque,
    ffi::c_void,
    fmt, ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

type OSStatus = i32;
type AudioQueueRef = *mut c_void;

const SAMPLE_RATE: f64 = 48_000.0;
const CHANNELS: u32 = 2;
const BITS_PER_CHANNEL: u32 = 16;
const BYTES_PER_FRAME: u32 = 4;
/// 10 ms at 48 kHz stereo S16LE = 480 stereo frames = 960 i16 samples = 1920 bytes.
const QUEUE_BUFFER_FRAMES: usize = 480;
const QUEUE_BUFFER_BYTES: u32 = (QUEUE_BUFFER_FRAMES * BYTES_PER_FRAME as usize) as u32;
const NUM_QUEUE_BUFFERS: usize = 4;
/// 3 buffers remain queued in CoreAudio whenever the 4th buffer's callback runs (~30 ms).
const AUDIO_QUEUE_PADDING_FRAMES: u32 = ((NUM_QUEUE_BUFFERS - 1) * QUEUE_BUFFER_FRAMES) as u32;

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
// kLinearPCMFormatFlagIsSignedInteger (4) | kLinearPCMFormatFlagIsPacked (8)
const K_AUDIO_FORMAT_FLAG_S16_PACKED: u32 = 4 | 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioStreamBasicDescription {
    m_sample_rate: f64,
    m_format_id: u32,
    m_format_flags: u32,
    m_bytes_per_packet: u32,
    m_frames_per_packet: u32,
    m_bytes_per_frame: u32,
    m_channels_per_frame: u32,
    m_bits_per_channel: u32,
    m_reserved: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    m_audio_data_bytes_capacity: u32,
    m_audio_data: *mut c_void,
    m_audio_data_byte_size: u32,
    m_user_data: *mut c_void,
    m_packet_description_capacity: u32,
    m_packet_descriptions: *mut c_void,
    m_packet_description_count: u32,
}

type AudioQueueBufferRef = *mut AudioQueueBuffer;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: unsafe extern "C" fn(*mut c_void, AudioQueueRef, AudioQueueBufferRef),
        in_user_data: *mut c_void,
        in_callback_run_loop: *const c_void,
        in_callback_run_loop_mode: *const c_void,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> OSStatus;

    fn AudioQueueNewInput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: unsafe extern "C" fn(
            *mut c_void,
            AudioQueueRef,
            AudioQueueBufferRef,
            *const c_void,
            u32,
            *const c_void,
        ),
        in_user_data: *mut c_void,
        in_callback_run_loop: *const c_void,
        in_callback_run_loop_mode: *const c_void,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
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

#[derive(Debug)]
struct AudioOsError {
    op: &'static str,
    status: OSStatus,
}

impl fmt::Display for AudioOsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed with OSStatus {}", self.op, self.status)
    }
}

impl std::error::Error for AudioOsError {}

fn check_audio(op: &'static str, status: OSStatus) -> Result<(), PlatformError> {
    if status == 0 {
        Ok(())
    } else {
        Err(PlatformError::native(AudioOsError { op, status }))
    }
}

struct OutputBuffer {
    queue: PcmQueue,
    pacer: AdaptivePacer,
    cold_starting: bool,
    scratch: [[i16; 2]; QUEUE_BUFFER_FRAMES],
}

impl OutputBuffer {
    fn new() -> Self {
        Self {
            queue: PcmQueue::default(),
            pacer: AdaptivePacer::default(),
            cold_starting: true,
            scratch: [[0, 0]; QUEUE_BUFFER_FRAMES],
        }
    }

    fn reset(&mut self) {
        self.queue.clear();
        self.pacer.reset();
        self.cold_starting = true;
    }

    fn push_interleaved(&mut self, interleaved_s16: &[i16], now: Instant) {
        if interleaved_s16.len() < 2 {
            return;
        }
        self.pacer.observe_arrival(now);
        self.queue.push_interleaved(interleaved_s16);
    }

    fn fill_next_quantum(&mut self, muted: bool, now: Instant) -> &[[i16; 2]; QUEUE_BUFFER_FRAMES] {
        if muted {
            self.scratch.fill([0, 0]);
            if self.queue.frames() > 0 || self.pacer.pending_frames() > 0 {
                self.reset();
            }
            return &self.scratch;
        }

        if self.cold_starting || self.pacer.is_rebuffering() {
            let queued = self
                .queue
                .frames()
                .saturating_add(self.pacer.pending_frames());
            if self
                .pacer
                .check_prebuffer(queued, CAPACITY_FRAMES, now)
                .is_err()
            {
                self.scratch.fill([0, 0]);
                return &self.scratch;
            }
            self.cold_starting = false;
        }

        let produced = self.pacer.pull_into(
            &mut self.queue,
            AUDIO_QUEUE_PADDING_FRAMES,
            &mut self.scratch,
        );
        if produced == QUEUE_BUFFER_FRAMES {
            return &self.scratch;
        }
        if produced > 0 {
            if !self.pacer.is_in_silent_tail() {
                apply_tail_fade_out(&mut self.scratch[..produced]);
            }
            self.scratch[produced..].fill([0, 0]);
        } else {
            self.scratch.fill([0, 0]);
        }

        if !self.pacer.on_empty_ring()
            && self.queue.frames() == 0
            && self.pacer.pending_frames() == 0
        {
            // Stream drained cleanly after trailing silence; re-arm cold start
            // prebuffer so the next sound burst accumulates 40 ms cleanly.
            self.cold_starting = true;
        }
        &self.scratch
    }
}

struct SharedRing {
    buffer: Mutex<OutputBuffer>,
    muted: AtomicBool,
    stopping: AtomicBool,
}

unsafe extern "C" fn audio_output_callback(
    user_data: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if user_data.is_null() || buffer.is_null() {
        return;
    }
    // SAFETY: `user_data` points to `Arc::into_raw(SharedRing)` kept alive until `AudioQueueDispose`.
    let ring = unsafe { &*(user_data as *const SharedRing) };
    if ring.stopping.load(Ordering::Acquire) {
        return;
    }

    let muted = ring.muted.load(Ordering::Acquire);
    let mut state = ring.buffer.lock().unwrap_or_else(|e| e.into_inner());
    let frames = state.fill_next_quantum(muted, Instant::now());

    // SAFETY: `buffer` is an owned AudioQueueBuffer with capacity `QUEUE_BUFFER_BYTES`
    // and `frames` is a contiguous 480-frame little-endian stereo S16 array (1920 bytes).
    unsafe {
        ptr::copy_nonoverlapping(
            frames.as_ptr().cast::<u8>(),
            (*buffer).m_audio_data.cast::<u8>(),
            QUEUE_BUFFER_BYTES as usize,
        );
        (*buffer).m_audio_data_byte_size = QUEUE_BUFFER_BYTES;
        drop(state);
        let _ = AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null());
    }
}

/// Real macOS 48 kHz stereo S16LE non-blocking audio playback backend via `AudioQueue`
/// with adaptive WSOLA jitter pacing and zero-click underrun recovery.
pub struct MacAudioOutput {
    queue: AudioQueueRef,
    ring: Arc<SharedRing>,
    user_data_ptr: *const SharedRing,
}

// SAFETY: `AudioQueue` API calls and `SharedRing` synchronization are thread-safe.
unsafe impl Send for MacAudioOutput {}

impl MacAudioOutput {
    pub fn new() -> Result<Self, PlatformError> {
        let format = AudioStreamBasicDescription {
            m_sample_rate: SAMPLE_RATE,
            m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            m_format_flags: K_AUDIO_FORMAT_FLAG_S16_PACKED,
            m_bytes_per_packet: BYTES_PER_FRAME,
            m_frames_per_packet: 1,
            m_bytes_per_frame: BYTES_PER_FRAME,
            m_channels_per_frame: CHANNELS,
            m_bits_per_channel: BITS_PER_CHANNEL,
            m_reserved: 0,
        };
        let ring = Arc::new(SharedRing {
            buffer: Mutex::new(OutputBuffer::new()),
            muted: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        });
        let user_data_ptr = Arc::into_raw(ring.clone());
        let mut queue: AudioQueueRef = ptr::null_mut();

        // SAFETY: `format` and `user_data_ptr` remain valid; `AudioQueueNewOutput` runs callbacks
        // on its internal CoreAudio thread when `in_callback_run_loop` is null.
        let status = unsafe {
            AudioQueueNewOutput(
                &format,
                audio_output_callback,
                user_data_ptr as *mut c_void,
                ptr::null(),
                ptr::null(),
                0,
                &mut queue,
            )
        };
        if status != 0 {
            // SAFETY: Reclaim `Arc` on creation failure.
            unsafe { drop(Arc::from_raw(user_data_ptr)) };
            check_audio("AudioQueueNewOutput", status)?;
        }

        // Allocate and prime 4 silent 10 ms buffers and start playback.
        // SAFETY: `queue` is a valid `AudioQueueRef`.
        unsafe {
            for _ in 0..NUM_QUEUE_BUFFERS {
                let mut buf: AudioQueueBufferRef = ptr::null_mut();
                let alloc_st = AudioQueueAllocateBuffer(queue, QUEUE_BUFFER_BYTES, &mut buf);
                if alloc_st != 0 {
                    let _ = AudioQueueDispose(queue, 1);
                    drop(Arc::from_raw(user_data_ptr));
                    check_audio("AudioQueueAllocateBuffer", alloc_st)?;
                }
                ptr::write_bytes((*buf).m_audio_data, 0, QUEUE_BUFFER_BYTES as usize);
                (*buf).m_audio_data_byte_size = QUEUE_BUFFER_BYTES;
                let enq_st = AudioQueueEnqueueBuffer(queue, buf, 0, ptr::null());
                if enq_st != 0 {
                    let _ = AudioQueueDispose(queue, 1);
                    drop(Arc::from_raw(user_data_ptr));
                    check_audio("AudioQueueEnqueueBuffer", enq_st)?;
                }
            }
            let start_st = AudioQueueStart(queue, ptr::null());
            if start_st != 0 {
                let _ = AudioQueueDispose(queue, 1);
                drop(Arc::from_raw(user_data_ptr));
                check_audio("AudioQueueStart", start_st)?;
            }
        }

        Ok(Self {
            queue,
            ring,
            user_data_ptr,
        })
    }

    /// Clears queued audio and re-arms cold-start prebuffering cleanly.
    pub fn reset(&mut self) {
        let mut state = self.ring.buffer.lock().unwrap_or_else(|e| e.into_inner());
        state.reset();
    }
}

impl AudioOutputBackend for MacAudioOutput {
    fn write_pcm(&mut self, interleaved_s16: &[i16]) -> Result<(), PlatformError> {
        let mut state = self.ring.buffer.lock().unwrap_or_else(|e| e.into_inner());
        state.push_interleaved(interleaved_s16, Instant::now());
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.ring.muted.store(muted, Ordering::Release);
        if muted {
            self.reset();
        }
    }
}

impl AudioPlaybackSink for MacAudioOutput {
    fn reset_buffer(&mut self) {
        self.reset();
    }
}

impl Drop for MacAudioOutput {
    fn drop(&mut self) {
        self.ring.stopping.store(true, Ordering::Release);
        // SAFETY: Immediate stop & dispose guarantees no further callbacks fire before
        // reclaiming `user_data_ptr`.
        unsafe {
            let _ = AudioQueueStop(self.queue, 1);
            let _ = AudioQueueDispose(self.queue, 1);
            drop(Arc::from_raw(self.user_data_ptr));
        }
    }
}

struct InputCallbackState {
    sink: Mutex<Box<dyn PcmCaptureSink>>,
    stopping: AtomicBool,
}

unsafe extern "C" fn audio_queue_input_callback(
    in_user_data: *mut c_void,
    in_aq: AudioQueueRef,
    in_buffer: AudioQueueBufferRef,
    _in_start_time: *const c_void,
    _in_num_packets: u32,
    _in_packet_desc: *const c_void,
) {
    if in_user_data.is_null() || in_buffer.is_null() {
        return;
    }
    // SAFETY: `in_user_data` is an `Arc::into_raw` pointer valid until `stop_capture` / `Drop`.
    let state = unsafe { &*(in_user_data as *const InputCallbackState) };
    if state.stopping.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: `in_buffer` is a valid CoreAudio input buffer filled by AudioQueue.
    unsafe {
        let buf = &*in_buffer;
        let sample_count = (buf.m_audio_data_byte_size as usize) / 2;
        if !buf.m_audio_data.is_null() && sample_count > 0 {
            let pcm = std::slice::from_raw_parts(buf.m_audio_data.cast::<i16>(), sample_count);
            if let Ok(mut sink) = state.sink.lock() {
                sink.on_pcm_48k_stereo(pcm);
            }
        }
        let _ = AudioQueueEnqueueBuffer(in_aq, in_buffer, 0, ptr::null());
    }
}

struct ActiveInputQueue {
    queue: AudioQueueRef,
    user_data_ptr: *const InputCallbackState,
    state: Arc<InputCallbackState>,
}

// SAFETY: Exclusively owned by `MacAudioInput`; `AudioQueueStop`/`Dispose` serialize teardown.
unsafe impl Send for ActiveInputQueue {}

impl Drop for ActiveInputQueue {
    fn drop(&mut self) {
        self.state.stopping.store(true, Ordering::Release);
        // SAFETY: Stop & dispose guarantee no further input callbacks fire before freeing `user_data_ptr`.
        unsafe {
            let _ = AudioQueueStop(self.queue, 1);
            let _ = AudioQueueDispose(self.queue, 1);
            drop(Arc::from_raw(self.user_data_ptr));
        }
    }
}

/// macOS microphone input backend powered by CoreAudio `AudioQueueNewInput`
/// (48 kHz stereo S16LE, 10 ms buffers).
#[derive(Default)]
pub struct MacAudioInput {
    active: Option<ActiveInputQueue>,
}

impl MacAudioInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_capturing(&self) -> bool {
        self.active.is_some()
    }
}

impl AudioInputBackend for MacAudioInput {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>, PlatformError> {
        Ok(vec![AudioDeviceInfo {
            id: "default".into(),
            name: "System Default Microphone".into(),
            is_default: true,
        }])
    }

    fn start_capture(
        &mut self,
        _device_id: Option<&str>,
        sink: Box<dyn PcmCaptureSink>,
    ) -> Result<(), PlatformError> {
        self.stop_capture();
        let format = AudioStreamBasicDescription {
            m_sample_rate: SAMPLE_RATE,
            m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            m_format_flags: K_AUDIO_FORMAT_FLAG_S16_PACKED,
            m_bytes_per_packet: BYTES_PER_FRAME,
            m_frames_per_packet: 1,
            m_bytes_per_frame: BYTES_PER_FRAME,
            m_channels_per_frame: CHANNELS,
            m_bits_per_channel: BITS_PER_CHANNEL,
            m_reserved: 0,
        };
        let state = Arc::new(InputCallbackState {
            sink: Mutex::new(sink),
            stopping: AtomicBool::new(false),
        });
        let user_data_ptr = Arc::into_raw(state.clone());
        let mut queue: AudioQueueRef = ptr::null_mut();

        // SAFETY: Standard CoreAudio `AudioQueueNewInput` + allocate + enqueue + start.
        let status = unsafe {
            AudioQueueNewInput(
                &format,
                audio_queue_input_callback,
                user_data_ptr.cast_mut().cast(),
                ptr::null(),
                ptr::null(),
                0,
                &mut queue,
            )
        };
        if status != 0 || queue.is_null() {
            // SAFETY: Reclaim `Arc` since queue creation failed.
            unsafe { drop(Arc::from_raw(user_data_ptr)) };
            return Err(PlatformError::Native(Box::new(AudioOsError {
                op: "AudioQueueNewInput",
                status,
            })));
        }

        // SAFETY: `queue` is a valid newly created input AudioQueue.
        unsafe {
            for _ in 0..NUM_QUEUE_BUFFERS {
                let mut buf: AudioQueueBufferRef = ptr::null_mut();
                let st = AudioQueueAllocateBuffer(queue, QUEUE_BUFFER_BYTES, &mut buf);
                if st != 0 || buf.is_null() {
                    let _ = AudioQueueDispose(queue, 1);
                    drop(Arc::from_raw(user_data_ptr));
                    return Err(PlatformError::Native(Box::new(AudioOsError {
                        op: "AudioQueueAllocateBuffer(input)",
                        status: st,
                    })));
                }
                let _ = AudioQueueEnqueueBuffer(queue, buf, 0, ptr::null());
            }
            let st = AudioQueueStart(queue, ptr::null());
            if st != 0 {
                let _ = AudioQueueDispose(queue, 1);
                drop(Arc::from_raw(user_data_ptr));
                return Err(PlatformError::Native(Box::new(AudioOsError {
                    op: "AudioQueueStart(input)",
                    status: st,
                })));
            }
        }

        self.active = Some(ActiveInputQueue {
            queue,
            user_data_ptr,
            state,
        });
        Ok(())
    }

    fn stop_capture(&mut self) {
        self.active = None;
    }
}

/// Stateful 48 kHz stereo Opus decoder matching `anyremote-session::audio::AudioProfile::Opus10`.
pub struct MacOpusDecoder {
    decoder: opus::Decoder,
    scratch: Vec<i16>,
}

impl MacOpusDecoder {
    pub fn new() -> Result<Self, PlatformError> {
        let decoder = opus::Decoder::new(48_000, opus::Channels::Stereo)
            .map_err(|e| PlatformError::Native(Box::new(e)))?;
        Ok(Self {
            decoder,
            // 20 ms max stereo buffer (960 frames * 2 channels).
            scratch: vec![0i16; 960 * 2],
        })
    }

    /// Resets internal Opus prediction state (e.g. across stream discontinuities).
    pub fn reset_state(&mut self) -> Result<(), PlatformError> {
        self.decoder
            .reset_state()
            .map_err(|e| PlatformError::Native(Box::new(e)))
    }

    /// Decodes one Opus packet into interleaved 48 kHz stereo S16LE PCM samples.
    pub fn decode_packet(&mut self, payload: &[u8]) -> Result<&[i16], PlatformError> {
        let frames = self
            .decoder
            .decode(payload, &mut self.scratch, false)
            .map_err(|e| PlatformError::Native(Box::new(e)))?;
        Ok(&self.scratch[..frames * 2])
    }

    /// Generates one 10 ms PLC concealment frame when a packet is lost.
    pub fn decode_plc(&mut self) -> Result<&[i16], PlatformError> {
        let frames = self
            .decoder
            .decode(&[], &mut self.scratch[..480 * 2], false)
            .map_err(|e| PlatformError::Native(Box::new(e)))?;
        Ok(&self.scratch[..frames * 2])
    }
}

/// Stateful 48 kHz stereo 10 ms Opus encoder for macOS microphone uplink
/// (`SESSION_MICROPHONE_ATTACHMENT`).
pub struct MacOpusEncoder {
    encoder: opus::Encoder,
    generation: u64,
    sequence: u64,
    device_position: u64,
    pending: VecDeque<i16>,
}

impl MacOpusEncoder {
    pub fn new(generation: u64) -> Result<Self, PlatformError> {
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Voip)
                .map_err(|e| PlatformError::Native(Box::new(e)))?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(96_000))
            .map_err(|e| PlatformError::Native(Box::new(e)))?;
        Ok(Self {
            encoder,
            generation: generation.max(1),
            sequence: 0,
            device_position: 0,
            pending: VecDeque::with_capacity(OPUS_FRAMES as usize * 4),
        })
    }

    /// Pushes interleaved 48 kHz stereo PCM16 samples and emits 10 ms Opus packets.
    pub fn push_pcm_48k_stereo(
        &mut self,
        interleaved_s16: &[i16],
    ) -> Result<Vec<AudioPacket>, PlatformError> {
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
                attachment: SESSION_MICROPHONE_ATTACHMENT,
                generation: self.generation,
                sequence: self.sequence,
                frames: OPUS_FRAMES,
                device_position: self.device_position,
                qpc_100ns: 0,
                timestamp_valid: false,
                discontinuity: self.sequence == 1,
                silent: all_zero,
            };
            self.device_position = self.device_position.saturating_add(u64::from(OPUS_FRAMES));
            let mut encoded = vec![0u8; OPUS_BYTES * 2];
            let n = self
                .encoder
                .encode(&frame_buf, &mut encoded)
                .map_err(|e| PlatformError::Native(Box::new(e)))?;
            encoded.truncate(n);
            out.push(AudioPacket::Opus {
                header,
                payload: encoded,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
