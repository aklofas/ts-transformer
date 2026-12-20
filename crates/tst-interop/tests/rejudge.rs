//! `tst-interop rejudge soak` end to end, with this build as both judges,
//! over the checked-in five-leg harvest in `tests/fixtures/rejudge/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use tst_interop::rejudge::compare::{Json, compare_json};
use tst_interop::rejudge::{
    ARCHIVED_NAME, IDENTITY_PATHS, Overrides, RECORD_NAME, derive_case, judge_argv,
};

const BIN: &str = env!("CARGO_BIN_EXE_tst-interop");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rejudge")
        .join("five-legs")
}

/// A per-test folder, removed on drop after giving every file back the
/// permissions it had before a test made it read-only (Windows refuses to
/// delete a read-only file).
struct Workspace {
    root: PathBuf,
    locked: Vec<(PathBuf, fs::Permissions)>,
}

impl Workspace {
    fn new(tag: &str) -> Workspace {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "tst-interop-rejudge-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Workspace {
            root,
            locked: Vec::new(),
        }
    }

    /// A copy of the fixture at `<root>/<parent>/<name>`.
    fn harvest(&self, parent: &str, name: &str) -> PathBuf {
        let dir = self.root.join(parent).join(name);
        copy_tree(&fixture(), &dir);
        dir
    }

    fn lock(&mut self, dir: &Path) {
        for file in files_under(dir) {
            let before = fs::metadata(&file).unwrap().permissions();
            let mut read_only = before.clone();
            read_only.set_readonly(true);
            fs::set_permissions(&file, read_only).unwrap();
            self.locked.push((file, before));
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        for (file, before) in self.locked.drain(..) {
            let _ = fs::set_permissions(&file, before);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::write(&target, fs::read(entry.path()).unwrap()).unwrap();
        }
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn rejudge(harvest: &Path, work: &Path) -> Output {
    rejudge_with(Path::new(BIN), Path::new(BIN), harvest, work)
}

fn rejudge_with(base: &Path, cand: &Path, harvest: &Path, work: &Path) -> Output {
    rejudge_many(base, cand, &[harvest], work)
}

fn rejudge_many(base: &Path, cand: &Path, harvests: &[&Path], work: &Path) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(["rejudge", "soak", "--base-bin"])
        .arg(base)
        .arg("--cand-bin")
        .arg(cand);
    for harvest in harvests {
        cmd.arg("--harvest").arg(harvest);
    }
    cmd.arg("--work").arg(work).output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn last_line(out: &Output) -> String {
    stdout(out).lines().last().unwrap_or_default().to_string()
}

#[test]
fn build_commit_prints_the_stamp() {
    let out = Command::new(BIN).arg("build-commit").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout(&out),
        format!("{}\n", tst_interop::build_info::BUILD_COMMIT)
    );
}

#[test]
fn the_same_judge_twice_is_equal() {
    let ws = Workspace::new("equal");
    let work = ws.root.join("work");
    let out = rejudge(&fixture(), &work);
    let text = stdout(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        last_line(&out),
        "rejudge: 1 harvest(s): 1 equal, 0 differ, 0 not judged"
    );
    assert!(text.contains("  result: EQUAL"), "{text}");
    assert!(text.contains("\n  output bytes identical: yes\n"), "{text}");

    let case = work.join("1-rejudge-five-legs");
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(case.join(RECORD_NAME)).unwrap()).unwrap();
    let inputs = record["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 14, "{inputs:?}");
    for input in inputs {
        assert_eq!(input["sha256"].as_str().unwrap().len(), 64, "{input}");
    }
    assert_eq!(record["result"], "equal");
    assert_eq!(record["output_bytes_identical"], true);
    for side in ["base", "cand"] {
        let run = &record[side];
        assert_eq!(run["sha256"].as_str().unwrap().len(), 64, "{run}");
        assert!(run["bytes"].as_u64().unwrap() > 0);
        assert_eq!(run["argv"][0], "report");
        assert_eq!(run["argv"][1], "soak");
        // The fixture fails one gating verdict: the judge exits 1 on both sides.
        assert_eq!(run["exit"], 1);
        assert!(case.join(side).join("rejudged-results.json").is_file());
    }
    assert_eq!(record["base"]["sha256"], record["cand"]["sha256"]);
    assert!(
        text.contains("rejudge soak: base and cand are the same build: a determinism check, not a comparison\n"),
        "{text}"
    );
    // Each judge ran from a copy taken before the first case, so a rebuild
    // during the run cannot change what the record names. The record names
    // the copy by its canonical path, which a temp folder may not be.
    let ran = PathBuf::from(record["base"]["ran"].as_str().unwrap());
    let bin = work.canonicalize().unwrap().join("bin");
    assert!(ran.starts_with(&bin), "{} {}", ran.display(), bin.display());
    assert_eq!(record["cand"]["ran"], record["base"]["ran"]);
    assert_eq!(record["base"]["bin"].as_str().unwrap(), BIN);
    assert!(fs::read(&ran).unwrap() == fs::read(BIN).unwrap());
    assert!(
        !files_under(&work)
            .iter()
            .any(|f| f.file_name().unwrap() == ARCHIVED_NAME),
        "a re-judged result was written under a run report's name"
    );
}

/// The fixture's `soak-results.json` is the judge's own output for its
/// inputs. A change to the judge's behaviour turns this red; regenerate the
/// file from the workspace root with
///
/// ```text
/// F=crates/tst-interop/tests/fixtures/rejudge/five-legs
/// cargo run -p tst-interop -- report soak --rss $F/rss.csv \
///   --config $F/soak-config.json --exits $F/exits.json \
///   --proxy-stats $F/srt/proxy-stats.json --recv-report $F/srt/recv-report.json \
///   --send-report $F/srt/send-report.json --outage-period-s 240 \
///   --rist-proxy-stats $F/rist/proxy-stats.json \
///   --rist-recv-report $F/rist/recv-report.json \
///   --rist-send-report $F/rist/send-report.json --out $F/soak-results.json \
///   --rtsp-publish-recv-report $F/rtsp-publish/recv-report.json \
///   --publish-leg rtsp-publish-es=$F/rtsp-publish-es/recv-report.json \
///   --whep-viewer-report $F/whep/viewer-report.json \
///   --whep-serve-report $F/whep/serve-counters.json \
///   --rss-slope-threshold-kb-per-hour 200
/// ```
///
/// and let the pull request's diff of the file show what moved.
#[test]
fn the_current_judge_reproduces_the_fixture() {
    let ws = Workspace::new("golden");
    let case = derive_case(1, &fixture(), &Overrides::default()).unwrap();
    let out = ws.root.join("results.json");
    let run = Command::new(BIN)
        .args(judge_argv(&case, &fixture(), &out))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stderr),
        "report soak: overall_pass=false legs=rist, rtsp-publish, rtsp-publish-es, srt, whep \
         (97 verdict(s), 2 provisional)\n"
    );
    assert_eq!(run.status.code(), Some(1));
    let recorded = Json::parse(&fs::read(fixture().join(ARCHIVED_NAME)).unwrap()).unwrap();
    let rejudged = Json::parse(&fs::read(&out).unwrap()).unwrap();
    let entries = compare_json(&recorded, &rejudged, IDENTITY_PATHS);
    assert!(
        entries.is_empty(),
        "the judge moved the fixture: {entries:#?}"
    );
}

