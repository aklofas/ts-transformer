//! `tst-interop rejudge soak`: runs the soak judge (`report soak`) from two
//! builds over copies of a harvest's inputs and lists every difference
//! between the two outputs. A judge refactor shows an empty list; a
//! behaviour change shows exactly which verdicts it moves.
//!
//! The judges only ever see staged copies; the harvest is opened for
//! reading, hashed before any judge runs, checked against that hash before,
//! during and after its own runs, and never written. A re-judged result
//! is a diagnostic, never a run's report, so it is never written under a
//! run report's name.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use compare::{Archived, Entry, Outcome, RunOutput};

pub mod cli;
pub mod compare;

/// Paths compared for presence only: fields whose value differs between
/// two runs of one judge on the same inputs. The judge's build commit
/// differs between any two builds.
pub const IDENTITY_PATHS: &[&str] = &["judge_commit"];

/// The name each judge's output is written under.
pub const RESULTS_NAME: &str = "rejudged-results.json";

/// The name of a case's record in the work directory.
pub const RECORD_NAME: &str = "rejudge-record.json";

/// The harvest's own report: read for the two flag values and for the
/// archived column, never written.
pub const ARCHIVED_NAME: &str = "soak-results.json";

/// Where a flag's value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The harvest's own `soak-results.json`.
    Harvest,
    CommandLine,
}

#[derive(Debug, Clone, Serialize)]
pub struct FlagValue<T> {
    pub value: T,
    pub from: Source,
}

/// Flag values given on the command line; each wins over the harvest's.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub outage_period_s: Option<u64>,
    pub rss_slope_threshold_kb_per_hour: Option<f64>,
}

/// One harvest to re-judge.
#[derive(Debug, Clone)]
pub struct Case {
    /// `<n>-<parent dir>-<harvest dir>`, the case's folder under `--work`.
    pub name: String,
    pub harvest: PathBuf,
    /// The legs `soak-config.json` declares.
    pub legs: Vec<String>,
    /// Every file `report soak` reads, relative to the harvest, `/`-separated.
    pub inputs: Vec<String>,
    /// Whether the harvest holds its own `soak-results.json`.
    pub archived: bool,
    pub outage_period_s: FlagValue<u64>,
    /// `None` when the harvest's report recorded no threshold: `soak.sh`
    /// then passed no flag.
    pub rss_slope_threshold_kb_per_hour: Option<FlagValue<f64>>,
    /// Lines worth printing with the case (a command-line value that won).
    pub notes: Vec<String>,
    /// Each of `hashed()`'s files as `derive_case` hashed it. The tool
    /// derives every case before the first judge runs, so this is what each
    /// harvest held before any judge could change it.
    first: Vec<Snap>,
}

impl Case {
    fn has_leg(&self, leg: &str) -> bool {
        self.legs.iter().any(|l| l == leg)
    }

    /// The files hashed: the inputs, then the harvest's own report if any.
    fn hashed(&self) -> Vec<&str> {
        let mut hashed: Vec<&str> = self.inputs.iter().map(String::as_str).collect();
        if self.archived {
            hashed.push(ARCHIVED_NAME);
        }
        hashed
    }
}

/// Reads a harvest's declared legs and its inputs, and derives the judge's
/// two flag values. A harvest missing an input the judge needs, or one
/// whose flag values cannot be derived, is not judged (the reason as `Err`).
///
/// # Errors
/// The reason the case cannot be judged.
pub fn derive_case(number: usize, harvest: &Path, overrides: &Overrides) -> Result<Case, String> {
    let file_name = |p: Option<&Path>| {
        p.and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let name = format!(
        "{number}-{}-{}",
        file_name(harvest.parent()),
        file_name(Some(harvest))
    );
    let config = read_json(harvest, "soak-config.json")?;
    let Some(declared) = config.get("legs").and_then(serde_json::Value::as_object) else {
        return Err("soak-config.json declares no legs".to_string());
    };
    let legs: Vec<String> = declared.keys().cloned().collect();

    // `soak.sh` passes the srt and rist files on every run.
    let mut inputs: Vec<String> = ALWAYS_READ.iter().map(|s| s.to_string()).collect();
    for leg in &legs {
        match leg.as_str() {
            "srt" | "rist" => {}
            "rtsp-publish" | "rtsp-publish-es" => {
                inputs.push(format!("{leg}/recv-report.json"));
                // Read beside the report when present.
                let digest = format!("{leg}/source.sha256");
                if under(harvest, &digest).is_file() {
                    inputs.push(digest);
                }
            }
            "whep" => {
                inputs.push("whep/viewer-report.json".to_string());
                inputs.push("whep/serve-counters.json".to_string());
            }
            other => {
                return Err(format!(
                    "soak-config.json declares the leg {other:?}, whose inputs rejudge does not know"
                ));
            }
        }
    }
    if let Some(missing) = inputs.iter().find(|rel| !under(harvest, rel).is_file()) {
        return Err(format!("{missing} is missing from the harvest"));
    }

    let archived = harvest.join(ARCHIVED_NAME).is_file();
    let mut notes = Vec::new();
    let report = if archived {
        match read_json(harvest, ARCHIVED_NAME) {
            Ok(report) => Some(report),
            // Nothing is derived from it when both flags are given: it is
            // then only the archived column, which shows it is no report.
            Err(e)
                if overrides.outage_period_s.is_some()
                    && overrides.rss_slope_threshold_kb_per_hour.is_some() =>
            {
                notes.push(format!(
                    "{ARCHIVED_NAME} could not be read, so both flags come from the command \
                     line alone: {e}"
                ));
                None
            }
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    let recorded_outage = report.as_ref().and_then(|r| {
        r.get("legs")?
            .as_array()?
            .iter()
            .find(|l| l.get("leg").and_then(serde_json::Value::as_str) == Some("srt"))?
            .get("outage_period_s")?
            .as_u64()
    });
    let outage_period_s = match (overrides.outage_period_s, recorded_outage) {
        (Some(value), recorded) => {
            notes.push(format!(
                "--outage-period-s {value} from the command line (the harvest's report: {})",
                recorded.map_or("none".to_string(), |r| r.to_string())
            ));
            FlagValue {
                value,
                from: Source::CommandLine,
            }
        }
        (None, Some(value)) => FlagValue {
            value,
            from: Source::Harvest,
        },
        (None, None) => {
            return Err(format!(
                "cannot derive --outage-period-s: the harvest has no {ARCHIVED_NAME} with \
                 legs[leg=srt].outage_period_s; give --outage-period-s"
            ));
        }
    };
    // Outer `None`: not recorded; `Some(None)`: recorded as null.
    let recorded_threshold = report
        .as_ref()
        .and_then(|r| r.get("rss_slope_threshold_kb_per_hour"))
        .and_then(|v| match v {
            serde_json::Value::Null => Some(None),
            serde_json::Value::Number(n) => Some(n.as_f64()),
            _ => None,
        });
    let rss_slope_threshold_kb_per_hour = match (
        overrides.rss_slope_threshold_kb_per_hour,
        recorded_threshold,
    ) {
        (Some(value), recorded) => {
            notes.push(format!(
                "--rss-slope-threshold-kb-per-hour {value} from the command line (the \
                     harvest's report: {})",
                match recorded {
                    Some(Some(r)) => r.to_string(),
                    Some(None) => "null".to_string(),
                    None => "none".to_string(),
                }
            ));
            Some(FlagValue {
                value,
                from: Source::CommandLine,
            })
        }
        (None, Some(Some(value))) => Some(FlagValue {
            value,
            from: Source::Harvest,
        }),
        (None, Some(None)) => None,
        (None, None) => {
            return Err(format!(
                "cannot derive --rss-slope-threshold-kb-per-hour: the harvest has no \
                     {ARCHIVED_NAME} recording rss_slope_threshold_kb_per_hour; give \
                     --rss-slope-threshold-kb-per-hour"
            ));
        }
    };
    let mut case = Case {
        name,
        harvest: harvest.to_path_buf(),
        legs,
        inputs,
        archived,
        outage_period_s,
        rss_slope_threshold_kb_per_hour,
        notes,
        first: Vec::new(),
    };
    case.first = snapshot(harvest, &case.hashed())?;
    Ok(case)
}

/// The files `report soak` reads on every run, whichever legs ran.
const ALWAYS_READ: &[&str] = &[
    "rss.csv",
    "soak-config.json",
    "exits.json",
    "srt/proxy-stats.json",
    "srt/recv-report.json",
    "srt/send-report.json",
    "rist/proxy-stats.json",
    "rist/recv-report.json",
    "rist/send-report.json",
];

fn read_json(dir: &Path, rel: &str) -> Result<serde_json::Value, String> {
    let (bytes, _) = read_file(&under(dir, rel)).map_err(|why| format!("{rel} {why}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {rel}: {e}"))
}

/// The argument list `soak.sh` passes `report soak`, with the inputs under
/// `input` and the output at `out`: the same flags, spelling and order.
pub fn judge_argv(case: &Case, input: &Path, out: &Path) -> Vec<OsString> {
    let file = |rel: &str| under(input, rel).into_os_string();
    let mut argv: Vec<OsString> = vec!["report".into(), "soak".into()];
    let mut flag = |name: &str, value: OsString| {
        argv.push(name.into());
        argv.push(value);
    };
    flag("--rss", file("rss.csv"));
    flag("--config", file("soak-config.json"));
    flag("--exits", file("exits.json"));
    flag("--proxy-stats", file("srt/proxy-stats.json"));
    flag("--recv-report", file("srt/recv-report.json"));
    flag("--send-report", file("srt/send-report.json"));
    flag(
        "--outage-period-s",
        case.outage_period_s.value.to_string().into(),
    );
    flag("--rist-proxy-stats", file("rist/proxy-stats.json"));
    flag("--rist-recv-report", file("rist/recv-report.json"));
    flag("--rist-send-report", file("rist/send-report.json"));
    flag("--out", out.as_os_str().to_owned());
    if case.has_leg("rtsp-publish") {
        flag(
            "--rtsp-publish-recv-report",
            file("rtsp-publish/recv-report.json"),
        );
    }
    if case.has_leg("rtsp-publish-es") {
        let mut leg = OsString::from("rtsp-publish-es=");
        leg.push(file("rtsp-publish-es/recv-report.json"));
        flag("--publish-leg", leg);
    }
    if case.has_leg("whep") {
        flag("--whep-viewer-report", file("whep/viewer-report.json"));
        flag("--whep-serve-report", file("whep/serve-counters.json"));
    }
    if let Some(threshold) = &case.rss_slope_threshold_kb_per_hour {
        flag(
            "--rss-slope-threshold-kb-per-hour",
            threshold.value.to_string().into(),
        );
    }
    argv
}

/// Resolves `--work` and refuses it when it lies inside a harvest or inside
/// the folder that holds one, or exists and is not empty. Writes nothing.
///
/// # Errors
/// The reason the directory is refused.
pub fn check_work_dir(work: &Path, harvests: &[PathBuf]) -> Result<PathBuf, String> {
    let resolved = resolve(work)?;
    for harvest in harvests {
        if resolved.starts_with(harvest) {
            return Err(format!(
                "--work {} lies inside the harvest {}",
                resolved.display(),
                harvest.display()
            ));
        }
        if let Some(parent) = harvest.parent()
            && resolved.starts_with(parent)
        {
            return Err(format!(
                "--work {} lies inside {}, the folder that holds the harvest {}",
                resolved.display(),
                parent.display(),
                harvest.display()
            ));
        }
    }
    if resolved.exists() {
        let mut entries =
            fs::read_dir(&resolved).map_err(|e| format!("read {}: {e}", resolved.display()))?;
        if entries.next().is_some() {
            return Err(format!("--work {} is not empty", resolved.display()));
        }
    }
    Ok(resolved)
}

/// `path` with its deepest existing ancestor canonicalised and the missing
/// part appended, so it compares with canonical harvest paths.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("current directory: {e}"))?
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut missing = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                existing = parent;
            }
            _ => return Err(format!("cannot resolve --work {}", path.display())),
        }
    }
    let mut resolved = existing
        .canonicalize()
        .map_err(|e| format!("resolve {}: {e}", existing.display()))?;
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

