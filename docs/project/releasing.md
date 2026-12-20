# Releasing

A single `v*` tag publishes to **three immutable registries** through
three workflows — treat them as one release transaction:

| Registry | Artifact(s) | Workflow | Publish mode |
|---|---|---|---|
| **crates.io** | the 12 Rust library crates, in dependency-layer order | `crates-io.yml` | automatic (OIDC trusted publishing, per-layer tokens) |
| **PyPI** | `tstrans` wheels + sdist | `python-wheels.yml` | automatic (OIDC trusted publishing) |
| **Maven Central** | `org.tstrans:tstrans-jvm` fat JAR | `jvm-jar.yml` | **staged** — a maintainer inspects and clicks Publish |

A GitHub Release (notes seeded from the CHANGELOG highlights block) completes
the set — 15 published artifacts per release in total.

The 1.0 release has further conditions, listed with the check that proves
each in the [1.0 exit criteria](/docs/project/1.0-exit-criteria.md).

> **Release state.** All three registries are
> live: crates.io (all 12 crates; the first 11 published at 0.4.0 and
> OIDC-wired since, `tst-webrtc` from 0.9.0), PyPI `tstrans` (since 0.2.0),
> and Maven Central `org.tstrans:tstrans-jvm` (since 0.1.0). Standing cautions: every one of
> these registries is immutable — **never tag a release without explicit
> maintainer confirmation** — and on the tag run **watch the OIDC
> `publish to PyPI` job**: a *skipped* publish means nothing reached PyPI
> (the way v0.1.0 silently missed). For crates.io, watch the `crates-io`
> run's ordered layers and verify docs.rs builds afterwards.

## One-time prerequisites

1. **GPG signing key** (for Maven artifact signatures):
   ```bash
   gpg --full-generate-key            # RSA 4096, your identity
   gpg --list-secret-keys --keyid-format=long
   # Publish the public key so Central can verify signatures:
   gpg --keyserver keyserver.ubuntu.com --send-keys <KEYID>
   # Export the ASCII-armored private key for the CI secret:
   gpg --armor --export-secret-keys <KEYID> > tstrans-signing-key.asc
   ```

2. **Central Portal user token** — at https://central.sonatype.com →
   Account → Generate User Token. Yields a username + password pair.
   (The `org.tstrans` namespace is already claimed + verified.)

3. **GitHub repository secrets** (Settings → Secrets and variables → Actions):
   | Secret | Value |
   |---|---|
   | `MAVEN_CENTRAL_USERNAME` | Portal token username |
   | `MAVEN_CENTRAL_PASSWORD` | Portal token password |
   | `SIGNING_KEY` | contents of `tstrans-signing-key.asc` (full armored block, including the `-----BEGIN/END-----` lines and newlines) |
   | `SIGNING_PASSWORD` | the GPG key passphrase (empty string if none) |

   PyPI needs no secret — it uses OIDC trusted publishing, configured and
   first exercised successfully at v0.2.0.

## Pre-tag checklist

The steps run in this order. From step 3 until the tag, nothing that ships
changes: the soak and the real-capture corpus run judge the release-prep
merge commit, and the qualification run checks that nothing outside
the release documents (`CHANGELOG.md`, `docs/` except the WebRTC player code under `docs/webrtc/`,
`tests/coverage/evidence-archives.toml` and the corpus rows' acceptance appendices under
`tests/coverage/corpus-acceptances/`) changed after it. Two other kinds of
change leave the soaked commit standing: anything under `scripts/gen/` (the
record and page generators and the gate itself, which build no shipped
artifact and run in no soak), and a version sweep, where the workspace
version moved and every other changed file differs only in that version (see
step 3).

1. **Version consistency (release preflight).** The rail checks six sources —
   workspace `Cargo.toml`, `bindings/python/pyproject.toml`, the tst-py
   `bindings/python/Cargo.toml`, the C `TST_VERSION_*` constants in
   `bindings/c/core/src/lib.rs`, the committed `bindings/c/include/tstrans.h`
   macros, and the Python version test:
   ```bash
   bash scripts/check/repo/release-version-consistency.sh
   ```
   It must report all-consistent at the release version before you tag. `ci`
   runs on pushes to `main` and on pull requests, never on a tag; it enforces
   that the six sources agree. Each of the three publish workflows runs the
   same rail on the tag and also requires the tag to be `vMAJOR.MINOR.PATCH`
   and equal to the source version.

   The rail reads `cargo metadata`, so it also asserts every publishable
   crate's own version and every internal path-dependency's version
   requirement (whatever the manifest spelling; the OK line prints the number
   it compared). A stale one would fail the crates.io ordered publish below
   at layer 2, after the irreversible layer-1 publish already landed. It does
   **not** cover everything the version sweep must touch; also update by hand:
   - the workspace `Cargo.lock` **and the embedded sub-project lockfiles**
     (`embedded/baremetal-qemu{,-c}/Cargo.lock`,
     `embedded/freertos-srt/example/host/Cargo.lock`) — all record workspace
     crate versions, and the embedded QEMU gates build `--locked`, so a stale
     one fails CI loudly (a `cargo metadata` run in each directory re-syncs);
   - **the four fuzz lockfiles** (`crates/{tst-core,tst-srt,tst-rtp,
     tst-webrtc}/fuzz/Cargo.lock`) — they record the workspace crates'
     versions too, and CI's fuzz compile step and release-qualify both run
     `cargo metadata --locked` there. Refresh each with
     `(cd crates/<c>/fuzz && cargo +nightly metadata --format-version 1 >/dev/null)`
     — unlocked metadata updates only the path dependencies' versions and
     leaves the registry pins alone — and commit them with the sweep;
   - the regenerated committed `tstrans.h` (regeneration picks up the new
     `TST_VERSION_*` values);
   - the `#define TST_VERSION_*` snippet in `docs/languages/c.md` — the
     doc-currency ratchet (`doc-abi-and-st1910-currency.sh` Rule 4) pins it
     to the workspace version and will hold CI red until it matches;
   - `crates/mbedtls-src/Cargo.toml`'s `version` field. It carries a
     `+3.6.7`-style local-version-identifier suffix pinned to the bundled
     Mbed TLS release (e.g. `0.4.0+3.6.7`) — bump the base number on every
     workspace version sweep, and bump the suffix independently whenever the
     vendored `crates/mbedtls-src/vendor/mbedtls` submodule itself advances.
   - Re-pin `rust-toolchain.toml` and `rust-version` to stable minus six
     releases (check `rustup check` for current stable); update the sites
     `msrv-consistency.sh` lists.
