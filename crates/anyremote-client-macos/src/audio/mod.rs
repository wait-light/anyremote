//! macOS `AudioOutputBackend` and `AudioInputBackend` backed by CoreAudio /
//! `AudioToolbox` (`AudioQueue`), with lock-free SPSC decoupling between
//! realtime CoreAudio callbacks and off-thread WSOLA pacing / Opus10 encoding,
//! automatic idle stop/pause (0% idle CPU), real CoreAudio input device
//! enumeration/selection, and default-device route-change hotplug recovery.

#![cfg(target_os = "macos")]

mod hal;
pub mod pipeline;
pub mod routes;
mod spsc;

pub use pipeline::{AudioPlaybackSink, AudioReorder, AudioStreamDecoder, MacAudioReceiver};
pub use routes::MacAudioRoutes;

use anyremote_audio_pipeline::{
    AdaptivePacer, CAPACITY_FRAMES, Opus10Packetizer, PcmQueue, apply_tail_fade_out,
    pcm_i16_is_silent,
};
use anyremote_client_core::platform::{
    AudioDeviceInfo, AudioInputBackend, AudioOutputBackend, PcmCaptureSink, PlatformError,
};
use anyremote_session::audio::{AudioPacket, AudioProfile, SESSION_MICROPHONE_ATTACHMENT};
use hal::{
    CoreAudioPropertyWatcher, K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE,
    K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE, K_AUDIO_HARDWARE_PROPERTY_DEVICES,
    enumerate_input_devices, set_audio_queue_device,
};
use spsc::SpscStereoRing;
use std::{
    collections::VecDeque,
    ffi::c_void,
    fmt, ptr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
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
/// Target frames kept pre-paced inside the lock-free SPSC ring (~20 ms = 2 quanta)
/// so CoreAudio callbacks never starve while keeping total end-to-end latency tight.
const OUTPUT_SPSC_TARGET_FRAMES: usize = QUEUE_BUFFER_FRAMES * 2;
/// Stop/pause CoreAudio after 15 s of sustained drained silence so idle sessions
/// incur zero 100 Hz `coreaudiod` wakeups (matches Windows WASAPI `IDLE_STOP_DELAY`).
const DEFAULT_IDLE_PAUSE_DURATION: Duration = Duration::from_secs(15);
/// Maximum queued incoming PCM chunks awaiting the pacing worker (~400 ms).
const MAX_OUTPUT_INBOX_CHUNKS: usize = 40;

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

fn stereo_48k_s16_format() -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        m_sample_rate: SAMPLE_RATE,
        m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        m_format_flags: K_AUDIO_FORMAT_FLAG_S16_PACKED,
        m_bytes_per_packet: BYTES_PER_FRAME,
        m_frames_per_packet: 1,
        m_bytes_per_frame: BYTES_PER_FRAME,
        m_channels_per_frame: CHANNELS,
        m_bits_per_channel: BITS_PER_CHANNEL,
        m_reserved: 0,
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

    fn is_drained(&self) -> bool {
        self.queue.frames() == 0 && self.pacer.pending_frames() == 0
    }

    /// Returns `Some(wait)` while cold-start or underrun rebuffering is still
    /// accumulating frames, so the worker waits without pre-stuffing artificial
    /// silence into the lock-free SPSC ring ahead of real audio.
    fn prebuffer_wait(&mut self, now: Instant) -> Option<Duration> {
        if !(self.cold_starting || self.pacer.is_rebuffering()) {
            return None;
        }
        let queued = self
            .queue
            .frames()
            .saturating_add(self.pacer.pending_frames());
        match self.pacer.check_prebuffer(queued, CAPACITY_FRAMES, now) {
            Ok(()) => {
                self.cold_starting = false;
                None
            }
            Err(wait) => wait,
        }
    }

    fn push_interleaved(&mut self, interleaved_s16: &[i16], now: Instant) {
        if interleaved_s16.len() < 2 {
            return;
        }
        self.pacer.observe_arrival(now);
        self.queue.push_interleaved(interleaved_s16);
    }

    #[cfg(test)]
    fn fill_next_quantum(&mut self, muted: bool, now: Instant) -> &[[i16; 2]; QUEUE_BUFFER_FRAMES] {
        self.fill_next_quantum_with_padding(muted, AUDIO_QUEUE_PADDING_FRAMES, now)
    }

    fn fill_next_quantum_with_padding(
        &mut self,
        muted: bool,
        padding_frames: u32,
        now: Instant,
    ) -> &[[i16; 2]; QUEUE_BUFFER_FRAMES] {
        if muted {
            self.scratch.fill([0, 0]);
            if !self.is_drained() {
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

        let produced = self
            .pacer
            .pull_into(&mut self.queue, padding_frames, &mut self.scratch);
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

        if !self.pacer.on_empty_ring() && self.is_drained() {
            // Stream drained cleanly after trailing silence; re-arm cold start
            // prebuffer so the next sound burst accumulates 40 ms cleanly.
            self.cold_starting = true;
        }
        &self.scratch
    }
}

/// Realtime-only shared state accessed by `audio_output_callback`.
/// Contains ZERO mutexes and ZERO heap allocations.
struct OutputRtState {
    spsc: SpscStereoRing,
    muted: AtomicBool,
    stopping: AtomicBool,
}

/// Hard realtime CoreAudio output callback: lock-free SPSC pop + memcpy only.
/// Never locks a mutex, never allocates, and never executes WSOLA.
unsafe extern "C" fn audio_output_callback(
    user_data: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if user_data.is_null() || buffer.is_null() {
        return;
    }
    // SAFETY: `user_data` points to `Arc::into_raw(OutputRtState)` kept alive until
    // `AudioQueueStop(..., 1)` + `AudioQueueDispose(..., 1)` complete.
    let rt = unsafe { &*(user_data as *const OutputRtState) };
    if rt.stopping.load(Ordering::Acquire) {
        return;
    }

    let mut frames = [[0i16; 2]; QUEUE_BUFFER_FRAMES];
    if !rt.muted.load(Ordering::Acquire) {
        let popped = rt.spsc.pop_slice(&mut frames);
        if popped < QUEUE_BUFFER_FRAMES {
            frames[popped..].fill([0, 0]);
        }
    }

    // SAFETY: `buffer` is an owned AudioQueueBuffer with capacity `QUEUE_BUFFER_BYTES`
    // and `frames` is a contiguous 480-frame little-endian stereo S16 array (1920 bytes).
    unsafe {
        ptr::copy_nonoverlapping(
            frames.as_ptr().cast::<u8>(),
            (*buffer).m_audio_data.cast::<u8>(),
            QUEUE_BUFFER_BYTES as usize,
        );
        (*buffer).m_audio_data_byte_size = QUEUE_BUFFER_BYTES;
        let _ = AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null());
    }
}

struct OwnedOutputQueue {
    queue: AudioQueueRef,
    buffers: [AudioQueueBufferRef; NUM_QUEUE_BUFFERS],
    rt: Arc<OutputRtState>,
    user_data_ptr: *const OutputRtState,
    running: bool,
}

// SAFETY: `OwnedOutputQueue` is exclusively owned by a single thread at a time
// and `AudioQueue` API calls serialize queue lifecycle safely across threads.
unsafe impl Send for OwnedOutputQueue {}

impl OwnedOutputQueue {
    fn create(muted: bool) -> Result<Self, PlatformError> {
        let format = stereo_48k_s16_format();
        let rt = Arc::new(OutputRtState {
            spsc: SpscStereoRing::new(),
            muted: AtomicBool::new(muted),
            stopping: AtomicBool::new(true),
        });
        let user_data_ptr = Arc::into_raw(rt.clone());
        let mut queue: AudioQueueRef = ptr::null_mut();

        // SAFETY: `format` and `user_data_ptr` remain valid; CoreAudio invokes
        // `audio_output_callback` on its internal realtime thread.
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
        if status != 0 || queue.is_null() {
            // SAFETY: Reclaim `Arc` on creation failure.
            unsafe { drop(Arc::from_raw(user_data_ptr)) };
            check_audio("AudioQueueNewOutput", status)?;
        }

        // Allocate 4 10 ms buffers up front; defer enqueue & `AudioQueueStart`
        // until audio is ready so idle/disconnected sessions keep CoreAudio's
        // hardware IOProc completely stopped (0% wakeups).
        let mut buffers = [ptr::null_mut(); NUM_QUEUE_BUFFERS];
        // SAFETY: `queue` is a valid `AudioQueueRef`.
        unsafe {
            for slot in &mut buffers {
                let mut buf: AudioQueueBufferRef = ptr::null_mut();
                let alloc_st = AudioQueueAllocateBuffer(queue, QUEUE_BUFFER_BYTES, &mut buf);
                if alloc_st != 0 || buf.is_null() {
                    let _ = AudioQueueDispose(queue, 1);
                    drop(Arc::from_raw(user_data_ptr));
                    check_audio("AudioQueueAllocateBuffer", alloc_st)?;
                }
                *slot = buf;
            }
        }

        Ok(Self {
            queue,
            buffers,
            rt,
            user_data_ptr,
            running: false,
        })
    }

    fn start(&mut self) -> Result<(), PlatformError> {
        if self.running {
            return Ok(());
        }
        self.rt.stopping.store(false, Ordering::Release);
        // SAFETY: `self.queue` is stopped and owns all `self.buffers`; prime
        // fresh zeroed buffers so stale pre-mute/pre-reset audio can never replay.
        unsafe {
            for &buf in &self.buffers {
                ptr::write_bytes((*buf).m_audio_data, 0, QUEUE_BUFFER_BYTES as usize);
                (*buf).m_audio_data_byte_size = QUEUE_BUFFER_BYTES;
                let enq_st = AudioQueueEnqueueBuffer(self.queue, buf, 0, ptr::null());
                if enq_st != 0 {
                    self.rt.stopping.store(true, Ordering::Release);
                    let _ = AudioQueueStop(self.queue, 1);
                    check_audio("AudioQueueEnqueueBuffer", enq_st)?;
                }
            }
            let status = AudioQueueStart(self.queue, ptr::null());
            if status != 0 {
                self.rt.stopping.store(true, Ordering::Release);
                let _ = AudioQueueStop(self.queue, 1);
                check_audio("AudioQueueStart", status)?;
            }
        }
        self.running = true;
        Ok(())
    }

    fn pause(&mut self) {
        if self.running {
            // Stop immediately & flush CoreAudio buffers so:
            // 1. Hardware IOProc releases completely (0% `coreaudiod` wakeups),
            // 2. Zero stale audio replays on unmute/reset/reconnect, and
            // 3. No callback can race with `spsc.reset_when_stopped()`.
            self.rt.stopping.store(true, Ordering::Release);
            // SAFETY: Synchronous stop joins any in-flight callbacks before returning.
            unsafe {
                let _ = AudioQueueStop(self.queue, 1);
            }
            self.running = false;
            self.rt.spsc.reset_when_stopped();
        }
    }
}

impl Drop for OwnedOutputQueue {
    fn drop(&mut self) {
        self.rt.stopping.store(true, Ordering::Release);
        // SAFETY: Immediate stop & dispose guarantees no further callbacks fire
        // before reclaiming `user_data_ptr`.
        unsafe {
            let _ = AudioQueueStop(self.queue, 1);
            let _ = AudioQueueDispose(self.queue, 1);
            drop(Arc::from_raw(self.user_data_ptr));
        }
    }
}

trait OutputQueueDriver: Send + 'static {
    fn rt(&self) -> &Arc<OutputRtState>;
    fn is_running(&self) -> bool;
    fn start(&mut self) -> Result<(), PlatformError>;
    fn pause(&mut self);
    fn rebuild(&mut self, muted: bool) -> Result<(), PlatformError>;
}

