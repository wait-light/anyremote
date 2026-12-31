//! Live macOS host probe verifying real Screen Recording / Accessibility permissions,
//! CoreGraphics display & window enumeration, and VideoToolbox H.264 hardware encoding.
//!
//! Run on macOS with:
//! `cargo run -p anyremote-host-macos --example macos_host_probe`

use anyremote_host_core::{
    CaptureTargetDescriptor, DesktopObserver, HostMediaPipeline, SessionAuthority, VideoTier,
};
use anyremote_host_macos::{MacDesktopObserver, MacHostMediaPipeline, MacSessionAuthority};
use anyremote_session::media::VideoCodec;
use std::time::{Duration, Instant};

fn main() {
    let authority = MacSessionAuthority::new();
    let perms = authority.check_permissions();
    let desktop_state = authority.input_desktop_state();
    println!("macOS host desktop state: {desktop_state:?}");
    println!(
        "macOS host permissions: screen_capture={}, input_injection={}, audio_capture={}",
        perms.screen_capture_granted, perms.input_injection_granted, perms.audio_capture_granted
    );

    let observer = MacDesktopObserver::new();
    let displays = observer.snapshot_displays().expect("enumerate displays");
    let windows = observer.snapshot_windows().expect("enumerate windows");
    println!(
        "Observed {} active display(s) and {} visible window(s):",
        displays.len(),
        windows.len()
    );
    for d in &displays {
        println!(
            "  - display_id={} primary={} bounds={:?} dpi={} ({})",
            d.info.display_id, d.info.primary, d.info.bounds, d.info.dpi, d.info.name
        );
    }

    let mut pipeline = MacHostMediaPipeline::new();
    let target = CaptureTargetDescriptor::Display {
        attachment: 1,
        display_id: displays.first().map_or(1, |d| d.info.display_id),
        topology_revision: 1,
        bounds: [0, 0, 1280, 720],
        dpi: 192,
        codec: VideoCodec::H264,
        tier: VideoTier::Active,
    };
    pipeline
        .configure_target(&target)
        .expect("configure VideoToolbox H.264 pipeline");
    let packet = pipeline
        .encode_next_frame(true, Instant::now() + Duration::from_secs(2))
        .expect("encode frame")
        .expect("IDR frame emitted");
    println!(
        "VideoToolbox H.264 hardware encode OK: size={:?}, keyframe={}, bytes={}",
        packet.header.size,
        packet.header.keyframe,
        packet.bitstream.len()
    );
}