/// The fixture's judge command line with `flag`'s value replaced.
fn fixture_argv_with(flag: &str, value: &str, out: &Path) -> Vec<std::ffi::OsString> {
    let case = derive_case(1, &fixture(), &Overrides::default()).unwrap();
    let mut argv = judge_argv(&case, &fixture(), out);
    let at = argv.iter().position(|a| a == flag).unwrap() + 1;
    argv[at] = value.into();
    argv
}

#[test]
fn a_threshold_that_is_not_a_positive_number_is_refused() {
    let ws = Workspace::new("threshold");
    let out = ws.root.join("results.json");
    for bad in ["inf", "NaN", "0", "-1"] {
        let argv = fixture_argv_with("--rss-slope-threshold-kb-per-hour", bad, &out);
        let run = Command::new(BIN).args(&argv).output().unwrap();
        let err = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(2), "{bad}: {err}");
        assert!(
            err.contains(&format!(
                "--rss-slope-threshold-kb-per-hour must be a finite number above 0, got '{bad}'"
            )),
            "{bad}: {err}"
        );
        assert!(!out.exists(), "{bad}: a refused judge wrote a report");
    }
}

/// A copy of the fixture with the `provenance.json` a launch writes:
/// `source.head` is not the fixture's `judge_commit`, so a row that took its
/// tree from the judge would show it.
const SOURCE_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn soak_row_harvest(ws: &Workspace, dirty: serde_json::Value) -> PathBuf {
    let dir = ws.harvest("archive", "harvest");
    let provenance = serde_json::json!({"source": {"head": SOURCE_HEAD, "dirty": dirty}});
    fs::write(dir.join("provenance.json"), provenance.to_string()).unwrap();
    dir
}

fn soak_row(dir: &Path, completed_utc: &str, out: Option<&Path>) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(["report", "soak-row", "--dir"])
        .arg(dir)
        .args(["--completed-utc", completed_utc]);
    if let Some(out) = out {
        cmd.arg("--out").arg(out);
    }
    cmd.output().unwrap()
}

fn fixture_results() -> serde_json::Value {
    serde_json::from_slice(&fs::read(fixture().join(ARCHIVED_NAME)).unwrap()).unwrap()
}

