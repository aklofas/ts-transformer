use serde_json::Value;
use tst_interop::build_info::BUILD_COMMIT;
use tst_interop::corpus::RunDir;
use tst_interop::corpus::replay::{self, ReplayArgs, judge_rss};
use tst_interop::corpus::sweep::{self, SweepArgs};
use tst_interop::report::stress::parse_rss_csv;

use crate::{gen_profile_bytes, temp_dir_named};

/// An `rss.csv` of `udp`'s receiver sampled every 10 s for two hours,
/// growing by `kb_per_hour`, and two samples of `tcp`'s.
fn csv(kb_per_hour: f64) -> String {
    let mut s = String::from("elapsed_s,leg,process,pid,rss_kb\n");
    for k in 0..=720 {
        let t = f64::from(k) * 10.0;
        let kb = 50_000.0 + kb_per_hour * t / 3600.0;
        s.push_str(&format!("{t:.3},udp,recv,100,{}\n", kb.round() as u64));
    }
    s.push_str("0.000,tcp,recv,101,40000\n10.000,tcp,recv,101,90000\n");
    s
}

fn judged(kb_per_hour: f64) -> tst_interop::corpus::replay::RssJudgement {
    let samples: Vec<(String, f64, u64)> = parse_rss_csv(&csv(kb_per_hour))
        .unwrap()
        .into_iter()
        .map(|r| (r.leg, r.elapsed_s, r.rss_kb.unwrap()))
        .collect();
    judge_rss(&samples, &["udp".to_string(), "tcp".to_string()], 10.0)
}

#[test]
fn a_flat_rss_is_noted_within_the_soak_threshold() {
    let j = judged(0.0);
    assert!(j.judged_by_path["udp"]);
    let note = &j.note_by_path["udp"];
    assert!(note.contains("within the soak's threshold 200"), "{j:?}");
    assert!(note.ends_with("(recorded, not gated)"), "{j:?}");
}

#[test]
fn a_rising_rss_is_noted_above_the_soak_threshold_and_nothing_fails() {
    // The judgement carries no pass or fail: the replay's verdict comes
    // from the per-file judgements, the soak gates memory.
    let j = judged(1000.0);
    assert!(j.judged_by_path["udp"]);
    let note = &j.note_by_path["udp"];
    assert!(note.contains("above the soak's threshold 200"), "{j:?}");
    assert!(note.ends_with("(recorded, not gated)"), "{j:?}");
}

#[test]
fn a_path_with_too_few_samples_is_noted_as_such() {
    // tcp's two samples rise by 50 MB, but no slope rule judges two points.
    let j = judged(0.0);
    assert!(!j.judged_by_path["tcp"]);
    assert!(
        j.note_by_path["tcp"].starts_with("too few samples: "),
        "{j:?}"
    );
    assert!(!j.note_by_path["tcp"].contains("above"), "{j:?}");
}

#[test]
fn the_udp_buffer_holds_bursts_of_the_larger_of_the_access_unit_and_the_paced_chunk() {
    use tst_interop::corpus::receive::{
        UDP_RCVBUF_BURST_FACTOR as F, UDP_RCVBUF_FLOOR, udp_rcvbuf_for, udp_rcvbuf_need,
    };
    // Linux stores twice the value set; macOS stores it exactly and charges
    // each datagram's mbuf against it.
    #[cfg(target_os = "linux")]
    assert_eq!((F, UDP_RCVBUF_FLOOR), (2, 256 * 1024));
    #[cfg(not(target_os = "linux"))]
    assert_eq!((F, UDP_RCVBUF_FLOOR), (4, 1024 * 1024));
    // 184 000 bytes of access unit are 1 000 packets: 188 000 on the wire.
    assert_eq!(udp_rcvbuf_need(184_000, 0), 188_000 * F);
    // A paced chunk larger than the access unit sets the burst.
    assert_eq!(udp_rcvbuf_need(184_000, 300_000), 300_000 * F);
    assert_eq!(udp_rcvbuf_need(0, 0), 0);
    // The request never falls below the floor, whatever the platform's
    // default, and is the need above it.
    assert_eq!(udp_rcvbuf_for(0, 0), UDP_RCVBUF_FLOOR);
    assert_eq!(udp_rcvbuf_for(1_000, 50_000), UDP_RCVBUF_FLOOR);
    assert_eq!(udp_rcvbuf_for(184_000, 600_000), 600_000 * F);
}

/// A run directory swept from one synthetic capture by this build, its
/// `sweep.json` then edited by `edit`.
fn swept_run(name: &str, edit: impl FnOnce(&mut Value)) -> RunDir {
    let dir = temp_dir_named(name);
    std::fs::write(dir.join("a.ts"), gen_profile_bytes("baseline", 2.0)).unwrap();
    let run = RunDir {
        root: temp_dir_named(&format!("{name}-run")),
    };
    sweep::run(&SweepArgs {
        dir,
        run: run.clone(),
        baseline: None,
        accepts: vec![],
        annotations: None,
    })
    .unwrap();
    let p = run.root.join("sweep.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    edit(&mut v);
    std::fs::write(&p, v.to_string()).unwrap();
    run
}

/// The error of a replay of `run` against a corpus directory that is not
/// the swept one: a replay that gets past its producer check stops at the
/// directory check, before any receiver starts.
fn replay_error(run: &RunDir) -> String {
    let args = ReplayArgs {
        dir: temp_dir_named("rp-producer-other-corpus"),
        run: run.clone(),
        paths: vec!["udp".into()],
        budget_seconds: 60,
        rss_sample_seconds: 1,
    };
    let err = replay::run_with(&args, &mut |_| {}).unwrap_err();
    for name in ["replay-plan.json", "replay-rss.csv", "replay.json"] {
        assert!(!run.root.join(name).exists(), "{name} written: {err}");
    }
    err
}

#[test]
fn a_sweep_records_the_build_that_produced_it() {
    let run = swept_run("rp-producer-own", |_| {});
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(run.root.join("sweep.json")).unwrap())
            .unwrap();
    assert_eq!(v["producer_commit"], BUILD_COMMIT);
    // This build's own sweep gets past the producer check.
    let err = replay_error(&run);
    assert!(err.contains("another corpus directory"), "{err}");
}

#[test]
fn a_replay_refuses_a_sweep_from_another_build() {
    for other in ["f".repeat(40), "unknown".to_string()] {
        let run = swept_run("rp-producer-other", |v| {
            v["producer_commit"] = Value::from(other.as_str());
        });
        let err = replay_error(&run);
        assert!(
            err.contains(&format!(
                "sweep.json was written by the build of {other}, not by this build ({BUILD_COMMIT})"
            )),
            "{err}"
        );
    }
}

#[test]
fn a_sweep_without_a_producer_commit_is_refused() {
    for edit in [
        |v: &mut Value| {
            v.as_object_mut().unwrap().remove("producer_commit");
        },
        |v: &mut Value| v["producer_commit"] = Value::Null,
    ] {
        let run = swept_run("rp-producer-none", edit);
        let err = replay_error(&run);
        assert!(err.contains("sweep.json names no producer_commit"), "{err}");
    }
}
