fn main() {
    println!("cargo:rerun-if-changed=objc/file_promise.m");

    #[cfg(target_os = "macos")]
    {
        cc::Build::new()
            .file("objc/file_promise.m")
            .flag("-fobjc-arc")
            .flag("-Wno-deprecated-declarations")
            .compile("anyremote_client_file_promise");

        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=UniformTypeIdentifiers");
    }
}
