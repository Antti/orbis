fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/drag/finder.m");
        cc::Build::new()
            .file("src/drag/finder.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("orbis_finder_drag");
        println!("cargo:rustc-link-lib=framework=AppKit");
    } else if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rerun-if-changed=src/drag/linux/x11.c");
        cc::Build::new()
            .file("src/drag/linux/x11.c")
            .compile("orbis_x11_drag");
        for lib in ["xcb", "X11"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
