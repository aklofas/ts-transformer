//! Argument handling and output for `tst-interop rejudge soak`.

use std::path::{Path, PathBuf};

use super::compare::{Entry, Outcome, RunOutput, clipped, stream_text};
use super::{
    Binary, Case, Folder, Overrides, ProcessJudge, Status, check_work_dir, derive_case, exit_code,
    run_case, work_moved,
};

fn fail(msg: &str) -> ! {
    eprintln!("rejudge: {msg}");
    std::process::exit(2);
}

fn value(args: &[String], i: usize, flag: &str) -> String {
    match args.get(i + 1) {
        Some(v) if !v.starts_with("--") => v.clone(),
        _ => fail(&format!("{flag} requires a value")),
    }
}

/// Entry point for `rejudge soak ...`: exits 0 when every harvest's two
/// judges agree, 1 when any differ, 2 on a usage error or a harvest not
/// judged.
pub fn run(args: &[String]) -> ! {
    match args.first().map(String::as_str) {
        Some("soak") => {}
        Some(other) => fail(&format!("unknown kind '{other}' (want: soak)")),
        None => fail(
            "usage: rejudge soak --base-bin FILE --cand-bin FILE --harvest DIR [--harvest DIR ...] \
             --work DIR [--outage-period-s N] [--rss-slope-threshold-kb-per-hour F]",
        ),
    }
    let mut base_bin: Option<PathBuf> = None;
    let mut cand_bin: Option<PathBuf> = None;
    let mut harvests: Vec<PathBuf> = Vec::new();
    let mut work: Option<PathBuf> = None;
    let mut overrides = Overrides::default();
    let mut seen: Vec<&str> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag != "--harvest" && seen.contains(&flag) {
            fail(&format!("{flag} is given twice"));
        }
        seen.push(flag);
        match flag {
            "--base-bin" => base_bin = Some(PathBuf::from(value(args, i, "--base-bin"))),
            "--cand-bin" => cand_bin = Some(PathBuf::from(value(args, i, "--cand-bin"))),
            "--harvest" => harvests.push(PathBuf::from(value(args, i, "--harvest"))),
            "--work" => work = Some(PathBuf::from(value(args, i, "--work"))),
            "--outage-period-s" => {
                let v = value(args, i, "--outage-period-s");
                overrides.outage_period_s = Some(v.parse().unwrap_or_else(|_| {
                    fail(&format!(
                        "--outage-period-s must be a non-negative integer, got '{v}'"
                    ))
                }));
            }
            "--rss-slope-threshold-kb-per-hour" => {
                let v = value(args, i, "--rss-slope-threshold-kb-per-hour");
                overrides.rss_slope_threshold_kb_per_hour = Some(v.parse().unwrap_or_else(|_| {
                    fail(&format!(
                        "--rss-slope-threshold-kb-per-hour must be a number, got '{v}'"
                    ))
                }));
            }
            other => fail(&format!("unknown argument: {other}")),
        }
        i += 2;
    }
    let base_bin = base_bin.unwrap_or_else(|| fail("--base-bin is required"));
    let cand_bin = cand_bin.unwrap_or_else(|| fail("--cand-bin is required"));
    let work = work.unwrap_or_else(|| fail("--work is required"));
    if harvests.is_empty() {
        fail("at least one --harvest is required");
    }
    // Absolute, because each judge runs in its case's folder.
    let [base_bin, cand_bin] = [base_bin, cand_bin].map(|bin| match std::path::absolute(&bin) {
        Ok(a) if a.is_file() => a,
        _ => fail(&format!("{} is not a file", bin.display())),
    });
    let harvests: Vec<PathBuf> = harvests
        .iter()
        .map(|h| match h.canonicalize() {
            Ok(c) if c.is_dir() => c,
            _ => fail(&format!("--harvest {} is not a directory", h.display())),
        })
        .collect();
    let work = check_work_dir(&work, &harvests).unwrap_or_else(|e| fail(&e));
    std::fs::create_dir_all(&work)
        .unwrap_or_else(|e| fail(&format!("create {}: {e}", work.display())));
    let work = Folder::existing(&work).unwrap_or_else(|e| fail(&e));

    let bin_dir = work.path().join("bin");
    let base = Binary::copy(&base_bin, &bin_dir.join("base")).unwrap_or_else(|e| fail(&e));
    // One build given twice (a determinism run) is copied once.
    let cand = if base_bin == cand_bin {
        base.clone()
    } else {
        Binary::copy(&cand_bin, &bin_dir.join("cand")).unwrap_or_else(|e| fail(&e))
    };
    for (side, bin) in [("base", &base), ("cand", &cand)] {
        println!(
            "rejudge soak: {side} {} (sha256 {}, {} bytes)",
            bin.given.display(),
            bin.sha256,
            bin.bytes
        );
    }
    if base.sha256 == cand.sha256 {
        println!(
            "rejudge soak: base and cand are the same build: a determinism check, not a comparison"
        );
    }

    // Every harvest is read and hashed before the first judge runs, so a
    // judge cannot change a later one unseen.
    let cases: Vec<Result<Case, String>> = harvests
        .iter()
        .enumerate()
        .map(|(index, harvest)| derive_case(index + 1, harvest, &overrides))
        .collect();
    let mut statuses = Vec::new();
    for (index, (harvest, case)) in harvests.iter().zip(cases).enumerate() {
        // A judge can swap `--work` for a link to any folder: once one has,
        // the run writes nothing more.
        if !work.in_place() {
            fail(&format!(
                "{}: stopped before harvest {}, and nothing more is written",
                work_moved(&work),
                index + 1
            ));
        }
        println!();
        let status = judge_one(index + 1, harvest, case, &base, &cand, &work);
        statuses.push(status);
    }
    let count = |s: Status| statuses.iter().filter(|&&x| x == s).count();
    println!();
    println!(
        "rejudge: {} harvest(s): {} equal, {} differ, {} not judged",
        statuses.len(),
        count(Status::Equal),
        count(Status::Differ),
        count(Status::NotJudged)
    );
    std::process::exit(exit_code(&statuses));
}

