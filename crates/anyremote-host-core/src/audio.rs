//! Host-side process/session loopback audio capture traits (`48 kHz / stereo / S16LE`).

use crate::HostError;

/// Zero-allocation PCM callback sink invoked on the host audio capture thread.
pub trait HostPcmSink: Send + 'static {
    fn on_pcm_48k_stereo(&mut self, interleaved_s16: &[i16], qpc_100ns: u64, silent: bool);
    fn on_capture_error(&mut self, err: HostError);
}

/// Process-level or session-wide host audio loopback capture backend.
///
/// - Windows: WASAPI Process Loopback (`anyremote-windows-audio`)
/// - macOS: CoreAudio Process Tap (`CATapDescription`)
/// - Linux: PipeWire per-client capture
pub trait AudioCaptureBackend: Send + 'static {
    fn start_app_loopback(
        &mut self,
        process_id: u32,
        sink: Box<dyn HostPcmSink>,
    ) -> Result<(), HostError>;

    fn start_session_loopback(&mut self, sink: Box<dyn HostPcmSink>) -> Result<(), HostError>;

    fn stop(&mut self);
}
