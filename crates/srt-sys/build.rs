use std::env;
use std::path::{Path, PathBuf};

#[path = "build/host_lib.rs"]
mod host_lib;

/// Sanitizer instrumentation for the vendored native builds.
///
/// `TST_NATIVE_SANITIZER=address|thread` (set by the sanitizers workflow's
/// `*-native` jobs) returns the compiler flags that instrument every
/// vendored C/C++ object this script builds, so the static libs match the
/// `-Z sanitizer=<x>` instrumentation of the Rust code they link into.
/// Unset/empty returns `None` — that path is byte-identical to a build
/// without this hook. Unknown values fail the build (fail-closed, matching
/// the embedded-gate convention) instead of silently producing
/// uninstrumented libs.
///
/// The SAME variable gates srt-sys and rist-sys — KEEP IN SYNC with the
/// twin helper in rist-sys/build.rs. A downstream artifact enabling both
/// `srt` and `rist` links two static builds of the same vendor/mbedtls
/// sources, collapsed by the linker first-definition-wins; that collapse
/// is sound only while both builds carry identical flags. One shared
/// variable makes a sanitized/unsanitized mix unrepresentable, which is
/// why there is deliberately no per-crate override.
///
/// The instrumented objects resolve their `__asan_*`/`__tsan_*` references
/// against the LLVM runtime that rustc links into the test binary, so
/// builds with this set need `CC=clang CXX=clang++` — gcc pairs
/// `-fsanitize` objects with libgcc's incompatible runtime. Not enforced
/// (clang binary names vary across distros); we warn when `CC` looks wrong.
fn native_sanitizer_cflags() -> Option<String> {
    let value = match env::var("TST_NATIVE_SANITIZER") {
        Err(env::VarError::NotPresent) => return None,
        Err(e) => panic!("TST_NATIVE_SANITIZER is not valid UTF-8: {e}"),
        Ok(v) if v.is_empty() => return None,
        Ok(v) => v,
    };
    match value.as_str() {
        "address" | "thread" => {}
        other => panic!(
            "Unsupported TST_NATIVE_SANITIZER value `{other}` \
             (expected `address` or `thread`)."
        ),
    }
    let cc = env::var("CC").unwrap_or_default();
    let cxx = env::var("CXX").unwrap_or_default();
    if !cc.contains("clang") || !cxx.contains("clang") {
        println!(
            "cargo:warning=srt-sys: TST_NATIVE_SANITIZER={value} but CC={} CXX={} — \
             sanitized native builds need CC=clang CXX=clang++ so the C/C++ \
             objects match the LLVM sanitizer runtime rustc links",
            if cc.is_empty() { "<unset>" } else { &cc },
            if cxx.is_empty() { "<unset>" } else { &cxx }
        );
    }
    // -fno-omit-frame-pointer keeps sanitizer stack traces walkable;
    // -g gives symbolized C frames in reports.
    Some(format!("-fsanitize={value} -fno-omit-frame-pointer -g"))
}

