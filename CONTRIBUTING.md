# Contributing

Issues and pull requests are welcome. This page is the process half;
[`docs/reference/conventions.md`](docs/reference/conventions.md) is the
code-style half, [`docs/reference/public-api.md`](docs/reference/public-api.md)
the public-API workflow and [`docs/reference/api-stability.md`](docs/reference/api-stability.md)
the per-module stability tiers. Security reports go through
[`SECURITY.md`](SECURITY.md), not the issue tracker.

## Toolchain

`rust-toolchain.toml` pins Rust 1.93; `cargo` inside the workspace picks it
up via rustup. The pin follows a rolling rule: stable minus six releases,
re-pinned at each minor release. The native libraries build from vendored submodules
(`git submodule update --init --recursive`): libsrt and mbedTLS via
`cmake`, librist via `meson` + `ninja`. The librist submodule is cloned from
`github.com/aklofas/librist`, an unmodified copy of
`code.videolan.org/rist/librist`; a clone made before the move needs
`git submodule sync` once. `SRT_FORCE_VENDORED=1
RIST_FORCE_VENDORED=1` skips the `pkg-config` probe so the build matches
CI. A cold build takes 3–5 minutes; warm builds seconds.

## Before you push

CI (`.github/workflows/ci.yml`) runs fmt + clippy, three test modes on four
platforms, doctests, nightly rustdoc, the bash rails under `scripts/check/` and three ratchets.
Run the same set locally from the workspace root:

```bash
export SRT_FORCE_VENDORED=1 RIST_FORCE_VENDORED=1
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
for feats in srt rtp udp tcp hls rist udp,tcp,hls,rist srt,rtp tcp,hls,rtp,tls; do    # per-feature tst-c clippy
  cargo clippy -p tst-c -p tst-c-core --all-targets --no-default-features \
    --features "tst-c/${feats//,/,tst-c/}" -- -D warnings
done
cargo nextest run --workspace --no-fail-fast                    # plain `cargo test` also works
cargo nextest run --workspace --no-default-features --no-fail-fast
cargo nextest run --workspace --all-features --no-fail-fast
cargo test --doc --workspace --no-fail-fast
RUSTDOCFLAGS="-D warnings" cargo "+$(head -n1 scripts/lib/public-api-toolchain)" doc --workspace --no-deps --all-features   # the nightly CI pins
for s in $(find scripts/check embedded/scripts/check -name '*.sh' ! -name 'freertos-srt.sh' ! -name 'abi-compat.sh'); do
  bash "$s" </dev/null || echo "FAIL: $s"
done
```