2. **The release-prep PR.** One PR carries the version sweep from step 1 and
   the CHANGELOG: the `[Unreleased]` section is retitled `[X.Y.Z]` with a
   date placeholder, and a fresh `[Unreleased]` stub opens above it. The
   "Release highlights" block is the seed for the GitHub Release notes.
   Then run `bash scripts/gen/known-issues.sh --write` and read the list it
   writes: the "Known issues" block (between its generated markers) moves from
   `[Unreleased]` into the section that carries the date marker, and lists the
   open rows of `docs/project/release-findings.md`. Run it again whenever the
   ledger changes before the date commit (step 9), which runs it twice; the
   `ci` step `known-issues.sh --check` fails until it has been run.

   The number `X.Y.Z` is settled before this PR, in the CHANGELOG itself.
   Directly under the `## [Unreleased]` heading one paragraph may say
   `Next release: X.Y.Z`, and `scripts/check/repo/changelog-breaking-version.sh`
   (a `ci` rail) requires it as soon as the section holds a `(BREAKING)`
   heading: the version it names must open a new compatibility line against
   the release below, a new minor before 1.0 and a new major from 1.0. So
   the pull request that adds the first breaking change of a cycle writes
   the line, and a plan that promised a patch release is corrected there
   and not at the tag. The line may also be written without a break, to
   state a planned patch or minor number. The retitle removes it: the rail
   refuses the line in any versioned section and one left in the stub above,
   requires a retitled section with `(BREAKING)` headings to be a new minor
   (or major) itself, with its date placeholder or already dated, and
   requires the workspace version to equal the retitled section's, so the
   sweep and the retitle land together. While
   `[Unreleased]` is the newest section, the workspace version is the
   previous release's or the one the line names.

   The same PR pins the decoded results the release's corpus run must
   compare with: on a machine that reads the corpus bucket, fetch the
   previous release's digests and fingerprint them with the tool the
   sweep uses,
   ```bash
   aws s3 sync s3://<bucket>/baselines/vX.Y.Z/ ~/baseline-vX.Y.Z/
   cargo run --release -p tst-interop -- corpus fingerprint ~/baseline-vX.Y.Z
   ```
   (`vX.Y.Z` the previous release), and set `[corpus]
   expected_baseline_digests_sha256` in
   `tests/coverage/evidence-archives.toml` to the SHA-256 it prints. It is
   a SHA-256 over the digests the directory's `manifest.txt` lists, the
   value a sweep against that directory records as
   `baseline_digests_sha256`. A directory without a whole manifest is
   refused (exit 2). A release-mode qualification with the pin empty is
   NO-GO, and so is one whose pin is not the `digests_sha256` the previous
   release's record names for its corpus run: the collector reads the
   `docs/project/qualification.json` committed at the tag the semver report
   compared with. A record without the key, as 0.10.0's, checks nothing
   (from 0.12.0 every previous record has it); a previous tag that is not
   recorded, or whose record cannot be read, is NO-GO.

   The same PR pins the RustSec advisory database: set `rev` in
   `tests/coverage/advisory-db-pin.toml` to the head commit that
   `git ls-remote https://github.com/rustsec/advisory-db HEAD` prints. From
   its merge, `ci`'s `deny` job checks every workspace against that commit
   with fetching disabled, and a release-mode qualification with the pin
   empty is NO-GO ("advisory-db pin not set at the freeze").
3. **Freeze.** The release-prep merge commit is the soaked commit. Nothing
   outside `CHANGELOG.md`, `docs/`,
   `tests/coverage/evidence-archives.toml` and
   `tests/coverage/corpus-acceptances/` changes after it until the tag,
   so a lockfile, toolchain pin or submodule change counts as much as source
   code. The one exception inside `docs/` is the JavaScript under
   `docs/webrtc/`, which the soak's browser leg runs, so only Markdown there
   counts as a document. A fix that must land elsewhere restarts the
   checklist at step 2,
   because the qualification run refuses a soak whose tree differs from the
   qualified one anywhere outside those four paths, `scripts/gen/` and a
   version sweep. The sweep belongs in the release-prep PR; one that lands
   after the soak instead is admitted only when the workspace version moved
   and each changed file differs line for line only in the version string
   (or a `TST_VERSION_*` component), and each TOML file or lockfile, parsed,
   only in the version of a workspace package, of a path dependency or of
   pyproject's `[project]`. A third-party package that happens to share the
   version, a comment, or any other line counts as a change.
   An advisory published during the freeze does not turn `ci` red on the
   frozen commit, because the `deny` job reads the pinned database; the
   weekly `deps-advisory` workflow reports it against the live one, and the
   maintainer decides whether it stops the release. A crate yanked during
   the freeze is a warning in that pinned check, not an error (cargo-deny
   reads yanks from the crates index, which the check refreshes); the weekly
   run's live check fails on it. A freeze need not hold a
   scheduled run: before the tag, dispatch `deps-advisory` with `dry_run` and
   read its `rustsec` job.
4. **`main` is green** — `ci`, `jvm-jar`, and `python-wheels` all passing on
   the frozen commit. Every rerun on that commit matches a row of
   the [CI flake ledger](/docs/project/ci-flakes.md), and the latest
   `ci-health` run's `ALERT` lines all have a row there; one that does not is
   a finding to settle before the soak starts.