/// Apply Apple-iOS cross-compile settings to a cmake config when `target` is
/// an `*-apple-ios` / `*-apple-ios-sim` triple; a no-op on every other target.
///
/// libsrt's own CMakeLists keys its Darwin/iOS handling on
/// `CMAKE_SYSTEM_NAME MATCHES "iOS"` (vendor/srt/CMakeLists.txt), so setting the
/// system name explicitly is required for a correct iOS configure — the `cmake`
/// crate supplies the sysroot/arch for Apple targets but does not reliably set
/// the system name. Setting the sysroot/arch here too is idempotent with what
/// the crate emits (cmake takes the last `-D`), and pins the correct values.
///
/// The whole body is gated on `target.contains("apple-ios")`, so linux / macos
/// / windows builds are completely unaffected. The gate is on the TARGET triple,
/// not the host — Apple cross-compilation only actually works on a macOS host
/// with the Xcode iOS SDK, so we fail early with a clear message if an
/// `apple-ios` target is attempted from a non-Darwin host rather than letting
/// cmake fail obscurely on a missing SDK.
fn apply_apple_ios(cfg: &mut cmake::Config, target: &str) {
    if !target.contains("apple-ios") {
        return;
    }
    let host = env::var("HOST").unwrap_or_default();
    assert!(
        host.contains("apple-darwin"),
        "cross-compiling to {target} needs a macOS host with the Xcode iOS SDK \
         (HOST={host}); Apple cross-compilation cannot run on this platform"
    );
    // Simulator SDK for the `-sim` triples AND for `x86_64-apple-ios` (there is
    // no x86_64 iOS *device*, so that triple is a simulator); device SDK otherwise.
    let sysroot = if target.ends_with("-sim") || target.starts_with("x86_64-apple-ios") {
        "iphonesimulator"
    } else {
        "iphoneos"
    };
    // CMAKE_OSX_ARCHITECTURES uses Apple arch names — map Rust's `aarch64` → `arm64`;
    // `x86_64` is already the Apple name. Derived from the target, not hard-coded,
    // so future non-arm64 iOS slices configure correctly.
    let arch = match env::var("CARGO_CFG_TARGET_ARCH")
        .unwrap_or_default()
        .as_str()
    {
        "aarch64" => "arm64".to_string(),
        other => other.to_string(),
    };
    cfg.define("CMAKE_SYSTEM_NAME", "iOS")
        .define("CMAKE_OSX_ARCHITECTURES", arch.as_str())
        .define("CMAKE_OSX_SYSROOT", sysroot)
        // A conservative floor; raise via the build script if a consumer needs
        // a newer minimum. Bitcode is intentionally left off (removed from the
        // toolchain in Xcode 14+).
        .define("CMAKE_OSX_DEPLOYMENT_TARGET", "13.0")
        // In cross-compile mode (which CMAKE_SYSTEM_NAME triggers) CMake
        // re-roots find_library/find_path/find_package into the SDK sysroot
        // and, by default, IGNORES CMAKE_PREFIX_PATH — so libsrt's
        // `find_package(MbedTLS)` (CMakeLists.txt:394) can't see the vendored
        // mbedTLS we just built + pointed CMAKE_PREFIX_PATH at, and configure
        // fails "Could NOT find MbedTLS". `...MODE_*=BOTH` makes find_* search
        // the host prefix AND the sysroot, so our private mbedTLS is found.
        .define("CMAKE_FIND_ROOT_PATH_MODE_LIBRARY", "BOTH")
        .define("CMAKE_FIND_ROOT_PATH_MODE_INCLUDE", "BOTH")
        .define("CMAKE_FIND_ROOT_PATH_MODE_PACKAGE", "BOTH");
}

/// bindgen's `CargoCallbacks`, minus the headers under `OUT_DIR`: cmake's
/// install step rewrites them on every run of this script, so watching them
/// would make cargo rerun it for ever. The vendored sources they come from are
/// watched in `main`.
#[derive(Debug)]
struct Callbacks {
    cargo: bindgen::CargoCallbacks,
    out_dir: PathBuf,
}

impl Callbacks {
    fn new() -> Self {
        Callbacks {
            cargo: bindgen::CargoCallbacks::new(),
            out_dir: PathBuf::from(env::var("OUT_DIR").unwrap()),
        }
    }
}

impl bindgen::callbacks::ParseCallbacks for Callbacks {
    fn header_file(&self, filename: &str) {
        self.cargo.header_file(filename);
    }
    fn include_file(&self, filename: &str) {
        if !Path::new(filename).starts_with(&self.out_dir) {
            self.cargo.include_file(filename);
        }
    }
    fn read_env_var(&self, key: &str) {
        self.cargo.read_env_var(key);
    }
}

/// Watches every variable the cmake and cc crates read to pick the compiler
/// and its flags (how cc splits them and, on an Apple target, the deployment
/// target among them) and CMake's toolchain file, generator, prefix path and
/// executable, under each name they look it up by. The cmake crate turns off
/// cc's own rerun lines, so nothing else tells cargo about them.
/// KEEP IN SYNC with the twin in rist-sys/build.rs.
fn watch_build_tool_env() {
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    let kind = if host == target { "HOST" } else { "TARGET" };
    // The cmake crate turns `-` into `_`; cc turns `.` into `_` as well.
    let target_u = target.replace('-', "_");
    let target_u_dots = target_u.replace('.', "_");
    for base in [
        "CC",
        "CXX",
        "CFLAGS",
        "CXXFLAGS",
        "CMAKE_TOOLCHAIN_FILE",
        "CMAKE_GENERATOR",
        "CMAKE_PREFIX_PATH",
        "CMAKE",
    ] {
        println!("cargo:rerun-if-env-changed={base}_{target}");
        println!("cargo:rerun-if-env-changed={base}_{target_u}");
        if target_u_dots != target_u {
            println!("cargo:rerun-if-env-changed={base}_{target_u_dots}");
        }
        println!("cargo:rerun-if-env-changed={kind}_{base}");
        println!("cargo:rerun-if-env-changed={base}");
    }
    println!("cargo:rerun-if-env-changed=CRATE_CC_NO_DEFAULTS");
    // How cc splits the flag variables above.
    println!("cargo:rerun-if-env-changed=CC_SHELL_ESCAPED_FLAGS");
    // On an Apple target cc reads the deployment target of the target's
    // system and passes it to the compiler.
    if env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple") {
        let deployment_target = match env::var("CARGO_CFG_TARGET_OS").as_deref() {
            Ok("macos") => Some("MACOSX_DEPLOYMENT_TARGET"),
            Ok("ios") => Some("IPHONEOS_DEPLOYMENT_TARGET"),
            Ok("tvos") => Some("TVOS_DEPLOYMENT_TARGET"),
            Ok("watchos") => Some("WATCHOS_DEPLOYMENT_TARGET"),
            Ok("visionos") => Some("XROS_DEPLOYMENT_TARGET"),
            _ => None,
        };
        if let Some(var) = deployment_target {
            println!("cargo:rerun-if-env-changed={var}");
        }
    }
}

