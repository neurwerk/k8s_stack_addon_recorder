fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && std::env::var_os("CARGO_FEATURE_DIRECT_TRANSCRIPTION").is_some()
    {
        println!("cargo:rerun-if-changed=macos/network-access.m");
        cc::Build::new()
            .file("macos/network-access.m")
            .flag("-fobjc-arc")
            .compile("network_access");
        println!("cargo:rustc-link-lib=framework=Network");
    }
    tauri_build::build()
}
