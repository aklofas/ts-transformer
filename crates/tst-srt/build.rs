fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DEP_SRT_SOURCE_FIXUPS");
    println!("cargo:rerun-if-env-changed=SRT_FORCE_VENDORED");
    println!("cargo:rerun-if-env-changed=SRT_NO_PKG_CONFIG");
    println!("cargo::rustc-check-cfg=cfg(libsrt_source_fixups)");
    println!("cargo::rustc-check-cfg=cfg(libsrt_vendored_forced)");
    // Set by srt-sys only when it built the vendored libsrt with its source
    // fixups applied; a system libsrt found through pkg-config has none.
    // CI builds the vendored libsrt only (`SRT_FORCE_VENDORED=1` in ci.yml),
    // so no CI leg compiles or runs the tests' branch for a system libsrt.
    if std::env::var_os("DEP_SRT_SOURCE_FIXUPS").is_some() {
        println!("cargo:rustc-cfg=libsrt_source_fixups");
    }
    // Either variable makes srt-sys build the vendored libsrt, so a build
    // with one of them must carry the fixups; a test holds it to that.
    if std::env::var_os("SRT_FORCE_VENDORED").is_some()
        || std::env::var_os("SRT_NO_PKG_CONFIG").is_some()
    {
        println!("cargo:rustc-cfg=libsrt_vendored_forced");
    }
}
