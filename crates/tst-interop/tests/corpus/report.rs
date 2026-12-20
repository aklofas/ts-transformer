use std::collections::BTreeMap;
use std::process::Command;

use tst_interop::build_info::BUILD_COMMIT;
use tst_interop::corpus::inventory::{self, FileEntry, Inventory};
use tst_interop::corpus::replay::{self, ReplayArgs, ReplaySummary, UnexpectedExit};
use tst_interop::corpus::report::{self, ArchiveRow, ReportOutputs};
use tst_interop::corpus::subset::{Pick, ReplayPlan};
use tst_interop::corpus::sweep::{Acceptance, Accepted, SweepSummary};
use tst_interop::corpus::{PATHS, RunDir, Sha256Hex};

use crate::temp_dir_named;

fn sha(c: char) -> Sha256Hex {
    Sha256Hex(c.to_string().repeat(64))
}

fn sweep(pass: bool) -> SweepSummary {
    SweepSummary {
        schema_version: 1,
        tree: Some("0123abcd".into()),
        producer_commit: Some(BUILD_COMMIT.into()),
        configs: vec!["default".into()],
        files: 12,
        identical: 10,
        changed_explained: 2,
        changed_unexplained: 0,
        new_no_baseline: 0,
        parse_failures: 0,
        invariant_failures: 0,
        unused_accepts: vec![],
        baseline_matched: Some(12),
        manifest_sha256: Some(sha('o')),
        baseline_manifest_sha256: Some(sha('m')),
        baseline_digests_sha256: Some(sha('d')),
        digests_sha256: Some(sha('e')),
        klv_field_errors: 0,
        files_with_klv_field_errors: 0,
        new_explained: 0,
        new_unexplained: 0,
        baseline_only: vec![],
        baseline_only_explained: 0,
        accepted: vec![],
        per_file: vec![],
        pass,
    }
}