/// Build the vendored mbedTLS to a private install prefix.
/// Returns the install prefix path.
///
/// Only called when the `mbedtls` cargo feature is enabled.
fn build_mbedtls(sanitizer: Option<&str>) -> PathBuf {
    let mbedtls_dir = tstrans_mbedtls_src::source_dir();

    if !mbedtls_dir.join("CMakeLists.txt").exists() {
        panic!(
            "Vendored mbedTLS not found at {}. \
             Run `git submodule update --init --recursive` from the workspace root.",
            mbedtls_dir.display()
        );
    }

    // Hide mbedTLS from -Wall sweeps; we don't author this code. Sanitizer
    // flags ride the same define: an explicit CMAKE_C_FLAGS define makes the
    // cmake crate skip its own computed C flags (cflag() would be ignored),
    // so the full flag string must be assembled here.
    let mut c_flags = String::from("-w");
    if let Some(san) = sanitizer {
        c_flags.push(' ');
        c_flags.push_str(san);
    }

    let mut cfg = cmake::Config::new(&mbedtls_dir);
    cfg.define("ENABLE_PROGRAMS", "OFF")
        .define("ENABLE_TESTING", "OFF")
        .define("USE_SHARED_MBEDTLS_LIBRARY", "OFF")
        .define("USE_STATIC_MBEDTLS_LIBRARY", "ON")
        .define("MBEDTLS_FATAL_WARNINGS", "OFF")
        .define("CMAKE_C_FLAGS", &c_flags)
        // Build the static mbedTLS objects position-independent so they can be
        // linked into the downstream cdylib (the tst-py wheel / libtstrans.so).
        // Debian/Ubuntu gcc defaults to PIE so this was implicit there, but the
        // RHEL/AlmaLinux gcc-toolset (manylinux wheel builds) does not — without
        // this the wheel link fails: "relocation R_X86_64_32S ... can not be
        // used when making a shared object; recompile with -fPIC". No-op on MSVC.
        .define("CMAKE_POSITION_INDEPENDENT_CODE", "ON");
    apply_apple_ios(&mut cfg, &env::var("TARGET").unwrap_or_default());
    cfg.build()
}

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=build.rs");
    // Version-bearing files of the vendored submodules. A submodule bump
    // otherwise leaves cargo's fingerprint untouched, so an incremental
    // local build silently reuses the PREVIOUS libsrt/mbedTLS static libs
    // (CI never sees this — fresh checkouts always rebuild). Tracking the
    // two top-level files (each carries the version) is enough to catch
    // every pin change without recursively statting the whole submodule.
    println!("cargo:rerun-if-changed=vendor/srt/CMakeLists.txt");
    // Every staged compile input: the staged copy under OUT_DIR is refreshed only
    // when this script runs, and bindgen's CargoCallbacks watch the STAGED
    // headers, not these.
    watch_staged_inputs(Path::new("vendor/srt"));
    // The file `SOURCE_FIXUPS` patches: a bump that changes it must re-run
    // the fixup check even when CMakeLists.txt is untouched.
    println!("cargo:rerun-if-changed=vendor/srt/srtcore/core.cpp");
    println!(
        "cargo:rerun-if-changed={}",
        tstrans_mbedtls_src::source_dir()
            .join("CMakeLists.txt")
            .display()
    );
    println!("cargo:rerun-if-env-changed=SRT_NO_PKG_CONFIG");
    println!("cargo:rerun-if-env-changed=SRT_FORCE_VENDORED");
    // Without this, toggling the sanitizer between builds leaves cargo's
    // fingerprint untouched and a cached UNINSTRUMENTED libsrt.a/libmbed*.a
    // silently survives into a sanitized run — an invisible false-green.
    println!("cargo:rerun-if-env-changed=TST_NATIVE_SANITIZER");
    watch_build_tool_env();

    // Symbol hygiene for downstream cdylib consumers is wired in each cdylib
    // crate's OWN build.rs, not here: a `cargo:rustc-link-arg-cdylib` directive
    // applies only to a cdylib target in the SAME package, and srt-sys is
    // rlib-only (rust-lang/cargo#9562). On Linux no `--exclude-libs=ALL` is
    // used (see bindings/c/build.rs): the version script rustc writes for a
    // cdylib already localizes every symbol that is not a crate-graph
    // `#[no_mangle]` export, and the "no srt_*/SRT_* symbol leak" C export
    // rail verifies it. macOS uses the cdylib crate's exported-symbols list.

    let force_vendored = env::var_os("SRT_FORCE_VENDORED").is_some();
    let no_pkg_config = env::var_os("SRT_NO_PKG_CONFIG").is_some();
    let want_mbedtls = env::var_os("CARGO_FEATURE_MBEDTLS").is_some();

    let sanitizer = native_sanitizer_cflags();
    // Fail closed: a sanitizer request must not silently resolve to an
    // uninstrumented system libsrt through the pkg-config path.
    if sanitizer.is_some() && !(force_vendored || no_pkg_config) {
        panic!(
            "TST_NATIVE_SANITIZER is set but the build may resolve system \
             libsrt via pkg-config, which cannot be instrumented. Set \
             SRT_FORCE_VENDORED=1 so the sanitized vendored build is used."
        );
    }

    let mbedtls_prefix: Option<PathBuf> = if want_mbedtls {
        Some(build_mbedtls(sanitizer.as_deref()))
    } else {
        None
    };

    let include_paths: Vec<PathBuf> = if force_vendored || no_pkg_config {
        build_vendored(mbedtls_prefix.as_ref(), sanitizer.as_deref())
    } else {
        // The floor is ours, not pkg-config's: an older host libsrt predates
        // the fixes the vendored tree carries, and one built against another
        // crypto backend would link a second TLS stack.
        let static_probe = pkg_config::Config::new()
            .cargo_metadata(false)
            .statik(true)
            .probe("srt");
        let installed_version = match &static_probe {
            Ok(_) => None,
            // A presence probe: plain `--libs` only. `--static` (also set by
            // `*_STATIC` or `PKG_CONFIG_ALL_STATIC`) and `--cflags` both make
            // pkg-config resolve `Requires.private`, so an installed library
            // with an unresolvable private dependency would fail here too and
            // take the silent nothing-installed path instead of the warning.
            Err(_) => pkg_config::Config::new()
                .cargo_metadata(false)
                .statik(false)
                .probe_cflags(false)
                .probe("srt")
                .ok()
                .map(|lib| lib.version),
        };
        let error_text = static_probe.as_ref().err().map(ToString::to_string);
        let probe = match (&static_probe, &error_text) {
            (Ok(lib), _) => host_lib::StaticProbe::Found {
                version: &lib.version,
                libs: &lib.libs,
            },
            (Err(_), error) => host_lib::StaticProbe::Failed {
                error: error.as_deref().unwrap_or_default(),
                installed_version: installed_version.as_deref(),
            },
        };
        // The admission probe above is static so `Libs.private` reveals the
        // crypto backend; the metadata probe below is plain so the emitted link
        // lines match what the distribution ships (a static-only install fails
        // loudly at link time, which is the right outcome). The plain probe in
        // the failure branch runs only after a failed static one, so a machine
        // with no host library makes two cheap failing calls and stays silent.
        match host_lib::host_lib_decision("libsrt", "srt", (1, 5, 7), want_mbedtls, probe) {
            host_lib::HostLibDecision::Link => match pkg_config::Config::new().probe("srt") {
                Ok(lib) => lib.include_paths,
                Err(e) => {
                    println!(
                        "cargo:warning={}",
                        host_lib::metadata_probe_failed_warning("libsrt", &e.to_string())
                    );
                    build_vendored(mbedtls_prefix.as_ref(), sanitizer.as_deref())
                }
            },
            host_lib::HostLibDecision::Vendored { warning } => {
                if let Some(w) = warning {
                    println!("cargo:warning={w}");
                }
                build_vendored(mbedtls_prefix.as_ref(), sanitizer.as_deref())
            }
        }
    };

    let mut builder = bindgen::Builder::default()
        .header("wrapper.h")
        .rust_edition(bindgen::RustEdition::Edition2024)
        .allowlist_function("srt_.*")
        .allowlist_type("SRT_.*|SRTSOCKET|UDPSOCKET|CBytePerfMon")
        .allowlist_var("SRT_.*")
        .ctypes_prefix("libc")
        .derive_debug(true)
        .derive_default(true)
        .derive_copy(true)
        .layout_tests(false)
        .parse_callbacks(Box::new(Callbacks::new()));

    // The libc crate exposes `sockaddr` / `sockaddr_storage` on Unix
    // targets, so we blocklist bindgen's auto-generated copies and
    // substitute libc's — this lets consumer crates reuse the same
    // sockaddr types as Rust's std::net layer.
    //
    // On Windows (`*-pc-windows-msvc`), libc does NOT export these
    // symbols at the crate root (Win32 uses its own `SOCKADDR` types
    // from <ws2def.h>), so the substitution would generate an
    // unresolved-import compile error. Let bindgen emit its own
    // copies on Windows — consumers cast through raw pointers in
    // either case, so the type identity doesn't matter end-to-end.
    let target_family = env::var("CARGO_CFG_TARGET_FAMILY").unwrap_or_default();
    if target_family == "unix" {
        builder = builder
            .blocklist_type("sockaddr.*")
            .raw_line("use libc::{sockaddr, sockaddr_storage};");
    }

    for path in &include_paths {
        builder = builder.clang_arg(format!("-I{}", path.display()));
    }

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());
    builder
        .generate()
        .expect("Failed to generate bindings against libsrt headers")
        .write_to_file(out_path.join("bindings.rs"))
        .expect("Failed to write bindings.rs to OUT_DIR");
}