/// Judges one derived harvest and prints its block.
fn judge_one(
    number: usize,
    harvest: &Path,
    case: Result<Case, String>,
    base: &Binary,
    cand: &Binary,
    work: &Folder,
) -> Status {
    let case = match case {
        Ok(case) => case,
        Err(reason) => {
            println!("case {number}: {}", harvest.display());
            println!("  result: NOT JUDGED: {reason}");
            return Status::NotJudged;
        }
    };
    println!("case {}: {}", case.name, harvest.display());
    for note in &case.notes {
        println!("  note: {note}");
    }
    let judged = match run_case(&case, base, cand, work, &mut ProcessJudge::new()) {
        Ok(judged) => judged,
        Err(reason) => {
            println!("  result: NOT JUDGED: {reason}");
            return Status::NotJudged;
        }
    };
    let bytes: u64 = judged.inputs.iter().map(|(_, _, n)| n).sum();
    println!("  inputs: {} file(s), {bytes} bytes", judged.inputs.len());
    print_run("base", &judged.base);
    print_run("cand", &judged.cand);
    match &judged.outcome {
        Outcome::Equal => println!("  result: EQUAL"),
        Outcome::NotJudged => println!("  result: NOT JUDGED (neither judge wrote a report)"),
        Outcome::Differ(entries) => {
            println!("  result: DIFFER ({} entr(ies))", entries.len());
            print_entries(entries);
        }
    }
    if let Some(line) = judged.bytes_line() {
        println!("  {line}");
    }
    let heading = "  archived (diagnostic; a re-judged result is never a run's report):";
    match &judged.archived {
        None => {
            println!("{heading} not compared (no candidate output or no report in the harvest)")
        }
        Some(archived) => {
            let values = if archived.entries.is_empty() {
                "equal in values".to_string()
            } else {
                format!("{} difference(s)", archived.entries.len())
            };
            let bytes = if archived.bytes_identical {
                "yes"
            } else {
                "no"
            };
            println!("{heading} {values}; bytes identical: {bytes}");
            print_entries(&archived.entries);
        }
    }
    println!("  record: {}", judged.record.display());
    judged.status()
}

fn print_run(side: &str, run: &RunOutput) {
    let exit = run.exit.map_or("none".to_string(), |c| c.to_string());
    let wrote = if run.results.is_some() {
        "wrote"
    } else {
        "wrote no"
    };
    println!("  {side}: exit {exit}, {wrote} output");
    for (name, bytes) in [("stdout", &run.stdout), ("stderr", &run.stderr)] {
        let text = stream_text(bytes);
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() <= 2 * SHOWN_LINES {
            for line in &lines {
                println!("    {name}: {}", clipped(line));
            }
            continue;
        }
        // A flood is shown by its ends; the record holds every line.
        for line in &lines[..SHOWN_LINES] {
            println!("    {name}: {}", clipped(line));
        }
        println!(
            "    {name}: ... {} line(s) not shown (the record holds them all)",
            lines.len() - 2 * SHOWN_LINES
        );
        for line in &lines[lines.len() - SHOWN_LINES..] {
            println!("    {name}: {}", clipped(line));
        }
    }
}

/// How many lines of a long stream are shown from each end.
const SHOWN_LINES: usize = 10;

fn print_entries(entries: &[Entry]) {
    for entry in entries {
        let text = entry.to_string();
        let mut lines = text.lines();
        if let Some(first) = lines.next() {
            println!("    - {first}");
        }
        for line in lines {
            println!("      {line}");
        }
    }
}
