//! Compares two judge runs: their exit status, their output streams (byte
//! for byte) and the JSON report each wrote. Objects are compared by key,
//! arrays of records by their natural key, numbers by the `u64`, `i64` or
//! `f64` they parse to, and key order apart from values, so a verdict
//! inserted mid-list is one addition, not a cascade.

use std::fmt;

use serde::de::{Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};

/// A JSON value that keeps the order of an object's keys as written
/// (`serde_json::Value` sorts them, which would hide an order change).
#[derive(Debug, Clone)]
pub enum Json {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// A JSON number as parsed: an integer stays an integer, a float keeps
/// every bit of its `f64`.
#[derive(Debug, Clone, Copy)]
pub enum Number {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Number::Unsigned(a), Number::Unsigned(b)) => a == b,
            (Number::Signed(a), Number::Signed(b)) => a == b,
            (Number::Float(a), Number::Float(b)) => a.to_bits() == b.to_bits(),
            _ => false,
        }
    }
}

impl Json {
    /// Parses one JSON document.
    ///
    /// # Errors
    /// The parser's message when `bytes` is not one JSON document.
    pub fn parse(bytes: &[u8]) -> Result<Json, String> {
        serde_json::from_slice(bytes).map_err(|e| e.to_string())
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }
}

impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        f.write_str(&text)
    }
}

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Json::Null => s.serialize_unit(),
            Json::Bool(b) => s.serialize_bool(*b),
            Json::Number(Number::Unsigned(n)) => s.serialize_u64(*n),
            Json::Number(Number::Signed(n)) => s.serialize_i64(*n),
            Json::Number(Number::Float(n)) => s.serialize_f64(*n),
            Json::String(text) => s.serialize_str(text),
            Json::Array(items) => {
                let mut seq = s.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Json::Object(entries) => {
                let mut map = s.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Json, D::Error> {
        struct JsonVisitor;
        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = Json;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_unit<E>(self) -> Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Json, E> {
                Ok(Json::Bool(v))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Json, E> {
                Ok(Json::Number(Number::Unsigned(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Json, E> {
                Ok(Json::Number(Number::Signed(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Json, E> {
                Ok(Json::Number(Number::Float(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Json, E> {
                Ok(Json::String(v.to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<Json, E> {
                Ok(Json::String(v))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Json::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, Json>()? {
                    entries.push(entry);
                }
                Ok(Json::Object(entries))
            }
        }
        d.deserialize_any(JsonVisitor)
    }
}

/// One difference between two runs. A path names a value the way a reader
/// finds it: `legs[leg=srt].loss_pct`, `verdicts[name=worker_exits]`,
/// `limitations[2]`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    /// A verdict's `pass`, `provisional` or `excused` differs.
    VerdictMoved {
        verdict: String,
        field: String,
        base: Json,
        cand: Json,
    },
    /// A verdict's `detail` text differs.
    VerdictDetail {
        verdict: String,
        base: Json,
        cand: Json,
    },
    VerdictAdded {
        verdict: String,
    },
    VerdictRemoved {
        verdict: String,
    },
    FieldChanged {
        path: String,
        base: Json,
        cand: Json,
    },
    FieldAdded {
        path: String,
        cand: Json,
    },
    FieldRemoved {
        path: String,
        base: Json,
    },
    /// A key both sides hold sits at another position. The two key lists
    /// are each side's, in its order.
    OrderChanged {
        path: String,
        base: Vec<String>,
        cand: Vec<String>,
    },
    /// An object holds a key twice, or an array of records holds a natural
    /// key twice and the two arrays differ, so they were compared by index.
    DuplicateKey {
        path: String,
        side: String,
        key: String,
    },
    Exit {
        base: Option<i32>,
        cand: Option<i32>,
    },
    Stdout {
        base: String,
        cand: String,
    },
    Stderr {
        base: String,
        cand: String,
    },
    /// One side wrote its results file and the other did not.
    Output {
        base: bool,
        cand: bool,
    },
    /// A side's results file is not a JSON report (one JSON object).
    NotAReport {
        side: String,
        error: String,
    },
}

fn shown(path: &str) -> &str {
    if path.is_empty() { "(top level)" } else { path }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Entry::VerdictMoved {
                verdict,
                field,
                base,
                cand,
            } => write!(f, "verdict moved: {verdict}: {field} {base} -> {cand}"),
            Entry::VerdictDetail {
                verdict,
                base,
                cand,
            } => write!(
                f,
                "verdict detail changed: {verdict}\nbase: {}\ncand: {}",
                clipped(&base.to_string()),
                clipped(&cand.to_string())
            ),
            Entry::VerdictAdded { verdict } => write!(f, "verdict added: {verdict}"),
            Entry::VerdictRemoved { verdict } => write!(f, "verdict removed: {verdict}"),
            Entry::FieldChanged { path, base, cand } => write!(
                f,
                "field changed: {}: {} -> {}",
                shown(path),
                clipped(&base.to_string()),
                clipped(&cand.to_string())
            ),
            Entry::FieldAdded { path, cand } => write!(
                f,
                "field added: {} = {}",
                shown(path),
                clipped(&cand.to_string())
            ),
            Entry::FieldRemoved { path, base } => write!(
                f,
                "field removed: {} (was {})",
                shown(path),
                clipped(&base.to_string())
            ),
            Entry::OrderChanged { path, base, cand } => {
                let moved: Vec<(&String, usize, usize)> = base
                    .iter()
                    .enumerate()
                    .filter_map(|(i, key)| {
                        let j = cand.iter().position(|k| k == key)?;
                        (i != j).then_some((key, i, j))
                    })
                    .collect();
                write!(
                    f,
                    "order changed: {}: {} key(s) at another position",
                    shown(path),
                    moved.len()
                )?;
                if let Some((key, i, j)) = moved.first() {
                    write!(f, ", first {key} ({i} -> {j})")?;
                }
                Ok(())
            }
            Entry::DuplicateKey { path, side, key } => write!(
                f,
                "duplicate key: {} holds {key} more than once on the {side} side",
                shown(path)
            ),
            Entry::Exit { base, cand } => {
                let code = |c: &Option<i32>| c.map_or("none".to_string(), |c| c.to_string());
                write!(f, "exit: base {}, cand {}", code(base), code(cand))
            }
            Entry::Stdout { base, cand } => first_difference(f, "stdout", base, cand),
            Entry::Stderr { base, cand } => first_difference(f, "stderr", base, cand),
            Entry::Output { base, cand } => {
                let wrote = |w: &bool| if *w { "wrote one" } else { "wrote none" };
                write!(
                    f,
                    "results file: base {}, cand {}",
                    wrote(base),
                    wrote(cand)
                )
            }
            Entry::NotAReport { side, error } => {
                write!(
                    f,
                    "results file is not a JSON report on the {side} side: {error}"
                )
            }
        }
    }
}

/// The most of one line an entry shows.
const SHOWN_CHARS: usize = 300;

/// `text` as printed: its first 300 characters and its length when it is
/// longer, so a value or a stream line cannot flood the tool's output (the
/// record keeps it whole).
pub fn clipped(text: &str) -> String {
    let chars = text.chars().count();
    if chars <= SHOWN_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(SHOWN_CHARS).collect();
    format!("{head}... ({chars} chars)")
}

/// Two streams shown at their first differing line, each line clipped: a
/// judge that floods a stream must not flood the tool's output (the record
/// keeps both in full).
fn first_difference(f: &mut fmt::Formatter<'_>, name: &str, base: &str, cand: &str) -> fmt::Result {
    // `split` keeps every byte (`lines` would drop a final line end), so two
    // different streams always differ at some piece.
    let b: Vec<&str> = base.split('\n').collect();
    let c: Vec<&str> = cand.split('\n').collect();
    let at = (0..b.len().max(c.len()))
        .find(|&i| b.get(i) != c.get(i))
        .unwrap_or(0);
    let shown = |line: Option<&&str>| match line {
        None => "(no such line)".to_string(),
        Some(line) if line.chars().count() > SHOWN_CHARS => {
            let head: String = line.chars().take(SHOWN_CHARS).collect();
            format!("{head:?}... ({} chars)", line.chars().count())
        }
        Some(line) => format!("{line:?}"),
    };
    write!(
        f,
        "{name} changed, first at line {} ({} line(s) on the base side, {} on the cand side)\n\
         base: {}\ncand: {}",
        at + 1,
        base.lines().count(),
        cand.lines().count(),
        shown(b.get(at)),
        shown(c.get(at))
    )
}

/// What one judge run left behind.
#[derive(Debug, Clone, Default)]
pub struct RunOutput {
    /// `None` when the process ended without an exit code (a signal).
    pub exit: Option<i32>,
    /// The streams as the judge wrote them: compared byte for byte.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The results file's bytes, `None` when the judge wrote none.
    pub results: Option<Vec<u8>>,
}

/// How two runs of one case compare.
#[derive(Debug, Clone)]
pub enum Outcome {
    Equal,
    Differ(Vec<Entry>),
    /// Neither side wrote a report (no results file, or one that is not a
    /// JSON object): nothing was judged, which is never "equal".
    NotJudged,
}

/// The candidate's output against the harvest's own report: a diagnostic
/// column that never decides a case.
#[derive(Debug, Clone, Serialize)]
pub struct Archived {
    pub bytes_identical: bool,
    /// From the archived report (`base`) to the candidate's (`cand`).
    pub entries: Vec<Entry>,
}

/// The fields whose change moves a verdict.
const VERDICT_FLAGS: &[&str] = &["pass", "provisional", "excused"];

/// The top-level array of verdicts, keyed by `name`.
const VERDICTS: &str = "verdicts";

/// Every difference between two JSON documents, in walk order. A path in
/// `identity` is compared for presence only.
pub fn compare_json(base: &Json, cand: &Json, identity: &[&str]) -> Vec<Entry> {
    let mut out = Vec::new();
    walk("", base, cand, identity, &mut out);
    out
}

fn walk(path: &str, base: &Json, cand: &Json, identity: &[&str], out: &mut Vec<Entry>) {
    if identity.contains(&path) {
        return;
    }
    match (base, cand) {
        (Json::Object(b), Json::Object(c)) => objects(path, b, c, None, identity, out),
        (Json::Array(b), Json::Array(c)) => arrays(path, b, c, identity, out),
        _ if scalar_eq(base, cand) => {}
        _ => out.push(Entry::FieldChanged {
            path: path.to_string(),
            base: base.clone(),
            cand: cand.clone(),
        }),
    }
}

/// Equal scalars; containers are never equal here (the walk descends into
/// them).
fn scalar_eq(base: &Json, cand: &Json) -> bool {
    match (base, cand) {
        (Json::Null, Json::Null) => true,
        (Json::Bool(a), Json::Bool(b)) => a == b,
        (Json::Number(a), Json::Number(b)) => a == b,
        (Json::String(a), Json::String(b)) => a == b,
        _ => false,
    }
}

fn child(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn first_duplicate(keys: &[String]) -> Option<&String> {
    keys.iter()
        .enumerate()
        .find(|(i, k)| keys[..*i].contains(k))
        .map(|(_, k)| k)
}

/// The common keys of two key lists sit at the same positions.
fn same_positions(base: &[String], cand: &[String]) -> bool {
    base.iter()
        .enumerate()
        .all(|(i, key)| cand.iter().position(|k| k == key).is_none_or(|j| i == j))
}

fn lookup<'a>(entries: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Compares two objects by key. In a verdict (`verdict` names it) a change
/// of a [`VERDICT_FLAGS`] field is a move and one of `detail` is listed as
/// such.
fn objects(
    path: &str,
    base: &[(String, Json)],
    cand: &[(String, Json)],
    verdict: Option<&str>,
    identity: &[&str],
    out: &mut Vec<Entry>,
) {
    let base_keys: Vec<String> = base.iter().map(|(k, _)| k.clone()).collect();
    let cand_keys: Vec<String> = cand.iter().map(|(k, _)| k.clone()).collect();
    for (side, keys) in [("base", &base_keys), ("cand", &cand_keys)] {
        if let Some(key) = first_duplicate(keys) {
            out.push(Entry::DuplicateKey {
                path: path.to_string(),
                side: side.to_string(),
                key: key.clone(),
            });
        }
    }
    for (key, b) in base {
        let at = child(path, key);
        match lookup(cand, key) {
            None => out.push(Entry::FieldRemoved {
                path: at,
                base: b.clone(),
            }),
            Some(c) => match verdict {
                Some(name)
                    if VERDICT_FLAGS.contains(&key.as_str())
                        && !scalar_eq(b, c)
                        && !identity.contains(&at.as_str()) =>
                {
                    out.push(Entry::VerdictMoved {
                        verdict: name.to_string(),
                        field: key.clone(),
                        base: b.clone(),
                        cand: c.clone(),
                    })
                }
                Some(name)
                    if key == "detail" && !scalar_eq(b, c) && !identity.contains(&at.as_str()) =>
                {
                    out.push(Entry::VerdictDetail {
                        verdict: name.to_string(),
                        base: b.clone(),
                        cand: c.clone(),
                    })
                }
                _ => walk(&at, b, c, identity, out),
            },
        }
    }
    for (key, c) in cand {
        if lookup(base, key).is_none() {
            out.push(Entry::FieldAdded {
                path: child(path, key),
                cand: c.clone(),
            });
        }
    }
    if !same_positions(&base_keys, &cand_keys) {
        out.push(Entry::OrderChanged {
            path: path.to_string(),
            base: base_keys,
            cand: cand_keys,
        });
    }
}

/// The natural key of a record: its `name`, else its `leg` (with its
/// `process` when it has one); `None` when it has neither as a string.
fn record_key(item: &Json, by_name: bool) -> Option<String> {
    if by_name {
        return item.get("name")?.as_str().map(|n| format!("name={n}"));
    }
    let leg = item.get("leg")?.as_str()?;
    Some(match item.get("process").and_then(Json::as_str) {
        Some(process) => format!("leg={leg},process={process}"),
        None => format!("leg={leg}"),
    })
}

/// Every item's key, when every item on both sides has one.
fn keys_of(base: &[Json], cand: &[Json]) -> Option<(Vec<String>, Vec<String>)> {
    [true, false].into_iter().find_map(|by_name| {
        let keys = |items: &[Json]| -> Option<Vec<String>> {
            items.iter().map(|i| record_key(i, by_name)).collect()
        };
        Some((keys(base)?, keys(cand)?))
    })
}

fn arrays(path: &str, base: &[Json], cand: &[Json], identity: &[&str], out: &mut Vec<Entry>) {
    let Some((base_keys, cand_keys)) = keys_of(base, cand) else {
        by_index(path, base, cand, identity, out);
        return;
    };
    let duplicate = [("base", &base_keys), ("cand", &cand_keys)]
        .into_iter()
        .find_map(|(side, keys)| first_duplicate(keys).map(|k| (side, k.clone())));
    if let Some((side, key)) = duplicate {
        // A repeated key cannot pair records; by index, identical arrays
        // stay equal and a difference says why it was compared that way.
        let mut found = Vec::new();
        by_index(path, base, cand, identity, &mut found);
        if !found.is_empty() {
            out.push(Entry::DuplicateKey {
                path: path.to_string(),
                side: side.to_string(),
                key,
            });
            out.append(&mut found);
        }
        return;
    }
    let verdicts = path == VERDICTS;
    let verdict_name = |key: &str| key.strip_prefix("name=").unwrap_or(key).to_string();
    for (b, key) in base.iter().zip(&base_keys) {
        let at = format!("{path}[{key}]");
        match cand_keys.iter().position(|k| k == key) {
            None if verdicts => out.push(Entry::VerdictRemoved {
                verdict: verdict_name(key),
            }),
            None => out.push(Entry::FieldRemoved {
                path: at,
                base: b.clone(),
            }),
            Some(j) => match (b, &cand[j]) {
                (Json::Object(bo), Json::Object(co))
                    if verdicts && !identity.contains(&at.as_str()) =>
                {
                    let name = verdict_name(key);
                    objects(&at, bo, co, Some(&name), identity, out);
                }
                (_, c) => walk(&at, b, c, identity, out),
            },
        }
    }
    for (c, key) in cand.iter().zip(&cand_keys) {
        if !base_keys.contains(key) {
            if verdicts {
                out.push(Entry::VerdictAdded {
                    verdict: verdict_name(key),
                });
            } else {
                out.push(Entry::FieldAdded {
                    path: format!("{path}[{key}]"),
                    cand: c.clone(),
                });
            }
        }
    }
    if !same_positions(&base_keys, &cand_keys) {
        out.push(Entry::OrderChanged {
            path: path.to_string(),
            base: base_keys.iter().map(|k| verdict_name(k)).collect(),
            cand: cand_keys.iter().map(|k| verdict_name(k)).collect(),
        });
    }
}

fn by_index(path: &str, base: &[Json], cand: &[Json], identity: &[&str], out: &mut Vec<Entry>) {
    for i in 0..base.len().max(cand.len()) {
        let at = format!("{path}[{i}]");
        match (base.get(i), cand.get(i)) {
            (Some(b), Some(c)) => walk(&at, b, c, identity, out),
            (Some(b), None) => out.push(Entry::FieldRemoved {
                path: at,
                base: b.clone(),
            }),
            (None, Some(c)) => out.push(Entry::FieldAdded {
                path: at,
                cand: c.clone(),
            }),
            (None, None) => {}
        }
    }
}

/// A results file as a report: one JSON object.
fn report(bytes: &[u8]) -> Result<Json, String> {
    match Json::parse(bytes)? {
        Json::Object(entries) => Ok(Json::Object(entries)),
        other => {
            let kind = match other {
                Json::Null => "null",
                Json::Bool(_) => "a boolean",
                Json::Number(_) => "a number",
                Json::String(_) => "a string",
                Json::Array(_) => "an array",
                Json::Object(_) => unreachable!(),
            };
            Err(format!("{kind}, not a JSON object"))
        }
    }
}

/// Parses both results files as reports and compares them; a side that is
/// not a report is an entry of its own.
fn compare_documents(
    (base_side, base): (&str, &[u8]),
    (cand_side, cand): (&str, &[u8]),
    identity: &[&str],
) -> Vec<Entry> {
    match (report(base), report(cand)) {
        (Ok(b), Ok(c)) => compare_json(&b, &c, identity),
        (b, c) => [(base_side, b), (cand_side, c)]
            .into_iter()
            .filter_map(|(side, parsed)| {
                parsed.err().map(|error| Entry::NotAReport {
                    side: side.to_string(),
                    error,
                })
            })
            .collect(),
    }
}

/// Compares the candidate's results with the harvest's own report.
pub fn compare_archived(archived: &[u8], cand: &[u8], identity: &[&str]) -> Archived {
    Archived {
        bytes_identical: archived == cand,
        entries: compare_documents(("archived", archived), ("cand", cand), identity),
    }
}

/// Begins a stream shown escaped because it is not UTF-8.
const NOT_UTF8: &str = "(not UTF-8) ";

/// Begins UTF-8 text shown escaped because it itself begins with one of
/// the two markers.
const ESCAPED: &str = "(escaped) ";

/// A stream as text: as written when it is UTF-8, else every byte that is
/// not printable ASCII escaped after `(not UTF-8) `. Text that itself
/// begins with either marker is escaped too, after `(escaped) `, so two
/// different streams never read alike.
pub fn stream_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.starts_with(NOT_UTF8) && !text.starts_with(ESCAPED) => text.to_string(),
        Ok(_) => format!("{ESCAPED}{}", bytes.escape_ascii()),
        Err(_) => format!("{NOT_UTF8}{}", bytes.escape_ascii()),
    }
}

/// Compares the candidate's run with the base's: exit status, stdout,
/// stderr and the results file (by value when both wrote a report).
pub fn compare_runs(base: &RunOutput, cand: &RunOutput, identity: &[&str]) -> Outcome {
    let wrote_a_report =
        |run: &RunOutput| run.results.as_deref().is_some_and(|r| report(r).is_ok());
    if !wrote_a_report(base) && !wrote_a_report(cand) {
        return Outcome::NotJudged;
    }
    let mut out = Vec::new();
    if base.exit != cand.exit {
        out.push(Entry::Exit {
            base: base.exit,
            cand: cand.exit,
        });
    }
    if base.stdout != cand.stdout {
        out.push(Entry::Stdout {
            base: stream_text(&base.stdout),
            cand: stream_text(&cand.stdout),
        });
    }
    if base.stderr != cand.stderr {
        out.push(Entry::Stderr {
            base: stream_text(&base.stderr),
            cand: stream_text(&cand.stderr),
        });
    }
    match (&base.results, &cand.results) {
        (Some(b), Some(c)) => out.extend(compare_documents(("base", b), ("cand", c), identity)),
        (b, c) => out.push(Entry::Output {
            base: b.is_some(),
            cand: c.is_some(),
        }),
    }
    if out.is_empty() {
        Outcome::Equal
    } else {
        Outcome::Differ(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Json {
        Json::parse(text.as_bytes()).unwrap()
    }

    fn verdicts(rows: &[(&str, bool, &str)]) -> Json {
        let rows: Vec<String> = rows
            .iter()
            .map(|(name, pass, detail)| {
                format!(
                    r#"{{"name":"{name}","pass":{pass},"provisional":false,"detail":"{detail}","excused":false}}"#
                )
            })
            .collect();
        parse(&format!(
            r#"{{"verdicts":[{}],"overall_pass":true}}"#,
            rows.join(",")
        ))
    }

    fn kinds(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| match e {
                Entry::VerdictMoved { verdict, field, .. } => format!("moved {verdict}.{field}"),
                Entry::VerdictDetail { verdict, .. } => format!("detail {verdict}"),
                Entry::VerdictAdded { verdict } => format!("added {verdict}"),
                Entry::VerdictRemoved { verdict } => format!("removed {verdict}"),
                Entry::FieldChanged { path, .. } => format!("changed {path}"),
                Entry::FieldAdded { path, .. } => format!("field added {path}"),
                Entry::FieldRemoved { path, .. } => format!("field removed {path}"),
                Entry::OrderChanged { path, .. } => format!("order {path}"),
                Entry::DuplicateKey { path, key, .. } => format!("duplicate {path} {key}"),
                Entry::Exit { .. } => "exit".to_string(),
                Entry::Stdout { .. } => "stdout".to_string(),
                Entry::Stderr { .. } => "stderr".to_string(),
                Entry::Output { .. } => "output".to_string(),
                Entry::NotAReport { side, .. } => format!("not a report {side}"),
            })
            .collect()
    }

    fn run(exit: i32, stderr: &str, results: Option<&str>) -> RunOutput {
        RunOutput {
            exit: Some(exit),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            results: results.map(|r| r.as_bytes().to_vec()),
        }
    }

    #[test]
    fn a_flipped_verdict_is_a_move() {
        let base = verdicts(&[("a", true, "x"), ("b", true, "y")]);
        let cand = verdicts(&[("a", true, "x"), ("b", false, "y")]);
        let entries = compare_json(&base, &cand, &[]);
        assert_eq!(kinds(&entries), ["moved b.pass"]);
        let Entry::VerdictMoved { base, cand, .. } = &entries[0] else {
            unreachable!()
        };
        assert_eq!(
            (base.to_string(), cand.to_string()),
            ("true".into(), "false".into())
        );
    }

    #[test]
    fn a_detail_change_is_listed() {
        let base = verdicts(&[("a", true, "seen 3"), ("b", true, "y")]);
        let cand = verdicts(&[("a", true, "seen 4"), ("b", true, "y")]);
        assert_eq!(kinds(&compare_json(&base, &cand, &[])), ["detail a"]);
    }

    #[test]
    fn an_added_verdict_is_listed() {
        let base = verdicts(&[("a", true, "x"), ("b", true, "y")]);
        let cand = verdicts(&[("a", true, "x"), ("b", true, "y"), ("c", false, "z")]);
        assert_eq!(kinds(&compare_json(&base, &cand, &[])), ["added c"]);
        assert_eq!(kinds(&compare_json(&cand, &base, &[])), ["removed c"]);
    }

    #[test]
    fn an_inserted_verdict_is_one_addition() {
        let base = verdicts(&[("a", true, "x"), ("b", true, "y"), ("c", true, "z")]);
        let cand = verdicts(&[
            ("a", true, "x"),
            ("new", true, "n"),
            ("b", true, "y"),
            ("c", true, "z"),
        ]);
        assert_eq!(
            kinds(&compare_json(&base, &cand, &[])),
            ["added new", "order verdicts"]
        );
    }

    #[test]
    fn a_swap_is_an_order_change() {
        let base = verdicts(&[("a", true, "x"), ("b", true, "y"), ("c", true, "z")]);
        let cand = verdicts(&[("a", true, "x"), ("c", true, "z"), ("b", true, "y")]);
        let entries = compare_json(&base, &cand, &[]);
        assert_eq!(kinds(&entries), ["order verdicts"]);
        let Entry::OrderChanged { base, cand, .. } = &entries[0] else {
            unreachable!()
        };
        assert_eq!(*base, ["a", "b", "c"]);
        assert_eq!(*cand, ["a", "c", "b"]);
    }

    #[test]
    fn records_are_keyed_by_leg_and_process() {
        let base = parse(
            r#"{"rss_slopes":[{"leg":"srt","process":"recv","s":1.5},{"leg":"srt","process":"send","s":2.0}],
                "legs":[{"leg":"srt","loss_pct":0.5}],"limitations":["one","two"]}"#,
        );
        let cand = parse(
            r#"{"rss_slopes":[{"leg":"srt","process":"recv","s":1.5},{"leg":"srt","process":"send","s":2.5}],
                "legs":[{"leg":"srt","loss_pct":0.25}],"limitations":["one","three"]}"#,
        );
        assert_eq!(
            kinds(&compare_json(&base, &cand, &[])),
            [
                "changed rss_slopes[leg=srt,process=send].s",
                "changed legs[leg=srt].loss_pct",
                "changed limitations[1]"
            ]
        );
    }

    #[test]
    fn object_key_order_is_compared_apart() {
        let base = parse(r#"{"a":1,"b":2,"c":3}"#);
        let cand = parse(r#"{"a":1,"c":3,"b":2}"#);
        assert_eq!(kinds(&compare_json(&base, &cand, &[])), ["order "]);
        let cand = parse(r#"{"a":1,"b":2}"#);
        assert_eq!(kinds(&compare_json(&base, &cand, &[])), ["field removed c"]);
    }

    #[test]
    fn a_repeated_record_key_is_compared_by_index() {
        // A process that exited leaves one row per empty sample, so the
        // natural key repeats; identical arrays are still equal.
        let base = parse(
            r#"{"x":[{"leg":"srt","process":"recv","t":1},{"leg":"srt","process":"recv","t":2}]}"#,
        );
        assert!(compare_json(&base, &base, &[]).is_empty());
        let cand = parse(
            r#"{"x":[{"leg":"srt","process":"recv","t":1},{"leg":"srt","process":"recv","t":3}]}"#,
        );
        assert_eq!(
            kinds(&compare_json(&base, &cand, &[])),
            ["duplicate x leg=srt,process=recv", "changed x[1].t"]
        );
    }

    #[test]
    fn adjacent_doubles_differ() {
        let a = 0.1_f64;
        let b = f64::from_bits(a.to_bits() + 1);
        let base = parse(&format!(r#"{{"v":{a:?}}}"#));
        let cand = parse(&format!(r#"{{"v":{b:?}}}"#));
        assert_eq!(kinds(&compare_json(&base, &cand, &[])), ["changed v"]);
        // The same value written two ways is equal: values, not bytes.
        let base = parse(r#"{"v":1.5}"#);
        let cand = parse(r#"{"v":1.50}"#);
        assert!(compare_json(&base, &cand, &[]).is_empty());
    }

    #[test]
    fn an_integer_and_a_float_differ() {
        let base = parse(r#"{"v":1}"#);
        let cand = parse(r#"{"v":1.0}"#);
        assert_eq!(kinds(&compare_json(&base, &cand, &[])), ["changed v"]);
    }

    #[test]
    fn another_exit_code_differs() {
        let doc = r#"{"overall_pass":true}"#;
        let base = run(0, "s", Some(doc));
        let cand = run(1, "s", Some(doc));
        let Outcome::Differ(entries) = compare_runs(&base, &cand, &[]) else {
            panic!("expected a difference");
        };
        assert_eq!(kinds(&entries), ["exit"]);
        let cand = run(0, "t", Some(doc));
        let Outcome::Differ(entries) = compare_runs(&base, &cand, &[]) else {
            panic!("expected a difference");
        };
        assert_eq!(kinds(&entries), ["stderr"]);
        assert!(matches!(compare_runs(&base, &base, &[]), Outcome::Equal));
    }

    #[test]
    fn streams_differing_only_in_bytes_that_are_not_utf8_differ() {
        let doc = Some(r#"{"overall_pass":true}"#);
        let mut base = run(0, "", doc);
        let mut cand = run(0, "", doc);
        base.stderr = vec![0xFF];
        cand.stderr = vec![0xFE];
        let Outcome::Differ(entries) = compare_runs(&base, &cand, &[]) else {
            panic!("expected a difference");
        };
        assert_eq!(kinds(&entries), ["stderr"]);
        let text = entries[0].to_string();
        assert!(text.contains("xff") && text.contains("xfe"), "{text}");
    }

    /// Text that begins with the second marker is escaped too: shown as
    /// written, it would read as the escaped form of text that begins with
    /// the first.
    #[test]
    fn text_that_begins_with_either_marker_is_escaped() {
        let first = stream_text(b"(not UTF-8) a");
        let second = stream_text(b"(escaped) (not UTF-8) a");
        assert_eq!(first, "(escaped) (not UTF-8) a");
        assert_eq!(second, "(escaped) (escaped) (not UTF-8) a");
    }

    /// The byte 0xFF against the text its escaped form spells: the two
    /// streams differ, and so do the values shown and recorded for them.
    #[test]
    fn text_that_spells_the_escaped_form_of_other_bytes_reads_apart() {
        let escaped = stream_text(&[0xFF]);
        assert_eq!(escaped, "(not UTF-8) \\xff");
        let doc = Some(r#"{"overall_pass":true}"#);
        let mut base = run(0, "", doc);
        let mut cand = run(0, "", doc);
        base.stderr = vec![0xFF];
        cand.stderr = escaped.into_bytes();
        let Outcome::Differ(entries) = compare_runs(&base, &cand, &[]) else {
            panic!("expected a difference");
        };
        let [Entry::Stderr { base, cand }] = &entries[..] else {
            panic!("{entries:?}");
        };
        assert_ne!(base, cand);
        assert_eq!(cand, "(escaped) (not UTF-8) \\\\xff");
        let shown = entries[0].to_string();
        let lines: Vec<&str> = shown.lines().collect();
        assert_ne!(
            lines[1].strip_prefix("base: "),
            lines[2].strip_prefix("cand: "),
            "{shown}"
        );
    }

    #[test]
    fn a_long_stream_is_shown_at_its_first_difference() {
        let base: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let cand = base.replace("line 500\n", "line five hundred\n");
        let entry = Entry::Stderr {
            base: base.clone(),
            cand,
        };
        let text = entry.to_string();
        assert_eq!(
            text,
            "stderr changed, first at line 501 (1000 line(s) on the base side, 1000 on the cand side)\n\
             base: \"line 500\"\ncand: \"line five hundred\""
        );
        // A trailing line end alone is a difference too.
        let entry = Entry::Stdout {
            base: "x\n".to_string(),
            cand: "x".to_string(),
        };
        assert!(entry.to_string().contains("first at line 2"), "{entry}");
        // One huge line is clipped.
        let entry = Entry::Stdout {
            base: "a".repeat(100_000),
            cand: String::new(),
        };
        assert!(entry.to_string().len() < 1000, "{entry}");
    }

    #[test]
    fn a_long_value_is_shown_clipped() {
        let long = parse(&format!("[{}1]", "1,".repeat(1000)));
        let entry = Entry::FieldRemoved {
            path: "verdicts".to_string(),
            base: long,
        };
        let text = entry.to_string();
        assert!(
            text.starts_with("field removed: verdicts (was [1,1,"),
            "{text}"
        );
        assert!(text.ends_with("... (2003 chars))"), "{text}");
        assert!(text.len() < 400, "{text}");
    }

    #[test]
    fn one_side_without_output_differs() {
        let base = run(2, "report soak: read x: gone", None);
        let cand = run(
            2,
            "report soak: read x: gone",
            Some(r#"{"overall_pass":true}"#),
        );
        let Outcome::Differ(entries) = compare_runs(&base, &cand, &[]) else {
            panic!("expected a difference");
        };
        assert_eq!(kinds(&entries), ["output"]);
        let Outcome::Differ(entries) = compare_runs(&cand, &base, &[]) else {
            panic!("expected a difference");
        };
        assert_eq!(kinds(&entries), ["output"]);
    }

    #[test]
    fn both_refused_is_not_judged() {
        let base = run(2, "report soak: one", None);
        let cand = run(2, "report soak: one", None);
        assert!(matches!(
            compare_runs(&base, &cand, &[]),
            Outcome::NotJudged
        ));
    }

    #[test]
    fn output_that_is_a_report_on_neither_side_is_not_judged() {
        for (base, cand) in [
            ("", ""),
            ("not json", "not json"),
            ("[1]", "[1]"),
            ("null", "null"),
            ("one", "two"),
        ] {
            let outcome = compare_runs(&run(1, "s", Some(base)), &run(1, "s", Some(cand)), &[]);
            assert!(
                matches!(outcome, Outcome::NotJudged),
                "{base:?} against {cand:?}: {outcome:?}"
            );
        }
        // No results file on one side and no report on the other.
        let outcome = compare_runs(&run(2, "s", None), &run(1, "s", Some("x")), &[]);
        assert!(matches!(outcome, Outcome::NotJudged), "{outcome:?}");
        // A report on one side only differs.
        let base = run(1, "s", Some("[1]"));
        let cand = run(1, "s", Some(r#"{"overall_pass":false}"#));
        assert!(matches!(
            compare_runs(&base, &cand, &[]),
            Outcome::Differ(_)
        ));
    }

    #[test]
    fn an_unparsable_output_differs() {
        let base = run(1, "", Some(r#"{"overall_pass":false}"#));
        let cand = run(1, "", Some("{\"overall_pass\":"));
        let Outcome::Differ(entries) = compare_runs(&base, &cand, &[]) else {
            panic!("expected a difference");
        };
        assert_eq!(kinds(&entries), ["not a report cand"]);
    }

    #[test]
    fn an_identity_field_is_compared_for_presence_only() {
        let base = parse(r#"{"judge":{"commit":"aaa"},"v":1}"#);
        let cand = parse(r#"{"judge":{"commit":"bbb"},"v":1}"#);
        assert!(compare_json(&base, &cand, &["judge.commit"]).is_empty());
        assert_eq!(
            kinds(&compare_json(&base, &cand, &[])),
            ["changed judge.commit"]
        );
        let cand = parse(r#"{"judge":{},"v":1}"#);
        assert_eq!(
            kinds(&compare_json(&base, &cand, &["judge.commit"])),
            ["field removed judge.commit"]
        );
    }
}
