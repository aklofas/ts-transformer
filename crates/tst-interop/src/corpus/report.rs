//! The report stage: renders a run's `sweep.json` and `replay.json` as the
//! evidence-page block and as one archive row, and writes the acceptance
//! appendix the row names. Counts, hashes and the reviewed reasons only; no
//! path and no capture file name appears in any of them.

use std::fmt::Write as _;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::PATHS;
use super::RunDir;
use super::Sha256Hex;
use super::replay::ReplaySummary;
use super::sweep::{Acceptance, SweepSummary, digests_fingerprint, reason_problem};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchiveRow {
    /// Always `"corpus"`.
    pub kind: String,
    pub tree: Option<String>,
    pub overall_pass: bool,
    pub files: u64,
    pub identical: u64,
    pub changed_explained: u64,
    /// Captures new against the baseline and accepted with a reason; with
    /// `identical` and `changed_explained` they add up to `files` in a
    /// passing sweep.
    #[serde(default)]
    pub new_explained: u64,
    /// Captures the baseline lists that the corpus no longer holds, accepted
    /// with a reason.
    #[serde(default)]
    pub removed_explained: u64,
    pub invariant_failures: u64,
    pub parse_failures: u64,
    pub replay_files: u64,
    pub replay_paths: u64,
    pub replay_failed: u64,
    /// SHA-256 of the `manifest.txt` of the baseline the sweep compared
    /// with; absent when it compared with none (`--no-baseline`). The
    /// release gate refuses a corpus row without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_manifest_sha256: Option<Sha256Hex>,
    /// SHA-256 of the `manifest.txt` the sweep wrote: which capture set it
    /// swept. Absent in a row written before the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<Sha256Hex>,
    /// The sweep's `baseline_digests_sha256`: the decoded results of the
    /// baseline it compared with. The release gate requires the previous
    /// release's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_digests_sha256: Option<Sha256Hex>,
    /// The sweep's `digests_sha256`: the decoded results it wrote, the next
    /// release's baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digests_sha256: Option<Sha256Hex>,
    /// SHA-256 of the run's acceptance appendix ([`acceptances_appendix`]):
    /// committed beside the archive table as the row's own file, so every
    /// acceptance and its reason is reviewed with the row.
    pub acceptances_sha256: Sha256Hex,
    /// The sweep's `producer_commit`: the build that swept, and replayed when
    /// the row counts a replay. The release gate requires the row's tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_commit: Option<String>,
    /// The UTC time the run's last stage completed (`--completed-utc`,
    /// `YYYY-MM-DDTHH:MM:SSZ`), and its date: the date that orders the row
    /// in the archive table. Absent without the flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_utc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    pub note: String,
}

/// Where `corpus report` writes what it renders; each is optional.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReportOutputs<'a> {
    pub markdown: Option<&'a Path>,
    pub archive_row: Option<&'a Path>,
    /// The acceptance appendix the row's `acceptances_sha256` names.
    pub acceptances: Option<&'a Path>,
    /// When the run completed, `YYYY-MM-DDTHH:MM:SSZ`: sets the row's
    /// `completed_utc` and `date`.
    pub completed_utc: Option<&'a str>,
}

