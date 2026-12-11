fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        if std::env::var_os("CARGO_FEATURE_DESKTOP_SELECTOR").is_none() {
            return;
        }
        println!("cargo:rerun-if-changed=src/claude/permission_selector.m");
        println!("cargo:rerun-if-changed=src/claude/sidebar_mover.m");
        println!("cargo:rerun-if-changed=src/claude/page_bridge/injector.m");
        println!("cargo:rerun-if-changed=src/claude/foreground.h");
        println!("cargo:rustc-link-lib=framework=Carbon");
        cc::Build::new()
            .file("src/claude/permission_selector.m")
            .file("src/claude/sidebar_mover.m")
            .file("src/claude/page_bridge/injector.m")
            .flag("-fobjc-arc")
            .compile("claude_permission_selector");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
    }
}