/// A judge build: the path it was given by, the copy that runs, and the
/// copy's SHA-256 and size.
#[derive(Debug, Clone)]
pub struct Binary {
    pub given: PathBuf,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    /// The copy's identity (`file_id`) as it was made.
    pub id: Option<(u64, u64)>,
}

impl Binary {
    /// Copies the build at `from` into `folder`, keeping its file name and
    /// permissions, and hashes the bytes copied. The judge runs from the
    /// copy, so a rebuild of `from` while the tool runs changes neither what
    /// runs nor what the record names.
    ///
    /// # Errors
    /// When the build cannot be read or the copy written.
    pub fn copy(from: &Path, folder: &Path) -> Result<Binary, String> {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        let name = from
            .file_name()
            .ok_or_else(|| format!("{} names no file", from.display()))?;
        fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
        let to = folder.join(name);
        let read_err = |e: std::io::Error| format!("read {}: {e}", from.display());
        let write_err = |e: std::io::Error| format!("write {}: {e}", to.display());
        let mut source = fs::File::open(from).map_err(read_err)?;
        let permissions = source.metadata().map_err(read_err)?.permissions();
        let mut copy = fs::File::create(&to).map_err(write_err)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut bytes = 0u64;
        loop {
            let n = source.read(&mut buf).map_err(read_err)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            copy.write_all(&buf[..n]).map_err(write_err)?;
            bytes += n as u64;
        }
        let id = file_id(&copy.metadata().map_err(write_err)?);
        drop(copy);
        fs::set_permissions(&to, permissions).map_err(write_err)?;
        Ok(Binary {
            given: from.to_path_buf(),
            path: to,
            sha256: hex(&hasher.finalize()),
            bytes,
            id,
        })
    }

    /// Fails, naming the build, unless the copy is still the file `copy`
    /// made and hashed. A judge can write anywhere under `--work`, the
    /// other build's copy included, so this runs before each judge does.
    fn unchanged(&self, side: &str) -> Result<(), String> {
        let copy = format!("the {side} build's copy {}", self.path.display());
        let now = hash_file(&self.path).map_err(|why| format!("{copy} {why}"))?;
        if now.id != self.id {
            return Err(format!("{copy} was replaced by another file"));
        }
        if now.sha256 != self.sha256 {
            return Err(format!(
                "{copy} changed (sha256 {} when copied, {} now)",
                self.sha256, now.sha256
            ));
        }
        Ok(())
    }
}

/// Runs one judge. The tool's own runner starts the binary; a test's
/// returns what it is told to.
pub trait Judge {
    /// Runs `bin` with `argv` in `cwd` and reports its exit status and
    /// streams (`results` left `None`: the caller reads the output file).
    /// `streams` is a folder the runner may keep the streams in.
    ///
    /// # Errors
    /// Why the judge did not run to its end, phrased to follow "the base
    /// judge": "could not be started: ..." or "did not finish ...".
    fn run(
        &mut self,
        bin: &Path,
        argv: &[OsString],
        cwd: &Path,
        streams: &Path,
    ) -> Result<RunOutput, String>;
}

/// Starts the judge as a process with a cleared environment and kills it
/// once it has run for its bound: on Unix with every process it started
/// (it leads a process group of its own), on Windows its own process only.
/// On Unix what is left of its group is also killed once it has exited.
pub struct ProcessJudge {
    bound: Duration,
}

/// How long one judge run may take before it is killed. The real judge
/// takes about 0.2 s on the largest archived 48-hour harvest in a debug
/// build; one still running after this has hung.
pub const JUDGE_BOUND: Duration = Duration::from_secs(300);

impl ProcessJudge {
    pub fn new() -> ProcessJudge {
        ProcessJudge { bound: JUDGE_BOUND }
    }
}

impl Default for ProcessJudge {
    fn default() -> ProcessJudge {
        ProcessJudge::new()
    }
}

/// The only variables a judge sees.
#[cfg(windows)]
const KEPT_ENV: &[&str] = &["PATH", "SystemRoot"];
#[cfg(not(windows))]
const KEPT_ENV: &[&str] = &["PATH"];

impl Judge for ProcessJudge {
    fn run(
        &mut self,
        bin: &Path,
        argv: &[OsString],
        cwd: &Path,
        streams: &Path,
    ) -> Result<RunOutput, String> {
        // Files, not pipes: a process the judge started and left behind
        // would hold a pipe open, and reading it would wait for that process.
        // They are made new, so a link left at the name is not written
        // through, and read back through the files opened here, never by
        // path: the judge can put anything at a path, such as a FIFO whose
        // open waits for a writer.
        let create = |name: &str| {
            let path = streams.join(name);
            let err =
                |e: std::io::Error| format!("could not be started: create {}: {e}", path.display());
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(err)?;
            let theirs = file.try_clone().map_err(err)?;
            Ok::<_, String>((file, theirs))
        };
        let (mut stdout, their_stdout) = create("stdout")?;
        let (mut stderr, their_stderr) = create("stderr")?;
        let mut cmd = std::process::Command::new(bin);
        cmd.args(argv)
            .current_dir(cwd)
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stdout(their_stdout)
            .stderr(their_stderr);
        for name in KEPT_ENV {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not be started: start {}: {e}", bin.display()))?;
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("could not be waited for: {e}"))?
            {
                break status;
            }
            if started.elapsed() >= self.bound {
                let pid = child.id();
                kill_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "did not finish within {} s and was killed (pid {pid})",
                    self.bound.as_secs_f64()
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // A process the judge started and left could change what the tool
        // reads or writes next: it goes before the tool goes on.
        kill_group(child.id());
        let read = |file: &mut fs::File, name: &str| {
            use std::io::{Read, Seek, SeekFrom};
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(0))
                .and_then(|_| file.read_to_end(&mut bytes))
                .map_err(|e| format!("left a {name} that cannot be read: {e}"))?;
            Ok::<_, String>(bytes)
        };
        Ok(RunOutput {
            exit: status.code(),
            stdout: read(&mut stdout, "stdout")?,
            stderr: read(&mut stderr, "stderr")?,
            results: None,
        })
    }
}