/// Build the vendored libsrt source via cmake.
///
/// cmake builds a staged copy under `OUT_DIR` (see [`SOURCE_FIXUPS`]), never
/// the submodule itself.
///
/// If `mbedtls_prefix` is `Some`, libsrt is configured with
/// `ENABLE_ENCRYPTION=ON` + `USE_ENCLIB=mbedtls` and uses the prefix
/// to locate mbedTLS via `find_package(MbedTLS)`.
///
/// Otherwise, libsrt is built with `ENABLE_ENCRYPTION=OFF`.
fn build_vendored(mbedtls_prefix: Option<&PathBuf>, sanitizer: Option<&str>) -> Vec<PathBuf> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let vendor_dir = manifest_dir.join("vendor/srt");

    if !vendor_dir.join("CMakeLists.txt").exists() {
        panic!(
            "Vendored libsrt not found at {}. \
             Run `git submodule update --init --recursive` from the workspace root.",
            vendor_dir.display()
        );
    }

    let source_dir = PathBuf::from(env::var("OUT_DIR").unwrap()).join("libsrt-src");
    stage_vendored_source(&vendor_dir, &source_dir);
    apply_source_fixups(&vendor_dir, &source_dir);
    // `DEP_SRT_SOURCE_FIXUPS` for dependents' build scripts: tests that need
    // the corrected behaviour gate on it, since a system libsrt lacks it.
    println!("cargo:source_fixups=1");

    let mut cfg = cmake::Config::new(&source_dir);
    cfg.define("ENABLE_APPS", "OFF")
        .define("ENABLE_SHARED", "OFF")
        .define("ENABLE_STATIC", "ON")
        .define("ENABLE_UNITTESTS", "OFF")
        // Heavy logging is ON by default in Debug builds and causes a C++
        // static-initialization-order fiasco: the CUDTException constructor
        // (called from a static CThreadError object) tries to log via aclog
        // before aclog and srt_logger_config are initialized.  Disabling it
        // avoids the SIGSEGV at process startup when libsrt is statically
        // linked.
        .define("ENABLE_HEAVY_LOGGING", "OFF");

    // MSVC requires explicit /EHsc to enable C++ exception unwind
    // semantics; gcc/clang have it on by default. libsrt's sources use
    // try/catch, so without this every catch site errors C4530 and
    // libsrt fails to build under windows-msvc.
    let target = env::var("TARGET").unwrap_or_default();
    if target.contains("msvc") {
        cfg.cxxflag("/EHsc");
    }

    // Sanitize the libsrt objects when requested. libsrt is C++ with C
    // entry shims — both languages need the flag. cflag()/cxxflag() append
    // to the C flags the cmake crate computes itself; that works here
    // because (unlike the mbedTLS config above) this config does not
    // define CMAKE_C(XX)_FLAGS explicitly.
    if let Some(san) = sanitizer {
        cfg.cflag(san);
        cfg.cxxflag(san);
    }

    match mbedtls_prefix {
        Some(prefix) => {
            cfg.define("ENABLE_ENCRYPTION", "ON")
                .define("USE_ENCLIB", "mbedtls")
                .define("CMAKE_PREFIX_PATH", prefix);
        }
        None => {
            cfg.define("ENABLE_ENCRYPTION", "OFF");
        }
    }

    // iOS cross-compile (macOS host only) — libsrt's CMakeLists needs
    // CMAKE_SYSTEM_NAME=iOS to take its Darwin path. No-op off apple-ios.
    apply_apple_ios(&mut cfg, &target);

    // Every run configures from scratch: CMake drops this call's definitions
    // when a changed compiler makes it reset a kept cache. With mbedTLS on,
    // the cmake crate clears this directory anyway (its two projects share
    // it).
    let _ = std::fs::remove_dir_all(PathBuf::from(env::var("OUT_DIR").unwrap()).join("build"));

    let dst = cfg.build();

    println!("cargo:rustc-link-search=native={}/lib", dst.display());
    println!("cargo:rustc-link-search=native={}/lib64", dst.display());

    // libsrt's CMakeLists names the static library `srt_static.lib` on
    // MSVC to avoid colliding with the shared-library import lib (also
    // named `srt.lib`); on every other platform it's `libsrt.a` /
    // `libsrt.so` (rustc strips the lib prefix when linking by name).
    // See vendor/srt/CMakeLists.txt L1169-1181.
    let srt_lib_name = if target.contains("msvc") {
        "srt_static"
    } else {
        "srt"
    };
    println!("cargo:rustc-link-lib=static={srt_lib_name}");

    // Link the mbedTLS static libs (libsrt's pkg-config file references them
    // but our static link line doesn't go through pkg-config).
    if let Some(prefix) = mbedtls_prefix {
        println!("cargo:rustc-link-search=native={}/lib", prefix.display());
        println!("cargo:rustc-link-search=native={}/lib64", prefix.display());
        // Order matters: libsrt -> libmbedtls -> libmbedx509 -> libmbedcrypto.
        println!("cargo:rustc-link-lib=static=mbedtls");
        println!("cargo:rustc-link-lib=static=mbedx509");
        println!("cargo:rustc-link-lib=static=mbedcrypto");

        // mbedTLS on Windows uses BCryptGenRandom from bcrypt.dll for
        // entropy collection (mbedtls_platform_entropy_poll calls into
        // it). On Linux it uses /dev/urandom and no extra link is
        // needed; on Windows we need bcrypt.lib (system import lib
        // shipped with the Windows SDK).
        if target.contains("windows") {
            println!("cargo:rustc-link-lib=dylib=bcrypt");
        }
    }

    // libsrt is C++ internally; link the C++ stdlib explicitly.
    if cfg!(target_os = "linux") {
        println!("cargo:rustc-link-lib=stdc++");
    } else if cfg!(target_os = "macos") {
        println!("cargo:rustc-link-lib=c++");
    }

    vec![dst.join("include")]
}