/// `tests/fixtures/archive-rows/soak.json` is the row `report soak-row`
/// writes for the fixture, byte for byte; the qualification collector's
/// tests (`scripts/gen/test_qualification.py`) load the same file as an
/// archive-table row. A change to the row turns this red; regenerate the
/// file from the workspace root with
///
/// ```text
/// T=$(mktemp -d)/harvest
/// cp -r crates/tst-interop/tests/fixtures/rejudge/five-legs "$T"
/// echo '{"source":{"head":"0123456789abcdef0123456789abcdef01234567","dirty":false}}' \
///   > "$T/provenance.json"
/// cargo run -p tst-interop -- report soak-row --dir "$T" \
///   --completed-utc 2026-12-20T08:15:30Z \
///   --out crates/tst-interop/tests/fixtures/archive-rows/soak.json
/// ```
///
/// and run the collector's tests on the result.
#[test]
fn soak_row_from_the_fixture() {
    let ws = Workspace::new("soak-row");
    let dir = soak_row_harvest(&ws, serde_json::json!(false));
    let out_path = ws.root.join("archive-row.json");
    let out = soak_row(&dir, "2026-12-20T08:15:30Z", Some(&out_path));
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let golden =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archive-rows/soak.json");
    let written = fs::read(&out_path).unwrap();
    assert!(
        written == fs::read(&golden).unwrap(),
        "the soak row moved from tests/fixtures/archive-rows/soak.json:\n{}",
        String::from_utf8_lossy(&written)
    );
    let row: serde_json::Value = serde_json::from_slice(&written).unwrap();
    // The fixture was judged by another build than the tree it names.
    let judge_commit = fixture_results()["judge_commit"].clone();
    assert_ne!(judge_commit, SOURCE_HEAD);
    assert_eq!(row["judge_commit"], judge_commit);
    assert_eq!(row["tree"], SOURCE_HEAD);
    // Without `--out` the row goes to stdout.
    let printed = soak_row(&dir, "2026-12-20T08:15:30Z", None);
    assert_eq!(printed.status.code(), Some(0), "{printed:?}");
    let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
    assert_eq!(printed, row);

    // The legs are the ones the judge judged, not the ones the config
    // declared; the verdict and the profile are the results' own.
    let mut results = fixture_results();
    results["whep_legs"] = serde_json::json!([]);
    results["overall_pass"] = serde_json::json!(true);
    results["release_profile"] = serde_json::json!({"eligible": true, "reasons": []});
    fs::write(dir.join(ARCHIVED_NAME), results.to_string()).unwrap();
    let out = soak_row(&dir, "2026-12-31T23:59:59Z", None);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        row["legs"],
        serde_json::json!(["rist", "rtsp-publish", "rtsp-publish-es", "srt"])
    );
    assert_eq!(row["overall_pass"], true);
    assert_eq!(row["release_profile"], true);
    assert_eq!(row["date"], "2026-12-31");
}

#[test]
fn soak_row_refuses_a_dirty_source_a_malformed_time_and_a_missing_file() {
    let refused = |dir: &Path, completed_utc: &str, why: &str| {
        let out_path = dir.parent().unwrap().join("refused-row.json");
        let out = soak_row(dir, completed_utc, Some(&out_path));
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{completed_utc}: {err}");
        assert!(err.starts_with("report soak-row: "), "{err}");
        assert!(err.contains(why), "{completed_utc}: {err}");
        assert!(
            !out_path.exists(),
            "{completed_utc}: a refused row was written"
        );
    };
    let ws = Workspace::new("soak-row-refused");
    let dir = soak_row_harvest(&ws, serde_json::json!(true));
    refused(&dir, "2026-12-20T08:15:30Z", "source.dirty: true");

    let ws = Workspace::new("soak-row-time");
    let dir = soak_row_harvest(&ws, serde_json::json!(false));
    for bad in [
        "",
        "2026-12-20",
        "2026-12-20 08:15:30Z",
        "2026-12-20T08:15:30",
        "2026-12-20T08:15:30+00:00",
        "2026-12-20T08:15:30.5Z",
        "2026-13-01T00:00:00Z",
        "2026-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-12-20T24:00:00Z",
        "2026-12-20T08:60:00Z",
        "2026-12-20T08:15:60Z",
        "2026-12-2OT08:15:30Z",
        "0000-01-01T00:00:00Z",
    ] {
        refused(&dir, bad, "--completed-utc must be YYYY-MM-DDTHH:MM:SSZ");
    }
    // A leap day is a day.
    assert_eq!(
        soak_row(&dir, "2028-02-29T00:00:00Z", None).status.code(),
        Some(0)
    );

    for (name, value) in [
        (
            "provenance.json",
            serde_json::json!({"source": {"head": SOURCE_HEAD}}),
        ),
        (
            "provenance.json",
            serde_json::json!({"source": {"head": "abc", "dirty": false}}),
        ),
        // `git rev-parse` writes lower case, and the collector reads only that.
        (
            "provenance.json",
            serde_json::json!({"source": {"head": SOURCE_HEAD.to_uppercase(), "dirty": false}}),
        ),
    ] {
        fs::write(dir.join(name), value.to_string()).unwrap();
        refused(&dir, "2026-12-20T08:15:30Z", "provenance.json");
    }
    for name in ["provenance.json", "soak-config.json", ARCHIVED_NAME] {
        let ws = Workspace::new("soak-row-missing");
        let dir = soak_row_harvest(&ws, serde_json::json!(false));
        fs::remove_file(dir.join(name)).unwrap();
        refused(&dir, "2026-12-20T08:15:30Z", name);
    }
}