/// Kills a judge's process group. On Unix the judge leads a group whose id
/// is its pid, so a process it started goes too, unless that process moved
/// into a new session or group; on Windows there is no group, and nothing
/// is done (at the bound the caller kills the judge's own process).
///
/// Called at the bound, before the judge is reaped, and after every exit,
/// once it is. A group's id stays taken while any process of the group
/// lives, so after the reap the kill reaches only what the judge left, and
/// once the group is empty nothing, unless the system's pids have since
/// come round to this one and its new owner leads a group.
fn kill_group(pid: u32) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(pid) {
        // SAFETY: kill(2) takes no pointer.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// How a judged case came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Equal,
    Differ,
    NotJudged,
}

/// A case both judges ran on.
#[derive(Debug, Clone)]
pub struct Judged {
    /// `(relative path, SHA-256, bytes)` of each input, as first hashed.
    pub inputs: Vec<(String, String, u64)>,
    pub base: RunOutput,
    pub cand: RunOutput,
    pub outcome: Outcome,
    /// Whether the two results files are the same bytes; `None` unless both
    /// judges wrote one. Values decide the outcome, so two outputs that
    /// differ only in formatting are equal: this says so.
    pub output_bytes_identical: Option<bool>,
    /// The candidate's output against the harvest's own report; `None`
    /// without one of the two.
    pub archived: Option<Archived>,
    pub record: PathBuf,
}

impl Judged {
    /// Equal, differ or not judged, from the base against the candidate
    /// only: the archived column never decides it.
    pub fn status(&self) -> Status {
        match self.outcome {
            Outcome::Equal => Status::Equal,
            Outcome::Differ(_) => Status::Differ,
            Outcome::NotJudged => Status::NotJudged,
        }
    }

    /// The case block's line on the two results files' bytes; `None` when
    /// the case was not judged.
    pub fn bytes_line(&self) -> Option<&'static str> {
        match (self.output_bytes_identical?, &self.outcome) {
            (_, Outcome::NotJudged) => None,
            (true, _) => Some("output bytes identical: yes"),
            (false, Outcome::Equal) => Some("output bytes identical: no (values and order equal)"),
            (false, Outcome::Differ(_)) => Some("output bytes identical: no"),
        }
    }
}

/// 0 when every case is equal, 1 when any differs and all were judged,
/// otherwise 2.
pub fn exit_code(statuses: &[Status]) -> i32 {
    if statuses.contains(&Status::NotJudged) {
        2
    } else if statuses.contains(&Status::Differ) {
        1
    } else {
        0
    }
}

/// Runs the base and then the candidate judge on fresh read-only copies of
/// the case's inputs under `dir`, compares the two, and writes the case's
/// record. A harvest that changed since it was first hashed (seen before
/// its runs, when copied for a judge or after the runs), a build's copy that is no longer
/// the one hashed when it was made, a judge that could not start,
/// ran past its bound, changed its staged inputs or the case's folders, or
/// left something where the tool writes leaves the case not judged.
///
/// # Errors
/// The reason the case was not judged.
pub fn run_case(
    case: &Case,
    base: &Binary,
    cand: &Binary,
    work: &Folder,
    judge: &mut dyn Judge,
) -> Result<Judged, String> {
    // A judge of an earlier case can have swapped `--work` for a link:
    // nothing is made through it.
    if !work.in_place() {
        return Err(work_moved(work));
    }
    let dir = work.path.join(&case.name);
    // A judge of an earlier case can have changed this harvest: each file
    // must still be the one hashed before any judge ran.
    let hashed = case.hashed();
    let before = &case.first;
    let now = snapshot(&case.harvest, &hashed)
        .map_err(|e| format!("harvest changed: {e}, before this harvest's runs"))?;
    for ((rel, first), now) in hashed.iter().zip(before).zip(&now) {
        same_file(rel, first, now, "before this harvest's runs")?;
    }
    let archived_bytes = if case.archived {
        Some(
            read_file(&case.harvest.join(ARCHIVED_NAME))
                .map_err(|why| format!("{ARCHIVED_NAME} {why}"))?
                .0,
        )
    } else {
        None
    };

    let case_dir = Folder::create(&dir)?;
    let input = dir.join("input");
    let mut stage = Stage {
        dir: input.clone(),
        files: Vec::new(),
    };
    let mut runs = Vec::new();
    for (side, bin) in [("base", base), ("cand", cand)] {
        // New, as the case's folder is: the base judge ran where the
        // candidate's folder goes and may have put anything there.
        let side_dir = dir.join(side);
        if let Err(e) = fs::create_dir(&side_dir) {
            stage.clear()?;
            return Err(format!("create {}: {e}", side_dir.display()));
        }
        let out = side_dir.join(RESULTS_NAME);
        if let Err(e) = stage.refresh(case, &before[..case.inputs.len()], side) {
            stage.clear()?;
            return Err(e);
        }
        let argv = judge_argv(case, &input, &out);
        if !work.in_place() {
            return Err(work_moved(work));
        }
        if let Err(e) = bin.unchanged(side) {
            stage.clear()?;
            return Err(e);
        }
        let ran = judge.run(&bin.path, &argv, &dir, &side_dir);
        if !case_dir.in_place() {
            return Err(format!(
                "the {side} judge replaced its case folder {}, so nothing under that name is \
                 touched",
                dir.display()
            ));
        }
        let mut run = match ran {
            Ok(run) => run,
            Err(e) => {
                stage.clear()?;
                return Err(format!("the {side} judge {e}"));
            }
        };
        // A judge that changed what it read did not judge the harvest.
        if let Err(e) = stage.check(side) {
            stage.clear()?;
            return Err(e);
        }
        run.results = match read_results(&out) {
            Ok(results) => results,
            Err(e) => {
                stage.clear()?;
                return Err(format!("the {side} judge {e}"));
            }
        };
        runs.push((argv, run));
    }
    stage.clear()?;

    let after = snapshot(&case.harvest, &hashed)
        .map_err(|e| format!("harvest changed: {e}, after the runs"))?;
    for ((rel, first), now) in hashed.iter().zip(before).zip(&after) {
        same_file(rel, first, now, "after the runs")?;
    }

    let (cand_argv, cand_run) = runs.pop().expect("two runs");
    let (base_argv, base_run) = runs.pop().expect("two runs");
    let outcome = compare::compare_runs(&base_run, &cand_run, IDENTITY_PATHS);
    let output_bytes_identical = match (&base_run.results, &cand_run.results) {
        (Some(b), Some(c)) => Some(b == c),
        _ => None,
    };
    let archived = match (&archived_bytes, &cand_run.results) {
        (Some(archived), Some(results)) => {
            Some(compare::compare_archived(archived, results, IDENTITY_PATHS))
        }
        _ => None,
    };
    let inputs: Vec<(String, String, u64)> = case
        .inputs
        .iter()
        .zip(before)
        .map(|(rel, snap)| (rel.clone(), snap.sha256.clone(), snap.bytes))
        .collect();

    let side = |bin: &Binary, argv: &[OsString], run: &RunOutput| SideRecord {
        bin: bin.given.display().to_string(),
        ran: bin.path.display().to_string(),
        sha256: bin.sha256.clone(),
        bytes: bin.bytes,
        argv: argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        exit: run.exit,
        stdout: compare::stream_text(&run.stdout),
        stderr: compare::stream_text(&run.stderr),
        results_sha256: run.results.as_deref().map(sha256_bytes),
    };
    let no_entries = Vec::new();
    let record = Record {
        case: &case.name,
        harvest: case.harvest.display().to_string(),
        inputs: inputs
            .iter()
            .map(|(path, sha256, bytes)| InputRecord {
                path: path.clone(),
                sha256: sha256.clone(),
                bytes: *bytes,
            })
            .collect(),
        archived_report: case.archived.then(|| {
            let snap = &before[before.len() - 1];
            InputRecord {
                path: ARCHIVED_NAME.to_string(),
                sha256: snap.sha256.clone(),
                bytes: snap.bytes,
            }
        }),
        outage_period_s: &case.outage_period_s,
        rss_slope_threshold_kb_per_hour: case.rss_slope_threshold_kb_per_hour.as_ref(),
        base: side(base, &base_argv, &base_run),
        cand: side(cand, &cand_argv, &cand_run),
        result: match outcome {
            Outcome::Equal => "equal",
            Outcome::Differ(_) => "differ",
            Outcome::NotJudged => "not judged",
        },
        entries: match &outcome {
            Outcome::Differ(entries) => entries,
            _ => &no_entries,
        },
        output_bytes_identical,
        archived: archived.as_ref(),
    };
    let record_path = dir.join(RECORD_NAME);
    let mut text = serde_json::to_string_pretty(&record).expect("a record always serializes");
    text.push('\n');
    // New: the judges ran in this folder and may have left anything at the
    // name, a link included.
    let write_err = |e: std::io::Error| format!("write {}: {e}", record_path.display());
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&record_path)
        .map_err(write_err)?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(write_err)?;

    Ok(Judged {
        inputs,
        base: base_run,
        cand: cand_run,
        outcome,
        output_bytes_identical,
        archived,
        record: record_path,
    })
}

