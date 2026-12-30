//! Standalone macOS native AppKit `NSWindow` + `CAMetalLayer` verification demo.
//!
//! Run on macOS with:
//! `cargo run -p anyremote-client-macos --example metal_window_demo`

#[cfg(target_os = "macos")]
fn main() {
    use anyremote_client_core::platform::{
        GraphicsPipeline, MappedWindowHost, SurfaceKind, SurfaceSpec, VirtualRectPx,
    };
    use anyremote_client_macos::{MacGraphicsPipeline, MacWindowHost};

    let pipeline = MacGraphicsPipeline;
    let ctx = pipeline.create_context().expect("Metal graphics context");
    let renderer = ctx
        .metal_renderer()
        .expect("Metal device required on macOS")
        .clone();

    let mut host = MacWindowHost::with_native_appkit(renderer);
    let mut presenter = pipeline.create_presenter(&ctx).expect("Metal presenter");

    let spec = SurfaceSpec {
        title: "AnyRemote macOS Metal Preview".into(),
        kind: SurfaceKind::Independent,
        alpha_composed: false,
        no_activate: false,
        initial_bounds: Some(VirtualRectPx::new(200, 200, 1000, 700)),
        frame_caps: None,
    };
    let surface_id = host.create_surface(&spec).expect("create AppKit NSWindow");
    let layer = host
        .surface_metal_layer(surface_id)
        .expect("native CAMetalLayer attached");
    presenter.attach_metal_layer(surface_id, layer);

    println!(
        "Created native AppKit window (id={}, scale={}x, client_px={:?})",
        surface_id.get(),
        host.surface_scale(surface_id).factor(),
        host.surface_client_size_px(surface_id),
    );
    host.destroy_surface(surface_id);
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("metal_window_demo requires macOS");
}