#[test]
fn soak_row_refuses_results_whose_judge_names_no_commit() {
    // A judge from before `judge_commit` wrote none; a row needs one.
    let ws = Workspace::new("soak-row-judge");
    let dir = soak_row_harvest(&ws, serde_json::json!(false));
    let out_path = ws.root.join("refused-row.json");
    for judge_commit in [None, Some(serde_json::json!(""))] {
        let mut results = fixture_results();
        match judge_commit {
            None => {
                results.as_object_mut().unwrap().remove("judge_commit");
            }
            Some(value) => results["judge_commit"] = value,
        }
        fs::write(dir.join(ARCHIVED_NAME), results.to_string()).unwrap();
        let out = soak_row(&dir, "2026-12-20T08:15:30Z", Some(&out_path));
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(
            err.contains("soak-results.json has no judge_commit"),
            "{err}"
        );
        assert!(!out_path.exists(), "a refused row was written");
    }
    // A build that could not say its commit is written as it says.
    let mut results = fixture_results();
    results["judge_commit"] = serde_json::json!("unknown");
    fs::write(dir.join(ARCHIVED_NAME), results.to_string()).unwrap();
    let out = soak_row(&dir, "2026-12-20T08:15:30Z", None);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["judge_commit"], "unknown");
}

#[test]
fn soak_row_refuses_a_longer_head_and_a_duration_of_no_whole_seconds() {
    let ws = Workspace::new("soak-row-shapes");
    let dir = soak_row_harvest(&ws, serde_json::json!(false));
    let out_path = ws.root.join("refused-row.json");
    let refused = |why: &str| {
        let out = soak_row(&dir, "2026-12-20T08:15:30Z", Some(&out_path));
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{why}: {err}");
        assert!(err.contains(why), "{err}");
        assert!(!out_path.exists(), "{why}: a refused row was written");
    };
    let provenance =
        |head: &str| serde_json::json!({"source": {"head": head, "dirty": false}}).to_string();
    fs::write(
        dir.join("provenance.json"),
        provenance(&format!("{SOURCE_HEAD}0")),
    )
    .unwrap();
    refused("provenance.json has no source.head of 40 lower-case hex digits");

    fs::write(dir.join("provenance.json"), provenance(SOURCE_HEAD)).unwrap();
    for duration in [serde_json::json!(3599.5), serde_json::json!(-1)] {
        let mut results = fixture_results();
        results["expected_duration_s"] = duration.clone();
        fs::write(dir.join(ARCHIVED_NAME), results.to_string()).unwrap();
        refused(&format!(
            "soak-results.json's expected_duration_s {duration} is not a whole number of seconds"
        ));
    }
}

#[test]
fn a_threshold_too_large_for_a_number_is_refused() {
    let ws = Workspace::new("threshold-range");
    let out = ws.root.join("results.json");
    let argv = fixture_argv_with("--rss-slope-threshold-kb-per-hour", "1e999", &out);
    let run = Command::new(BIN).args(&argv).output().unwrap();
    let err = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(2), "{err}");
    assert!(
        err.contains(
            "--rss-slope-threshold-kb-per-hour must be a finite number above 0, got '1e999'"
        ),
        "{err}"
    );
    assert!(!out.exists(), "a refused judge wrote a report");
}

#[test]
fn a_declared_leg_without_its_report_is_not_judged() {
    let ws = Workspace::new("missing");
    let harvest = ws.harvest("archive", "harvest");
    fs::remove_file(harvest.join("whep").join("viewer-report.json")).unwrap();
    let work = ws.root.join("work");
    let out = rejudge(&harvest, &work);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    // Refused by the presence check, which names the file as the harvest
    // lays it out, not by a later failure to read it.
    assert!(
        text.contains("NOT JUDGED: whep/viewer-report.json is missing from the harvest"),
        "{text}"
    );
    assert_eq!(
        last_line(&out),
        "rejudge: 1 harvest(s): 0 equal, 0 differ, 1 not judged"
    );
    assert!(!work.join("1-archive-harvest").join("base").exists());
}

fn assert_work_refused(harvest: &Path, work: &Path, why: &str) {
    let before = files_under(harvest.parent().unwrap());
    let existed = work.exists();
    let out = rejudge(harvest, work);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains(why), "{err}");
    assert_eq!(work.exists(), existed, "the refused --work was created");
    assert_eq!(
        files_under(harvest.parent().unwrap()),
        before,
        "something was written"
    );
}

#[test]
fn a_work_dir_inside_the_harvest_is_refused() {
    let ws = Workspace::new("inside");
    let harvest = ws.harvest("archive", "harvest");
    assert_work_refused(&harvest, &harvest.join("work"), "inside the harvest");
}

#[test]
fn a_work_dir_beside_the_harvest_is_refused() {
    let ws = Workspace::new("beside");
    let harvest = ws.harvest("archive", "harvest");
    assert_work_refused(
        &harvest,
        &harvest.parent().unwrap().join("work"),
        "holds the harvest",
    );
}

#[test]
fn a_non_empty_work_dir_is_refused() {
    let ws = Workspace::new("non-empty");
    let harvest = ws.harvest("archive", "harvest");
    let work = ws.root.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("kept"), "kept").unwrap();
    assert_work_refused(&harvest, &work, "is not empty");
    assert_eq!(files_under(&work), [work.join("kept")]);
}