/// The results a judge left at `out`, `None` when it left none. The path is
/// opened without following a link and without waiting (a FIFO's open
/// waits for a writer), and read only when what was opened is a file. The
/// error follows "the base judge".
fn read_results(out: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let not_a_file = |what: &str| format!("left {what} at {}, not a results file", out.display());
    let unreadable = |e: std::io::Error| {
        format!(
            "left a results file that cannot be read: {}: {e}",
            out.display()
        )
    };
    let mut file = match open_file(out).map_err(unreadable)? {
        Opened::File(file, _) => file,
        Opened::Missing => return Ok(None),
        Opened::Other(what) => return Err(not_a_file(what)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(unreadable)?;
    Ok(Some(bytes))
}

/// A path the tool opened to read, as `open_file` found it.
enum Opened {
    File(fs::File, fs::Metadata),
    Missing,
    /// What is there instead of a file ("a link", "a FIFO", ...).
    Other(&'static str),
}

/// Opens `path` to read without following a link at its name and without
/// waiting (a FIFO's open waits for a writer), and keeps it only when what
/// was opened is a file. Every file the tool reads after a judge could have
/// run is opened this way: a judge can put anything at a path under
/// `--work` and, with the rights to, in a harvest.
fn open_file(path: &Path) -> std::io::Result<Opened> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    // FILE_FLAG_OPEN_REPARSE_POINT: a link is opened as itself.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Opened::Missing),
        // How `O_NOFOLLOW` refuses a link.
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(Opened::Other("a link")),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(Opened::Other(kind_name(meta.file_type())));
    }
    Ok(Opened::File(file, meta))
}

/// `open_file` for a file that must be there; the error follows its name.
fn open_existing(path: &Path) -> Result<(fs::File, fs::Metadata), String> {
    match open_file(path) {
        Ok(Opened::File(file, meta)) => Ok((file, meta)),
        Ok(Opened::Missing) => Err("is missing".to_string()),
        Ok(Opened::Other(what)) => Err(format!("is {what}, not a file")),
        Err(e) => Err(format!("cannot be read: {e}")),
    }
}

/// A file's bytes, read through `open_existing`, with what tells it apart.
fn read_file(path: &Path) -> Result<(Vec<u8>, Snap), String> {
    use std::io::Read;
    let (mut file, meta) = open_existing(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("cannot be read: {e}"))?;
    let snap = Snap {
        sha256: sha256_bytes(&bytes),
        bytes: bytes.len() as u64,
        id: file_id(&meta),
    };
    Ok((bytes, snap))
}

/// What a path holds that is not a file, as an error names it.
fn kind_name(kind: fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if kind.is_fifo() {
            return "a FIFO";
        }
        if kind.is_socket() {
            return "a socket";
        }
        if kind.is_block_device() || kind.is_char_device() {
            return "a device";
        }
    }
    if kind.is_dir() {
        "a folder"
    } else if kind.is_symlink() {
        "a link"
    } else {
        "something other than a file"
    }
}

/// A case's record: what was judged, with what, and every difference.
#[derive(Serialize)]
struct Record<'a> {
    case: &'a str,
    harvest: String,
    inputs: Vec<InputRecord>,
    archived_report: Option<InputRecord>,
    outage_period_s: &'a FlagValue<u64>,
    rss_slope_threshold_kb_per_hour: Option<&'a FlagValue<f64>>,
    base: SideRecord,
    cand: SideRecord,
    result: &'static str,
    entries: &'a [Entry],
    output_bytes_identical: Option<bool>,
    archived: Option<&'a Archived>,
}

#[derive(Serialize)]
struct InputRecord {
    path: String,
    sha256: String,
    bytes: u64,
}

#[derive(Serialize)]
struct SideRecord {
    bin: String,
    /// The copy of `bin` that ran.
    ran: String,
    sha256: String,
    bytes: u64,
    argv: Vec<String>,
    exit: Option<i32>,
    stdout: String,
    stderr: String,
    results_sha256: Option<String>,
}

/// A folder by its name and identity: `--work` as the run began with it,
/// or a case's folder as the tool made it. The judges run inside `--work`
/// and can swap any folder there for a link or another folder; once one
/// has, the tool does nothing more under its name (a removal there would
/// follow the link).
#[derive(Debug, Clone)]
pub struct Folder {
    path: PathBuf,
    canonical: PathBuf,
    id: Option<(u64, u64)>,
}

