fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/drag/finder.m");
        cc::Build::new()
            .file("src/drag/finder.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("orbis_finder_drag");
        println!("cargo:rustc-link-lib=framework=AppKit");
    } else if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=src/drag/explorer.cpp");
        cc::Build::new()
            .cpp(true)
            .file("src/drag/explorer.cpp")
            .define("UNICODE", None)
            .define("_UNICODE", None)
            .compile("orbis_explorer_drag");
        for lib in ["shell32", "shlwapi", "ole32", "user32"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