impl OutputQueueDriver for OwnedOutputQueue {
    fn rt(&self) -> &Arc<OutputRtState> {
        &self.rt
    }

    fn is_running(&self) -> bool {
        self.running
    }

    fn start(&mut self) -> Result<(), PlatformError> {
        OwnedOutputQueue::start(self)
    }

    fn pause(&mut self) {
        OwnedOutputQueue::pause(self);
    }

    fn rebuild(&mut self, muted: bool) -> Result<(), PlatformError> {
        let rebuilt = OwnedOutputQueue::create(muted)?;
        *self = rebuilt;
        Ok(())
    }
}

struct OutputInbox {
    pcm: VecDeque<(Instant, Vec<i16>)>,
    reset_requested: bool,
    muted: bool,
    shutdown: bool,
}

struct OutputControl {
    inbox: Mutex<OutputInbox>,
    cvar: Condvar,
    running: AtomicBool,
    muted: AtomicBool,
    route_changed: Arc<AtomicBool>,
}

/// Real macOS 48 kHz stereo S16LE audio playback backend via `AudioQueue` with
/// lock-free SPSC realtime decoupling, off-thread adaptive WSOLA jitter pacing,
/// automatic idle pause (0% idle CPU), and CoreAudio route-change recovery.
pub struct MacAudioOutput {
    control: Arc<OutputControl>,
    _route_watcher: Option<CoreAudioPropertyWatcher>,
    worker: Option<JoinHandle<()>>,
}