/// The fingerprint of the digest file `write_run` lays down: its name, its
/// length as u64 little-endian, then its bytes.
fn fingerprint_of_digest_files() -> Sha256Hex {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{}.json", sha('a')).as_bytes());
    h.update((DIGEST_FILE.len() as u64).to_le_bytes());
    h.update(DIGEST_FILE);
    Sha256Hex(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

const DIGEST_FILE: &[u8] = b"{\"digest\":1}";

fn replay(pass: bool) -> ReplaySummary {
    let mut max = BTreeMap::new();
    let mut slope = BTreeMap::new();
    for p in PATHS {
        max.insert(p.to_string(), 120_000);
        slope.insert(p.to_string(), 1.5);
    }
    ReplaySummary {
        schema_version: 1,
        sweep_tree: "0123abcd".into(),
        sweep_digests_sha256: fingerprint_of_digest_files(),
        producer_commit: Some(BUILD_COMMIT.into()),
        plan: ReplayPlan {
            schema_version: 1,
            budget_seconds: 7200,
            paths: PATHS.iter().map(|p| p.to_string()).collect(),
            picks: vec![Pick {
                sha256: sha('a'),
                why: "largest".into(),
                prefix_seconds: Some(600),
                seconds: 600.0,
            }],
            trimmed: vec![sha('b')],
            skipped: vec![(sha('c'), "over the pick size cap".into())],
            total_seconds: 600.0,
            predicted_peak_bytes: 4096,
        },
        verdicts: vec![],
        files: 3,
        paths: PATHS.iter().map(|p| p.to_string()).collect(),
        failed: if pass { 0 } else { 1 },
        rss_max_kb_by_path: max,
        rss_slope_kb_per_hour_by_path: slope,
        rss_judged_by_path: BTreeMap::new(),
        rss_note_by_path: BTreeMap::new(),
        unexpected_exits_by_path: BTreeMap::new(),
        restarted_before_by_path: BTreeMap::new(),
        pass,
    }
}

#[test]
fn passing_sweep_and_replay_give_a_passing_row_with_the_counts() {
    let row = report::archive_row(&sweep(true), Some(&replay(true)));
    assert!(row.overall_pass);
    assert_eq!(row.kind, "corpus");
    assert_eq!(row.tree.as_deref(), Some("0123abcd"));
    assert_eq!(
        (row.files, row.identical, row.changed_explained),
        (12, 10, 2)
    );
    assert_eq!(
        (row.replay_files, row.replay_paths, row.replay_failed),
        (3, 5, 0)
    );
    assert_eq!(row.baseline_manifest_sha256, Some(sha('m')));
    assert_eq!(row.manifest_sha256, Some(sha('o')));
}

#[test]
fn a_missing_replay_is_not_a_pass() {
    let row = report::archive_row(&sweep(true), None);
    assert!(!row.overall_pass);
    assert_eq!(
        (row.replay_files, row.replay_paths, row.replay_failed),
        (0, 0, 0)
    );
}

#[test]
fn a_failing_half_fails_the_row() {
    assert!(!report::archive_row(&sweep(false), Some(&replay(true))).overall_pass);
    assert!(!report::archive_row(&sweep(true), Some(&replay(false))).overall_pass);
}

#[test]
fn the_note_is_the_fixed_sentence() {
    let row = report::archive_row(&sweep(true), Some(&replay(true)));
    assert_eq!(
        row.note,
        format!(
            "Sweep 12 files: 10 identical, 2 changed and explained, 0 new and accepted, \
             0 invariant failures, 0 parse failures; replay 3 files over 5 paths, 0 failed. Compared with the \
             baseline whose manifest has SHA-256 {}: 12 captures matched.",
            sha('m')
        )
    );
}

/// A replay that fails only on a receiver exit says so in the row's note and
/// in the block.
#[test]
fn an_unexpected_receiver_exit_is_named_in_the_row_and_the_block() {
    let mut r = replay(false);
    r.failed = 0;
    r.unexpected_exits_by_path.insert(
        PATHS[0].to_string(),
        vec![UnexpectedExit {
            after_pick: Some(sha('a')),
            status: "exit code 134 after bye".into(),
        }],
    );
    let row = report::archive_row(&sweep(true), Some(&r));
    assert!(!row.overall_pass);
    assert!(
        row.note
            .contains("0 failed, 1 unexpected receiver exit(s)."),
        "{}",
        row.note
    );
    let md = report::markdown(&sweep(true), Some(&r));
    assert!(
        md.contains(&format!(
            "- {}: receiver exited unexpectedly after pick {} (exit code 134 after bye)\n",
            PATHS[0],
            sha('a').0
        )),
        "{md}"
    );
}

/// A run without a baseline says so in its row and its block, so a release
/// run that skipped the comparison cannot read as one that made it.
#[test]
fn a_sweep_without_a_baseline_says_so_in_the_row_and_the_block() {
    let mut s = sweep(true);
    s.baseline_matched = None;
    s.baseline_manifest_sha256 = None;
    let row = report::archive_row(&s, Some(&replay(true)));
    assert!(
        row.note.ends_with(" No baseline was compared."),
        "{}",
        row.note
    );
    assert!(row.overall_pass);
    assert_eq!(row.baseline_manifest_sha256, None);
    let json = serde_json::to_string(&row).unwrap();
    assert!(!json.contains("baseline_manifest_sha256"), "{json}");
    let md = report::markdown(&s, None);
    assert!(md.contains("\nNo baseline was compared.\n"), "{md}");
    // The "Restarted before" column lists SHAs, so it is not right-aligned.
    let md = report::markdown(&sweep(true), Some(&replay(true)));
    assert!(
        md.contains("| --- | ---: | ---: | --- | ---: | ---: |\n"),
        "{md}"
    );
    assert!(
        md.contains(&format!(
            "\nCompared with the baseline whose manifest has SHA-256 {}: 12 captures matched.\n",
            sha('m')
        )),
        "{md}"
    );
}

#[test]
fn the_markdown_names_no_path_and_no_capture_file() {
    let md = report::markdown(&sweep(true), Some(&replay(true)));
    assert!(!md.contains('/'), "{md}");
    assert!(!md.contains(".ts"), "{md}");
    assert!(md.contains(&"b".repeat(64)));
    assert!(md.contains(&"c".repeat(64)));
    for p in PATHS {
        assert!(md.contains(p), "{p}");
    }
    let no_replay = report::markdown(&sweep(true), None);
    assert!(no_replay.contains("No replay"), "{no_replay}");
}

#[test]
fn the_markdown_is_deterministic() {
    let a = report::markdown(&sweep(true), Some(&replay(true)));
    assert_eq!(a, report::markdown(&sweep(true), Some(&replay(true))));
}

fn write_run(name: &str, with_replay: bool) -> std::path::PathBuf {
    let dir = temp_dir_named(name);
    std::fs::write(
        dir.join("sweep.json"),
        serde_json::to_string_pretty(&sweep(true)).unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("digests")).unwrap();
    std::fs::write(
        dir.join("digests").join(format!("{}.json", sha('a'))),
        DIGEST_FILE,
    )
    .unwrap();
    if with_replay {
        std::fs::write(
            dir.join("replay.json"),
            serde_json::to_string_pretty(&replay(true)).unwrap(),
        )
        .unwrap();
    }
    dir
}

#[test]
fn the_cli_writes_an_archive_row_that_round_trips_and_prints_the_note() {
    let run = write_run("rep-cli", true);
    let row_file = run.join("row.json");
    let md_file = run.join("block.md");
    let out = Command::new(env!("CARGO_BIN_EXE_tst-interop"))
        .args(["corpus", "report"])
        .arg(&run)
        .arg("--archive-row")
        .arg(&row_file)
        .arg("--markdown")
        .arg(&md_file)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let row: ArchiveRow =
        serde_json::from_str(&std::fs::read_to_string(&row_file).unwrap()).unwrap();
    assert_eq!(row, report::archive_row(&sweep(true), Some(&replay(true))));
    assert!(String::from_utf8_lossy(&out.stdout).contains(&row.note));
    assert!(!std::fs::read_to_string(&md_file).unwrap().is_empty());
}

#[test]
fn a_run_without_a_replay_reports_but_fails_the_row() {
    let run = write_run("rep-noreplay", false);
    let r = report::run(&RunDir { root: run }, &ReportOutputs::default()).unwrap();
    assert!(!r.overall_pass);
}

#[test]
fn a_run_without_a_sweep_is_an_error_that_names_no_path() {
    let dir = temp_dir_named("rep-nosweep");
    let err = report::run(&RunDir { root: dir.clone() }, &ReportOutputs::default()).unwrap_err();
    assert!(!err.contains(dir.to_str().unwrap()), "{err}");
    let out = Command::new(env!("CARGO_BIN_EXE_tst-interop"))
        .args(["corpus", "report"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

fn verdict(path: &str, pass: bool) -> tst_interop::corpus::judge::FileVerdict {
    tst_interop::corpus::judge::FileVerdict {
        sha256: sha('a'),
        path: path.into(),
        pass,
        failures: if pass { vec![] } else { vec!["short".into()] },
    }
}

#[test]
fn the_markdown_table_carries_the_per_path_counts_rss_and_the_dash_fallback() {
    let mut r = replay(false);
    r.verdicts = vec![
        verdict("srt", true),
        verdict("srt", false),
        verdict("udp", true),
    ];
    r.rss_max_kb_by_path.remove("rist");
    r.rss_slope_kb_per_hour_by_path.remove("rist");
    r.rss_max_kb_by_path.insert("srt".into(), 123_456);
    r.restarted_before_by_path
        .insert("srt".into(), vec![sha('b')]);
    r.rss_note_by_path.insert(
        "srt".into(),
        "9000.0 KiB/h over 181 post-warm-up sample(s), above the soak's threshold 200 \
         (recorded, not gated)"
            .into(),
    );
    let md = report::markdown(&sweep(true), Some(&r));
    // A restart is named by the SHA of the pick it preceded.
    assert!(
        md.contains(&format!("| srt | 2 | 1 | {} | 123456 | 1.5 |", sha('b'))),
        "{md}"
    );
    // A path with no recorded restarts, as in an older replay.json, shows -.
    assert!(md.contains("| udp | 1 | 0 | - | 120000 | 1.5 |"), "{md}");
    assert!(md.contains("| rist | 0 | 0 | - | - | - |"), "{md}");
    assert!(
        md.contains("RSS is recorded, not gated; the soak gates memory."),
        "{md}"
    );
    assert!(md.contains("- srt: 9000.0 KiB/h over 181"), "{md}");
    assert!(md.contains("Predicted peak 4096 bytes."), "{md}");
}

#[test]
fn an_rss_slope_above_the_soak_threshold_leaves_a_passing_replay_passing() {
    let mut r = replay(true);
    r.rss_slope_kb_per_hour_by_path
        .insert("rist".into(), 6250.0);
    r.rss_note_by_path.insert(
        "rist".into(),
        "6249.8 KiB/h over 181 post-warm-up sample(s), above the soak's threshold 200 \
         (recorded, not gated)"
            .into(),
    );
    let row = report::archive_row(&sweep(true), Some(&r));
    assert!(row.overall_pass, "{row:?}");
    assert_eq!(row.replay_failed, 0);
}

#[test]
fn a_corrupt_sweep_or_replay_json_exits_two_and_names_no_path() {
    for bad in ["sweep.json", "replay.json"] {
        let run = write_run("rep-corrupt", true);
        std::fs::write(run.join(bad), "{ not json").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_tst-interop"))
            .args(["corpus", "report"])
            .arg(&run)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{bad}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(bad), "{err}");
        assert!(!err.contains(run.to_str().unwrap()), "{err}");
    }
}

fn report_of(run: &std::path::Path) -> ArchiveRow {
    report::run(
        &RunDir {
            root: run.to_path_buf(),
        },
        &ReportOutputs::default(),
    )
    .unwrap()
}

#[test]
fn a_replay_of_another_tree_or_other_digests_is_no_replay() {
    let run = write_run("rep-stale", true);
    assert!(report_of(&run).overall_pass);

    let mut r = replay(true);
    r.sweep_tree = "ffff".into();
    std::fs::write(run.join("replay.json"), serde_json::to_string(&r).unwrap()).unwrap();
    let row = report_of(&run);
    assert!(!row.overall_pass);
    assert!(row.note.contains("earlier sweep"), "{}", row.note);
    assert_eq!(row.replay_files, 0);

    std::fs::write(
        run.join("replay.json"),
        serde_json::to_string(&replay(true)).unwrap(),
    )
    .unwrap();
    assert!(report_of(&run).overall_pass);
    std::fs::write(
        run.join("digests").join(format!("{}.json", sha('b'))),
        b"{}",
    )
    .unwrap();
    let row = report_of(&run);
    assert!(!row.overall_pass);
    assert!(row.note.contains("earlier sweep"), "{}", row.note);
}

#[test]
fn a_replay_without_the_sweep_fields_is_no_replay() {
    let run = write_run("rep-oldfields", true);
    let mut v = serde_json::to_value(replay(true)).unwrap();
    let o = v.as_object_mut().unwrap();
    o.remove("sweep_tree");
    o.remove("sweep_digests_sha256");
    std::fs::write(run.join("replay.json"), v.to_string()).unwrap();
    let row = report_of(&run);
    assert!(!row.overall_pass);
    assert!(row.note.contains("earlier sweep"), "{}", row.note);
}

/// ST 0601 field errors are reported beside the sweep table with no
/// threshold: the verdict and the archive row stay those of the sweep.
#[test]
fn the_markdown_reports_st0601_field_errors_without_a_threshold() {
    let mut s = sweep(true);
    s.klv_field_errors = 7;
    s.files_with_klv_field_errors = 2;
    let md = report::markdown(&s, None);
    assert!(
        md.contains(
            "ST 0601 field errors: 7 across 2 capture(s) (no threshold; a changed count \
             against a baseline is a change that needs acceptance)"
        ),
        "{md}"
    );
    assert!(md.contains("Sweep verdict: pass."), "{md}");
    assert_eq!(
        report::archive_row(&s, None),
        report::archive_row(&sweep(true), None)
    );
}

/// Captures added to or gone from the corpus since the baseline are
/// counted in the sweep table.
#[test]
fn the_markdown_counts_captures_new_to_or_gone_from_the_baseline() {
    let mut s = sweep(true);
    s.new_no_baseline = 3;
    s.new_explained = 2;
    s.new_unexplained = 1;
    s.baseline_only = vec![sha('b'), sha('c')];
    s.baseline_only_explained = 1;
    s.accepted = vec![
        Accepted {
            sha: sha('d'),
            kind: Acceptance::New,
            because: "new capture".into(),
        },
        Accepted {
            sha: sha('b'),
            kind: Acceptance::Removed,
            because: "capture withdrawn".into(),
        },
    ];
    let md = report::markdown(&s, None);
    assert!(
        md.contains(&format!("- {} new: new capture\n", sha('d'))),
        "{md}"
    );
    assert!(
        md.contains(&format!("- {} removed: capture withdrawn\n", sha('b'))),
        "{md}"
    );
    for row in [
        "| New and accepted | 2 |",
        "| New and not accepted | 1 |",
        "| In the baseline only | 2 |",
        "| In the baseline only, accepted | 1 |",
    ] {
        assert!(md.contains(row), "{row}: {md}");
    }
}

/// A retry that fails its preflight leaves no replay for the report to
/// pass: the old PASS was removed when the retry started.
#[test]
fn a_failed_replay_retry_leaves_no_pass_behind() {
    let run = write_run("rep-retry", true);
    assert!(report_of(&run).overall_pass);
    // One capture under the run directory, so the inventory names a path
    // the other corpus directory does not hold.
    let capture = run.join("capture.ts");
    std::fs::write(&capture, b"").unwrap();
    let inv = Inventory {
        schema_version: 1,
        files: vec![FileEntry {
            sha256: sha('a'),
            paths: vec![capture],
            bytes: 0,
            duration_s: 0.0,
            pcr_discontinuities: 0,
            shape: "other".into(),
            pcr_pid: None,
            programs: 0,
            streams: vec![],
            codecs: vec![],
            klv_sets: vec![],
            largest_au_bytes: 0,
            feed_errors: 0,
            probe_error: None,
        }],
        skipped_dirs: 0,
    };
    let run_dir = RunDir { root: run.clone() };
    inventory::write(&inv, &run_dir).unwrap();
    std::fs::write(run.join("replay-rss.csv"), "elapsed_s\n").unwrap();
    std::fs::write(run.join("replay-plan.json"), "{}").unwrap();
    let args = ReplayArgs {
        dir: temp_dir_named("rep-retry-other-corpus"),
        run: run_dir,
        paths: vec!["udp".into()],
        budget_seconds: 60,
        rss_sample_seconds: 1,
    };
    let err = replay::run_with(&args, &mut |_| {}).unwrap_err();
    assert!(err.contains("another corpus directory"), "{err}");
    for name in ["replay.json", "replay-rss.csv", "replay-plan.json"] {
        assert!(!run.join(name).exists(), "{name} survived the failed retry");
    }
    assert!(!report_of(&run).overall_pass);
}

#[test]
fn the_row_counts_accepted_new_captures_so_the_three_counts_add_up() {
    let mut s = sweep(true);
    s.files = 12;
    s.identical = 9;
    s.changed_explained = 2;
    s.new_explained = 1;
    let row = report::archive_row(&s, Some(&replay(true)));
    assert_eq!(row.new_explained, 1);
    assert_eq!(
        row.identical + row.changed_explained + row.new_explained,
        row.files
    );
    assert!(
        row.note.starts_with(
            "Sweep 12 files: 9 identical, 2 changed and explained, 1 new and accepted,"
        ),
        "{}",
        row.note
    );
}

/// A row written before `manifest_sha256` and `new_explained` existed reads
/// with neither, and a row without a manifest digest writes no key for it.
#[test]
fn an_archive_row_without_the_manifest_digest_and_new_count_still_reads() {
    let mut s = sweep(true);
    s.manifest_sha256 = None;
    let row = report::archive_row(&s, None);
    let mut v = serde_json::to_value(&row).unwrap();
    let o = v.as_object_mut().unwrap();
    assert!(!o.contains_key("manifest_sha256"));
    assert!(o.remove("new_explained").is_some());
    let back: report::ArchiveRow = serde_json::from_value(v).unwrap();
    assert_eq!((back.manifest_sha256, back.new_explained), (None, 0));
}

#[test]
fn the_row_names_the_decoded_results_its_baseline_held_and_its_sweep_wrote() {
    let row = serde_json::to_value(report::archive_row(&sweep(true), Some(&replay(true)))).unwrap();
    assert_eq!(row["baseline_digests_sha256"], sha('d').0.as_str());
    assert_eq!(row["digests_sha256"], sha('e').0.as_str());
    // A sweep.json from before the fields: the row writes neither key, so
    // the archive table never holds a null.
    let mut v = serde_json::to_value(sweep(true)).unwrap();
    let o = v.as_object_mut().unwrap();
    assert!(o.remove("baseline_digests_sha256").is_some());
    assert!(o.remove("digests_sha256").is_some());
    let old: SweepSummary = serde_json::from_value(v).unwrap();
    let row = serde_json::to_value(report::archive_row(&old, None)).unwrap();
    let o = row.as_object().unwrap();
    assert!(!o.contains_key("baseline_digests_sha256"), "{row}");
    assert!(!o.contains_key("digests_sha256"), "{row}");
}

/// A run whose sweep accepted two changed captures, one new and one removed,
/// listed out of order.
fn run_with_acceptances(name: &str, because: &str) -> std::path::PathBuf {
    let run = write_run(name, true);
    let mut v = serde_json::to_value(sweep(true)).unwrap();
    v["new_explained"] = 1.into();
    v["baseline_only"] = serde_json::json!([sha('f').0]);
    v["baseline_only_explained"] = 1.into();
    v["accepted"] = serde_json::json!([
        {"sha": sha('f').0, "kind": "removed", "because": "capture withdrawn"},
        {"sha": sha('c').0, "kind": "changed", "because": because},
        {"sha": sha('9').0, "kind": "new", "because": "new capture"},
        {"sha": sha('b').0, "kind": "changed", "because": "the demuxer keeps the stream"},
    ]);
    std::fs::write(run.join("sweep.json"), v.to_string()).unwrap();
    run
}

fn report_cli(run: &std::path::Path, extra: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_tst-interop"))
        .args(["corpus", "report"])
        .arg(run)
        .args(extra)
        .output()
        .unwrap()
}

/// `tests/fixtures/archive-rows/corpus-run/` is a release-shaped run: the
/// build of the swept tree swept it against a baseline, accepted two changes
/// and replayed it. `corpus.json` and `corpus-acceptances.txt` beside it are
/// what `corpus report` writes for it, byte for byte; the qualification
/// collector's tests (`scripts/gen/test_qualification.py`) load the same two
/// files as an archive-table row and its committed appendix. A change to
/// either turns this red; regenerate them from the workspace root with
///
/// ```text
/// F=crates/tst-interop/tests/fixtures/archive-rows
/// cargo run -p tst-interop -- corpus report $F/corpus-run \
///   --archive-row $F/corpus.json --acceptances $F/corpus-acceptances.txt \
///   --completed-utc 2026-12-20T07:08:09Z
/// ```
///
/// and run the collector's tests on the result.
#[test]
fn the_release_shaped_run_writes_the_golden_row_and_appendix() {
    let golden =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archive-rows");
    let out = temp_dir_named("rep-golden");
    let (row, appendix) = (out.join("row.json"), out.join("acceptances.txt"));
    let o = report_cli(
        &golden.join("corpus-run"),
        &[
            "--archive-row".as_ref(),
            row.as_os_str(),
            "--acceptances".as_ref(),
            appendix.as_os_str(),
            "--completed-utc".as_ref(),
            "2026-12-20T07:08:09Z".as_ref(),
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    for (written, name) in [(&row, "corpus.json"), (&appendix, "corpus-acceptances.txt")] {
        let got = std::fs::read(written).unwrap();
        assert!(
            got == std::fs::read(golden.join(name)).unwrap(),
            "tests/fixtures/archive-rows/{name} moved:\n{}",
            String::from_utf8_lossy(&got)
        );
    }
}

#[test]
fn the_appendix_lists_every_acceptance_sorted() {
    let run = run_with_acceptances("rep-appendix", "a stated reason");
    let (appendix, row_file) = (run.join("acceptances.txt"), run.join("row.json"));
    let out = report_cli(
        &run,
        &[
            "--acceptances".as_ref(),
            appendix.as_os_str(),
            "--archive-row".as_ref(),
            row_file.as_os_str(),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = std::fs::read_to_string(&appendix).unwrap();
    assert_eq!(
        text,
        format!(
            "changed {} the demuxer keeps the stream\nchanged {} a stated reason\n\
             new {} new capture\nremoved {} capture withdrawn\n",
            sha('b'),
            sha('c'),
            sha('9'),
            sha('f')
        )
    );
    let row: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&row_file).unwrap()).unwrap();
    assert_eq!(
        row["acceptances_sha256"],
        crate::sha_of(text.as_bytes()).0.as_str()
    );
    assert_eq!(
        (
            &row["changed_explained"],
            &row["new_explained"],
            &row["removed_explained"]
        ),
        (&2.into(), &1.into(), &1.into())
    );
    // Without --acceptances the row still names the appendix it would write.
    let bare = run.join("bare.json");
    assert_eq!(
        report_cli(&run, &["--archive-row".as_ref(), bare.as_os_str()])
            .status
            .code(),
        Some(0)
    );
    let bare: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bare).unwrap()).unwrap();
    assert_eq!(bare["acceptances_sha256"], row["acceptances_sha256"]);
}

#[test]
fn a_reason_with_a_control_character_never_reaches_the_appendix() {
    let run = run_with_acceptances("rep-appendix-ctrl", "two\nlines");
    let appendix = run.join("acceptances.txt");
    let out = report_cli(&run, &["--acceptances".as_ref(), appendix.as_os_str()]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!(
            "the reason accepted for {} holds a control character",
            sha('c')
        )),
        "{err}"
    );
    assert!(!appendix.exists());
}

#[test]
fn the_row_names_the_build_that_produced_the_sweep() {
    let mut v = serde_json::to_value(sweep(true)).unwrap();
    v["producer_commit"] = "1".repeat(40).into();
    let s: SweepSummary = serde_json::from_value(v).unwrap();
    let row = serde_json::to_value(report::archive_row(&s, None)).unwrap();
    assert_eq!(row["producer_commit"], "1".repeat(40).as_str());
}

#[test]
fn a_replay_by_another_build_is_no_replay() {
    let run = write_run("rep-producer", true);
    let with = |name: &str, producer: Option<&str>| {
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run.join(name)).unwrap()).unwrap();
        let o = v.as_object_mut().unwrap();
        match producer {
            Some(p) => o.insert("producer_commit".into(), p.into()),
            None => o.remove("producer_commit"),
        };
        std::fs::write(run.join(name), v.to_string()).unwrap();
    };
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    with("sweep.json", Some(&a));
    with("replay.json", Some(&a));
    assert!(report_of(&run).overall_pass);
    for other in [Some(b.as_str()), None] {
        with("replay.json", other);
        let row = report_of(&run);
        assert!(!row.overall_pass, "{other:?}");
        assert!(row.note.contains("earlier sweep"), "{}", row.note);
        assert_eq!(row.replay_files, 0);
    }
}

#[test]
fn the_row_takes_its_date_from_completed_utc() {
    let run = write_run("rep-completed", true);
    let row_file = run.join("row.json");
    let row = |extra: &[&str]| {
        let mut args: Vec<&std::ffi::OsStr> = vec!["--archive-row".as_ref(), row_file.as_os_str()];
        args.extend(extra.iter().map(|a| std::ffi::OsStr::new(*a)));
        let out = report_cli(&run, &args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&row_file).unwrap())
            .unwrap()
    };
    let dated = row(&["--completed-utc", "2026-12-20T07:08:09Z"]);
    assert_eq!(dated["completed_utc"], "2026-12-20T07:08:09Z");
    assert_eq!(dated["date"], "2026-12-20");
    let leap = row(&["--completed-utc", "2028-02-29T23:59:59Z"]);
    assert_eq!(leap["date"], "2028-02-29");
    // Without the flag the row carries neither: the date is then the
    // operator's to write.
    let bare = row(&[]);
    let o = bare.as_object().unwrap();
    assert!(
        !o.contains_key("completed_utc") && !o.contains_key("date"),
        "{bare}"
    );
}