impl Folder {
    /// The folder at `path` as it is now; a link to one is refused.
    ///
    /// # Errors
    /// When `path` is not a folder.
    pub fn existing(path: &Path) -> Result<Folder, String> {
        let err = |e: std::io::Error| format!("{}: {e}", path.display());
        let meta = fs::symlink_metadata(path).map_err(err)?;
        if !meta.is_dir() {
            return Err(format!("{} is not a folder", path.display()));
        }
        Ok(Folder {
            path: path.to_path_buf(),
            canonical: path.canonicalize().map_err(err)?,
            id: file_id(&meta),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Makes the folder new, so a name already taken (a judge of an earlier
    /// case can leave a link at the next case's) is not used.
    fn create(path: &Path) -> Result<Folder, String> {
        fs::create_dir(path).map_err(|e| format!("create {}: {e}", path.display()))?;
        Folder::existing(path).map_err(|e| format!("create {e}"))
    }

    /// Still the same folder, under the same name.
    pub fn in_place(&self) -> bool {
        matches!(fs::symlink_metadata(&self.path),
            Ok(meta) if meta.is_dir() && file_id(&meta) == self.id)
            && self
                .path
                .canonicalize()
                .is_ok_and(|resolved| resolved == self.canonical)
    }
}

/// Why nothing more is done under `--work` once a judge has swapped it.
pub fn work_moved(work: &Folder) -> String {
    format!(
        "--work {} is no longer the folder this run began with",
        work.path.display()
    )
}

/// Writes a staged copy new and makes it read-only through the file
/// written, so a link a process left at the name is neither written
/// through nor has its target's mode changed.
fn write_read_only(to: &Path, bytes: &[u8]) -> Result<fs::Metadata, String> {
    use std::io::Write;
    let err = |e: std::io::Error| format!("write {}: {e}", to.display());
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(err)?;
    file.write_all(bytes).map_err(err)?;
    let meta = file.metadata().map_err(err)?;
    let mut read_only = meta.permissions();
    read_only.set_readonly(true);
    file.set_permissions(read_only)
        .map_err(|e| format!("protect {}: {e}", to.display()))?;
    Ok(meta)
}

/// The staged copies one judge reads.
struct Stage {
    dir: PathBuf,
    files: Vec<Staged>,
}

/// One staged copy: the folder it was written in (resolved, so a folder a
/// judge swaps for a link reads as another folder) and the file's identity.
struct Staged {
    rel: String,
    path: PathBuf,
    folder: PathBuf,
    /// Of the bytes written.
    sha256: String,
    id: Option<(u64, u64)>,
}

/// What tells a file from another with the same bytes, such as a hard link
/// to the harvest's own file: its device and inode on Unix. Stable std
/// offers no file identity on Windows, so there a swapped file with the
/// staged bytes passes.
fn file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

impl Staged {
    /// Still the file that was written, in the folder it was written in:
    /// neither the copy nor a folder above it inside the stage was swapped
    /// for a link or for another file.
    fn in_place(&self) -> Result<(), &'static str> {
        let meta = match fs::symlink_metadata(&self.path) {
            Err(_) => return Err("gone"),
            Ok(meta) if !meta.file_type().is_file() => return Err("no longer a file"),
            Ok(meta) => meta,
        };
        match self.path.parent().map(Path::canonicalize) {
            Some(Ok(folder)) if folder == self.folder => {}
            _ => return Err("its folder is no longer the staged one"),
        }
        if file_id(&meta) != self.id {
            return Err("replaced by another file");
        }
        Ok(())
    }
}

impl Stage {
    /// Removes the previous copy and copies every input afresh, read-only.
    /// Each copy must be of the file first hashed (`hashed`, in the inputs'
    /// order), so both judges are given the same inputs.
    fn refresh(&mut self, case: &Case, hashed: &[Snap], side: &str) -> Result<(), String> {
        self.clear()?;
        let then = format!("when copied for the {side} judge");
        for (rel, first) in case.inputs.iter().zip(hashed) {
            let from = under(&case.harvest, rel);
            let to = under(&self.dir, rel);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            // Read and write rather than `fs::copy`, which would carry a
            // read-only harvest file's permissions over to the copy.
            let (bytes, now) =
                read_file(&from).map_err(|why| format!("harvest changed: {rel} {why}, {then}"))?;
            same_file(rel, first, &now, &then)?;
            let sha256 = now.sha256;
            let meta = write_read_only(&to, &bytes)?;
            let folder = to
                .parent()
                .map(Path::canonicalize)
                .transpose()
                .map_err(|e| format!("resolve {}: {e}", to.display()))?
                .unwrap_or_default();
            self.files.push(Staged {
                rel: rel.clone(),
                path: to,
                folder,
                sha256,
                id: file_id(&meta),
            });
        }
        Ok(())
    }

    /// Fails, naming the first input, when a judge's run left a staged copy
    /// anything but the file it was given: gone, swapped for a link or a
    /// folder, under a folder swapped for a link, or other bytes.
    fn check(&self, side: &str) -> Result<(), String> {
        for file in &self.files {
            let what = match file.in_place() {
                Err(what) => Some(what),
                Ok(()) => match hash_file(&file.path) {
                    Ok(now) if now.sha256 == file.sha256 => None,
                    _ => Some("its bytes changed"),
                },
            };
            if let Some(what) = what {
                return Err(format!(
                    "the {side} judge changed its staged input: {} ({what})",
                    file.rel
                ));
            }
        }
        Ok(())
    }

    /// Removes the folder, read-only copies and all, and changes no
    /// permission first: after a judge has run, a staged path may name a
    /// file it put there, such as a hard link to the harvest's own file.
    /// The removal follows no link and takes a link itself. A read-only
    /// file needs no permission of its own to go: on Unix the folder's
    /// write permission is enough, and on Windows std deletes it with POSIX
    /// semantics, ignoring the read-only attribute, where the filesystem
    /// offers them (not on FAT, where the removal fails and says so).
    fn clear(&mut self) -> Result<(), String> {
        self.files.clear();
        if fs::symlink_metadata(&self.dir).is_ok() {
            fs::remove_dir_all(&self.dir)
                .map_err(|e| format!("remove {}: {e}", self.dir.display()))?;
        }
        Ok(())
    }
}

/// What the tool knows of a file it read: its SHA-256, its length and its
/// identity (`file_id`), so a file put back with the same bytes, or a link
/// to them, is not taken for the one first read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    sha256: String,
    bytes: u64,
    id: Option<(u64, u64)>,
}

/// Each harvest file in order; the error names the first that is not a
/// file that can be read.
fn snapshot(harvest: &Path, rels: &[&str]) -> Result<Vec<Snap>, String> {
    rels.iter()
        .map(|rel| hash_file(&under(harvest, rel)).map_err(|why| format!("{rel} {why}")))
        .collect()
}

/// `Ok` when `now` is the file `first` describes; otherwise why not, with
/// `then` saying when `now` was taken.
fn same_file(rel: &str, first: &Snap, now: &Snap, then: &str) -> Result<(), String> {
    if now.sha256 != first.sha256 {
        return Err(format!(
            "harvest changed: {rel} (sha256 {} when first hashed, {} {then})",
            first.sha256, now.sha256
        ));
    }
    if now.id != first.id {
        return Err(format!(
            "harvest changed: {rel} (replaced by another file {then})"
        ));
    }
    Ok(())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(bytes))
}

/// `rel` (`/`-separated) under `dir`.
fn under(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(dir.to_path_buf(), |path, part| path.join(part))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A file read in pieces through `open_existing`; the error follows its
/// name.
fn hash_file(path: &Path) -> Result<Snap, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let (mut file, meta) = open_existing(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot be read: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok(Snap {
        sha256: hex(&hasher.finalize()),
        bytes: total,
        id: file_id(&meta),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A temporary directory removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "tst-interop-rejudge-unit-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const FIVE_LEGS: &[&str] = &["srt", "rist", "rtsp-publish", "rtsp-publish-es", "whep"];

    /// A harvest whose inputs hold placeholder text (the tests' judges never
    /// parse them) and whose `soak-results.json` is `results`, if any.
    fn harvest(root: &Path, legs: &[&str], results: Option<&str>) -> PathBuf {
        let dir = root.join("archive").join("harvest");
        fs::create_dir_all(&dir).unwrap();
        let declared: Vec<String> = legs.iter().map(|l| format!("\"{l}\":{{}}")).collect();
        fs::write(
            dir.join("soak-config.json"),
            format!("{{\"legs\":{{{}}}}}", declared.join(",")),
        )
        .unwrap();
        for f in ["rss.csv", "exits.json"] {
            fs::write(dir.join(f), f).unwrap();
        }
        for leg in ["srt", "rist"] {
            for f in ["proxy-stats.json", "recv-report.json", "send-report.json"] {
                fs::create_dir_all(dir.join(leg)).unwrap();
                fs::write(dir.join(leg).join(f), format!("{leg} {f}")).unwrap();
            }
        }
        for leg in legs {
            match *leg {
                "rtsp-publish" | "rtsp-publish-es" => {
                    fs::create_dir_all(dir.join(leg)).unwrap();
                    fs::write(dir.join(leg).join("recv-report.json"), "{}").unwrap();
                }
                "whep" => {
                    fs::create_dir_all(dir.join("whep")).unwrap();
                    fs::write(dir.join("whep").join("viewer-report.json"), "{}").unwrap();
                    fs::write(dir.join("whep").join("serve-counters.json"), "{}").unwrap();
                }
                _ => {}
            }
        }
        if let Some(results) = results {
            fs::write(dir.join(ARCHIVED_NAME), results).unwrap();
        }
        dir
    }

    const RESULTS: &str = r#"{"rss_slope_threshold_kb_per_hour":200.0,"legs":[{"leg":"srt","outage_period_s":14400},{"leg":"rist","outage_period_s":null}],"verdicts":[{"name":"a","pass":true}],"overall_pass":true}"#;

    /// `<root>/work`, made when missing, as a run's `--work`.
    fn work_folder(root: &Path) -> Folder {
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        Folder::existing(&work).unwrap()
    }

    /// A build's copy under `dir`, for a judge that never starts it.
    fn binary(dir: &Path, name: &str) -> Binary {
        let build = dir.join(format!("{name}.build"));
        fs::write(&build, name).unwrap();
        Binary::copy(&build, &dir.join("bin").join(name)).unwrap()
    }

    /// A judge that runs a closure: given the call's number (0 = base) and
    /// its argv, it returns the exit code, the stderr text and the results
    /// to write at `--out` (none: write nothing).
    struct Fake<F>(F, usize);

    impl<F> Judge for Fake<F>
    where
        F: FnMut(usize, &[OsString]) -> (i32, String, Option<String>),
    {
        fn run(
            &mut self,
            _bin: &Path,
            argv: &[OsString],
            _cwd: &Path,
            _streams: &Path,
        ) -> Result<RunOutput, String> {
            let call = self.1;
            self.1 += 1;
            let (exit, stderr, results) = (self.0)(call, argv);
            if let Some(results) = results {
                fs::write(flag_value(argv, "--out"), results).unwrap();
            }
            Ok(RunOutput {
                exit: Some(exit),
                stdout: Vec::new(),
                stderr: stderr.into_bytes(),
                results: None,
            })
        }
    }

    fn flag_value(argv: &[OsString], flag: &str) -> PathBuf {
        let at = argv.iter().position(|a| a == flag).unwrap();
        PathBuf::from(&argv[at + 1])
    }

    fn flags(argv: &[OsString]) -> Vec<String> {
        argv.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .filter(|a| a.starts_with("--"))
            .collect()
    }

    fn five_leg_case(root: &Path) -> Case {
        let dir = harvest(root, FIVE_LEGS, Some(RESULTS));
        derive_case(1, &dir, &Overrides::default()).unwrap()
    }

    /// An executable shell script standing in for a judge build.
    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> Binary {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Binary::copy(&path, &dir.join("bin").join(name)).unwrap()
    }

    /// Shell that sets `$out` to the path the judge is given with `--out`.
    #[cfg(unix)]
    const FIND_OUT: &str = "for a in \"$@\"; do [ \"$prev\" = --out ] && out=$a; prev=$a; done\n";

    #[cfg(unix)]
    #[test]
    fn streams_are_compared_as_bytes() {
        let scratch = Scratch::new("stream-bytes");
        let case = five_leg_case(&scratch.0);
        // 0xFF and 0xFE are not UTF-8: both read U+FFFD once made lossy.
        let write = format!("{FIND_OUT}printf '{{}}' > \"$out\"\n");
        let base = script(&scratch.0, "base", &format!("{write}printf '\\377' >&2\n"));
        let cand = script(&scratch.0, "cand", &format!("{write}printf '\\376' >&2\n"));
        let work = work_folder(&scratch.0);
        let judged = run_case(&case, &base, &cand, &work, &mut ProcessJudge::new()).unwrap();
        let Outcome::Differ(entries) = &judged.outcome else {
            panic!("two different stderr bytes read {:?}", judged.outcome);
        };
        assert!(
            matches!(&entries[..], [Entry::Stderr { base, cand }] if base != cand),
            "{entries:?}"
        );
    }

    #[test]
    fn the_candidate_is_compared_with_the_base() {
        let scratch = Scratch::new("compare");
        let case = five_leg_case(&scratch.0);
        let flipped = RESULTS.replace(r#""pass":true"#, r#""pass":false"#);
        let mut judge = Fake(
            |call: usize, _: &[OsString]| {
                let results = if call == 0 { RESULTS } else { flipped.as_str() };
                (0, "s".to_string(), Some(results.to_string()))
            },
            0,
        );
        let judged = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work_folder(&scratch.0),
            &mut judge,
        )
        .unwrap();
        assert_eq!(judged.status(), Status::Differ);
        let Outcome::Differ(entries) = &judged.outcome else {
            unreachable!()
        };
        assert!(
            matches!(&entries[..], [Entry::VerdictMoved { verdict, field, .. }] if verdict == "a" && field == "pass"),
            "{entries:?}"
        );
        assert_eq!(exit_code(&[judged.status()]), 1);
    }

    #[test]
    fn the_archived_column_never_sets_the_exit() {
        let scratch = Scratch::new("archived");
        let case = five_leg_case(&scratch.0);
        let flipped = RESULTS.replace(r#""pass":true"#, r#""pass":false"#);
        let mut judge = Fake(
            |_: usize, _: &[OsString]| (1, "s".to_string(), Some(flipped.clone())),
            0,
        );
        let judged = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work_folder(&scratch.0),
            &mut judge,
        )
        .unwrap();
        let archived = judged.archived.as_ref().unwrap();
        assert!(!archived.bytes_identical);
        assert_eq!(archived.entries.len(), 1, "{:?}", archived.entries);
        assert_eq!(judged.status(), Status::Equal);
        assert_eq!(exit_code(&[judged.status()]), 0);
    }

    /// Two runs of one judge differ in nothing but the build that wrote
    /// them, which only a rebuild changes.
    #[test]
    fn the_judge_commit_is_an_identity_path() {
        assert_eq!(IDENTITY_PATHS, ["judge_commit"]);
        let one = compare::Json::parse(br#"{"overall_pass":true,"judge_commit":"a"}"#).unwrap();
        let two = compare::Json::parse(br#"{"overall_pass":true,"judge_commit":"b"}"#).unwrap();
        assert!(compare::compare_json(&one, &two, IDENTITY_PATHS).is_empty());
        let without = compare::Json::parse(br#"{"overall_pass":true}"#).unwrap();
        assert_eq!(
            compare::compare_json(&without, &one, IDENTITY_PATHS).len(),
            1,
            "a judge commit is still compared for presence"
        );
    }

    #[test]
    fn the_argv_matches_soak_sh() {
        let scratch = Scratch::new("argv");
        let case = five_leg_case(&scratch.0);
        let argv = judge_argv(&case, Path::new("in"), Path::new("out.json"));
        assert_eq!(argv[..2], ["report", "soak"]);

        // The flags `soak.sh` passes, in its order, read from its
        // REPORT_ARGS block.
        let soak_sh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("scripts")
            .join("interop")
            .join("soak.sh");
        // Line ends normalised: the block is searched by its line breaks,
        // and a checkout may write them as CRLF.
        let text = fs::read_to_string(soak_sh).unwrap().replace("\r\n", "\n");
        let start = text.find("REPORT_ARGS=(\n  report soak\n").unwrap();
        let end = start + text[start..].find("REPORT_RC=0").unwrap();
        let script_flags: Vec<String> = text[start..end]
            .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
            .filter(|t| t.starts_with("--"))
            .map(str::to_string)
            .collect();
        assert_eq!(flags(&argv), script_flags);
        assert!(text[start..end].contains("--publish-leg \"rtsp-publish-es="));
        let publish = flag_value(&argv, "--publish-leg");
        assert!(publish.to_string_lossy().starts_with("rtsp-publish-es="));
        assert_eq!(flag_value(&argv, "--outage-period-s"), Path::new("14400"));
        assert_eq!(
            flag_value(&argv, "--rss-slope-threshold-kb-per-hour"),
            Path::new("200")
        );
        assert_eq!(flag_value(&argv, "--out"), Path::new("out.json"));
        assert_eq!(
            flag_value(&argv, "--rist-recv-report"),
            Path::new("in").join("rist").join("recv-report.json")
        );
    }

    #[test]
    fn undeclared_legs_add_no_flags() {
        let scratch = Scratch::new("two-legs");
        let dir = harvest(&scratch.0, &["srt", "rist"], Some(RESULTS));
        let case = derive_case(1, &dir, &Overrides::default()).unwrap();
        assert_eq!(case.inputs.len(), 9);
        let argv = judge_argv(&case, Path::new("in"), Path::new("out.json"));
        assert!(
            !flags(&argv)
                .iter()
                .any(|f| f.contains("publish") || f.contains("whep"))
        );
    }

    #[test]
    fn a_publish_legs_digest_is_an_input_when_present() {
        let scratch = Scratch::new("digest");
        let dir = harvest(&scratch.0, FIVE_LEGS, Some(RESULTS));
        fs::write(dir.join("rtsp-publish").join("source.sha256"), "ab\n").unwrap();
        let case = derive_case(1, &dir, &Overrides::default()).unwrap();
        assert_eq!(case.inputs.len(), 14);
        assert!(
            case.inputs
                .iter()
                .any(|i| i == "rtsp-publish/source.sha256")
        );
        assert!(
            !case
                .inputs
                .iter()
                .any(|i| i == "rtsp-publish-es/source.sha256")
        );
        assert_eq!(case.name, "1-archive-harvest");
    }

    #[test]
    fn a_null_threshold_is_omitted() {
        let scratch = Scratch::new("null");
        let results = RESULTS.replace("200.0", "null");
        let dir = harvest(&scratch.0, FIVE_LEGS, Some(&results));
        let case = derive_case(1, &dir, &Overrides::default()).unwrap();
        assert!(case.rss_slope_threshold_kb_per_hour.is_none());
        let argv = judge_argv(&case, Path::new("in"), Path::new("out.json"));
        assert!(!flags(&argv).contains(&"--rss-slope-threshold-kb-per-hour".to_string()));
    }

    #[test]
    fn an_underivable_flag_is_not_judged() {
        let scratch = Scratch::new("underivable");
        let dir = harvest(&scratch.0, FIVE_LEGS, None);
        let err = derive_case(1, &dir, &Overrides::default()).unwrap_err();
        assert!(err.contains("--outage-period-s"), "{err}");
        let only_outage = Overrides {
            outage_period_s: Some(60),
            ..Overrides::default()
        };
        let err = derive_case(1, &dir, &only_outage).unwrap_err();
        assert!(err.contains("--rss-slope-threshold-kb-per-hour"), "{err}");
        let both = Overrides {
            outage_period_s: Some(60),
            rss_slope_threshold_kb_per_hour: Some(150.5),
        };
        let case = derive_case(1, &dir, &both).unwrap();
        assert_eq!(case.outage_period_s.from, Source::CommandLine);
        assert_eq!(case.notes.len(), 2, "{:?}", case.notes);
        let argv = judge_argv(&case, Path::new("in"), Path::new("out.json"));
        assert_eq!(flag_value(&argv, "--outage-period-s"), Path::new("60"));
        assert_eq!(
            flag_value(&argv, "--rss-slope-threshold-kb-per-hour"),
            Path::new("150.5")
        );
    }

    /// With both flags given nothing is derived from the harvest's report,
    /// so one that cannot be read is only the archived column's business.
    #[test]
    fn an_unreadable_report_with_both_flags_given_is_judged() {
        let scratch = Scratch::new("unreadable-report");
        let dir = harvest(&scratch.0, FIVE_LEGS, Some(&RESULTS[..40]));
        let only_outage = Overrides {
            outage_period_s: Some(60),
            ..Overrides::default()
        };
        let err = derive_case(1, &dir, &only_outage).unwrap_err();
        assert!(err.starts_with("parse soak-results.json: "), "{err}");
        let both = Overrides {
            outage_period_s: Some(60),
            rss_slope_threshold_kb_per_hour: Some(150.5),
        };
        let case = derive_case(1, &dir, &both).unwrap();
        assert!(
            case.notes[0].starts_with(
                "soak-results.json could not be read, so both flags come from the command \
                 line alone: parse soak-results.json: "
            ),
            "{:?}",
            case.notes
        );
        let mut judge = Fake(
            |_: usize, _: &[OsString]| (0, String::new(), Some(RESULTS.to_string())),
            0,
        );
        let work = work_folder(&scratch.0);
        let judged = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work,
            &mut judge,
        )
        .unwrap();
        assert_eq!(judged.status(), Status::Equal);
        assert_eq!(exit_code(&[judged.status()]), 0);
        let archived = judged.archived.unwrap();
        assert!(
            matches!(&archived.entries[..], [Entry::NotAReport { side, .. }] if side == "archived"),
            "{:?}",
            archived.entries
        );
    }

    #[test]
    fn a_command_line_flag_wins() {
        let scratch = Scratch::new("wins");
        let dir = harvest(&scratch.0, FIVE_LEGS, Some(RESULTS));
        let overrides = Overrides {
            outage_period_s: Some(7200),
            rss_slope_threshold_kb_per_hour: None,
        };
        let case = derive_case(1, &dir, &overrides).unwrap();
        assert_eq!(case.outage_period_s.value, 7200);
        assert!(case.notes[0].contains("14400"), "{:?}", case.notes);
        let threshold = case.rss_slope_threshold_kb_per_hour.unwrap();
        assert_eq!((threshold.value, threshold.from), (200.0, Source::Harvest));
    }

    #[test]
    fn an_unknown_leg_is_not_judged() {
        let scratch = Scratch::new("unknown");
        let dir = harvest(&scratch.0, &["srt", "rist", "hls"], Some(RESULTS));
        let err = derive_case(1, &dir, &Overrides::default()).unwrap_err();
        assert!(err.contains("hls"), "{err}");
    }

    #[test]
    fn a_changed_input_is_detected() {
        let scratch = Scratch::new("changed");
        let case = five_leg_case(&scratch.0);
        let rss = case.harvest.join("rss.csv");
        let mut judge = Fake(
            |call: usize, _: &[OsString]| {
                if call == 0 {
                    fs::write(&rss, "changed").unwrap();
                }
                (0, String::new(), Some(RESULTS.to_string()))
            },
            0,
        );
        let err = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work_folder(&scratch.0),
            &mut judge,
        )
        .unwrap_err();
        assert!(
            err.contains("harvest changed") && err.contains("rss.csv"),
            "{err}"
        );
    }

    #[test]
    fn a_judge_that_rewrites_a_staged_input_is_not_judged() {
        let scratch = Scratch::new("rewrite");
        let case = five_leg_case(&scratch.0);
        let mut judge = Fake(
            |call: usize, argv: &[OsString]| {
                if call == 1 {
                    let rss = flag_value(argv, "--rss");
                    let mut writable = fs::metadata(&rss).unwrap().permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    writable.set_readonly(false);
                    fs::set_permissions(&rss, writable).unwrap();
                    fs::write(&rss, "rewritten").unwrap();
                }
                (0, String::new(), Some(RESULTS.to_string()))
            },
            0,
        );
        let work = work_folder(&scratch.0);
        let dir = work.path().join(&case.name);
        let err = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work,
            &mut judge,
        )
        .unwrap_err();
        assert_eq!(
            err,
            "the cand judge changed its staged input: rss.csv (its bytes changed)"
        );
        assert!(!dir.join("input").exists());
    }

    #[test]
    fn each_run_gets_a_fresh_copy() {
        let scratch = Scratch::new("fresh");
        let case = five_leg_case(&scratch.0);
        let mut seen = Vec::new();
        let mut judge = Fake(
            |call: usize, argv: &[OsString]| {
                let input = flag_value(argv, "--config").parent().unwrap().to_path_buf();
                let rss = input.join("rss.csv");
                seen.push((
                    input.join("stray").exists(),
                    fs::read(&rss).unwrap(),
                    fs::metadata(&rss).unwrap().permissions().readonly(),
                ));
                if call == 0 {
                    fs::write(input.join("stray"), "left by the base run").unwrap();
                }
                (0, String::new(), Some(RESULTS.to_string()))
            },
            0,
        );
        let work = work_folder(&scratch.0);
        let dir = work.path().join(&case.name);
        run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work,
            &mut judge,
        )
        .unwrap();
        let rss = fs::read(case.harvest.join("rss.csv")).unwrap();
        assert_eq!(
            seen,
            [(false, rss.clone(), true), (false, rss, true)],
            "the candidate saw the base run's staged folder"
        );
        // The staged copies are gone once the case is done.
        assert!(!dir.join("input").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_judge_that_does_not_finish_is_killed_at_the_bound() {
        let scratch = Scratch::new("bound");
        let case = five_leg_case(&scratch.0);
        let base = script(
            &scratch.0,
            "base",
            &format!("{FIND_OUT}printf '{{}}' > \"$out\"\n"),
        );
        // The judge starts a process of its own before it hangs.
        let started = scratch.0.join("started.pid");
        let cand = script(
            &scratch.0,
            "cand",
            &format!(
                "sleep 120 &\necho $! > '{}'\nexec sleep 600\n",
                started.display()
            ),
        );
        let work = work_folder(&scratch.0);
        let dir = work.path().join(&case.name);
        // The bound also governs the base script, which must not read as
        // hung on a box that stalls its start for a moment.
        let mut judge = ProcessJudge {
            bound: Duration::from_secs(5),
        };
        let err = run_case(&case, &base, &cand, &work, &mut judge).unwrap_err();
        let prefix = "the cand judge did not finish within 5 s and was killed (pid ";
        assert!(err.starts_with(prefix), "{err}");
        assert!(!dir.join("input").exists());
        let judge_pid = err[prefix.len()..].trim_end_matches(')').to_string();
        let started_pid = fs::read_to_string(&started).unwrap().trim().to_string();
        // A killed process the judge started stays a zombie until its new
        // parent reaps it, so wait for neither to run, with a deadline.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let alive = [judge_pid.as_str(), started_pid.as_str()].map(running);
            if alive == [false, false] {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "outlived the kill (judge {judge_pid}, the process it started \
                 {started_pid}): {alive:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether `pid` names a process that still runs (a zombie does not).
    #[cfg(unix)]
    fn running(pid: &str) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    /// `f` on a thread waited for with a deadline far past what it needs: a
    /// tool that blocks fails the test rather than holding it.
    #[cfg(unix)]
    fn unblocked<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the tool blocked")
    }

    /// `run_case` with the process runner, unblocked.
    #[cfg(unix)]
    fn run_case_unblocked(
        case: &Case,
        base: &Binary,
        cand: &Binary,
        work: &Folder,
    ) -> Result<Judged, String> {
        run_case_unblocked_with(case, base, cand, work, ProcessJudge::new())
    }

    #[cfg(unix)]
    fn run_case_unblocked_with(
        case: &Case,
        base: &Binary,
        cand: &Binary,
        work: &Folder,
        mut judge: impl Judge + Send + 'static,
    ) -> Result<Judged, String> {
        let (case, base, cand, work) = (case.clone(), base.clone(), cand.clone(), work.clone());
        unblocked(move || run_case(&case, &base, &cand, &work, &mut judge))
    }

    #[cfg(unix)]
    fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success(), "mkfifo {}", path.display());
    }

    /// A FIFO put where a harvest file was: by the base judge's run it is
    /// met when the candidate's copies are made, by the candidate's at the
    /// hash after the runs. Neither opens it (that open would wait for a
    /// writer), and each names it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_put_in_the_harvest_is_not_read() {
        for (by, then) in [(0, "when copied for the cand judge"), (1, "after the runs")] {
            let scratch = Scratch::new("harvest-fifo");
            let case = five_leg_case(&scratch.0);
            let rss = case.harvest.join("rss.csv");
            let judge = Fake(
                move |call: usize, _: &[OsString]| {
                    if call == by {
                        fs::remove_file(&rss).unwrap();
                        mkfifo(&rss);
                    }
                    (0, String::new(), Some(RESULTS.to_string()))
                },
                0,
            );
            let work = work_folder(&scratch.0);
            let err = run_case_unblocked_with(
                &case,
                &binary(&scratch.0, "base"),
                &binary(&scratch.0, "cand"),
                &work,
                judge,
            )
            .unwrap_err();
            assert_eq!(
                err,
                format!("harvest changed: rss.csv is a FIFO, not a file, {then}")
            );
        }
    }

    /// A harvest file put back with its own bytes, as a new file or as a
    /// link to a copy elsewhere, is not the file first read: the harvest
    /// now holds something it did not, so it is not judged.
    #[cfg(unix)]
    #[test]
    fn a_harvest_file_put_back_with_its_bytes_is_told_apart() {
        for by in [0, 1] {
            let then = if by == 0 {
                "when copied for the cand judge"
            } else {
                "after the runs"
            };
            for (how, want) in [
                (
                    "new",
                    format!("harvest changed: rss.csv (replaced by another file {then})"),
                ),
                (
                    "link",
                    format!("harvest changed: rss.csv is a link, not a file, {then}"),
                ),
            ] {
                let scratch = Scratch::new("harvest-put-back");
                let case = five_leg_case(&scratch.0);
                let rss = case.harvest.join("rss.csv");
                let elsewhere = scratch.0.join("rss.elsewhere");
                let judge = Fake(
                    move |call: usize, _: &[OsString]| {
                        if call == by {
                            fs::copy(&rss, &elsewhere).unwrap();
                            fs::remove_file(&rss).unwrap();
                            if how == "new" {
                                fs::rename(&elsewhere, &rss).unwrap();
                            } else {
                                std::os::unix::fs::symlink(&elsewhere, &rss).unwrap();
                            }
                        }
                        (0, String::new(), Some(RESULTS.to_string()))
                    },
                    0,
                );
                let work = work_folder(&scratch.0);
                let err = run_case_unblocked_with(
                    &case,
                    &binary(&scratch.0, "base"),
                    &binary(&scratch.0, "cand"),
                    &work,
                    judge,
                )
                .unwrap_err();
                assert_eq!(err, want, "{how}, by the {by} run");
            }
        }
    }

    /// `soak-config.json` is read to derive the case: a FIFO there is not
    /// opened.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_the_config_is_not_read() {
        let scratch = Scratch::new("config-fifo");
        let dir = harvest(&scratch.0, FIVE_LEGS, Some(RESULTS));
        let config = dir.join("soak-config.json");
        fs::remove_file(&config).unwrap();
        mkfifo(&config);
        let err = unblocked(move || derive_case(1, &dir, &Overrides::default())).unwrap_err();
        assert_eq!(err, "soak-config.json is a FIFO, not a file");
    }

    /// The tool reads a judge's streams through the files it opened for
    /// them, so a judge that swaps its capture for a FIFO (whose open would
    /// wait for a writer) neither blocks the tool nor hides what it wrote.
    #[cfg(unix)]
    #[test]
    fn a_judge_that_swaps_its_stdout_capture_for_a_fifo_is_read_from_the_tools_file() {
        let scratch = Scratch::new("capture-fifo");
        let case = five_leg_case(&scratch.0);
        let write = format!("{FIND_OUT}printf '{{}}' > \"$out\"\n");
        let base = script(&scratch.0, "base", &write);
        let cand = script(
            &scratch.0,
            "cand",
            &format!(
                "{write}echo real-output\n\
                 d=$(dirname \"$out\"); rm -f \"$d/stdout\"; mkfifo \"$d/stdout\"\n"
            ),
        );
        let work = work_folder(&scratch.0);
        let judged = run_case_unblocked(&case, &base, &cand, &work).unwrap();
        assert_eq!(judged.cand.stdout, b"real-output\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_left_at_the_results_path_is_not_judged() {
        let scratch = Scratch::new("out-fifo");
        let case = five_leg_case(&scratch.0);
        let base = script(
            &scratch.0,
            "base",
            &format!("{FIND_OUT}printf '{{}}' > \"$out\"\n"),
        );
        let cand = script(&scratch.0, "cand", &format!("{FIND_OUT}mkfifo \"$out\"\n"));
        let work = work_folder(&scratch.0);
        let dir = work.path().join(&case.name);
        let err = run_case_unblocked(&case, &base, &cand, &work).unwrap_err();
        let out = dir.join("cand").join(RESULTS_NAME);
        assert_eq!(
            err,
            format!(
                "the cand judge left a FIFO at {}, not a results file",
                out.display()
            )
        );
    }

    /// A link at the results path is not followed: the file it names is
    /// never read as the judge's results.
    #[cfg(unix)]
    #[test]
    fn a_link_left_at_the_results_path_is_not_followed() {
        let scratch = Scratch::new("out-link");
        let case = five_leg_case(&scratch.0);
        let outside = scratch.0.join("outside.json");
        fs::write(&outside, r#"{"outside":true}"#).unwrap();
        let base = script(
            &scratch.0,
            "base",
            &format!("{FIND_OUT}printf '{{}}' > \"$out\"\n"),
        );
        let cand = script(
            &scratch.0,
            "cand",
            &format!("{FIND_OUT}ln -s '{}' \"$out\"\n", outside.display()),
        );
        let work = work_folder(&scratch.0);
        let dir = work.path().join(&case.name);
        let err = run_case_unblocked(&case, &base, &cand, &work).unwrap_err();
        let out = dir.join("cand").join(RESULTS_NAME);
        assert_eq!(
            err,
            format!(
                "the cand judge left a link at {}, not a results file",
                out.display()
            )
        );
    }

    /// A link a process left where a judge's stream file goes is not
    /// written through.
    #[cfg(unix)]
    #[test]
    fn a_link_at_a_stream_files_name_is_not_written_through() {
        let scratch = Scratch::new("stream-link");
        let victim = scratch.0.join("victim");
        fs::write(&victim, "not the tool's").unwrap();
        let streams = scratch.0.join("streams");
        fs::create_dir(&streams).unwrap();
        std::os::unix::fs::symlink(&victim, streams.join("stdout")).unwrap();
        let judge = script(&scratch.0, "judge", "echo line\n");
        let err = ProcessJudge::new()
            .run(&judge.path, &[], &scratch.0, &streams)
            .unwrap_err();
        let stdout = streams.join("stdout");
        assert!(
            err.starts_with(&format!(
                "could not be started: create {}: ",
                stdout.display()
            )),
            "{err}"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"not the tool's");
    }

    /// The same for a staged copy, whose read-only mode is also set through
    /// the file written, never by its name.
    #[cfg(unix)]
    #[test]
    fn a_link_at_a_staged_copys_name_is_not_written_through() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("staged-link");
        let victim = scratch.0.join("victim");
        fs::write(&victim, "not the tool's").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
        let to = scratch.0.join("rss.csv");
        std::os::unix::fs::symlink(&victim, &to).unwrap();
        let err = write_read_only(&to, b"staged").unwrap_err();
        assert!(
            err.starts_with(&format!("write {}: ", to.display())),
            "{err}"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"not the tool's");
        let mode = fs::metadata(&victim).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// A process a judge starts and leaves behind is killed once the judge
    /// has exited, before the tool goes on.
    #[cfg(unix)]
    #[test]
    fn a_process_a_judge_leaves_is_killed_when_it_exits() {
        let scratch = Scratch::new("left-process");
        let started = scratch.0.join("started.pid");
        let judge = script(
            &scratch.0,
            "judge",
            &format!("sleep 600 &\necho $! > '{}'\n", started.display()),
        );
        let streams = scratch.0.join("streams");
        fs::create_dir(&streams).unwrap();
        let run = ProcessJudge::new()
            .run(&judge.path, &[], &scratch.0, &streams)
            .unwrap();
        assert_eq!(run.exit, Some(0));
        let pid = fs::read_to_string(&started).unwrap().trim().to_string();
        // SIGKILL is delivered at once, but a killed process stays a zombie
        // until its new parent reaps it: wait for it to stop running.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while running(&pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "the process the judge left (pid {pid}) still runs"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `--work` swapped for a link before a case starts (by a judge of an
    /// earlier case): nothing is made through the link.
    #[cfg(unix)]
    #[test]
    fn a_work_folder_swapped_before_a_case_is_not_written_through() {
        let scratch = Scratch::new("work-swapped");
        let case = five_leg_case(&scratch.0);
        let work = work_folder(&scratch.0);
        let elsewhere = scratch.0.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::rename(work.path(), scratch.0.join("work.moved")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, work.path()).unwrap();
        let mut judge = Fake(
            |_: usize, _: &[OsString]| (0, String::new(), Some(RESULTS.to_string())),
            0,
        );
        let err = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work,
            &mut judge,
        )
        .unwrap_err();
        assert_eq!(
            err,
            format!(
                "--work {} is no longer the folder this run began with",
                work.path().display()
            )
        );
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    /// The tool creates a case's folder new: a name already taken (here by
    /// a link a judge of an earlier case could have left) is not followed.
    #[cfg(unix)]
    #[test]
    fn a_case_folder_that_already_exists_is_not_used() {
        let scratch = Scratch::new("case-taken");
        let case = five_leg_case(&scratch.0);
        let elsewhere = scratch.0.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let work = work_folder(&scratch.0);
        let dir = work.path().join(&case.name);
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        let mut judge = Fake(
            |_: usize, _: &[OsString]| (0, String::new(), Some(RESULTS.to_string())),
            0,
        );
        let err = run_case(
            &case,
            &binary(&scratch.0, "base"),
            &binary(&scratch.0, "cand"),
            &work,
            &mut judge,
        )
        .unwrap_err();
        assert!(
            err.starts_with(&format!("create {}: ", dir.display())),
            "{err}"
        );
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn exit_codes() {
        use Status::*;
        assert_eq!(exit_code(&[Equal, Equal]), 0);
        assert_eq!(exit_code(&[Equal, Differ]), 1);
        assert_eq!(exit_code(&[Differ, NotJudged]), 2);
        assert_eq!(exit_code(&[NotJudged]), 2);
    }
}