/// A source correction applied to the staged copy of `vendor/srt`, so the
/// submodule stays pinned at the upstream commit and untouched.
struct SourceFixup {
    /// Named in the panic when the fixup stops matching.
    name: &'static str,
    /// Path relative to the libsrt source root.
    file: &'static str,
    old: &'static str,
    new: &'static str,
}

const SOURCE_FIXUPS: &[SourceFixup] = &[
    SourceFixup {
        // libsrt's accept hook copies every SID block over the same buffer and
        // passes the first, while the socket keeps the last: two blocks let a
        // rule decide on one stream ID and admit another. Refuse the repeat.
        name: "repeated-sid-block: accept hook",
        file: "srtcore/core.cpp",
        old: "\x20       for (;;) // ONE SHOT, but continuable loop\n\
              \x20       {\n\
              \x20           int cmd = FindExtensionBlock(begin, length, (blocklen), (next));\n\
              \n\
              \x20           const size_t bytelen = blocklen * sizeof(uint32_t);\n\
              \n\
              \x20           if (cmd == SRT_CMD_SID)\n\
              \x20           {\n",
        new: "\x20       bool have_sid = false;\n\
              \x20       for (;;) // ONE SHOT, but continuable loop\n\
              \x20       {\n\
              \x20           int cmd = FindExtensionBlock(begin, length, (blocklen), (next));\n\
              \n\
              \x20           const size_t bytelen = blocklen * sizeof(uint32_t);\n\
              \n\
              \x20           if (cmd == SRT_CMD_SID)\n\
              \x20           {\n\
              \x20               // A repeated SID block would let this hook and the socket's own parser\n\
              \x20               // read different stream IDs; refuse it like a repeated CONGESTION block.\n\
              \x20               if (have_sid)\n\
              \x20               {\n\
              \x20                   acore->m_RejectReason = SRT_REJ_ROGUE;\n\
              \x20                   LOGC(cnlog.Error, log << CONID() << \"STREAMID BLOCK REPEATED!\");\n\
              \x20                   return false;\n\
              \x20               }\n\
              \x20               have_sid = true;\n",
    },
    SourceFixup {
        // The handshake parser's flag for the guard below.
        name: "repeated-sid-block: handshake flag",
        file: "srtcore/core.cpp",
        old: "\x20   bool   have_congctl = false;\n\
              \x20   bool   have_filter  = false;\n",
        new: "\x20   bool   have_congctl = false;\n\
              \x20   bool   have_filter  = false;\n\
              \x20   bool   have_sid     = false;\n",
    },
    SourceFixup {
        // The socket's own parse refuses the repeat too, so a listener with no
        // accept hook reads one stream ID like every other.
        name: "repeated-sid-block: handshake",
        file: "srtcore/core.cpp",
        old: "\x20           const size_t bytelen = blocklen * sizeof(uint32_t);\n\
              \x20           if (cmd == SRT_CMD_SID)\n\
              \x20           {\n",
        new: "\x20           const size_t bytelen = blocklen * sizeof(uint32_t);\n\
              \x20           if (cmd == SRT_CMD_SID)\n\
              \x20           {\n\
              \x20               // A repeated SID block would let the accept hook and this parser read\n\
              \x20               // different stream IDs; refuse it like a repeated CONGESTION block.\n\
              \x20               if (have_sid)\n\
              \x20               {\n\
              \x20                   m_RejectReason = SRT_REJ_ROGUE;\n\
              \x20                   LOGC(cnlog.Error, log << CONID() << \"STREAMID BLOCK REPEATED!\");\n\
              \x20                   return false;\n\
              \x20               }\n\
              \x20               have_sid = true;\n",
    },
    SourceFixup {
        // libsrt's blocking receive reads after its wait without the play-time
        // check its broken and non-blocking paths make, and drops what it read
        // when the connection broke meanwhile: a wait ended by the receive
        // timeout hands a message out before its play time, and one ended by
        // the peer's close loses a message. Read only a due message after such
        // a wait, and hand out what was read before reporting the break.
        name: "blocking-receive play time",
        file: "srtcore/core.cpp",
        old: "\x20       enterCS(m_RcvBufferLock);\n\
              \x20       res = m_pRcvBuffer->readMessage((data), len, &w_mctrl);\n\
              \x20       leaveCS(m_RcvBufferLock);\n\
              \x20       HLOGC(arlog.Debug, log << CONID() << \"AFTER readMsg: (BLOCKING) result=\" << res);\n\
              \n\
              \x20       if (m_bBroken || m_bClosing)\n",
        new: "\x20       enterCS(m_RcvBufferLock);\n\
              \x20       // After a timed-out wait or a break, only a message that is due, as the\n\
              \x20       // broken and non-blocking paths above read: one that is not yet due\n\
              \x20       // stays in the buffer (res 0: the timeout or CONNLOST below).\n\
              \x20       res = ((timeout || !stillConnected()) && !isRcvBufferReadyNoLock())\n\
              \x20           ? 0\n\
              \x20           : m_pRcvBuffer->readMessage((data), len, &w_mctrl);\n\
              \x20       leaveCS(m_RcvBufferLock);\n\
              \x20       HLOGC(arlog.Debug, log << CONID() << \"AFTER readMsg: (BLOCKING) result=\" << res);\n\
              \n\
              \x20       // A message read as the connection broke is handed out, as the broken\n\
              \x20       // path above hands one out; the next call reports CONNLOST.\n\
              \x20       if (res == 0 && (m_bBroken || m_bClosing))\n",
    },
];

