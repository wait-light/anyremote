//! Platform-neutral host orchestration traits, cross-process serializable
//! capture target descriptors, structured host errors, and media scheduling.

pub mod audio;
pub mod authority;
pub mod error;
pub mod media;
pub mod observer;
pub mod testing;
pub mod text;

pub use audio::{AudioCaptureBackend, HostPcmSink};
pub use authority::{HostPermissionReport, LaunchRequest, LaunchedApp, SessionAuthority};
pub use error::{BoxError, HostError};
pub use media::{
    CaptureTargetDescriptor, EncodedFramePacket, HostMediaPipeline, StaticRefinement, VideoTier,
};
pub use observer::{DesktopObservationEvent, DesktopObserver, ObservedDisplay, ObservedWindow};
pub use text::{RemoteTextHost, TextOutcome};