/// `t` is `YYYY-MM-DDTHH:MM:SSZ` and names a real UTC time (no leap second).
fn is_utc_time(t: &str) -> bool {
    let b = t.as_bytes();
    let shaped = b.len() == 20
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'Z',
            _ => c.is_ascii_digit(),
        });
    if !shaped {
        return false;
    }
    let n = |from: usize, to: usize| {
        b[from..to]
            .iter()
            .fold(0u32, |acc, c| acc * 10 + u32::from(c - b'0'))
    };
    let (year, month, day) = (n(0, 4), n(5, 7), n(8, 10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    // No year 0: the collector reads the time in the proleptic Gregorian
    // calendar, which has none.
    year > 0 && (1..=days).contains(&day) && n(11, 13) < 24 && n(14, 16) < 60 && n(17, 19) < 60
}

fn appendix_text(sweep: &SweepSummary) -> String {
    let kind = |k: Acceptance| match k {
        Acceptance::Changed => "changed",
        Acceptance::New => "new",
        Acceptance::Removed => "removed",
    };
    let mut lines: Vec<(&str, &Sha256Hex, &str)> = sweep
        .accepted
        .iter()
        .map(|a| (kind(a.kind), &a.sha, a.because.as_str()))
        .collect();
    lines.sort();
    lines
        .into_iter()
        .map(|(k, sha, because)| format!("{k} {sha} {because}\n"))
        .collect()
}

/// The acceptance appendix of a sweep: one line per acceptance, sorted by
/// kind, then by capture SHA, `<changed|new|removed> <sha> <reason>`. Refuses
/// a reason the appendix cannot hold as one line (a `sweep.json` from before
/// `--because` refused control characters).
pub fn acceptances_appendix(sweep: &SweepSummary) -> Result<String, String> {
    for a in &sweep.accepted {
        if reason_problem(&a.because).is_some() {
            return Err(format!(
                "the reason accepted for {} holds a control character or a line separator, or is empty; sweep again with a one-line --because",
                a.sha
            ));
        }
    }
    Ok(appendix_text(sweep))
}

fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
    use sha2::{Digest, Sha256};
    Sha256Hex(
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// Which baseline the sweep compared with, or that it compared with none.
fn baseline_sentence(sweep: &SweepSummary) -> String {
    match (&sweep.baseline_manifest_sha256, sweep.baseline_matched) {
        (Some(m), Some(n)) => format!(
            "Compared with the baseline whose manifest has SHA-256 {m}: {n} captures matched."
        ),
        _ => "No baseline was compared.".into(),
    }
}

/// The archive row of a run. A run without a replay is not a pass. The note
/// says which baseline the sweep compared with, or that it compared with
/// none. The row carries the baseline's manifest digest as a field too, so
/// the release gate can require it.
pub fn archive_row(sweep: &SweepSummary, replay: Option<&ReplaySummary>) -> ArchiveRow {
    let (replay_files, replay_paths, replay_failed) = replay
        .map(|r| (r.files, r.paths.len() as u64, r.failed))
        .unwrap_or((0, 0, 0));
    let exits: usize = replay
        .map(|r| r.unexpected_exits_by_path.values().map(Vec::len).sum())
        .unwrap_or(0);
    let exits_note = if exits > 0 {
        format!(", {exits} unexpected receiver exit(s)")
    } else {
        String::new()
    };
    let note = format!(
        "Sweep {} files: {} identical, {} changed and explained, {} new and accepted, \
         {} invariant failures, {} parse failures; replay {replay_files} files over \
         {replay_paths} paths, {replay_failed} failed{exits_note}. {}",
        sweep.files,
        sweep.identical,
        sweep.changed_explained,
        sweep.new_explained,
        sweep.invariant_failures,
        sweep.parse_failures,
        baseline_sentence(sweep),
    );
    ArchiveRow {
        kind: "corpus".into(),
        tree: sweep.tree.clone(),
        overall_pass: sweep.pass && replay.is_some_and(|r| r.pass),
        files: sweep.files,
        identical: sweep.identical,
        changed_explained: sweep.changed_explained,
        new_explained: sweep.new_explained,
        removed_explained: sweep.baseline_only_explained,
        invariant_failures: sweep.invariant_failures,
        parse_failures: sweep.parse_failures,
        replay_files,
        replay_paths,
        replay_failed,
        baseline_manifest_sha256: sweep.baseline_manifest_sha256.clone(),
        manifest_sha256: sweep.manifest_sha256.clone(),
        baseline_digests_sha256: sweep.baseline_digests_sha256.clone(),
        digests_sha256: sweep.digests_sha256.clone(),
        acceptances_sha256: sha256_hex(appendix_text(sweep).as_bytes()),
        producer_commit: sweep.producer_commit.clone(),
        completed_utc: None,
        date: None,
        note,
    }
}

/// The evidence-page block: a sweep table and a per-path replay table.
pub fn markdown(sweep: &SweepSummary, replay: Option<&ReplaySummary>) -> String {
    let mut s = String::new();
    if let Some(t) = &sweep.tree {
        let _ = writeln!(s, "Tree {t}.\n");
    }
    s.push_str("| Sweep | Count |\n| --- | ---: |\n");
    for (label, n) in [
        ("Files", sweep.files),
        ("Identical", sweep.identical),
        ("Changed and explained", sweep.changed_explained),
        ("Changed and unexplained", sweep.changed_unexplained),
        ("New without a baseline", sweep.new_no_baseline),
        ("New and accepted", sweep.new_explained),
        ("New and not accepted", sweep.new_unexplained),
        ("In the baseline only", sweep.baseline_only.len() as u64),
        (
            "In the baseline only, accepted",
            sweep.baseline_only_explained,
        ),
        ("Parse failures", sweep.parse_failures),
        ("Invariant failures", sweep.invariant_failures),
    ] {
        let _ = writeln!(s, "| {label} | {n} |");
    }
    if !sweep.accepted.is_empty() {
        s.push_str("\nAccepted against the baseline:\n\n");
        for a in &sweep.accepted {
            let kind = match a.kind {
                Acceptance::Changed => "changed",
                Acceptance::New => "new",
                Acceptance::Removed => "removed",
            };
            let _ = writeln!(s, "- {} {kind}: {}", a.sha, a.because);
        }
    }
    let _ = writeln!(
        s,
        "\nST 0601 field errors: {} across {} capture(s) (no threshold; a changed count against a baseline is a change that needs acceptance).",
        sweep.klv_field_errors, sweep.files_with_klv_field_errors
    );
    let _ = writeln!(s, "\n{}", baseline_sentence(sweep));
    let _ = writeln!(s, "\nSweep verdict: {}.", verdict(sweep.pass));
    let Some(r) = replay else {
        s.push_str("\nNo replay was recorded for this run.\n");
        return s;
    };
    s.push_str(
        "\n| Replay path | Files | Failed | Restarted before | RSS max (kB) | RSS slope (kB per hour) |\n",
    );
    s.push_str("| --- | ---: | ---: | --- | ---: | ---: |\n");
    for p in PATHS.iter().filter(|p| r.paths.iter().any(|q| q == *p)) {
        let failed = r
            .verdicts
            .iter()
            .filter(|v| v.path == *p && !v.pass)
            .count();
        let files = r.verdicts.iter().filter(|v| v.path == *p).count();
        // The SHA of each pick a restart preceded; never a path.
        let restarts = match r.restarted_before_by_path.get(*p) {
            Some(shas) if !shas.is_empty() => shas
                .iter()
                .map(|s| s.0.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            _ => "-".into(),
        };
        let max = r
            .rss_max_kb_by_path
            .get(*p)
            .map_or("-".into(), |v| v.to_string());
        let slope = r
            .rss_slope_kb_per_hour_by_path
            .get(*p)
            .map_or("-".into(), |v| format!("{v:.1}"));
        let _ = writeln!(
            s,
            "| {p} | {files} | {failed} | {restarts} | {max} | {slope} |"
        );
    }
    s.push_str("\nRSS is recorded, not gated; the soak gates memory.\n");
    for (path, note) in &r.rss_note_by_path {
        let _ = writeln!(s, "- {path}: {note}");
    }
    for (path, exits) in &r.unexpected_exits_by_path {
        for e in exits {
            let pick = e.after_pick.as_ref().map_or("none", |p| p.0.as_str());
            let _ = writeln!(
                s,
                "- {path}: receiver exited unexpectedly after pick {pick} ({})",
                e.status
            );
        }
    }
    let _ = writeln!(
        s,
        "\nReplayed {} files over {} paths, {} failed. Predicted peak {} bytes.",
        r.files,
        r.paths.len(),
        r.failed,
        r.plan.predicted_peak_bytes
    );
    let _ = writeln!(s, "Trimmed to fit the budget: {}.", r.plan.trimmed.len());
    for t in &r.plan.trimmed {
        let _ = writeln!(s, "- {t}");
    }
    let _ = writeln!(s, "Skipped: {}.", r.plan.skipped.len());
    for (sha, why) in &r.plan.skipped {
        let _ = writeln!(s, "- {sha}: {why}");
    }
    let _ = writeln!(s, "Replay verdict: {}.", verdict(r.pass));
    s
}

fn verdict(pass: bool) -> &'static str {
    if pass { "pass" } else { "fail" }
}

fn read_json<T: DeserializeOwned>(root: &Path, name: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(root.join(name))
        .map_err(|e| format!("read {name}: {}", e.kind()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {name}: {e}"))
}

/// Reads `sweep.json` (required) and `replay.json` (optional), writes the
/// requested files and returns the row.
pub fn run(run: &RunDir, outputs: &ReportOutputs) -> Result<ArchiveRow, String> {
    if let Some(t) = outputs.completed_utc
        && !is_utc_time(t)
    {
        return Err(format!(
            "--completed-utc must be a UTC time YYYY-MM-DDTHH:MM:SSZ, not {t:?}"
        ));
    }
    let sweep: SweepSummary = read_json(&run.root, "sweep.json")?;
    // Checked before anything is written.
    let appendix = acceptances_appendix(&sweep)?;
    let replay: Option<ReplaySummary> = if run.root.join("replay.json").exists() {
        Some(read_json(&run.root, "replay.json")?)
    } else {
        None
    };
    // A replay of another sweep, or by another build, is no replay of this one.
    let (replay, stale) = match replay {
        Some(r)
            if r.sweep_tree != sweep.tree.clone().unwrap_or_default()
                || r.sweep_digests_sha256 != digests_fingerprint(run)?
                || r.producer_commit != sweep.producer_commit =>
        {
            (None, true)
        }
        r => (r, false),
    };
    let mut row = archive_row(&sweep, replay.as_ref());
    if let Some(t) = outputs.completed_utc {
        row.completed_utc = Some(t.to_string());
        row.date = Some(t[..10].to_string());
    }
    if stale {
        row.note
            .push_str(" The replay belongs to an earlier sweep.");
    }
    if let Some(p) = outputs.markdown {
        let mut md = markdown(&sweep, replay.as_ref());
        if stale {
            md.push_str("The replay recorded in this run belongs to an earlier sweep.\n");
        }
        std::fs::write(p, md).map_err(|e| format!("write markdown: {}", e.kind()))?;
    }
    if let Some(p) = outputs.acceptances {
        std::fs::write(p, &appendix)
            .map_err(|e| format!("write the acceptance appendix: {}", e.kind()))?;
    }
    if let Some(p) = outputs.archive_row {
        let text = serde_json::to_string_pretty(&row).map_err(|e| format!("row json: {e}"))?;
        std::fs::write(p, text + "\n").map_err(|e| format!("write archive row: {}", e.kind()))?;
    }
    Ok(row)
}