#[test]
fn a_flag_given_twice_is_refused() {
    let ws = Workspace::new("twice");
    let work = ws.root.join("work");
    let out = Command::new(BIN)
        .args([
            "rejudge",
            "soak",
            "--base-bin",
            BIN,
            "--cand-bin",
            BIN,
            "--harvest",
        ])
        .arg(fixture())
        .arg("--work")
        .arg(&work)
        .arg("--work")
        .arg(ws.root.join("other"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("--work is given twice"), "{err}");
    assert!(!work.exists());
}

#[test]
fn a_judge_named_by_a_relative_path_runs() {
    // Each judge runs in its case's folder, so a relative path given on the
    // command line must still name the build, and the record names it by
    // its absolute path.
    let ws = Workspace::new("relative");
    let bin = Path::new(BIN);
    let name = bin.file_name().unwrap();
    let out = Command::new(BIN)
        .current_dir(bin.parent().unwrap())
        .args(["rejudge", "soak", "--base-bin"])
        .arg(name)
        .arg("--cand-bin")
        .arg(name)
        .arg("--harvest")
        .arg(fixture())
        .arg("--work")
        .arg(ws.root.join("work"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let record = ws
        .root
        .join("work")
        .join("1-rejudge-five-legs")
        .join(RECORD_NAME);
    let record: serde_json::Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
    for side in ["base", "cand"] {
        assert_eq!(record[side]["bin"].as_str().unwrap(), BIN, "{side}");
    }
}

#[test]
fn a_read_only_harvest_is_judged_in_place() {
    let mut ws = Workspace::new("read-only");
    let harvest = ws.harvest("archive", "harvest");
    ws.lock(&harvest);
    let before: Vec<(PathBuf, Vec<u8>)> = files_under(&harvest)
        .into_iter()
        .map(|f| {
            let bytes = fs::read(&f).unwrap();
            (f, bytes)
        })
        .collect();
    let out = rejudge(&harvest, &ws.root.join("work"));
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("  result: EQUAL"));
    for (file, bytes) in &before {
        assert_eq!(
            &fs::read(file).unwrap(),
            bytes,
            "{} changed",
            file.display()
        );
        assert!(fs::metadata(file).unwrap().permissions().readonly());
    }
    assert_eq!(files_under(&harvest).len(), before.len());
}

/// Judges that are shell scripts writing a chosen results file: outputs the
/// real judge never writes.
#[cfg(unix)]
mod script_judges {
    use super::*;

    /// A judge that runs `before`, then copies `results` to its `--out`.
    /// `before` may use `$exits` and `$recv`, the paths it is given with
    /// `--exits` and `--recv-report` (the srt leg's).
    fn judge(ws: &Workspace, name: &str, results: &str, before: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let json = ws.root.join(format!("{name}.json"));
        fs::write(&json, results).unwrap();
        let path = ws.root.join(name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n\
                 for a in \"$@\"; do\n\
                 case $prev in --out) out=$a;; --exits) exits=$a;; --recv-report) recv=$a;; esac\n\
                 prev=$a\n\
                 done\n\
                 {before}\
                 cat '{}' > \"$out\"\n",
                json.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn record(work: &Path) -> serde_json::Value {
        let file = work.join("1-archive-harvest").join(RECORD_NAME);
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
    }

    #[test]
    fn outputs_that_differ_only_in_whitespace_are_equal_and_say_their_bytes_differ() {
        let ws = Workspace::new("whitespace");
        let harvest = ws.harvest("archive", "harvest");
        let base = judge(&ws, "base", r#"{"a": 1, "b": [1, 2]}"#, "");
        let cand = judge(&ws, "cand", r#"{"a":1,"b":[1,2]}"#, "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(0), "{text}");
        assert!(text.contains("  result: EQUAL"), "{text}");
        assert!(
            text.contains("\n  output bytes identical: no (values and order equal)\n"),
            "{text}"
        );
        assert_eq!(record(&work)["output_bytes_identical"], false);
        assert!(!text.contains("the same build"), "{text}");
    }

    /// Numbers compare as the `u64`, `i64` or `f64` they parse to, so two
    /// integers past 2^64 that differ collapse to one value: today that
    /// reads EQUAL, and only the bytes line shows the outputs differ.
    #[test]
    fn integers_wider_than_64_bits_read_equal_by_value_with_the_bytes_line_saying_no() {
        let ws = Workspace::new("wide-integers");
        let harvest = ws.harvest("archive", "harvest");
        let base = judge(&ws, "base", r#"{"n":18446744073709551616}"#, "");
        let cand = judge(&ws, "cand", r#"{"n":18446744073709551617}"#, "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(0), "{text}");
        assert!(text.contains("  result: EQUAL"), "{text}");
        assert!(
            text.contains("\n  output bytes identical: no (values and order equal)\n"),
            "{text}"
        );
    }

    fn mode(path: &Path) -> fs::Permissions {
        fs::metadata(path).unwrap().permissions()
    }

    /// A judge that swaps a staged input for a link to a file outside
    /// `--work`: the tool must not change that file when it clears the
    /// stage, and a judge that changed its inputs has not judged the
    /// harvest, so the case is refused rather than compared.
    #[test]
    fn a_judge_that_links_an_input_elsewhere_is_not_judged_and_the_target_is_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let ws = Workspace::new("link-file");
        let harvest = ws.harvest("archive", "harvest");
        let victim = ws.root.join("victim");
        fs::write(&victim, "not the judge's").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o444)).unwrap();
        let before = mode(&victim);
        let plant = format!(
            "rm -f \"$exits\"; ln -s '{}' \"$exits\"\n",
            victim.display()
        );
        let base = judge(&ws, "base", "{}", &plant);
        let cand = judge(&ws, "cand", "{}", "");
        let out = rejudge_with(&base, &cand, &harvest, &ws.root.join("work"));
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            text.contains(
                "NOT JUDGED: the base judge changed its staged input: exits.json (no longer a file)"
            ),
            "{text}"
        );
        assert_eq!(mode(&victim), before, "the link's target was chmodded");
        assert_eq!(fs::read(&victim).unwrap(), b"not the judge's");
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// The same with a staged folder swapped for a link to the harvest's own
    /// folder: the inputs read the same bytes, so only the tool's check of
    /// where each staged file lives catches it, and the read-only harvest
    /// files keep their mode.
    #[test]
    fn a_judge_that_links_a_staged_folder_to_the_harvest_is_not_judged_and_the_harvest_is_untouched()
     {
        let mut ws = Workspace::new("link-folder");
        let harvest = ws.harvest("archive", "harvest");
        ws.lock(&harvest);
        let before: Vec<(PathBuf, fs::Permissions, Vec<u8>)> = files_under(&harvest)
            .into_iter()
            .map(|f| (f.clone(), mode(&f), fs::read(&f).unwrap()))
            .collect();
        let plant = format!(
            "d=$(dirname \"$recv\"); rm -rf \"$d\"; ln -s '{}' \"$d\"\n",
            harvest.join("srt").display()
        );
        let base = judge(&ws, "base", "{}", &plant);
        let cand = judge(&ws, "cand", "{}", "");
        let out = rejudge_with(&base, &cand, &harvest, &ws.root.join("work"));
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            text.contains(
                "NOT JUDGED: the base judge changed its staged input: srt/proxy-stats.json \
                 (its folder is no longer the staged one)"
            ),
            "{text}"
        );
        for (file, permissions, bytes) in &before {
            assert_eq!(&mode(file), permissions, "{} chmodded", file.display());
            assert_eq!(
                &fs::read(file).unwrap(),
                bytes,
                "{} changed",
                file.display()
            );
        }
    }

    /// The same with a staged copy swapped for a hard link to the harvest's
    /// own file: the link is a file, in the staged folder, with the staged
    /// bytes, so only the file's identity tells it from the copy. The tool
    /// changes no permission in the stage, so the read-only harvest file
    /// keeps its mode. (Its ctime moves: linking and unlinking change it.)
    #[test]
    fn a_judge_that_hard_links_an_input_to_the_harvest_is_not_judged_and_the_harvest_is_untouched()
    {
        use std::os::unix::fs::MetadataExt;
        let mut ws = Workspace::new("hard-link");
        let harvest = ws.harvest("archive", "harvest");
        ws.lock(&harvest);
        let target = harvest.join("exits.json");
        let state = |path: &Path| {
            let meta = fs::metadata(path).unwrap();
            (
                format!("mode {:o}", meta.mode()),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.nlink(),
                String::from_utf8(fs::read(path).unwrap()).unwrap(),
            )
        };
        let before = state(&target);
        let plant = format!("rm -f \"$exits\"; ln '{}' \"$exits\"\n", target.display());
        let base = judge(&ws, "base", "{}", &plant);
        let cand = judge(&ws, "cand", "{}", "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(state(&target), before, "the harvest's exits.json changed");
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            text.contains(
                "NOT JUDGED: the base judge changed its staged input: exits.json \
                 (replaced by another file)"
            ),
            "{text}"
        );
        assert!(!work.join("1-archive-harvest").join("input").exists());
    }

    /// A harvest file the base judge's run changes and the candidate's run
    /// puts back: the snapshot after both runs matches the first, but the
    /// candidate would have been given other inputs than the base.
    #[test]
    fn a_harvest_changed_between_the_runs_and_put_back_is_not_judged() {
        let ws = Workspace::new("changed-between");
        let harvest = ws.harvest("archive", "harvest");
        let rss = harvest.join("rss.csv");
        let saved = ws.root.join("rss.saved");
        fs::copy(&rss, &saved).unwrap();
        let change = format!("printf changed > '{}'\n", rss.display());
        let put_back = format!("cp '{}' '{}'\n", saved.display(), rss.display());
        let base = judge(&ws, "base", "{}", &change);
        let cand = judge(&ws, "cand", "{}", &put_back);
        let out = rejudge_with(&base, &cand, &harvest, &ws.root.join("work"));
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            text.contains("NOT JUDGED: harvest changed: rss.csv (sha256 ")
                && text.contains(" when copied for the cand judge)"),
            "{text}"
        );
    }

    /// A judge runs inside its case folder and can put anything at the
    /// names the tool writes there: the tool creates what it writes new, so
    /// a link left at the record's name is not written through.
    #[test]
    fn a_link_left_at_the_records_name_is_not_written_through() {
        let ws = Workspace::new("record-link");
        let harvest = ws.harvest("archive", "harvest");
        let victim = ws.root.join("victim");
        fs::write(&victim, "not the tool's").unwrap();
        let plant = format!("ln -s '{}' {RECORD_NAME}\n", victim.display());
        let base = judge(&ws, "base", "{}", &plant);
        let cand = judge(&ws, "cand", "{}", "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(fs::read(&victim).unwrap(), b"not the tool's");
        assert_eq!(out.status.code(), Some(2), "{text}");
        let record = work
            .canonicalize()
            .unwrap()
            .join("1-archive-harvest")
            .join(RECORD_NAME);
        assert!(
            text.contains(&format!("NOT JUDGED: write {}: ", record.display())),
            "{text}"
        );
    }

    /// The same with the candidate's folder made by the base judge, as a
    /// link to a folder elsewhere: nothing is written there.
    #[test]
    fn a_side_folder_made_by_the_other_judge_is_not_used() {
        let ws = Workspace::new("side-link");
        let harvest = ws.harvest("archive", "harvest");
        let elsewhere = ws.root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let plant = format!("ln -s '{}' cand\n", elsewhere.display());
        let base = judge(&ws, "base", "{}", &plant);
        let cand = judge(&ws, "cand", "{}", "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "{text}");
        assert_eq!(out.status.code(), Some(2), "{text}");
        let side = work
            .canonicalize()
            .unwrap()
            .join("1-archive-harvest")
            .join("cand");
        assert!(
            text.contains(&format!("NOT JUDGED: create {}: ", side.display())),
            "{text}"
        );
        assert!(!work.join("1-archive-harvest").join("input").exists());
    }

    /// A judge that moves its case folder aside and puts a link to another
    /// folder at its name: the tool does nothing more under that name, so
    /// the other folder's `input` is not removed as the stage.
    #[test]
    fn a_case_folder_swapped_for_a_link_has_nothing_removed_through_it() {
        let ws = Workspace::new("case-link");
        let harvest = ws.harvest("archive", "harvest");
        let elsewhere = ws.root.join("elsewhere");
        fs::create_dir_all(elsewhere.join("input")).unwrap();
        fs::write(elsewhere.join("input").join("keep"), "keep").unwrap();
        let swap = format!(
            "d=$(pwd); mv \"$d\" \"$d.moved\"; ln -s '{}' \"$d\"\n",
            elsewhere.display()
        );
        let base = judge(&ws, "base", "{}", &swap);
        let cand = judge(&ws, "cand", "{}", "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert!(elsewhere.join("input").join("keep").exists(), "{text}");
        assert_eq!(out.status.code(), Some(2), "{text}");
        let dir = work.canonicalize().unwrap().join("1-archive-harvest");
        assert!(
            text.contains(&format!(
                "NOT JUDGED: the base judge replaced its case folder {}",
                dir.display()
            )),
            "{text}"
        );
    }

    /// The base judge writes its own script over the candidate's copy: the
    /// candidate's run would be the base's, and the two would read equal.
    #[test]
    fn a_judge_that_rewrites_the_other_builds_copy_is_not_judged() {
        let ws = Workspace::new("rewrite-copy");
        let harvest = ws.harvest("archive", "harvest");
        let plant = "cat \"$0\" > \"$(dirname \"$0\")/../cand/cand\"\n";
        let base = judge(&ws, "base", r#"{"overall_pass":true,"v":1}"#, plant);
        let cand = judge(&ws, "cand", r#"{"overall_pass":true,"v":2}"#, "");
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        let copy = work
            .canonicalize()
            .unwrap()
            .join("bin")
            .join("cand")
            .join("cand");
        assert!(
            text.contains(&format!(
                "NOT JUDGED: the cand build's copy {} changed (sha256 ",
                copy.display()
            )),
            "{text}"
        );
    }

    /// The same across harvests, with the candidate putting a new file in
    /// the base's copy's place: the next harvest's base run is refused.
    #[test]
    fn a_copy_replaced_during_an_earlier_harvest_is_not_run() {
        let ws = Workspace::new("replace-copy");
        let first = ws.harvest("archive", "h1");
        let second = ws.harvest("archive", "h2");
        let plant = "cp \"$0\" \"$0.new\"; mv \"$0.new\" \"$(dirname \"$0\")/../base/base\"\n";
        let base = judge(&ws, "base", r#"{"overall_pass":true,"v":1}"#, "");
        let cand = judge(&ws, "cand", r#"{"overall_pass":true,"v":2}"#, plant);
        let work = ws.root.join("work");
        let out = rejudge_many(&base, &cand, &[&first, &second], &work);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        let copy = work
            .canonicalize()
            .unwrap()
            .join("bin")
            .join("base")
            .join("base");
        let (one, two) = text.split_once("case 2-archive-h2").unwrap();
        assert!(one.contains("  result: DIFFER"), "{text}");
        assert!(
            two.contains(&format!(
                "NOT JUDGED: the base build's copy {} was replaced by another file",
                copy.display()
            )),
            "{text}"
        );
    }

    /// The first harvest's base judge swaps `--work` for a link to another
    /// folder (standing in for an archive): the run stops before the next
    /// harvest and makes nothing there.
    #[test]
    fn a_work_folder_swapped_for_a_link_stops_the_run() {
        let ws = Workspace::new("work-link");
        let first = ws.harvest("archive", "h1");
        let second = ws.harvest("archive", "h2");
        let elsewhere = ws.root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let swap = format!(
            "w=$(dirname \"$(pwd)\"); mv \"$w\" \"$w.moved\"; ln -s '{}' \"$w\"\n",
            elsewhere.display()
        );
        let base = judge(&ws, "base", "{}", &swap);
        let cand = judge(&ws, "cand", "{}", "");
        let work = ws.root.join("work");
        let out = rejudge_many(&base, &cand, &[&first, &second], &work);
        let err = String::from_utf8_lossy(&out.stderr);
        let text = stdout(&out);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "{text}{err}");
        assert_eq!(out.status.code(), Some(2), "{text}{err}");
        let work = ws.root.canonicalize().unwrap().join("work");
        assert_eq!(
            err,
            format!(
                "rejudge: --work {} is no longer the folder this run began with: stopped before \
                 harvest 2, and nothing more is written\n",
                work.display()
            )
        );
        assert!(!text.contains("case 2-archive-h2"), "{text}");
    }

    /// The first harvest's base judge appends to the second harvest's
    /// `rss.csv`, once: the second is NOT JUDGED, its change seen against
    /// the hash taken before any judge ran.
    #[test]
    fn a_later_harvest_changed_by_an_earlier_judge_is_not_judged() {
        let ws = Workspace::new("later-harvest");
        let first = ws.harvest("archive", "h1");
        let second = ws.harvest("archive", "h2");
        let edit = format!(
            "[ -e '{marker}' ] || {{ echo extra >> '{rss}'; : > '{marker}'; }}\n",
            marker = ws.root.join("edited").display(),
            rss = second.join("rss.csv").display()
        );
        let base = judge(&ws, "base", "{}", &edit);
        let cand = judge(&ws, "cand", "{}", "");
        let out = rejudge_many(&base, &cand, &[&first, &second], &ws.root.join("work"));
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        let (one, two) = text.split_once("case 2-archive-h2").unwrap();
        assert!(one.contains("  result: EQUAL"), "{text}");
        assert!(
            two.contains("NOT JUDGED: harvest changed: rss.csv (sha256 ")
                && two.contains(" before this harvest's runs)"),
            "{text}"
        );
    }

    /// With both flags given, a report that cannot be opened still leaves
    /// the harvest NOT JUDGED (its bytes cannot be hashed), and no note says
    /// the case goes on with the flags alone.
    #[test]
    fn an_unopenable_report_with_both_flags_is_not_judged_without_a_note() {
        use std::os::unix::fs::PermissionsExt;
        let ws = Workspace::new("report-000");
        let harvest = ws.harvest("archive", "harvest");
        let report = harvest.join(ARCHIVED_NAME);
        fs::set_permissions(&report, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&report).is_ok() {
            return; // running as a user the mode does not bind
        }
        let out = Command::new(BIN)
            .args(["rejudge", "soak", "--base-bin", BIN, "--cand-bin", BIN])
            .args(["--outage-period-s", "240"])
            .args(["--rss-slope-threshold-kb-per-hour", "200"])
            .arg("--harvest")
            .arg(&harvest)
            .arg("--work")
            .arg(ws.root.join("work"))
            .output()
            .unwrap();
        fs::set_permissions(&report, fs::Permissions::from_mode(0o644)).unwrap();
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            text.contains("  result: NOT JUDGED: soak-results.json cannot be read: "),
            "{text}"
        );
        assert!(
            !text.contains("both flags come from the command line alone"),
            "{text}"
        );
    }

    #[test]
    fn a_long_stream_is_printed_by_its_ends() {
        let ws = Workspace::new("long-stream");
        let harvest = ws.harvest("archive", "harvest");
        let noisy = "i=0; while [ $i -lt 100 ]; do echo \"note $i\" >&2; i=$((i+1)); done\n";
        let base = judge(&ws, "base", "{}", noisy);
        let cand = judge(&ws, "cand", "{}", noisy);
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(0), "{text}");
        for shown in ["note 0\n", "note 9\n", "note 90\n", "note 99\n"] {
            assert!(text.contains(&format!("    stderr: {shown}")), "{text}");
        }
        assert!(!text.contains("note 10\n"), "{text}");
        assert!(
            text.contains("    stderr: ... 80 line(s) not shown (the record holds them all)\n"),
            "{text}"
        );
        let stderr = record(&work)["base"]["stderr"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(stderr.lines().count(), 100);
    }

    #[test]
    fn a_long_line_is_printed_clipped() {
        let ws = Workspace::new("long-line");
        let harvest = ws.harvest("archive", "harvest");
        let wide = "i=0; while [ $i -lt 2000 ]; do printf x >&2; i=$((i+1)); done; echo >&2\n";
        let base = judge(&ws, "base", "{}", wide);
        let cand = judge(&ws, "cand", "{}", wide);
        let work = ws.root.join("work");
        let out = rejudge_with(&base, &cand, &harvest, &work);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(0), "{text}");
        let longest = text.lines().map(|l| l.chars().count()).max().unwrap();
        assert!(longest < 400, "a {longest}-char line was printed");
        assert!(
            text.contains(&format!(
                "    stderr: {}... (2000 chars)\n",
                "x".repeat(300)
            )),
            "{text}"
        );
        let stderr = record(&work)["base"]["stderr"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(stderr, format!("{}\n", "x".repeat(2000)));
    }
}
