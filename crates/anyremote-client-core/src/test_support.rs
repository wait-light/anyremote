use anyremote_session::{Geometry, WindowInfo, media::VideoHeader};

pub fn header(mapping: u64, revision: u64) -> VideoHeader {
    VideoHeader {
        mapping: anyremote_session::media::ViewMapping::Window {
            window_id: 20,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: revision,
                window: [0, 0, 100, 100],
                client: [0, 0, 100, 100],
                capture_origin: [0, 0],
            },
            surfaces: vec![anyremote_session::media::SurfaceMapping {
                window_id: 20,
                geometry: Geometry {
                    position_revision: 1,
                    layout_revision: 1,
                    input_revision: revision,
                    window: [0, 0, 100, 100],
                    client: [0, 0, 100, 100],
                    capture_origin: [0, 0],
                },
                enabled: true,
                foreground: true,
                capture_timestamp_100ns: 1,
            }],
        },
        attachment: 10,
        mapping_id: mapping,

        stream_id: 10,
        generation: 1,
        sequence: mapping,
        size: [100, 100],
        frame_rate: [60, 1],
        timestamp_100ns: mapping as i64,
        capture_timestamp_100ns: mapping as i64,
        duration_100ns: 1,
        keyframe: true,
        codec: anyremote_session::media::VideoCodec::H264,
    }
}
pub fn window(foreground: bool, revision: u64) -> WindowInfo {
    WindowInfo {
        window_id: 20,
        app_id: 1,
        role: anyremote_session::WindowRole::Independent,
        parent_window_id: None,
        title: "fixture".into(),
        app_name: None,
        app_group_id: None,
        process_id: 1,
        process_start_time: None,
        dpi: 96,
        monitor_dpi: 96,
        frame: None,
        mode: None,
        transient_popup: false,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
        geometry: header(1, revision).mapping.window().unwrap().1.clone(),
        visible: true,
        enabled: true,
        minimized: false,
        foreground,
    }
}

pub fn surfaces(header: &mut VideoHeader) -> &mut Vec<anyremote_session::media::SurfaceMapping> {
    let anyremote_session::media::ViewMapping::Window { surfaces, .. } = &mut header.mapping else {
        panic!("window fixture expected")
    };
    surfaces
}
pub fn geometry(header: &mut VideoHeader) -> &mut Geometry {
    let anyremote_session::media::ViewMapping::Window { geometry, .. } = &mut header.mapping else {
        panic!("window fixture expected")
    };
    geometry
}