5. **Dry-run the wheels:**
   `gh workflow run python-wheels.yml --ref <ref>` builds every wheel + sdist
   and skips publish (publish is tag-gated). `<ref>` is a branch or tag whose
   head is the frozen commit (the same rule as step 6's `--dispatch-wheels`);
   a bare dispatch builds the default branch's tip, not the candidate. Confirm all legs are green, and watch for a
   leg sitting *queued* — that is the v0.1.0 failure mode.
6. **The release VMs.** One dedicated x86 cloud VM runs the corpus phase and
   then the soak, both on the frozen commit. An arm64 soak VM and an arm64
   stress VM run beside it, on the same commit. Three scripts under
   `scripts/interop/` carry the steps; each prints `<stage> rc=N` lines and
   a marker a watcher can anchor on: `release-vm-setup.sh` ends with
   `SETUP-DONE rc=N`, `release-vm-corpus.sh` with `CORPUS-DONE rc=N`, and
   `release-vm-soak.sh launch` with `SOAK-UP roles=N running_until=…` (or
   `SOAK-UP FAILED`). The stress run is `stress.sh`, started by hand on a
   stress VM; it has no stage lines and marks its two phases with
   `SWEEP-DONE` and `HOLD-DONE` (`scripts/interop/README.md`, "Stress
   sweep"):
   - Provision the VMs: the x86 soak VM (`t3.xlarge`); the arm64 soak VM
     (`t4g.xlarge`); the arm64 stress VM (`c7g.2xlarge`, never the soak
     VM); and, optionally, the x86 stress VM (`c7i.2xlarge`), when stress
     numbers are wanted beside the arm64 ones. The instance role reads the corpus bucket, which holds
     the real captures and the previous release's corpus baseline. Then, on
     each VM, `release-vm-setup.sh <full sha>`: packages, a Rust toolchain,
     the AWS CLI, the UDP receive-buffer ceiling, a browser (Google Chrome
     on x86_64, Chromium on aarch64), and a clean checkout of the frozen
     commit with `tst-interop` built in release mode (`SETUP-DONE rc=0`).
     Its `version` stage (`scripts/interop/release-version-check.sh`, which
     `release-vm-corpus.sh` and `release-vm-soak.sh launch` run again)
     refuses a commit whose
     workspace version is not above the newest `vMAJOR.MINOR.PATCH` tag:
     that is a tree without its version sweep, and two days of soak on it
     would judge a commit that cannot be tagged. A checkout with no release
     tag visible is refused too (`git fetch --tags origin`). A VM prepared
     for a run that is not release evidence, such as a stress run between
     releases, sets `TSTRANS_NOT_A_RELEASE=1`, and the stage says it was
     skipped; a soak started under the variable records it in
     `soak-config.json` as `not_a_release: true`.
     The corpus phase below runs on the x86 VM only.
   - The 0.9.0 digests were never promoted under their tag's name, so before
     the first comparison against them copy them there once:
     ```bash
     aws s3 cp --recursive \
       s3://<bucket>/baselines/unreleased-9b8acb3b6fae559dc8b4dc0c4bbcc31af097d234/ \
       s3://<bucket>/baselines/v0.9.0/
     ```
     Then `aws s3 sync s3://<bucket>/baselines/vX.Y.Z/ ~/baseline-vX.Y.Z/`
     fetches the previous release's digests.
   - A baseline written before the sweep kept a `manifest.txt` (the 0.9.0
     digests are one) is refused until its manifest is written, once, before
     the first comparison against it:
     ```bash
     ~/ts-transformer/target/release/tst-interop corpus manifest \
       ~/baseline-vX.Y.Z --expect-files 251
     ```
     The same first comparison changes the digest of every capture whose
     ST 0605 packs did not decode before. These are the captures whose
     baseline digest has undecoded KLV records; review each and pass its
     SHA-256 to the `release-vm-corpus.sh` run below as
     `--accept <sha256> --because <text>`:
     ```bash
     jq -r 'select(.prefix_seconds == null and .configs.default.klv_unknown > 0) | .sha256' ~/baseline-vX.Y.Z/*.json
     ```
     [Real-capture testing](/docs/project/real-capture-testing.md) has the
     rules behind both.
   - `release-vm-corpus.sh <full sha> --baseline ~/baseline-vX.Y.Z`
     runs the corpus phase: `corpus inventory` lists the captures,
     `corpus sweep` digests each one and compares it with the baseline,
     `corpus replay` sends each selected capture through the transports and
     judges what arrives, `corpus report` writes the result and its archive
     row, and the digests go to the bucket as the commit's unreleased
     baseline (`CORPUS-DONE rc=0`). The script refuses to run without
     either `--baseline DIR` or `--no-baseline` (a first run, with no
     previous release to compare with), and the archive row carries
     the baseline's manifest digest as `baseline_manifest_sha256` (its note
     names it too), or says none was compared. The release gate refuses a
     corpus row without the digest, so the release run is the `--baseline`
     one. The row also carries `manifest_sha256`, the digest of the
     `digests/manifest.txt` its own sweep wrote. The gate refuses a row whose
     `manifest_sha256` is not `[corpus] expected_manifest_sha256` in
     `tests/coverage/evidence-archives.toml` and a row whose baseline digest is
     not `expected_baseline_manifest_sha256` there: they prove which captures
     were swept and which capture set the baseline covered, not whose decoded
     results the baseline holds. When the corpus
     gained or lost a capture since the last release, the pull request that
     adds the corpus archive row also moves `expected_manifest_sha256` (and
     `expected_files`) to the digest of the new sweep
     (`sha256sum digests/manifest.txt`); that file may change after the
     freeze, as it is a release document to the gate. The PR's description
     names the captures added or removed, as the sweep's accept list has them.
     The first PR after the tag moves `expected_baseline_manifest_sha256` to
     the released set's digest (Release procedure, step 8). Rows before 0.11.0 carry no `manifest_sha256`.

     Two more digests name decoded results, not capture sets:
     `baseline_digests_sha256`, a SHA-256 over the baseline's
     manifest-listed digest files (each file's name, length and bytes, in
     manifest order), and `digests_sha256`, the same over the digests this
     sweep wrote, which become the next release's baseline. The gate refuses
     a row whose `baseline_digests_sha256` is not `[corpus]
     expected_baseline_digests_sha256` and a release whose pin is empty, so a
     baseline of the right captures from the wrong run (the candidate's own
     earlier sweep, an older release) reads differently whenever its
     decoded results differ. The row also names
     the build that produced it, `producer_commit`: the sweep and the replay
     record the commit `tst-interop` was built from, the replay refuses a
     `sweep.json` another build wrote, the report counts no replay by
     another build (its row then replayed nothing), and the gate refuses a
     row whose `producer_commit` is not its `tree`. `corpus report` writes
     the run's completion time, which the script passes as
     `--completed-utc` (taken when the last stage before the report ended),
     into the row's `completed_utc` and `date`.

     A reviewed change is accepted with `--accept <sha256> --because <text>`
     (the reason is one line of text: a control character, a newline among
     them, or a Unicode line separator is refused). The reason is published:
     the appendix below is committed to this repository, so it names no
     capture file name, path or internal name, only what changed and why
     that is right. The report writes every acceptance to
     `acceptances.txt` in the run directory (the script prints it after the
     row): one line per accepted capture, `changed`, `new` or `removed`, its
     SHA-256 and the reason, sorted. The row's `acceptances_sha256` is that
     file's SHA-256, and its `changed_explained`, `new_explained` and
     `removed_explained` count its lines of each kind.

     On a reused VM the phase refuses two leftovers before the inventory: a
     previous run directory that cannot be moved aside (an existing one is
     renamed `<dir>-prev-<UTC time>`), and a `.ts` under
     `captures/annotations`, `captures/baselines` or `captures/quarantine`,
     which the sync excludes and so never deletes (remove them by hand; the
     message counts them).

     A failure stops the checklist here; it is a finding to fix, and the fix
     restarts at step 2.
   - From a machine with an authenticated `gh`,
     `release-vm-soak.sh ci-green <full sha> ubuntu@<vm> --dispatch-wheels <ref>`
     dispatches the wheels dry run and, once the newest push or dispatch run of
     `ci`, `jvm-jar` and `python-wheels` has succeeded on the commit, writes the
     sha into `~/ci-green` on the VM.
     `<ref>` is a branch or tag whose head is the frozen commit (`main`
     while it still points there; otherwise push one, for example
     `git push origin <sha>:refs/heads/release/X.Y.Z`): a workflow dispatch
     takes no commit, and the script refuses a ref that has moved on.
   - The arm64 soak starts with a drill, with the browser leg on:
     `PUBLISHER_DROP_PERIOD_S=60 WHEP_RECONNECT_S=60 SRT_RECONNECT_MODE=background bash scripts/interop/soak.sh --outdir ~/soak-drill --hours 0.05 --seed 1`
     (the outdir sits under `$HOME` because snap Chromium has a private
     `/tmp`; the two shorter periods are needed because a run under two
     publisher generations or two browser connections exits 2 before any
     browser starts, and the drill gets three of each). A browser failure shows as a failed
     `whep_counters_present_whep` or `whep_frames_continuous_whep` verdict in the
     drill's `report soak` output, and the `whep-viewer` log under
     `~/soak-drill/logs/` says why. A browser that fails on aarch64 is a
     finding to settle before the 48-hour run: from 0.11.0 the arm64 soak
     gates the release under the five-leg rule below, as the x86 one does,
     so a run launched with `--no-whep` does not pass the gate. The arm64
     stress VM runs `stress.sh` as its own run; the soak VM never doubles
     as the stress VM.
   - On the VM, `release-vm-soak.sh launch <full sha> --outdir ~/soak-X.Y.Z
     --wait-marker ~/ci-green` first repeats the version check, then waits for that marker and refuses one written for another commit, so a
     reused VM cannot launch on a stale marker, then runs the pre-flight
     (soak.sh's own memory gate and the rtsp-publish disk rule, which needs
     1.2 × the pre-generated stream's peak free — about 94 GiB for 48 hours),
     launches `soak.sh` detached so no session limit can end it, and reports
     `SOAK-UP roles=N running_until=…` only once every role is alive. A
     refused pre-flight names the largest directories beside the outdir: a
     previous run's outdir is the usual cause, and
     `release-vm-soak.sh stop --outdir <old>` keeps its logs and frees its
     media. Run `launch` detached too (it waits for the marker and then for
     the roles, which can be an hour). The same `ci-green` and `launch`
     steps run on the arm64 soak VM after its drill. Its archive row is
     the `archive-row.json` its `soak.sh` writes (`arch = "aarch64"`),
     copied as step 7 says. For that VM `ci-green` is run without
     `--dispatch-wheels`: the dispatch already happened for the x86 VM, and
     the marker is bound to the sha either way.
   - Check the run at 24 hours (the midpoint) and again before the end,
     without touching it, on both soak VMs (each with its own outdir):
     `release-vm-soak.sh status --outdir ~/soak-X.Y.Z` lists every role
     alive, the absence of the fail-fast marker, and the SRT receiver's
     `reconnects`, which reads 6 at 24 hours and 12 at the end.
   - When the runs end, harvest the corpus run directory and the soak
     directory, plus the arm64 soak and arm64 stress directories and the x86 stress
     directory when one ran. Write a checksum list for each on the VM and check the
     copies against it.
   - The `tst-interop report soak` that closes each run, x86 and arm64,
     must print `overall_pass=true`, and the script exits 0. Any other
     verdict is a finding, not a rerun. The gate does not enforce this: on
     each architecture it judges the
     newest release-length soak that stands for the qualified tree and holds
     only a newer failure against it, so a passing rerun on the same tree
     would supersede an older failure. A rerun without a fix is a runbook
     breach the gate cannot see; the failed run keeps its archive row either
     way. From 0.11.0 an arm64 failure blocks the release as an x86 one
     does; in 0.10.0 it was recorded in its row as a finding only.
   - After the verdict, `soak.sh` writes the run's archive row
     (`tst-interop report soak-row`) to `archive-row.json` in the outdir,
     with the keys `kind`, `tree` (the commit the run was launched from),
     `date` and `completed_utc` (when the workers ended), `overall_pass`,
     `expected_duration_s` (the declared duration), `legs` (the judged
     legs), `arch` (left out when the run's config has none),
     `judge_commit` (the commit the judge was built from) and
     `release_profile` (whether the run was the release experiment). Before
     the judge runs, `soak.sh` removes the outdir's `soak-results.json` and
     `archive-row.json`, so a re-used outdir never offers an earlier run's.
     It writes the row only when the judge exits 0 or 1, the two exits that
     wrote results. A judge that wrote nothing, or a row `report soak-row`
     refused (it prints why: a run launched from a tree with uncommitted
     changes, results without a `judge_commit`), leaves no
     `archive-row.json`, and the run gets a failed row typed by hand
     (step 7).
   - A commit that replaces the frozen one restarts the whole step on the
     same VM (and on the arm64 VMs): `release-vm-soak.sh stop` on the running soak, then setup's
     checkout stage (or `release-vm-corpus.sh` on the new sha, which checks
     it out), then the chain above. A reused VM still holds the previous
     commit's binary at `~/ts-transformer/target/release/tst-interop`, the
     path the corpus phase and the soak run, so first confirm on each VM
     that the new build lands there:
     `cargo metadata --format-version 1 --no-deps | jq -r .target_directory`
     in the checkout prints `~/ts-transformer/target`, and neither
     `env | grep -E '^(CARGO|RUSTFLAGS|RUSTUP)'` nor `~/.cargo/config*`
     redirects it. The corpus phase and `soak.sh` make the first check
     themselves.
7. **The archive-entry PR.** A docs-only PR adds the rows below to
   `tests/coverage/evidence-archives.toml`, each with the frozen commit as
   its `tree`. Every run `release-vm-soak.sh launch` started on a candidate
   commit gets a row, and so does every `release-vm-corpus.sh` run on one,
   failed runs included; a drill (`soak.sh` run directly, or a run under
   `TSTRANS_NOT_A_RELEASE=1`) never does. A run on the candidate commit
   that is not the release experiment (another `--profile`, a bisect form)
   is launched under `TSTRANS_NOT_A_RELEASE=1`, so it gets no row: its
   `soak.sh` still writes `archive-row.json`, with `release_profile =
   false` (its judge's reasons include `not_a_release is true`). Such a
   row in the table, newer than the release run on the same tree and
   declaring at least `[soak] required_duration_s`, is the soak the gate
   judges, and the gate refuses it: it did not run the release profile.
   A run stopped for an operator
   error gets a failed row, with the cause in an `[archive.waiver]` table.
   A row's `date` is the UTC date the run completed, the date part of its
   emitted `completed_utc` (the validator refuses a row whose two
   disagree), or, for a stopped run, the UTC date it was stopped. The
   validator refuses a `date` or `completed_utc` after the current UTC day.

   The soak and corpus rows are written by the tools, as JSON in each run's
   `archive-row.json`. Copy each verbatim into TOML and add `id`; a soak
   row also gets a `note` (the corpus tool writes the corpus row's own, so
   adding one there is a duplicate key). Paste the JSON into the PR's
   description; change no other key.
   - the soak, from the x86 soak's `archive-row.json`: `expected_duration_s`
     is the one its `soak-config.json` declares (at least `[soak]
     required_duration_s`), `legs` the judged legs, `arch = "x86_64"`; the
     gate requires `release_profile = true` and a `judge_commit` that is
     the row's `tree`;
   - the corpus run, from the `archive-row.json` that `release-vm-corpus.sh`
     wrote into the run directory (and printed): the counts,
     `new_explained` and `removed_explained` (the new and the removed
     captures the sweep accepted with `--accept`),
     `baseline_manifest_sha256` and `manifest_sha256` (the digests of the
     baseline's `manifest.txt` and of the `digests/manifest.txt` this sweep
     wrote), `baseline_digests_sha256` and `digests_sha256` (the decoded
     results; step 6), `acceptances_sha256` and `producer_commit`. A row
     without `manifest_sha256` is NO-GO in release mode, and one without
     `new_explained` is judged by the weaker count rule (its counts may add
     up to less than `files`). Its `files`
     must equal `expected_files` in the file's `[corpus]` table. When the
     corpus has changed, the same PR updates `expected_files` and
     `expected_manifest_sha256` (step 6). The same PR commits each corpus
     row's `acceptances.txt` (a failed run's too, in its
     `<dir>-prev-<UTC>` directory once a later run has moved it aside) as
     `tests/coverage/corpus-acceptances/<id>.txt`, byte for byte: the table does not load while a corpus row's
     `acceptances_sha256` names a file that is missing, differs, or counts
     another number of acceptances of a kind than the row;
   - the arm64 soak, from its own `archive-row.json` (`arch = "aarch64"`),
     and the arm64 stress run, with `arch = "aarch64"`, by hand. A soak or stress row dated
     2026-11-04 or later must carry `arch`; the validator refuses one without it, and an older row
     without it is an x86_64 row. The arm64 soak row needs `expected_duration_s` like the x86
     one (the validator refuses a soak row without it), and from 0.11.0 the
     gate holds it to the same duration, the same five legs and the same
     profile and judge rules;
   - `overall_pass` exactly as the harness printed it. A failed harness
     verdict stays `false`; the maintainer's review goes in
     `[archive.waiver]` (the verdicts it covers, the reason, the reviewer,
     the date and the release that fixes the cause). A release needs a raw
     pass, so a harness defect is fixed and the soak rerun. The verdict is
     the one the run's own judge printed when the run ended. Judging an old
     harvest again with a newer `report soak` is a diagnostic: its pass is
     never a row's `overall_pass`, and no tree is qualified on one.

   Then render the benchmarks page with the arm64 ceilings beside the x86
   ones: `benchmarks-page.sh <x86 archive> --arm <arm archive>`.

   This PR does not move `[corpus] expected_baseline_digests_sha256`: it was
   set before the freeze (step 2), and the gate checks the corpus row's
   `baseline_digests_sha256` against it. A row that differs compared with
   other decoded results than the previous release's; it is a finding, and
   the corpus phase runs again against the right baseline.

   Rows are judged by `date`, newest first; two rows with the same date are
   ordered by their position in the file, the later row being the newer, so
   rows of one date go into the file in the order their runs completed. The
   validator refuses two soak rows of one arch, or two corpus rows, of one
   date whose `completed_utc` times contradict their file order. The
   gate reads a soak or corpus row for any commit whose tree matches the
   qualified one outside the release documents, `scripts/gen/` and a version
   sweep.

   The same PR adds the soaks to the runs table on the
   [validation evidence page](/docs/project/validation-evidence.md).
8. **Destroy the VMs** once every archive is harvested and checked. They
   were provisioned from the maintainer's own infrastructure configuration,
   which lives outside this repository; run the targeted destroy from that
   configuration's directory. It names the instances and their security
   groups:
   ```bash
   terraform destroy \
     -target=aws_instance.soak_vm -target=aws_instance.soak_vm_arm \
     -target=aws_security_group.soak_access \
     -target=aws_instance.stress_vm -target=aws_instance.stress_vm_arm \
     -target=aws_security_group.stress_access
   ```
9. **The date commit.** One commit: bring the
   [release findings ledger](/docs/project/release-findings.md) up to date
   (one row per defect found during this release-candidate cycle, with the
   class of test that now covers it, and `open` in `Fixed in` for one that
   ships with a workaround), then set the date around two runs of the
   generator:
   ```bash
   bash scripts/gen/known-issues.sh --write   # the marker is still there: the list goes into [X.Y.Z]
   # replace the date placeholder with the release date and delete the <!-- TODO(release) line
   bash scripts/gen/known-issues.sh --write   # the new [Unreleased] stub gets the open issues carried over
   bash scripts/gen/known-issues.sh --check
   ```
   The dated section keeps the block the first run wrote; without the marker
   the generator writes into `[Unreleased]` only, so a row recorded after
   this commit reaches the next release's list, not this one's. The commit
   touches `CHANGELOG.md` and the ledger under `docs/` only, both release
   documents, so the frozen tree still stands for it.
10. **Qualify the candidate.** Once `ci` is green on the date commit, dispatch
    the qualification run on that exact commit, in release mode:
    ```bash
    gh workflow run release-qualify.yml -f sha=<the full 40-hex commit sha> -f release=true
    ```
    The commit must be on `main` or be a `v*` tag; the run's `resolve` job
    refuses anything else. Dispatch from a ref whose workflows match the
    commit (`main` while it points at the frozen commit; if `.github/` or
    `scripts/gen/` changes on main after the freeze, that is a thaw, so
    re-freeze; a dispatch from any other ref produces an attestation
    `release-eligible` refuses at tag time, because it accepts only
    `refs/heads/main` or a release tag): `resolve` and the collector refuse a commit whose
    `.github/` or `scripts/gen/` differs from the workflow definitions that
    ran. The workflow files come from the dispatched ref and the scripts their
    jobs run from the qualified commit, so only a commit that carries the
    workflow's scripts can be qualified. One run calls the wheels, JVM, interop,
    sanitizer, fuzz, ABI, instruction-count and semver legs in rehearsal mode (nothing is
    published) and writes a record. The run must end **GO**: every leg
    succeeded on that commit, the tree was clean, the `ci` result came from a
    push or dispatch run rather than a pull-request run, no workflow
    definition under `.github/` or `scripts/gen/` differs from the qualified
    commit, and the interop census matches `expectations.toml`. `release=true` adds the release gate: GO
    also needs, on x86_64 and from 0.11.0 on aarch64 too, a passing soak archive that declares at least the required
    duration (`[soak] required_duration_s`, 172 800 s) and all
    five legs (srt, rist, rtsp-publish, rtsp-publish-es, whep), and a
    newest corpus archive on a tree equivalent to the qualified commit, which passed, swept the declared
    `expected_files` count and replayed all five paths (at least one file,
    none failed), with no change outside `CHANGELOG.md`, `docs/`,
    `tests/coverage/evidence-archives.toml` and
    `tests/coverage/corpus-acceptances/` between the soaked tree and this
    commit. The JavaScript under `docs/webrtc/` is not a
    document, because the soak's browser leg runs it. A `v*` tag push
    applies the same gate. On each architecture the gate
    judges the newest release soak that stands for the commit, from that
    architecture's rows only. A newer failed
    soak of any declared duration on the same or an equivalent tree is a
    reason for NO-GO, while a newer passing short run never replaces the
    release-length pass. The newest corpus row on an equivalent tree is the one
    judged, so a newer failed corpus run blocks and a newer passing one
    replaces an earlier failure. The arm64 soak gates from 0.11.0: the
    record names the aarch64 archive it judged as `release_vm.arm_soak`,
    says so with `release_vm.arm_soak_gates`, and prefixes its reasons
    `soak (aarch64)`; a release with no aarch64 soak archive for the tree,
    or one that is failed, waived, short, leg-short or superseded, is a
    NO-GO. The 0.10.0 record has no `arm_soak_gates`: its arm64 soak was
    recorded beside the x86 one and did not gate. Without
    the input the record is a mid-cycle one and states that the gate was not
    applied.

    A **NO-GO** record lists its reasons. Among them: a failed or missing
    leg, a stale `ci` result, a dirty tree, an unexpected interop failure, a
    break the version number does not admit; a missing, failed, waived,
    short, superseded or leg-short soak archive on either architecture, one
    that does not say it ran the release profile, or one judged by a build
    other than its tree's; a missing, failed or waived corpus archive, one
    that swept a different file count or capture set, compared with no
    baseline, with another capture set or with decoded results other than
    the pinned ones (or with the pin empty), records failure counts, lacks
    its counts, its digests, its acceptance appendix or its producer, or was
    produced by a build other than its tree's; and a newer corpus row whose
    tree git cannot resolve and that could not stand for a release. This is
    a summary: the record's `verdict_reasons` are the full list, and the archive
    table's header in `tests/coverage/evidence-archives.toml` states each
    key's rule. A real leg failure is a finding to fix, not a rerun; rerun
    only a failure that belongs to a ledgered flake class.

    The `ci` leg is the newest `push` or `workflow_dispatch` run of `ci.yml`
    whose head commit is the qualified one, ordered by creation time and
    then run id, whatever its conclusion (`scripts/ci/ci-run-select.jq`).
    A `ci` dispatch whose `sha` input is not the full tip of the dispatched
    ref fails at its first job (`dispatch-sha`), skips the rest, and is
    still recorded under the ref's tip. When that tip is the commit you
    qualify, the red run is the newest one and the qualification reads `ci`
    as failed. Dispatch `ci` again on that ref with the tip's full sha
    (`git rev-parse <ref>`) and let it finish before qualifying; a rerun of
    the older push run keeps its creation time, so the failed dispatch would
    still be the newest.

    Two dispatches of one workflow on the same ref run side by side; neither
    cancels the other. In a dispatched run, a sanitizer, fuzz or interop job shown as
    `cancelled` that nobody cancelled was cut by its own job cap: read its failing step, and if that is an
    install step, no test ran and the job is rerun alone (the runner-setup
    class in `docs/project/ci-flakes.md`).

    The semver leg (`scripts/dev/semver-checks.sh`, cargo-semver-checks per
    public crate against the previous release tag) gates a release candidate.
    A candidate is a release qualification, or any tree whose workspace
    version differs from the previous tag's, which is every tree after the
    version sweep. For a candidate the report must exist, its step must have
    succeeded and every crate must have been analysed; a report that did not
    run is a NO-GO, never "no breaks". The collector does not take the
    report's word for "every": it lists the crates that hold a
    `public-api.txt` at the qualified commit, and the report must name each
    of them exactly once and no other crate. A crate is broken when the
    tool ended with exit status 100 or counted a failed check; a row in
    which the two disagree is a NO-GO, and a malformed row ends the
    collection. A break is admitted only when the
    workspace version opens a new compatibility line against the previous
    tag: a new minor before 1.0, a new major from 1.0. A break under a patch
    bump is a NO-GO, so is a release whose workspace version still equals
    the previous tag's or is below it, so is a run that recorded no
    previous tag, and so is a report whose previous tag is not the one the
    ABI leg compared with. Both this gate and the VM scripts' version check
    compare with the newest release tag by version order, so a maintenance
    release cut behind a newer tag (a 0.10.1 once v0.11.0 exists) is refused
    by both, and there is no override today. On a development tree before
    its version sweep
    the report stays informational, because breaks land there before the
    release has its number. The record's `semver_gate` holds the inputs: the
    previous tag and its version, the workspace version, whether the tree
    was a candidate, whether the two versions share a line, the break count
    and the crates the report had to name.

    The ABI leg compares against the previous tag's C package from that
    tag's Release only when `SHA256SUMS` and the package's build-provenance
    attestation, signed by `release-qualify.yml` at that tag, verify it.
    Otherwise it builds the previous tag from source, and the record's ABI
    source reads `built: <reason>` instead of `attested`. Two cases always
    take the source build, by design: a fork, since the check names the
    signing workflow by the `aklofas/ts-transformer` slug, and a runner
    whose `gh` lacks the attestation flags, which records
    `built: attestation verify failed`.

    The run's bundle holds `qualification.json`, the rendered
    `qualification.md`, `TREE-EQUIVALENCE.txt`, the SBOMs, `SHA256SUMS`, the
    build attestations, the C package and the cargo-semver-checks report
    (`semver-checks.json` and one `semver-<crate>.txt` per crate). Download it from the run's
    artefacts. `TREE-EQUIVALENCE.txt` states the collector's decision: the
    qualified commit (and the tag on a tag push), then one block for the
    x86_64 soak and one for the aarch64 soak, each with the commit that soak
    ran on, the number of paths that supersede it (none for a GO), then,
    each under its own heading, the generator paths and the version-sweep
    files the gate admitted, the release documents that changed, and every
    path that differs between that soak's commit and the qualified one.
    `bash scripts/gen/qualification.sh tree-equivalence` prints the
    same text for the committed record. The record's
    `release_vm.soak.equivalence` lists the release documents
    (`changed_release_documents`), the generator paths
    (`changed_generators`) and the version sweep (`version_sweep`: the two
    workspace versions and the files it changed) that the soaked tree stands
    across.

    The instruction-count leg (`scripts/dev/bench-ir.sh`) builds tst-core
    at the previous release tag and at the candidate on one runner, runs
    fixed workloads under callgrind and fails when a workload executes more
    than 3 % more instructions per iteration, unless
    `tests/coverage/bench-accepted.toml` carries a row for it that says what
    the instructions buy. `ci` runs the same comparison on every push and
    pull request, so add that row in the pull request that causes the
    growth; a row added after the freeze is a change outside the release
    documents. Instruction counts do not see cache, alignment or
    branch-prediction effects, and both commits are built with the
    candidate's pinned toolchain, so a toolchain bump between the two does
    not show up either.

    The fuzz leg (`fuzz.yml`, called by the run) fuzzes every target in
    `tests/coverage/fuzz-targets.toml` on the qualified commit: for 60 s
    each in a mid-cycle run, for 600 s each when `release=true` or a `v*`
    tag push makes the run a release qualification. The targets are dealt
    into eight parallel jobs, about an hour each at 600 s. In release mode
    the collector refuses a fuzz leg that ran less than 600 s per target
    (`fuzz: ran 60 s per target; a release needs at least 600`), so a
    release cannot be qualified on the short run. In either mode the record
    is a NO-GO when a declared target did not run, ended before its time or
    crashed. A crash fails its job after the job's other targets ran, and
    the run keeps the reproducer and the target's last output as the
    artefact `fuzz-failed-shard-<n>-<crate>-<target>` (with more than one
    failed target in a job the name ends `-and-<k>-more`, and the artefact
    holds them all); reproduce it with
    `cargo +nightly fuzz run <target> <file>` in `crates/<crate>/fuzz`. A
    target that fuzzed for its time and exited 0 passed even when it left
    artefact files: libFuzzer writes `slow-unit-*` for an input that took
    over ten seconds and goes on. The job raises a warning that names the
    target and keeps the files and the target's last output as the artefact
    `fuzz-kept-shard-<n>`, and the result job's summary counts them; read
    them before the tag, because a slow input to a parser is a finding even
    though it does not change the verdict. The record's fuzz line states
    the seconds per target. To run the leg alone
    on a commit:
    ```bash
    gh workflow run fuzz.yml -f sha=<the full 40-hex commit sha> -f seconds_per_target=600
    ```
11. **Commit the record.** In a docs-only PR, add the run's
    `qualification.json` as `docs/project/qualification.json` (CI's
    `check-qualification` step verifies the page matches it) and render the
    evidence page's generated block:
    ```bash
    bash scripts/gen/qualification.sh --write
    ```
    Keep the run's bundle: its `semver-checks.json` feeds the API break
    table after the tag (Release procedure, step 8).
12. **Maintainer-local checks.** Some validation needs inputs that are not on a
    CI runner, so the record lists them as `maintainer_local` and they stay
    with you. Run each and note the result before tagging:
    - the wall-clock benchmark comparison against the baseline saved at
      the previous tag. It is a report with no threshold: where the linker
      places unchanged code moves a criterion number by up to a fifth, so
      the instruction-count leg of step 10 is the gate;
    - the mux-to-file run: the `mux_to_file` example muxes 3 600 s of
      synthetic frames to a file as fast as it can, a few seconds of wall
      clock. It shows that an hour of stream time muxes without an error
      and nothing more; the endurance evidence is the release soak of
      step 6.

    The long fuzz runs, 10 minutes per target, are the fuzz leg of step 10
    from 0.11.0. The 0.10.0 record lists them here, and names the
    mux-to-file run a one-hour soak, because they were run by hand for that
    release.

    The real-capture corpus check runs on the release VM in step 6.

    The separate pre-release validation battery is retired. Its other steps
    are covered as follows:

    | Former step | Now covered by |
    |---|---|
    | Regression tier | `ci` |
    | Baseline mux | the interop matrix's generated input |
    | `tsanalyze` / `tspsi` / `ffprobe` goldens | the `analyze/{tsanalyze,tsp-analyze,ffprobe}/*` cells |
    | FFmpeg muxer differential | retired; the `srt-live/*` and `decode/*` cells use FFmpeg as a peer |
    | Player decode matrix | the `decode/*` cells |
    | C demux round trip | `bindings/c/tests/receiving/demux_receiver_loopback.rs` |
    | HLS segment probe | the `hls/{ffmpeg,tsp}-pull` cells and `crates/tst-hls/tests/net_hls_e2e.rs` |
    | PTS-rollover and PCR-jitter checks | removed; they never ran |
13. **Tag** the commit that carries the qualification record from step 11,
    following the release procedure below. Before tagging, run
    `bash scripts/gen/qualification.sh release-eligible --sha <the commit you will tag>`
    with `gh` signed in. It exits non-zero, naming each reason, unless:
    - the record is a release-mode qualification (`release_vm.release_mode`);
    - its verdict is GO;
    - it is not a pull-request rehearsal;
    - the commit differs from the record's `source.sha` in release documents only;
    - `tests/coverage/evidence-archives.toml` and every acceptance appendix
      under `tests/coverage/corpus-acceptances/` are the same at both
      commits: the record judged the archive table at its own commit, so a
      row added or changed after it (a newer failed run, a raised
      `required_duration_s`) or an appendix edited after it needs a new
      qualification run;
    - a build-provenance attestation by `release-qualify.yml` on `main` or
      a release tag covers the committed file's sha256, so the file is the
      bundle's, byte for byte. `release-eligible` reads the attestation's
      payload (the subject digest, the workflow and its ref) through `gh`;
      it does not verify the signature. The publish workflows of the tag do,
      right after it: `gh attestation verify docs/project/qualification.json`
      with a certificate identity of `release-qualify.yml` on
      `refs/heads/main` or a `refs/tags/vX.Y.Z` (the command is in
      `crates-io.yml`, `jvm-jar.yml` and `python-wheels.yml`; run it by hand
      to check before the tag).

    `render --check` is unchanged: a committed GO of a main or tag commit is
    admissible, and historical records stay admissible mid-cycle. Three commits and two records are
    involved, each in one place:
    - the committed `docs/project/qualification.json` was collected on the
      commit it names (`source.sha`), the one step 10 qualified; the tag sits
      on the record PR's merge, which changes release documents only;
    - the tag push runs `release-qualify` again on the tagged commit, and
      that run's record (with `source.tag`) is in the Release bundle beside
      its `TREE-EQUIVALENCE.txt`;
    - the heavy evidence, the soak and the corpus run, ran on the soaked
      tree both records name in `release_vm`, and the equivalence file shows
      that tree differs from the qualified one only in release documents,
      `scripts/gen/` and a version sweep.

    The tag-time qualification reads the newest `push` or `workflow_dispatch`
    `ci` run on the sha, which is the record PR's merge push. A red one is
    rerun (`gh run rerun <id> --failed`) or fixed before tagging.

## Release procedure

(`vX.Y.Z` below stands for the release tag, e.g. `v0.3.0`.) The tag goes on
the record PR's merge commit (step 13 above). The tag push's own
qualification record and tree-equivalence proof are attached to the draft
Release; the committed record stays the one step 10 collected.

1. **Tag and push** (only after explicit maintainer confirmation — Maven
   Central is immutable):
   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```
2. The tag triggers all three publish workflows (`crates-io.yml` is
   covered in its own section below). Each one, and the Release attach in
   `release-qualify.yml`, first runs `release-eligible` (step 13) and stops
   on a record that is not release-eligible for the tagged commit:
   - **python-wheels.yml** builds wheels + sdist and **publishes to PyPI via
     OIDC trusted publishing.** **Watch the publish job:** if any required
     wheel leg is cancelled or stuck queued, the `needs:`-gated publish job
     is *skipped* (not failed); a skipped publish means nothing reached PyPI
     (the v0.1.0 failure mode).
   - **jvm-jar.yml** builds the 4 native libs, assembles the fat jar, then the
     `publish` job uploads a signed bundle to the **Central Portal (staged)**.
     The tag-only publish tasks, and the macOS, Windows and Linux ARM legs,
     meet the Gradle dependency verification for the first time on a runner:
     a verification failure there means regenerating the metadata on that
     platform and reviewing the diff (`CONTRIBUTING.md`), never switching
     verification off.
3. **Release Maven manually:** https://central.sonatype.com → Deployments,
   inspect the staged `org.tstrans:tstrans-jvm:X.Y.Z` bundle (validation must
   pass), then click **Publish**. It appears on Maven Central shortly after.
4. **Verify BEFORE advertising:**
   - Run `bash scripts/release/post-publish-consumers.sh X.Y.Z` once the
     registries list the release. It builds a consumer from each registry in
     a temp dir, retrying while the indexes catch up: a fresh venv with
     `pip install tstrans==X.Y.Z` that imports the package and checks its
     version; a Cargo project on exact-version dependencies of the library
     crates with no `[patch]` (the vendored C libraries build from the
     published packages, about ten minutes cold); and a Gradle project on
     `mavenCentral()` that runs the module-path consumer against
     `org.tstrans:tstrans-jvm:X.Y.Z`. Each part prints `PART <name>: rc=N`;
     any non-zero part blocks the announcement. It runs on this host's
     platform only, from the tagged checkout (the module-path consumer is that
     checkout's `bindings/jvm/src/moduleSmoke`), and needs `python3` with
     `venv`, `cargo` and `jq`, `gradle` and a JDK 17 or newer. The Python part
     takes wheels only, so it fails on a platform or Python with no wheel;
     unset `CARGO_TARGET_DIR` first, or the consumer builds outside its temp
     dir.
   - Every crate page at `https://crates.io/crates/<pkg>` shows X.Y.Z and
     the docs.rs builds are green (see the crates.io section below).
   Only **after** both checks pass, announce the release.
5. **Promote the corpus baseline.** The corpus run pushed its digests as the
   soaked commit's unreleased baseline; the next release compares with them
   under the tag's name:
   ```bash
   aws s3 cp --recursive s3://<bucket>/baselines/unreleased-<soaked sha>/ \
     s3://<bucket>/baselines/vX.Y.Z/
   ```
   `<soaked sha>` is the full commit the record's `release_vm.corpus.tree`
   names.
6. **GitHub Release.** The tag push also runs `release-qualify.yml` again.
   The publish workflows above do not wait for it: `jvm-jar.yml` and
   `python-wheels.yml` publish on their own tag triggers, in parallel,
   whatever that run's verdict. The pre-tag dispatch in step 10 of the
   checklist is the real gate. On a GO the tag run attaches the bundle and
   the C package to a **draft** Release for the tag. Edit that draft's notes
   from the CHANGELOG highlights block and publish it; do not create a second
   Release by hand. If the record is not a GO, no draft is created: read the
   reasons, then create the Release by hand. To qualify again after the tag,
   re-run the tag's own run (`gh run rerun <id>`), not a dispatch on the
   frozen sha: the tag sits on the record commit, so on the frozen commit
   the previous release tag is the new tag itself and a release-mode run
   there reports a missing version sweep.

7. **Save the benchmark baseline.** On a quiet machine, run tst-core's
   criterion benches on the tag's tree and keep the result outside
   `target/` as the next release's wall-clock comparison base:
   `CRITERION_HOME=<dir> cargo bench -p tst-core --bench '*' -- --save-baseline main`.
   Note the commit, the toolchain and the machine beside it.
8. **The first PR after the tag.** A change to any of these files between
   the record and the tag makes `release-eligible` refuse the tag (checklist
   step 13), so they wait until the tag has been pushed:
   - Clear the advisory-db pin: set `rev = ""` in
     `tests/coverage/advisory-db-pin.toml` again, so `ci` checks the live
     database until the next release prep.
   - Move `[corpus] expected_baseline_manifest_sha256` in
     `tests/coverage/evidence-archives.toml` to the released set's digest,
     the `manifest_sha256` of the release's corpus row (the digests step 5
     promoted), so the next release's sweep must compare with them. (The
     decoded-results pin beside it is set by the next release-prep PR,
     checklist step 2.)
   - Add the release's row to `tests/coverage/api-churn.toml` and render the
     break table of the [API stability page](/docs/reference/api-stability.md),
     from the `semver-checks.json` in the bundle of the step 10 qualification:
     ```bash
     python3 scripts/gen/api_churn.py tally <the bundle's semver-checks.json> --release X.Y.Z
     bash scripts/gen/api-churn.sh --write
     ```
     `tally` prints the four tier counts of the row; it stops, naming the
     line, at a break line no classification row covers, at a crate whose
     parsed lines differ in number from the report's item count, and at a
     crate the tool reported broken with no break line parsed. The table
     therefore shows a release from the first commit after its tag.

## crates.io publish (Rust crates)

`ts-transformer` publishes its 12 publishable Rust library crates to
crates.io. Since the v0.4.0 first publish this is **wired to CI via
Trusted Publishing (OIDC)**: pushing a `v*` release tag runs
`.github/workflows/crates-io.yml`, which publishes all 12 crates in
dependency order with per-layer OIDC-minted tokens — no maintainer-held
API token. The crates.io side of the binding (per crate: repository
`aklofas/ts-transformer`, workflow `crates-io.yml`, environment
`crates-io`) lives at each crate's Settings → Trusted Publishing page;
renaming the workflow file or environment breaks it on both sides. Only the
tag-only `publish` job enters the `crates-io` environment, and the
environment's deployment policy in the repository's Settings → Environments
admits `v*` tags only. The policy is a repository setting, not a file in the
tree, so the maintainer sets it once and checks it before a release.

**At release time:** the tag you push for PyPI/Maven triggers this too.
Watch the `crates-io` run; after it goes green do the same per-crate
verification as always — `https://crates.io/crates/<pkg>` shows the new
version, docs.rs builds are green. **First green OIDC publish → revoke
the maintainer API token** (it becomes dead weight; the OIDC path is
then the only publisher).

**If the run fails mid-sequence:** fix the cause and re-run the job —
the layer script (`scripts/release/publish-crates-layer.sh`) skips
crates already live at their current version, so re-runs fast-forward
through the published prefix (crates.io publishes are immutable; that
skip is what makes re-running safe). Versions are resolved per crate
from `cargo metadata` — `tstrans-mbedtls-src` carries a build-metadata
suffix (`X.Y.Z+<mbedtls-version>`), so there is no single shared
version string.

**Rehearsal:** the workflow's `rehearse` job, on `workflow_dispatch` or a PR
touching the workflow file or the release scripts, runs the identical
sequence as `cargo publish --dry-run` — packages and verify-builds
everything, uploads nothing. It has neither the environment nor an OIDC
token, so it cannot publish. The rehearsal
resolves internal dependencies from the tree (a `[patch.crates-io]` table
written by `scripts/release/dry-run-patch-config.sh`, dry-run only), so it
also passes after a release version sweep, when the index cannot yet
satisfy the bumped `version =` keys. To rehearse locally at such a
version, set any local `.cargo/config.toml` aside, write the patch table,
run each layer in the workflow's order, then put the local config back:

```bash
mkdir -p .cargo
[ ! -f .cargo/config.toml ] || mv .cargo/config.toml .cargo/config.toml.keep
bash scripts/release/dry-run-patch-config.sh > .cargo/config.toml
PUBLISH=0 bash scripts/release/publish-crates-layer.sh tstrans-mbedtls-src   # then each later layer
rm .cargo/config.toml
[ ! -f .cargo/config.toml.keep ] || mv .cargo/config.toml.keep .cargo/config.toml
```

### Manual fallback (token-based)

If the OIDC path is unavailable, the pre-0.4.1 manual flow below still
works with a maintainer API token (scope: publish-update). It follows
the same order and verification steps the workflow automates.

**Publish order** (topo-sorted from the dependency graph — a crate cannot
publish until every crate it depends on with a `version =` key is already
live on the index):

1. `tstrans-mbedtls-src` (no internal dependencies — the base of the chain)
2. `tstrans-srt-sys`, `tstrans-rist-sys` (each depends on `tstrans-mbedtls-src`
   as a build-dependency; these two can publish in either order relative to
   each other)
3. `tst-core` (no internal path dependencies with a `version` key)
4. `tst-pipeline` (depends on `tst-core`)
5. `tst-udp`, `tst-tcp`, `tst-hls`, `tst-rtp`, `tst-webrtc`, `tst-srt`,
   `tst-rist` (each depends on `tst-core` and `tst-pipeline` — the shared
   `tst_pipeline::binding` layer — with pinned `version` keys; `tst-srt`
   additionally depends on `tstrans-srt-sys` and `tst-rist` on
   `tstrans-rist-sys` — both already live from layer 2 — and `tst-webrtc`
   on `tst-rtp`, so publish `tst-webrtc` after `tst-rtp` is visible on the
   index. The rest publish in any order once layers 2-4 are live)

For each crate, in the order above:

```bash
cargo publish --dry-run -p <pkg>   # catches metadata/packaging problems for free
cargo publish -p <pkg>
```

**Wait for index visibility between layers** — crates.io's index takes on
the order of tens of seconds to a couple of minutes to propagate a fresh
publish; a same-session `cargo publish` for a *dependent* crate can otherwise
fail with the same "no matching package named ..." error the
`publish-package-sanity` CI rail's manual-fallback branch works around
pre-first-publish (see below). Confirm the crate's `https://crates.io/crates/<pkg>`
page is live before moving to the next layer, not just that the `cargo
publish` command returned success.

**Post-publish, before moving on:**
- Check `https://crates.io/crates/<pkg>` resolves and shows the expected
  version.
- Check the docs.rs build status at `https://docs.rs/<pkg>` — docs.rs builds
  automatically on publish; a build failure there (e.g. the vendored native
  source failing to compile in docs.rs's sandboxed build environment) is a
  real signal worth investigating even though it doesn't block the publish
  itself.

**Rail note:** the `publish-package-sanity` CI rail
(`scripts/check/rust/publish-package-sanity.sh`) cannot run a real `cargo
package --no-verify` on `tstrans-srt-sys` / `tstrans-rist-sys` whenever the
`tstrans-mbedtls-src` version they pin is not yet live on crates.io
(Cargo's packaging step validates every
path-dependency-with-a-`version`-key against the real index, independent
of `--no-verify`). That happens in two windows: before the first-ever
publish, and — recurring every release — between a version sweep and the
new version's publish. In both, the rail falls back to a manual tar+gzip
size reconstruction of the exact `cargo package --list` file set and
self-heals the moment the new `tstrans-mbedtls-src` version is live.

## Notes

- Every workflow and composite action pins its actions by commit SHA,
  including `dtolnay/rust-toolchain`, which used to follow its moving
  `stable` ref. Dependabot moves those pins weekly; a toolchain or action
  update arrives as its pull request, never by a tag moving.
- Maven Central releases are **permanent/immutable** — a bad bundle means
  shipping a corrective `0.2.1`, never overwriting. That is why the publish
  stages for manual inspection (`publishToMavenCentral(automaticRelease =
  false)` in `bindings/jvm/build.gradle.kts`). Confirm that flag's current
  value before publishing if you intend to change the staged behavior.
- crates.io publishes are likewise **permanent/immutable** — a published
  version can never be overwritten or deleted, only `cargo yank`ed (which
  hides it from new dependency resolution but does not remove it from the
  index). A bad crates.io publish means shipping a corrective patch version,
  same as Maven above.
- If the Portal upload fails with an opaque error, re-run the publish with
  `--info` added to the `./gradlew publishToMavenCentral` invocation to capture
  the HTTP response body from the Portal.
- The fat jar covers linux-x86_64/aarch64, macos-aarch64, windows-x86_64.
  macOS Intel (`macos-x86_64`) is deferred — see
  [deferred-features.md](deferred-features.md). Intel-Mac Python users install
  from the sdist.
