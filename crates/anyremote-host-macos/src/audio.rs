//! macOS `AudioCaptureBackend` (CoreAudio Process Tap lifecycle adapter).

use anyremote_host_core::{AudioCaptureBackend, HostError, HostPcmSink};

/// macOS host audio loopback capture backend.
#[derive(Default)]
pub struct MacAudioCaptureBackend {
    active_pid: Option<u32>,
    session_active: bool,
    sink: Option<Box<dyn HostPcmSink>>,
}

impl MacAudioCaptureBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_capturing(&self) -> bool {
        self.session_active || self.active_pid.is_some()
    }
}

impl AudioCaptureBackend for MacAudioCaptureBackend {
    fn start_app_loopback(
        &mut self,
        process_id: u32,
        sink: Box<dyn HostPcmSink>,
    ) -> Result<(), HostError> {
        self.active_pid = Some(process_id);
        self.session_active = false;
        self.sink = Some(sink);
        Ok(())
    }

    fn start_session_loopback(&mut self, sink: Box<dyn HostPcmSink>) -> Result<(), HostError> {
        self.active_pid = None;
        self.session_active = true;
        self.sink = Some(sink);
        Ok(())
    }

    fn stop(&mut self) {
        self.active_pid = None;
        self.session_active = false;
        self.sink = None;
    }
}
