fn main() {
    #[cfg(target_os = "macos")]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
            println!("cargo:rerun-if-changed=src/claude/sidebar_mover.m");
            println!("cargo:rerun-if-changed=src/claude/foreground.h");
            cc::Build::new()
                .file("src/claude/sidebar_mover.m")
                .flag("-fobjc-arc")
                .compile("claude_sidebar_mover");
            println!("cargo:rustc-link-lib=framework=Carbon");
            println!("cargo:rustc-link-lib=framework=AppKit");
            println!("cargo:rustc-link-lib=framework=ApplicationServices");
            println!("cargo:rustc-link-lib=framework=CoreGraphics");
        }
    }
}