#[test]
fn a_malformed_completed_utc_is_refused() {
    let run = write_run("rep-completed-bad", true);
    let row_file = run.join("row.json");
    for bad in [
        "2026-12-20 07:08:09",
        "2026-12-20T07:08:09",
        "2026-12-20T07:08:09+00:00",
        "2026-12-20T07:08:09.5Z",
        "2026-13-01T00:00:00Z",
        "2026-00-10T00:00:00Z",
        "2026-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-12-00T00:00:00Z",
        "2026-12-20T24:00:00Z",
        "2026-12-20T23:60:00Z",
        "2026-12-20T23:59:60Z",
        "２026-12-20T07:08:09Z",
        "\u{662}026-12-20T07:08:09Z",
        // There is no year 0 in the proleptic Gregorian calendar the
        // collector reads the time with.
        "0000-01-01T00:00:00Z",
        "",
    ] {
        let out = report_cli(
            &run,
            &[
                "--archive-row".as_ref(),
                row_file.as_os_str(),
                "--completed-utc".as_ref(),
                bad.as_ref(),
            ],
        );
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("--completed-utc must be a UTC time YYYY-MM-DDTHH:MM:SSZ"),
            "{bad:?}: {out:?}"
        );
        assert!(!row_file.exists(), "{bad:?}");
    }
}
