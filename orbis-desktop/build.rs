fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/drag/finder.m");
        cc::Build::new()
            .file("src/drag/finder.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("orbis_finder_drag");
        println!("cargo:rustc-link-lib=framework=AppKit");
    }
}
