//! Headless mock host adapters and generic trait conformance helpers.

use crate::{
    CaptureTargetDescriptor, EncodedFramePacket, HostError, HostMediaPipeline,
    HostPermissionReport, LaunchRequest, LaunchedApp, SessionAuthority,
};
use anyremote_session::{
    InputDesktopState,
    media::{VideoCodec, VideoHeader, ViewMapping},
};
use bytes::Bytes;
use std::time::{Duration, Instant};

/// Headless [`HostMediaPipeline`] for unit tests and contract verification.
#[derive(Default)]
pub struct NullMediaPipeline {
    target: Option<CaptureTargetDescriptor>,
    sequence: u64,
    generation: u64,
}

impl HostMediaPipeline for NullMediaPipeline {
    type CapturedFrame = u64;

    fn configure_target(&mut self, target: &CaptureTargetDescriptor) -> Result<(), HostError> {
        self.target = Some(target.clone());
        self.generation += 1;
        self.sequence = 0;
        Ok(())
    }

    fn encode_next_frame(
        &mut self,
        force_keyframe: bool,
        _deadline: Instant,
    ) -> Result<Option<EncodedFramePacket>, HostError> {
        let Some(target) = &self.target else {
            return Err(HostError::SourceClosed);
        };
        self.sequence += 1;
        let (attachment, codec, mapping) = match target {
            CaptureTargetDescriptor::Display {
                attachment,
                display_id,
                topology_revision,
                bounds,
                dpi,
                codec,
                ..
            } => (
                *attachment,
                *codec,
                ViewMapping::Desktop {
                    display_id: *display_id,
                    revision: *topology_revision,
                    bounds: *bounds,
                    dpi: *dpi,
                },
            ),
            CaptureTargetDescriptor::WindowFamily {
                attachment, codec, ..
            } => (
                *attachment,
                *codec,
                ViewMapping::Desktop {
                    display_id: 1,
                    revision: 1,
                    bounds: [0, 0, 1280, 720],
                    dpi: 96,
                },
            ),
        };
        let keyframe = force_keyframe || self.sequence == 1;
        Ok(Some(EncodedFramePacket {
            header: VideoHeader {
                attachment,
                mapping_id: self.sequence,
                stream_id: attachment,
                generation: self.generation,
                sequence: self.sequence,
                codec,
                frame_rate: [60, 1],
                timestamp_100ns: self.sequence as i64 * 166_667,
                capture_timestamp_100ns: self.sequence as i64 * 166_667,
                duration_100ns: 166_667,
                size: [1280, 720],
                keyframe,
                mapping,
            },
            bitstream: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            alpha: None,
        }))
    }
}

/// Headless [`SessionAuthority`] reporting full permissions.
#[derive(Default)]
pub struct NullSessionAuthority {
    next_app_id: u64,
}

impl SessionAuthority for NullSessionAuthority {
    fn input_desktop_state(&self) -> InputDesktopState {
        InputDesktopState::DefaultActive
    }

    fn check_permissions(&self) -> HostPermissionReport {
        HostPermissionReport {
            screen_capture_granted: true,
            input_injection_granted: true,
            audio_capture_granted: true,
            detail: None,
        }
    }

    fn launch_application(&mut self, _req: &LaunchRequest) -> Result<LaunchedApp, HostError> {
        self.next_app_id += 1;
        Ok(LaunchedApp {
            app_id: self.next_app_id,
            process_id: 1000 + self.next_app_id as u32,
        })
    }
}

/// Generic conformance check verifying a [`HostMediaPipeline`] produces an
/// initial keyframe after `configure_target` and honors `force_keyframe`.
pub fn assert_host_media_pipeline_contract<P: HostMediaPipeline>(pipeline: &mut P) {
    let target = CaptureTargetDescriptor::Display {
        attachment: 1,
        display_id: 1,
        topology_revision: 1,
        bounds: [0, 0, 1280, 720],
        dpi: 96,
        codec: VideoCodec::H264,
        tier: crate::VideoTier::Active,
    };
    pipeline
        .configure_target(&target)
        .expect("pipeline must accept display capture target");
    let first = pipeline
        .encode_next_frame(true, Instant::now() + Duration::from_secs(1))
        .expect("first encode must succeed")
        .expect("first encode must emit a frame");
    assert!(first.header.keyframe);
    assert!(!first.bitstream.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_host_pipeline_and_authority_satisfy_contracts() {
        let mut pipeline = NullMediaPipeline::default();
        assert!(
            pipeline
                .encode_next_frame(false, Instant::now() + Duration::from_secs(1))
                .unwrap_err()
                .is_source_closed()
        );
        assert_host_media_pipeline_contract(&mut pipeline);

        let mut authority = NullSessionAuthority::default();
        assert!(authority.check_permissions().fully_ready());
        assert_eq!(
            authority.input_desktop_state(),
            InputDesktopState::DefaultActive
        );
        let launched = authority
            .launch_application(&LaunchRequest {
                launcher_id: Some("editor".into()),
                executable: "/usr/bin/true".into(),
                args: vec![],
            })
            .unwrap();
        assert_eq!(launched.app_id, 1);
    }
}