`freertos-srt.sh` takes a gate target and `abi-compat.sh` takes two libraries
and their ABI minors, so CI runs each explicitly (the `c-abi` job gives
`abi-compat.sh` the previous tag's library and header); the sweep runs the
`abi-compat` self-test under `scripts/check/c/tests/` instead.

Read the rail output, not only the exit codes: a rail prints `SKIP:` or
`WARNING:` when a prerequisite is missing (a built Python extension for
`scripts/check/python/stubtest.sh`, QEMU for the embedded gates) and that
is not a pass.

A change to the C API changes `bindings/c/include/tstrans.h`: regenerate it (`env -u CI cargo build -p tst-c && cp target/debug/include/tstrans.h bindings/c/include/tstrans.h`) and commit it in the same commit. A build with `CI` set refuses a stale committed copy. To compile C code against a header, config and library that are certain to come from one build, stage a package with `scripts/dev/c-package.sh --features <list> --out <dir>` (see `docs/languages/c.md`); `target/<profile>/include` is refreshed only when tst-c's build script re-runs, so it can be stale beside a fresh library.

Three ratchets need a deliberate update when your change is intentional:

- **Public API** — `cargo public-api` baselines for eleven crates at
  `crates/<dir>/public-api.txt`. Re-render with the nightly PINNED in
  `scripts/lib/public-api-toolchain` (currently `nightly-2026-07-03`; CI and
  `bash scripts/dev/public-api-diff.sh` read the same file) and the crate's declared feature
  envelope (`[package.metadata.public-api] features`; tst-core `tls`,
  tst-rtp `rtsp-server-tls`; `bash scripts/lib/roster.sh public-api-features`
  lists them):
  `cargo +nightly-2026-07-03 public-api -p <pkg> --features <envelope> --simplified > crates/<dir>/public-api.txt`
  (no `--features` where the envelope is `-`).
  An unpinned nightly renders `std::io` vs `core::io` paths differently
  and produces false drift.
- **`#[non_exhaustive]` count** — `BASELINE` in `ci.yml` (search
  `non_exhaustive count`) must not decrease; measure with
  `rg -c '^\s*#\[non_exhaustive\]' crates/ bindings/ --type rust | awk -F: '{s+=$2} END {print s}'`
  and set the baseline to the observed value.
- **Fuzz harnesses** — separate workspaces under `crates/*/fuzz/`, not
  covered by `--workspace`; a signature change needs
  `cargo +nightly fuzz check` in each (and `cargo fmt --check` there, with the pinned toolchain).

Bindings: `bindings/python` builds with `maturin develop --release` in its
own venv and tests with `pytest`; `bindings/jvm` runs `./gradlew test`.
The JVM build checks every file it downloads (plugins, their classpath, the
test dependencies; POM and module files too) against the SHA-256 in
`bindings/jvm/gradle/verification-metadata.xml`. After a dependency or
plugin change Gradle stops with `Dependency verification failed for
configuration …` and "If the artifacts are trustworthy, you will need to
update the gradle/verification-metadata.xml file". Regenerate it from
`bindings/jvm` with `./gradlew --write-verification-metadata sha256 help`,
review the diff (each new hash is a file the build will now trust; check it
against the publisher's published checksum where there is one), run
`./gradlew test`, and commit the file with the change. Regenerate over the
existing file, which keeps its header comment; never start from an empty one.
Generation only adds: to drop the entries of a removed dependency, delete its
`<component>` elements and regenerate. The project's dependencies come from
Maven Central first and Google's mirror of it last; the plugins come from the
Gradle Plugin Portal first (which answers every plugin file of this build with
a redirect to Maven Central), then Maven Central, then the mirror. With
`TSTRANS_MAVEN_MIRROR_FIRST=1` both ask the mirror first, under the same
check (the CI resolve step sets it for its attempt after a failed one, and for
the rest of the job when that attempt succeeds;
`scripts/check/jvm/repository-order.sh` checks both orders).
The embedded sub-project has its own gates under `embedded/scripts/check/`.

## Pull requests

One branch per work package, rebase-merged after CI is green on all four
platforms. Every user-visible change gets a `CHANGELOG.md` entry under
`[Unreleased]`. Commit subjects read `<area>: <what changed>` with a body
only when the why is not obvious; no generated-by trailers. A red CI leg
is a rerun candidate only when it matches a known flake class (runner-load
timeouts in the Windows loopback group, a vendor-fetch 5xx). Three
failures are real regressions and are never rerun: the RTSP max-sessions
burst cap assert, the interop `transparent_relay` loss test, and the HTTP
`oom_guard` tests.

A newer push to a pull request cancels that pull request's older runs of
`ci`, `jvm-jar`, `python-wheels`, `interop`, `sanitizers`,
`release-qualify` and `crates-io`; push, dispatch and scheduled runs are never
cancelled by that rule. The nightly dispatcher queues one run at a time and
waits on a nightly run already pending for the same commit. The Linux jobs'
packages, ripgrep and the JVM dependencies come through `scripts/ci/`
(`apt-install.sh`, `install-build-tools.sh`, `install-ripgrep.sh`,
`gradle-resolve.sh`), each with three attempts, time-bounded where GNU `timeout` exists. The PyPI tools of the
build and test jobs are in the hashed files
`scripts/ci/requirements-build-tools.txt`, `requirements-test-tools.txt` and
`requirements-test-tools-pandas.txt`; the header of each gives the command
that regenerates it.
