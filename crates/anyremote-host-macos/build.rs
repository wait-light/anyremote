fn main() {
    println!("cargo:rerun-if-changed=objc/sck_capture.m");
    println!("cargo:rerun-if-changed=objc/host_helpers.m");

    #[cfg(target_os = "macos")]
    {
        cc::Build::new()
            .file("objc/sck_capture.m")
            .file("objc/host_helpers.m")
            .flag("-fobjc-arc")
            .flag("-Wno-deprecated-declarations")
            .compile("anyremote_sck_capture");

        println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=CoreVideo");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=CoreAudio");
        println!("cargo:rustc-link-lib=framework=AudioToolbox");
    }
}
