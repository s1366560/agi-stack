//! Build script for `agistack-desktop-control`.
//!
//! Compiles the macOS Objective-C ARC bridge (`src/driver_macos_bridge.m`) for
//! dynamically loaded `ScreenCaptureKit` (`SCContentFilter` HUD exclusion),
//! `Vision` OCR (`VNRecognizeTextRequest`), and `AVFoundation` microphone
//! authorization probing. Zero-op on Linux and Windows; zero OS keychain links.

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    const BRIDGE_M: &str = "src/driver_macos_bridge.m";
    const DEPLOY_TARGET: &str = "MACOSX_DEPLOYMENT_TARGET";
    println!("cargo:rerun-if-changed={BRIDGE_M}");
    println!("cargo:rerun-if-env-changed={DEPLOY_TARGET}");

    let mut build = cc::Build::new();
    if std::env::var_os(DEPLOY_TARGET).is_none() {
        build.env(DEPLOY_TARGET, "11.0");
    }
    build
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .file(BRIDGE_M)
        .compile("agistack_desktop_macos_bridge");

    // ScreenCaptureKit is loaded dynamically via dlopen/NSBundle + NSClassFromString
    // inside driver_macos_bridge.m so downstream binaries require no weak-link flag
    // and macOS 11-13 systems fall back cleanly to Quartz.
    for framework in [
        "AppKit",
        "ApplicationServices",
        "AVFoundation",
        "Carbon",
        "CoreFoundation",
        "CoreGraphics",
        "Foundation",
        "Vision",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