// SAFETY: `MacAudioOutput` communicates with its dedicated audio worker exclusively
// through `Arc<OutputControl>` and owns the HAL watcher + worker `JoinHandle`.
unsafe impl Send for MacAudioOutput {}

impl MacAudioOutput {
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_idle_timeout(DEFAULT_IDLE_PAUSE_DURATION)
    }

    pub(crate) fn with_idle_timeout(idle_pause_duration: Duration) -> Result<Self, PlatformError> {
        // Validate that CoreAudio can create an output queue synchronously on init.
        let initial_queue = OwnedOutputQueue::create(false)?;
        Self::from_driver(initial_queue, idle_pause_duration, true)
    }

    fn from_driver<D: OutputQueueDriver>(
        initial_queue: D,
        idle_pause_duration: Duration,
        watch_hal: bool,
    ) -> Result<Self, PlatformError> {
        let control = Arc::new(OutputControl {
            inbox: Mutex::new(OutputInbox {
                pcm: VecDeque::with_capacity(MAX_OUTPUT_INBOX_CHUNKS),
                reset_requested: false,
                muted: false,
                shutdown: false,
            }),
            cvar: Condvar::new(),
            running: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            route_changed: Arc::new(AtomicBool::new(false)),
        });

        let route_watcher = if watch_hal {
            let wake_ctrl = control.clone();
            Some(CoreAudioPropertyWatcher::start(
                &[K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE],
                control.route_changed.clone(),
                Some(Box::new(move || {
                    wake_ctrl.cvar.notify_one();
                })),
            ))
        } else {
            None
        };

        let worker_ctrl = control.clone();
        let worker = thread::Builder::new()
            .name("anyremote-mac-audio-out".into())
            .spawn(move || {
                run_output_worker(initial_queue, worker_ctrl, idle_pause_duration);
            })
            .map_err(PlatformError::native)?;

        Ok(Self {
            control,
            _route_watcher: route_watcher,
            worker: Some(worker),
        })
    }

    /// Returns `true` while CoreAudio's output queue is actively running.
    pub fn is_running(&self) -> bool {
        self.control.running.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn trigger_route_change_for_test(&self) {
        self.control.route_changed.store(true, Ordering::Release);
        self.control.cvar.notify_one();
    }

    /// Clears queued audio, pauses CoreAudio idle wakeups, and re-arms
    /// cold-start prebuffering cleanly.
    pub fn reset(&mut self) {
        let mut inbox = self.control.inbox.lock().unwrap_or_else(|e| e.into_inner());
        inbox.pcm.clear();
        inbox.reset_requested = true;
        drop(inbox);
        self.control.cvar.notify_one();
    }
}

