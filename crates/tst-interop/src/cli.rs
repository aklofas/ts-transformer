//! Shared CLI argument-parsing and output helpers for `main.rs`'s subcommands.

/// Parse a `--seconds` argument, rejecting anything that isn't a finite,
/// strictly positive number.
///
/// `gen`/`send`/`recv`/`verify` all divide by (or multiply nominal
/// per-second counts against) this value — zero, negative, NaN, or
/// infinite would either produce no traffic at all or make
/// `Tally::finish`'s `(nominal * seconds * slack).floor() as u64` floor
/// collapse to `0`, letting `verify`/`recv` report PASS on a capture that
/// carried essentially nothing. Rejecting those shapes here, at parse
/// time, keeps that floor meaningful.
pub fn parse_seconds(s: &str) -> Option<f64> {
    let v: f64 = s.parse().ok()?;
    if v > 0.0 && v.is_finite() {
        Some(v)
    } else {
        None
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` in ASCII digits: a day that exists, a time of day
/// without a leap second, and no year 0 (the release collector reads the
/// time in the proleptic Gregorian calendar, which has none). The one rule
/// for every `--completed-utc`.
pub fn is_utc_second(s: &str) -> bool {
    let b = s.as_bytes();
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
    year > 0 && (1..=days).contains(&day) && n(11, 13) < 24 && n(14, 16) < 60 && n(17, 19) < 60
}

/// Serialize `value` to pretty JSON and write it to `target`, or print it
/// to stdout if `target` is `"-"`.
///
/// Shared by every subcommand's `--json OUT` flag (`send`/`recv`/`verify`)
/// so a write failure is reported identically everywhere, instead of each
/// call site inlining its own `serde_json::to_string_pretty` +
/// `fs::write` (which had drifted: `verify`'s inline copy reported a
/// write failure directly via `eprintln!` + `process::exit`, not via the
/// `Result` the other two call sites already used).
pub fn write_json<T: serde::Serialize>(target: &str, value: &T) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).expect("value always serializes");
    if target == "-" {
        println!("{json}");
    } else {
        std::fs::write(target, json).map_err(|e| format!("write {target}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_a_normal_positive_value() {
        assert_eq!(parse_seconds("3.0"), Some(3.0));
        assert_eq!(parse_seconds("0.5"), Some(0.5));
    }

    #[test]
    fn rejects_zero_negative_nan_and_infinite() {
        assert_eq!(parse_seconds("0"), None);
        assert_eq!(parse_seconds("0.0"), None);
        assert_eq!(parse_seconds("-1"), None);
        assert_eq!(parse_seconds("-3.5"), None);
        assert_eq!(parse_seconds("NaN"), None);
        assert_eq!(parse_seconds("inf"), None);
        assert_eq!(parse_seconds("-inf"), None);
    }

    #[test]
    fn rejects_unparseable_input() {
        assert_eq!(parse_seconds("not-a-number"), None);
        assert_eq!(parse_seconds(""), None);
    }

    #[test]
    fn a_utc_second_of_another_shape_is_refused() {
        assert!(is_utc_second("2026-12-20T08:15:30Z"));
        for bad in [
            "2026-12-20T08:15:30Z0",
            "2026x12-20T08:15:30Z",
            "2026-12x20T08:15:30Z",
            "2026-12-20T08x15:30Z",
            "2026-12-20T08:15x30Z",
            "2026-12-20T08:15:30X",
        ] {
            assert!(!is_utc_second(bad), "{bad}");
        }
    }

    #[test]
    fn a_utc_second_follows_the_gregorian_leap_years() {
        // Every fourth year, but a century only when it divides by 400.
        assert!(is_utc_second("2000-02-29T00:00:00Z"));
        assert!(is_utc_second("2024-02-29T00:00:00Z"));
        assert!(!is_utc_second("1900-02-29T00:00:00Z"));
        // A leap February has 29 days, not 30.
        assert!(!is_utc_second("2024-02-30T00:00:00Z"));
    }

    #[derive(serde::Serialize)]
    struct Sample {
        n: u32,
    }

    // Per-test-process-unique temp path — a fixed filename would collide
    // under parallel/retried test execution (nextest runs tests
    // concurrently, and can spawn a fresh process per retry), where two
    // runs racing on the same literal path in the shared OS temp dir can
    // overwrite or remove each other's file mid-test. `name` alone
    // already disambiguates the two file-touching tests below within one
    // process; std::process::id() disambiguates across processes.
    fn unique_temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "tst-interop-cli-test-{name}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn write_json_writes_pretty_json_to_a_file() {
        let path = unique_temp_path("write");
        let path_str = path.to_str().unwrap();
        write_json(path_str, &Sample { n: 7 }).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"n\": 7"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn write_json_dash_target_does_not_error() {
        // "-" means "print to stdout" — just assert it doesn't error;
        // stdout content isn't worth capturing here. No file touched, so
        // no unique-path concern.
        write_json("-", &Sample { n: 1 }).unwrap();
    }

    #[test]
    fn write_json_surfaces_the_write_error() {
        // A path under a nonexistent directory can never be created.
        let bad = unique_temp_path("nonexistent-dir").join("out.json");
        let err = write_json(bad.to_str().unwrap(), &Sample { n: 1 }).unwrap_err();
        assert!(err.contains("write"));
    }
}