/// Paths under `vendor/srt` that are not staged. KEEP IN SYNC with the
/// `vendor/srt/…` entries of Cargo.toml's `exclude` list (prefix stripped),
/// so a build from the git checkout compiles exactly the tree a build from
/// the published crate does. `.git` is a file (submodule) or directory that
/// the package never carries either.
const STAGE_SKIP: &[&str] = &[
    ".git",
    "apps",
    "docs",
    "test",
    "testing",
    ".github",
    "examples",
    "submodules",
];

/// Emits a `rerun-if-changed` for every top-level entry of the vendored tree
/// that [`stage_vendored_source`] copies (a directory entry is scanned
/// recursively), derived from [`STAGE_SKIP`] so the two cannot drift.
fn watch_staged_inputs(vendor_rel: &Path) {
    let Ok(entries) = std::fs::read_dir(vendor_rel) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !STAGE_SKIP.contains(&name.as_str()) {
            println!("cargo:rerun-if-changed={}/{name}", vendor_rel.display());
        }
    }
}

/// Copies the vendored tree to `staged`, skipping [`STAGE_SKIP`] and the
/// [`SOURCE_FIXUPS`] targets (which [`apply_source_fixups`] writes). A file is
/// written only when it is missing or its bytes differ, so a re-run keeps
/// mtimes and the native build rebuilds nothing. Nothing is ever deleted from
/// `staged`.
fn stage_vendored_source(vendor_dir: &Path, staged: &Path) {
    fn copy_dir(src_root: &Path, src: &Path, dst_root: &Path) {
        let entries = std::fs::read_dir(src)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", src.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("Failed to read {}: {e}", src.display()));
            let path = entry.path();
            let rel = path.strip_prefix(src_root).unwrap();
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if STAGE_SKIP.contains(&rel_str.as_str())
                || SOURCE_FIXUPS.iter().any(|f| f.file == rel_str)
            {
                continue;
            }
            let dst = dst_root.join(rel);
            let file_type = entry
                .file_type()
                .unwrap_or_else(|e| panic!("Failed to stat {}: {e}", path.display()));
            if file_type.is_dir() {
                std::fs::create_dir_all(&dst)
                    .unwrap_or_else(|e| panic!("Failed to create {}: {e}", dst.display()));
                copy_dir(src_root, &path, dst_root);
            } else {
                let bytes = std::fs::read(&path)
                    .unwrap_or_else(|e| panic!("Failed to read {}: {e}", path.display()));
                write_if_changed(&dst, &bytes);
            }
        }
    }
    std::fs::create_dir_all(staged)
        .unwrap_or_else(|e| panic!("Failed to create {}: {e}", staged.display()));
    copy_dir(vendor_dir, vendor_dir, staged);
}