fn run_output_worker<D: OutputQueueDriver>(
    mut queue: D,
    control: Arc<OutputControl>,
    idle_pause_duration: Duration,
) {
    let mut output_buf = OutputBuffer::new();
    let mut last_active_at = Instant::now();
    let mut prebuffer_sleep: Option<Duration> = None;

    loop {
        let (pending_chunks, reset_requested, muted, shutdown) = {
            let mut inbox = control.inbox.lock().unwrap_or_else(|e| e.into_inner());
            let no_pending_ctrl = inbox.pcm.is_empty()
                && !inbox.reset_requested
                && !inbox.shutdown
                && !control.route_changed.load(Ordering::Acquire);
            if no_pending_ctrl {
                if let Some(wait) = prebuffer_sleep.take() {
                    let (guard, _) = control
                        .cvar
                        .wait_timeout(inbox, wait.min(Duration::from_millis(5)))
                        .unwrap_or_else(|e| e.into_inner());
                    inbox = guard;
                } else if !queue.is_running() && output_buf.is_drained() {
                    // Idle & stopped: sleep indefinitely with zero 100 Hz wakeups.
                    inbox = control.cvar.wait(inbox).unwrap_or_else(|e| e.into_inner());
                } else if queue.is_running()
                    && (queue.rt().spsc.len() >= OUTPUT_SPSC_TARGET_FRAMES
                        || output_buf.is_drained())
                {
                    let wait = if output_buf.is_drained() {
                        Duration::from_millis(25)
                    } else {
                        Duration::from_millis(5)
                    };
                    let (guard, _) = control
                        .cvar
                        .wait_timeout(inbox, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    inbox = guard;
                }
            } else {
                prebuffer_sleep = None;
            }
            let chunks: Vec<(Instant, Vec<i16>)> = inbox.pcm.drain(..).collect();
            let reset = std::mem::take(&mut inbox.reset_requested);
            let muted = inbox.muted;
            let shutdown = inbox.shutdown;
            (chunks, reset, muted, shutdown)
        };

        if shutdown {
            break;
        }

        queue.rt().muted.store(muted, Ordering::Release);

        if reset_requested || muted {
            queue.pause();
            control.running.store(false, Ordering::Release);
            output_buf.reset();
            prebuffer_sleep = None;
            if muted {
                continue;
            }
        }

        if control.route_changed.swap(false, Ordering::AcqRel) {
            let was_running = queue.is_running();
            queue.pause();
            control.running.store(false, Ordering::Release);
            match queue.rebuild(muted) {
                Ok(()) => {
                    output_buf.cold_starting = true;
                    if was_running && !muted && queue.start().is_ok() {
                        control.running.store(true, Ordering::Release);
                    }
                }
                Err(err) => {
                    eprintln!("[anyremote-client-macos] audio output rebuild failed: {err:?}");
                }
            }
        }

        let now = Instant::now();
        for (at, chunk) in pending_chunks {
            if !pcm_i16_is_silent(&chunk) {
                last_active_at = now;
            }
            output_buf.push_interleaved(&chunk, at);
        }

        if !output_buf.is_drained() && !muted {
            if let Some(wait) = output_buf.prebuffer_wait(Instant::now()) {
                // Accumulating initial 40 ms prebuffer (or underrun rebuffer):
                // avoid stuffing artificial silence into SPSC ahead of real audio.
                prebuffer_sleep = Some(wait);
                continue;
            }
            if !queue.is_running() {
                last_active_at = Instant::now();
                match queue.start() {
                    Ok(()) => control.running.store(true, Ordering::Release),
                    Err(err) => {
                        // If the current output device vanished (e.g. AirPods unplugged
                        // right before HAL notification fired), rebuild once and retry.
                        if queue.rebuild(muted).is_ok() && queue.start().is_ok() {
                            control.running.store(true, Ordering::Release);
                        } else {
                            eprintln!("[anyremote-client-macos] AudioQueueStart failed: {err:?}");
                        }
                    }
                }
            }
        }

        if !queue.is_running() {
            continue;
        }

        while !output_buf.is_drained() && queue.rt().spsc.len() < OUTPUT_SPSC_TARGET_FRAMES {
            if let Some(wait) = output_buf.prebuffer_wait(Instant::now()) {
                prebuffer_sleep = Some(wait);
                break;
            }
            let padding = AUDIO_QUEUE_PADDING_FRAMES.saturating_add(queue.rt().spsc.len() as u32);
            let frames = output_buf.fill_next_quantum_with_padding(muted, padding, Instant::now());
            let has_signal = frames
                .iter()
                .any(|&[l, r]| l.unsigned_abs() > 4 || r.unsigned_abs() > 4);
            let pushed = queue.rt().spsc.push_slice(frames);
            if has_signal || !output_buf.is_drained() {
                last_active_at = Instant::now();
            }
            if pushed < QUEUE_BUFFER_FRAMES {
                break;
            }
        }

        if output_buf.is_drained()
            && queue.rt().spsc.len() == 0
            && Instant::now().saturating_duration_since(last_active_at) >= idle_pause_duration
        {
            queue.pause();
            control.running.store(false, Ordering::Release);
            output_buf.pacer.on_idle_stop();
            output_buf.cold_starting = true;
        }
    }

    queue.pause();
    control.running.store(false, Ordering::Release);
}

impl AudioOutputBackend for MacAudioOutput {
    fn write_pcm(&mut self, interleaved_s16: &[i16]) -> Result<(), PlatformError> {
        if self.control.muted.load(Ordering::Acquire) || interleaved_s16.len() < 2 {
            return Ok(());
        }
        let mut inbox = self.control.inbox.lock().unwrap_or_else(|e| e.into_inner());
        while inbox.pcm.len() >= MAX_OUTPUT_INBOX_CHUNKS {
            inbox.pcm.pop_front();
        }
        inbox
            .pcm
            .push_back((Instant::now(), interleaved_s16.to_vec()));
        drop(inbox);
        self.control.cvar.notify_one();
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.control.muted.store(muted, Ordering::Release);
        let mut inbox = self.control.inbox.lock().unwrap_or_else(|e| e.into_inner());
        inbox.muted = muted;
        if muted {
            inbox.pcm.clear();
            inbox.reset_requested = true;
        }
        drop(inbox);
        self.control.cvar.notify_one();
    }
}

impl AudioPlaybackSink for MacAudioOutput {
    fn reset_buffer(&mut self) {
        self.reset();
    }
}

impl Drop for MacAudioOutput {
    fn drop(&mut self) {
        {
            let mut inbox = self.control.inbox.lock().unwrap_or_else(|e| e.into_inner());
            inbox.shutdown = true;
        }
        self.control.cvar.notify_one();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Realtime-only shared state accessed by `audio_queue_input_callback`.
/// Contains ZERO mutexes and ZERO heap allocations.
struct InputRtState {
    spsc: SpscStereoRing,
    stopping: AtomicBool,
}

/// Hard realtime CoreAudio input callback: lock-free SPSC push only.
/// Never locks a mutex, never allocates, and never runs Opus encoding.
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
    // SAFETY: `in_user_data` points to `Arc::into_raw(InputRtState)` valid until
    // `AudioQueueStop(..., 1)` + `AudioQueueDispose(..., 1)` complete.
    let rt = unsafe { &*(in_user_data as *const InputRtState) };
    if rt.stopping.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: `in_buffer` is a valid CoreAudio input buffer filled by AudioQueue.
    unsafe {
        let buf = &*in_buffer;
        let sample_count = (buf.m_audio_data_byte_size as usize) / 2;
        if !buf.m_audio_data.is_null() && sample_count >= 2 {
            let pcm = std::slice::from_raw_parts(buf.m_audio_data.cast::<i16>(), sample_count);
            let mut stack_frames = [[0i16; 2]; QUEUE_BUFFER_FRAMES];
            let mut offset = 0usize;
            let pairs = pcm.len() / 2;
            while offset < pairs {
                let n = (pairs - offset).min(QUEUE_BUFFER_FRAMES);
                for (i, dst) in stack_frames[..n].iter_mut().enumerate() {
                    let base = (offset + i) * 2;
                    *dst = [pcm[base], pcm[base + 1]];
                }
                let _ = rt.spsc.push_slice(&stack_frames[..n]);
                offset += n;
            }
        }
        let _ = AudioQueueEnqueueBuffer(in_aq, in_buffer, 0, ptr::null());
    }
}

struct OwnedInputQueue {
    queue: AudioQueueRef,
    rt: Arc<InputRtState>,
    user_data_ptr: *const InputRtState,
}

// SAFETY: `OwnedInputQueue` is exclusively owned by the capture worker thread
// and `AudioQueueStop`/`Dispose` join CoreAudio callbacks before dropping.
unsafe impl Send for OwnedInputQueue {}

impl OwnedInputQueue {
    fn create_and_start(device_uid: Option<&str>) -> Result<Self, PlatformError> {
        let format = stereo_48k_s16_format();
        let rt = Arc::new(InputRtState {
            spsc: SpscStereoRing::new(),
            stopping: AtomicBool::new(false),
        });
        let user_data_ptr = Arc::into_raw(rt.clone());
        let mut queue: AudioQueueRef = ptr::null_mut();

        // SAFETY: Standard CoreAudio `AudioQueueNewInput` + optional device binding
        // + allocate + enqueue + start.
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

        if let Some(uid) = device_uid {
            let bind_st = set_audio_queue_device(queue, uid);
            if bind_st != 0 {
                eprintln!(
                    "[anyremote-client-macos] AudioQueueSetProperty(CurrentDevice={uid}) returned OSStatus {bind_st}; falling back to default input"
                );
            }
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

        Ok(Self {
            queue,
            rt,
            user_data_ptr,
        })
    }
}

impl Drop for OwnedInputQueue {
    fn drop(&mut self) {
        self.rt.stopping.store(true, Ordering::Release);
        // SAFETY: Stop & dispose guarantee no further input callbacks fire before
        // freeing `user_data_ptr`.
        unsafe {
            let _ = AudioQueueStop(self.queue, 1);
            let _ = AudioQueueDispose(self.queue, 1);
            drop(Arc::from_raw(self.user_data_ptr));
        }
    }
}

struct ActiveInputSession {
    stop: Arc<AtomicBool>,
    _route_watcher: CoreAudioPropertyWatcher,
    worker: Option<JoinHandle<()>>,
}

impl Drop for ActiveInputSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// macOS microphone input backend powered by CoreAudio `AudioQueueNewInput`
/// (48 kHz stereo S16LE, 10 ms buffers) with lock-free SPSC capture offload,
/// real CoreAudio device enumeration/selection, and hotplug route recovery.
#[derive(Default)]
pub struct MacAudioInput {
    active: Option<ActiveInputSession>,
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
        Ok(enumerate_input_devices())
    }

    fn start_capture(
        &mut self,
        device_id: Option<&str>,
        mut sink: Box<dyn PcmCaptureSink>,
    ) -> Result<(), PlatformError> {
        self.stop_capture();
        let selected_uid = device_id
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != "default")
            .map(str::to_owned);
        let initial_queue = OwnedInputQueue::create_and_start(selected_uid.as_deref())?;

        let stop = Arc::new(AtomicBool::new(false));
        let route_changed = Arc::new(AtomicBool::new(false));
        let route_watcher = CoreAudioPropertyWatcher::start(
            &[
                K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE,
                K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            ],
            route_changed.clone(),
            None,
        );

        let stop_bg = stop.clone();
        let worker = thread::Builder::new()
            .name("anyremote-mac-audio-in".into())
            .spawn(move || {
                let mut active_queue = Some(initial_queue);
                let mut frames = [[0i16; 2]; QUEUE_BUFFER_FRAMES];
                let mut interleaved = [0i16; QUEUE_BUFFER_FRAMES * 2];

                while !stop_bg.load(Ordering::Acquire) {
                    if route_changed.swap(false, Ordering::AcqRel) {
                        // Drop & dispose the old AudioQueue BEFORE opening the
                        // replacement so Bluetooth HFP / exclusive input devices
                        // never contend with two concurrent capture queues.
                        active_queue.take();
                        match OwnedInputQueue::create_and_start(selected_uid.as_deref()) {
                            Ok(rebuilt) => {
                                active_queue = Some(rebuilt);
                            }
                            Err(err) => {
                                sink.on_device_error(err);
                            }
                        }
                    }

                    let mut drained_any = false;
                    if let Some(queue) = active_queue.as_ref() {
                        loop {
                            let n = queue.rt.spsc.pop_slice(&mut frames);
                            if n == 0 {
                                break;
                            }
                            drained_any = true;
                            for (i, &[l, r]) in frames[..n].iter().enumerate() {
                                interleaved[i * 2] = l;
                                interleaved[i * 2 + 1] = r;
                            }
                            sink.on_pcm_48k_stereo(&interleaved[..n * 2]);
                        }
                    }

                    if !drained_any {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            })
            .map_err(PlatformError::native)?;

        self.active = Some(ActiveInputSession {
            stop,
            _route_watcher: route_watcher,
            worker: Some(worker),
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

/// Stateful 48 kHz stereo 10 ms Opus10 CBR / PCM encoder for macOS microphone
/// uplink (`SESSION_MICROPHONE_ATTACHMENT`), backed by `anyremote-audio-pipeline`.
pub struct MacOpusEncoder {
    packetizer: Opus10Packetizer,
}

impl MacOpusEncoder {
    pub fn new(generation: u64) -> Result<Self, PlatformError> {
        Self::with_profile(generation, AudioProfile::Opus10)
    }

    pub fn with_profile(generation: u64, profile: AudioProfile) -> Result<Self, PlatformError> {
        let packetizer =
            Opus10Packetizer::new(SESSION_MICROPHONE_ATTACHMENT, generation.max(1), profile)
                .map_err(|e| PlatformError::Native(e.into()))?;
        Ok(Self { packetizer })
    }

    /// Pushes interleaved 48 kHz stereo PCM16 samples and emits strictly
    /// validated 10 ms `Opus10` CBR (240-byte) or `Pcm` packets.
    pub fn push_pcm_48k_stereo(
        &mut self,
        interleaved_s16: &[i16],
    ) -> Result<Vec<AudioPacket>, PlatformError> {
        self.packetizer
            .push_pcm_48k_stereo(interleaved_s16, 0, false)
            .map_err(|e| PlatformError::Native(e.into()))
    }
}

#[cfg(test)]
mod tests;