/// Writes each [`SOURCE_FIXUPS`] target into the staged tree with its fixups
/// applied in table order, cumulatively per file. The text is read from the
/// pristine `vendor_dir`, never from the staged copy, so a re-run sees the
/// upstream bytes and writes nothing new. Panics unless each fixup's `old`
/// text occurs exactly once in the text the earlier fixups of that file
/// left, so a vendor bump that changes the patched code fails the build
/// instead of silently shipping the bug or a double patch, and panics when a
/// later fixup erases an earlier one's `new` text.
fn apply_source_fixups(vendor_dir: &Path, staged: &Path) {
    let mut files: Vec<&str> = Vec::new();
    for fixup in SOURCE_FIXUPS {
        if !files.contains(&fixup.file) {
            files.push(fixup.file);
        }
    }
    for file in files {
        let fixups: Vec<&SourceFixup> = SOURCE_FIXUPS.iter().filter(|f| f.file == file).collect();
        let src = vendor_dir.join(file);
        // The Windows checkout rewrites line endings to CRLF; the fixup text is LF.
        let mut text = std::fs::read_to_string(&src)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", src.display()))
            .replace("\r\n", "\n");
        for fixup in &fixups {
            match text.matches(fixup.old).count() {
                1 => text = text.replacen(fixup.old, fixup.new, 1),
                0 if text.contains(fixup.new) => panic!(
                    "srt-sys source fixup `{}` no longer matches {}: upstream now carries \
                     this fix: delete the fixup from SOURCE_FIXUPS in build.rs",
                    fixup.name, file
                ),
                n => panic!(
                    "srt-sys source fixup `{}` matched {n} times in {} (expected exactly \
                     once): refresh the fixup text against the bumped source",
                    fixup.name, file
                ),
            }
        }
        for (i, fixup) in fixups.iter().enumerate() {
            if !text.contains(fixup.new) {
                let later: Vec<&str> = fixups[i + 1..].iter().map(|f| f.name).collect();
                panic!(
                    "srt-sys source fixup `{}` in {} was overwritten by a later fixup \
                     (one of {later:?}): make their `old` texts disjoint",
                    fixup.name, file
                );
            }
        }
        write_if_changed(&staged.join(file), text.as_bytes());
    }
}

/// Writes `bytes` to `path` only when the file is missing or differs.
fn write_if_changed(path: &Path, bytes: &[u8]) {
    if std::fs::read(path).is_ok_and(|current| current == bytes) {
        return;
    }
    std::fs::write(path, bytes)
        .unwrap_or_else(|e| panic!("Failed to write {}: {e}", path.display()));
}
