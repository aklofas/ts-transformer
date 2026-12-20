"""Unit tests for scripts/gen/qualification.py.

Run:  python3 -m unittest scripts/gen/test_qualification.py
"""
import argparse
import contextlib
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

if sys.version_info < (3, 11):
    raise unittest.SkipTest("qualification needs Python >= 3.11 (tomllib)")

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import qualification as q  # noqa: E402

SHA = "1a2b3c4d" + "0" * 32
SUBS = {
    "crates/srt-sys/vendor/srt": {"sha": "a" * 40, "describe": "v1.5.7"},
    "crates/rist-sys/vendor/librist": {"sha": "b" * 40, "describe": "v0.2.20"},
    "crates/mbedtls-src/vendor/mbedtls": {"sha": "c" * 40, "describe": "mbedtls-3.6.7"},
}
CONTEXT = {
    "label": "main at 1a2b3c4d",
    "source": {"sha": SHA, "ref": "refs/heads/main", "dirty": False, "submodules": SUBS,
               "workflow_sha": SHA},
    "toolchain": {"rust": "rustc 1.85.1", "nightly_public_api": "nightly-2026-07-03",
                  "cbindgen": "0.29.2", "tools": {"abidiff": "2.4.0"}},
    "host": {"runner": "ubuntu-24.04", "arch": "x86_64", "kernel": "6.8.0"},
}
LEGS = {n: {"conclusion": "success", "run_url": "https://example.test/run/" + str(i)}
        for i, n in enumerate(["interop", "jvm-jar", "python-wheels", "c-abi", "bench-ir", "fuzz", "semver-checks"])}
LEGS["sanitizers"] = {"conclusion": "success", "run_url": "https://example.test/run/san"}
CI = {"conclusion": "success", "run_url": "https://example.test/run/ci", "event": "push",
      "run_id": 41, "run_attempt": 1, "head_sha": SHA}
RESULTS = {"summary": {"total": 159, "pass": 94, "fail": 0, "expected_unsupported": 65,
                       "skipped_tool_missing": 0, "stale_expectations": []},
           "inventory": {"shape": "full", "declared_cells": 159, "expected_full_cells": 159,
                         "allowed_skips": []},
           "meta": {"au_sizes": "realistic"}}
INVENTORY = {"tools": {"ffmpeg": "7.1", "tsp": "3.40", "gst-launch-1.0": "1.24", "vlc": "3.0", "mpv": "0.37"}}
# The release budget, so that a release fixture passes the fuzz rule; the tests of
# the rule (ReleaseFuzzTests) set their own seconds.
FUZZ = {"targets_run": 37, "seconds_per_target": q.RELEASE_FUZZ_SECONDS, "crashes": 0}
ABI = {"major": 0, "minor": 25, "symbols": 505, "previous_tag": "v0.8.0",
       "previous_source": "built: no package for v0.8.0", "abidiff_exit": 0, "verdict": "compatible"}
BENCH_IR = {"old": {"ref": "v0.8.0", "sha": "a" * 40}, "new": {"ref": "HEAD", "sha": SHA},
            "threshold_percent": 3.0, "tool": "valgrind-3.22.0", "verdict": "pass",
            "workloads": [
                {"name": "st0601_decode", "iterations": 100, "old_instructions": 6130.0,
                 "new_instructions": 7691.0, "delta_percent": 25.47, "status": "accepted", "reason": "second walk"},
                {"name": "muxer_new", "iterations": 100, "old_instructions": 15587.0,
                 "new_instructions": 15600.0, "delta_percent": 0.08, "status": "ok"}]}
SEMVER = [{"crate": "tst-core", "exit": 0, "failed_checks": 0, "items": 0, "report": "r", "analysed": True}]
# The fixture tree: workspace 0.9.0, compared with the tag v0.8.0, so the version
# sweep has happened and the semver report gates. The fixture roots are mostly
# not git repositories, so `collect` below supplies the version git would give.
VERSION = "0.9.0"
SEMVER_BASELINE = {"previous_tag": "v0.8.0"}
# The crates with a public-api baseline in the fixture tree: the one SEMVER reports on.
ROSTER = ["tst-core"]
CARGO_TOML = '[workspace.package]\nversion = "%s"\n' % VERSION
SAN_JOBS = ["asan", "asan-native", "tsan", "tsan-native"]

FUZZ_TOML = "schema_version = 0\n" + "".join(
    '\n[[target]]\ncrate = "tst-core"\nname = "t%d"\n' % i for i in range(37))
ARCHIVES = """\
schema_version = 0

[corpus]
expected_files = 260
expected_manifest_sha256 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
expected_baseline_manifest_sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
expected_baseline_digests_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[soak]
required_duration_s = 172800

[[archive]]
id = "soak-x"
kind = "soak"
tree = "%s"
overall_pass = false
note = "The SRT leg passed; the RIST leg failed attribution."
date = "2026-10-04"
expected_duration_s = 259200
""" % ("d" * 40)


def slurp(path):
    with open(path) as f:
        return f.read()


def spit(path, text):
    with open(path, "w") as f:
        f.write(text)


def put(path, obj):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        if isinstance(obj, str):
            f.write(obj)
        else:
            json.dump(obj, f)


# A pin set at the freeze; PIN_EMPTY is the file between releases.
PIN_SET = 'rev = "%s"\n' % ("ab" * 20)
PIN_EMPTY = 'rev = ""\n'


def build(tmp, mutate=None, archives=ARCHIVES, pin=PIN_SET, appendices=None):
    """A complete artefact directory + repo root; `mutate(files)` edits the dict first;
    `pin` is tests/coverage/advisory-db-pin.toml (None: no file); `appendices` as for
    put_archives."""
    files = {
        "context.json": dict(CONTEXT),
        "legs.json": json.loads(json.dumps(LEGS)),
        "ci.json": dict(CI),
        "interop-evidence/results.json": json.loads(json.dumps(RESULTS)),
        "interop-evidence/inventory.json": dict(INVENTORY),
        "fuzz.json": dict(FUZZ),
        "abi.json": dict(ABI),
        "bench-ir.json": json.loads(json.dumps(BENCH_IR)),
        "semver-checks.json": json.loads(json.dumps(SEMVER)),
        "semver-baseline.json": dict(SEMVER_BASELINE),
    }
    for j in SAN_JOBS:
        files["sanitizer-%s/sanitizer-%s.json" % (j, j)] = {"job": j, "conclusion": "success"}
    if mutate:
        mutate(files)
    art = os.path.join(tmp, "art")
    for rel, obj in files.items():
        if obj is not None:
            put(os.path.join(art, rel), obj)
    root = os.path.join(tmp, "root")
    put(os.path.join(root, "tests/coverage/fuzz-targets.toml"), FUZZ_TOML)
    put_archives(root, archives, appendices)
    if pin is not None:
        put(os.path.join(root, "tests/coverage/advisory-db-pin.toml"), pin)
    return art, root


def put_archives(root, archives, appendices=None):
    """The archive table under `root`, with each corpus row's acceptance appendix that
    APPENDICES knows by its SHA-256; `appendices` maps a row id to the text to commit
    instead (None: no file)."""
    put(os.path.join(root, "tests/coverage/evidence-archives.toml"), archives)
    try:
        rows = q.tomllib.loads(archives).get("archive", [])
    except q.tomllib.TOMLDecodeError:
        rows = []
    texts = {r["id"]: APPENDICES.get(r.get("acceptances_sha256")) for r in rows if isinstance(r.get("id"), str)}
    texts.update(appendices or {})
    for i, text in texts.items():
        if text is not None:
            put(os.path.join(root, "tests/coverage/corpus-acceptances", i + ".txt"), text)


@contextlib.contextmanager
def at_version(version=VERSION, roster=ROSTER, previous=None):
    """What `collect` reads from git, for a fixture root that is not a git repository: the
    workspace version and the crates with a public-api baseline at the qualified commit, and
    the record committed at the previous release tag (`previous`; by default one whose corpus
    entry carries no decoded-results fingerprint, as 0.10.0's)."""
    with mock.patch.object(q, "workspace_version", return_value=version), \
            mock.patch.object(q, "public_api_crates", return_value=roster), \
            mock.patch.object(q, "previous_release_record",
                              return_value=PREVIOUS_RECORD if previous is None else previous):
        yield


def collect(mutate=None, release=False, archives=ARCHIVES, version=VERSION, arm=True, roster=ROSTER,
            pin=PIN_SET, appendices=None, previous=None):
    """One collected record. A release needs a soak on both architectures, so a release
    fixture that names no aarch64 row gets a passing one on the qualified commit (ARM_OK)
    and a test about the x86_64 soak or the corpus stays about that; `arm=False` leaves
    the fixture without one."""
    if release and arm and 'arch = "aarch64"' not in archives:
        archives += ARM_OK
    tmp = tempfile.mkdtemp()
    art, root = build(tmp, mutate, archives, pin, appendices)
    with at_version(version, roster, previous):
        return q.collect(art, root, release=release)


def leg(rec, name):
    return next(l for l in rec["legs"] if l["name"] == name)


class VerdictTests(unittest.TestCase):
    def test_complete_fixture_is_go(self):
        rec = collect()
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["verdict_reasons"], [])
        self.assertEqual(rec["schema_version"], 0)
        self.assertEqual(rec["interop"]["shape"], "full-159")
        self.assertEqual(rec["fuzz"]["targets_declared"], 37)
        self.assertEqual(rec["natives"], {"libsrt": "1.5.7", "librist": "0.2.20", "mbedtls": "3.6.7"})
        self.assertEqual(len(rec["archives"]), 1)
        self.assertEqual(rec["peers"]["ffmpeg"], "7.1")

    def test_skipped_required_leg_is_no_go_and_named(self):
        def m(f):
            f["legs.json"]["jvm-jar"]["conclusion"] = "skipped"
        rec = collect(m)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("jvm-jar" in r and "skipped" in r for r in rec["verdict_reasons"]))

    def test_cancelled_required_leg_is_no_go(self):
        def m(f):
            f["sanitizer-tsan/sanitizer-tsan.json"]["conclusion"] = "cancelled"
        rec = collect(m)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("sanitizers/tsan" in r and "cancelled" in r for r in rec["verdict_reasons"]))

    def test_cancelled_sanitizers_workflow_is_no_go(self):
        def m(f):
            f["legs.json"]["sanitizers"]["conclusion"] = "cancelled"
        rec = collect(m)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(leg(rec, "sanitizers")["conclusion"], "cancelled")

    def test_missing_interop_artefact_is_missing_and_no_go(self):
        def m(f):
            f["interop-evidence/results.json"] = None
        rec = collect(m)
        self.assertEqual(leg(rec, "interop")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any(r.startswith("interop") for r in rec["verdict_reasons"]))

    def test_missing_sanitizer_artefact_is_missing_and_no_go(self):
        def m(f):
            f["sanitizer-asan-native/sanitizer-asan-native.json"] = None
        rec = collect(m)
        self.assertEqual(leg(rec, "sanitizers/asan-native")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("sanitizers/asan-native" in r for r in rec["verdict_reasons"]))

    def test_census_short_of_declared_is_no_go(self):
        def m(f):
            f["interop-evidence/results.json"]["summary"]["total"] = 158
        rec = collect(m)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("158" in r and "159" in r for r in rec["verdict_reasons"]))

    def test_subset_shape_stale_skips_failures_are_no_go(self):
        cases = [
            lambda f: f["interop-evidence/results.json"]["inventory"].update(shape="subset"),
            lambda f: f["interop-evidence/results.json"]["summary"].update(fail=1),
            lambda f: f["interop-evidence/results.json"]["summary"].update(skipped_tool_missing=2),
            lambda f: f["interop-evidence/results.json"]["summary"].update(
                stale_expectations=[{"id": "x"}]),
        ]
        for m in cases:
            self.assertEqual(collect(m)["verdict"], "NO-GO")

    def test_semver_checks_failure_never_flips_the_verdict_of_a_development_tree(self):
        def m(f):
            f["legs.json"]["semver-checks"] = {"conclusion": "failure", "run_url": ""}
            f["semver-checks.json"][0].update(exit=1, failed_checks=3, analysed=False)
        # The workspace still says the previous tag's version: no sweep yet, not a candidate.
        rec = collect(m, version="0.8.0")
        self.assertEqual(rec["verdict"], "GO")
        self.assertFalse(leg(rec, "semver-checks")["required"])
        self.assertEqual(rec["semver_checks"][0]["breaking"], 3)
        # Once the version has moved, the same failure decides.
        self.assertEqual(collect(m)["verdict"], "NO-GO")

    def test_fuzz_crash_or_short_run_is_no_go(self):
        self.assertEqual(collect(lambda f: f["fuzz.json"].update(crashes=1))["verdict"], "NO-GO")
        self.assertEqual(collect(lambda f: f["fuzz.json"].update(targets_run=36))["verdict"], "NO-GO")

    def test_absent_ci_is_missing_no_go(self):
        def m(f):
            f["ci.json"] = None
        rec = collect(m)
        self.assertEqual(leg(rec, "ci (on this sha)")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")

    def test_fuzz_leg_without_a_conclusion_is_missing_even_with_a_clean_fuzz_json(self):
        def m(f):
            del f["legs.json"]["fuzz"]
        rec = collect(m)
        self.assertEqual(leg(rec, "fuzz")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")


def fuzz_ran(**fields):
    """A mutation that sets fields of the fixture's fuzz.json."""
    return lambda f: f["fuzz.json"].update(fields)


class ReleaseFuzzTests(unittest.TestCase):
    """A release needs every declared target fuzzed for RELEASE_FUZZ_SECONDS each; any
    other record keeps whatever budget its run had."""

    def release(self, **fields):
        return collect(fuzz_ran(**fields), release=True, archives=RELEASE_OK)

    def test_the_release_budget_is_ten_minutes_per_target(self):
        self.assertEqual(q.RELEASE_FUZZ_SECONDS, 600)

    def test_the_qualification_workflow_gives_a_release_the_release_budget(self):
        repo = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
        text = slurp(os.path.join(repo, ".github/workflows/release-qualify.yml"))
        release, other = re.search(r"^      seconds_per_target: \$\{\{ .* && (\d+) \|\| (\d+) \}\}$", text, re.M).groups()
        self.assertEqual(int(release), q.RELEASE_FUZZ_SECONDS)
        self.assertLess(int(other), q.RELEASE_FUZZ_SECONDS)

    def test_a_release_fuzzed_at_the_short_budget_is_no_go_and_the_reason_names_the_seconds(self):
        rec = self.release(seconds_per_target=60)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], ["fuzz: ran 60 s per target; a release needs at least 600"])
        self.assertEqual(rec["fuzz"]["seconds_per_target"], 60)

    def test_one_second_short_is_short(self):
        rec = self.release(seconds_per_target=599)
        self.assertEqual(rec["verdict_reasons"], ["fuzz: ran 599 s per target; a release needs at least 600"])

    def test_a_release_fuzzed_at_the_release_budget_or_longer_passes_the_rule(self):
        for seconds in (600, 3600):
            with self.subTest(seconds=seconds):
                rec = self.release(seconds_per_target=seconds)
                self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
                self.assertEqual(rec["fuzz"]["seconds_per_target"], seconds)

    def test_a_release_whose_fuzz_result_names_no_seconds_is_no_go(self):
        def m(f):
            del f["fuzz.json"]["seconds_per_target"]
        rec = collect(m, release=True, archives=RELEASE_OK)
        self.assertEqual(rec["verdict_reasons"], ["fuzz: ran 0 s per target; a release needs at least 600"])

    def test_a_fuzz_result_of_another_shape_is_refused_with_its_reason(self):
        def field(name, value):
            return lambda f: f["fuzz.json"].__setitem__(name, value)
        cases = [(lambda f: f.__setitem__("fuzz.json", [dict(FUZZ)]), "not an object")]
        cases += [(field(name, value), name) for name in ("targets_run", "seconds_per_target", "crashes")
                  for value in (None, "600", 600.0, True, -1)]
        for mutate, said in cases:
            for release in (False, True):
                with self.subTest(said=said, release=release), self.assertRaises(SystemExit) as e, \
                        contextlib.redirect_stderr(io.StringIO()) as err:
                    collect(mutate, release=release, archives=RELEASE_OK if release else ARCHIVES)
                self.assertEqual(e.exception.code, 2)
                self.assertIn("fuzz.json", err.getvalue())
                self.assertIn(said, err.getvalue())

    def test_a_release_with_a_shard_missing_is_no_go_whatever_the_budget(self):
        rec = self.release(seconds_per_target=600, targets_run=32)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], ["fuzz: ran 32 of 37 declared targets"])

    def test_a_release_with_no_target_run_is_no_go(self):
        rec = self.release(seconds_per_target=600, targets_run=0)
        self.assertEqual(rec["verdict_reasons"], ["fuzz: ran 0 of 37 declared targets"])

    def test_a_release_without_a_fuzz_result_is_no_go(self):
        rec = collect(lambda f: f.__setitem__("fuzz.json", None), release=True, archives=RELEASE_OK)
        self.assertEqual(rec["verdict_reasons"], ["fuzz: no result recorded"])

    def test_outside_release_mode_the_short_budget_changes_nothing(self):
        rec = collect(fuzz_ran(seconds_per_target=60))
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["fuzz"], {"targets_declared": 37, "targets_run": 37, "seconds_per_target": 60,
                                       "crashes": 0})

    def test_the_block_states_the_seconds_per_target(self):
        for seconds in (60, 600):
            with self.subTest(seconds=seconds):
                self.assertIn("\nFuzz: 37 of 37 declared targets ran for %d s each with 0 crash(es).\n" % seconds,
                              q.render_block(collect(fuzz_ran(seconds_per_target=seconds))))

    def test_a_new_record_lists_no_fuzz_run_and_no_soak_as_maintainer_local(self):
        rec = collect()
        self.assertEqual(rec["maintainer_local"], [
            "wall-clock bench comparison (a report, no threshold)",
            "mux 3 600 s of synthetic frames to a file (unpaced)",
        ])
        self.assertTrue(q.render_block(rec).endswith(
            "\nChecks that stay with the maintainer and are not part of this record:\n\n"
            "- wall-clock bench comparison (a report, no threshold)\n"
            "- mux 3 600 s of synthetic frames to a file (unpaced)\n"))

    def test_an_older_record_keeps_its_own_list_and_its_own_seconds(self):
        # A release record written while the long fuzz runs were the maintainer's:
        # the list and the 60 s are data in the record, and render as they did.
        rec = self.release(seconds_per_target=600)
        rec["fuzz"]["seconds_per_target"] = 60
        rec["maintainer_local"] = ["long fuzz runs (10 min per target)", "bench regression",
                                   "one-hour synthetic soak"]
        text = q.render_block(rec)
        self.assertIn("\nFuzz: 37 of 37 declared targets ran for 60 s each with 0 crash(es).\n", text)
        self.assertTrue(text.endswith("\n- long fuzz runs (10 min per target)\n- bench regression\n"
                                      "- one-hour synthetic soak\n"))


def sem(crate, breaking=0, analysed=True):
    """One row of semver-checks.json as scripts/dev/semver-checks.sh writes it."""
    return {"crate": crate, "exit": (100 if breaking else 0) if analysed else 1, "failed_checks": breaking,
            "items": breaking, "report": "r", "analysed": analysed}


BREAKS = [sem("tst-core", 2), sem("tst-hls", 1), sem("tst-udp")]


class SemverGateTests(unittest.TestCase):
    """The semver report gates a release candidate: a tree in release mode, or one whose
    workspace version has moved off the previous release tag's. A break needs a new
    compatibility line: a new minor before 1.0, a new major from 1.0."""

    FROM_ROWS = object()

    def run_gate(self, previous, version, rows=BREAKS, release=False, conclusion="success", archives=None,
                 roster=FROM_ROWS, abi_tag=FROM_ROWS):
        """One record. Unless a test says otherwise the tree's public-api roster is the
        crates its rows name and the ABI comparison used the same previous tag, so a
        test about versions stays about versions."""
        if roster is self.FROM_ROWS:
            roster = sorted({r["crate"] for r in rows or [] if isinstance(r, dict) and "crate" in r})

        def m(f):
            f["semver-checks.json"] = None if rows is None else json.loads(json.dumps(rows))
            f["semver-baseline.json"] = None if previous is None else {"previous_tag": previous}
            f["legs.json"]["semver-checks"] = {"conclusion": conclusion, "run_url": ""}
            if abi_tag is not self.FROM_ROWS:
                f["abi.json"] = dict(ABI, previous_tag=abi_tag)
            elif previous is not None:
                f["abi.json"] = dict(ABI, previous_tag=previous)
        if archives is None:
            archives = RELEASE_OK if release else ARCHIVES
        return collect(m, release=release, archives=archives, version=version, roster=roster)

    def semver_reasons(self, rec):
        return [r for r in rec["verdict_reasons"] if r.startswith("semver-checks")]

    def test_breaks_under_a_new_minor_are_go_and_the_record_states_the_inputs(self):
        # Compared with v0.9.0, breaks reported, the version a new minor.
        for release in (True, False):
            with self.subTest(release=release):
                rec = self.run_gate("v0.9.0", "0.10.0", release=release)
                self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
                self.assertEqual(rec["semver_gate"], {
                    "previous_tag": "v0.9.0", "previous_version": "0.9.0", "workspace_version": "0.10.0",
                    "candidate": True, "same_line": False, "breaking": 3,
                    "expected_crates": ["tst-core", "tst-hls", "tst-udp"], "reasons": []})
                self.assertTrue(leg(rec, "semver-checks")["required"])

    def test_breaks_under_a_patch_bump_are_no_go(self):
        # Breaks under a patch number: the tree says 0.9.1 after v0.9.0.
        for release in (True, False):
            with self.subTest(release=release):
                rec = self.run_gate("v0.9.0", "0.9.1", release=release)
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: 3 breaking change(s) in tst-core, tst-hls but 0.9.1 stays in the 0.9 line "
                    "of v0.9.0; a break needs a new minor"])
                self.assertIs(rec["semver_gate"]["same_line"], True)
                self.assertEqual(rec["semver_gate"]["reasons"], self.semver_reasons(rec))

    def test_a_patch_bump_without_breaks_is_go(self):
        for release in (True, False):
            with self.subTest(release=release):
                rec = self.run_gate("v0.9.0", "0.9.1", rows=[sem("tst-core"), sem("tst-hls")], release=release)
                self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
                self.assertEqual(rec["semver_gate"]["breaking"], 0)

    def test_a_development_tree_before_its_sweep_is_informational(self):
        rec = self.run_gate("v0.9.0", "0.9.0")
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertIs(rec["semver_gate"]["candidate"], False)
        self.assertEqual(rec["semver_gate"]["reasons"], [])
        self.assertEqual(rec["semver_gate"]["breaking"], 3)
        self.assertEqual(leg(rec, "semver-checks"),
                         {"name": "semver-checks", "required": False, "conclusion": "success", "run_url": ""})
        # Neither a missing report nor an unanalysed crate decides for it, nor does a
        # report that misses a crate, names one twice, names an unknown one or
        # contradicts itself, a roster that cannot be listed or another ABI baseline.
        three = ["tst-core", "tst-hls", "tst-udp"]
        for rows, roster in ((None, three), ([sem("tst-core", analysed=False)], three), ([sem("tst-core")], three),
                             ([sem("tst-core")] * 2, three), (BREAKS + [sem("tst-extra")], three),
                             ([self.raw("tst-core", 100, 0)], three), (BREAKS, None)):
            rec = self.run_gate("v0.9.0", "0.9.0", rows=rows, conclusion="failure", roster=roster, abi_tag="v0.8.0")
            self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
            self.assertEqual(rec["semver_gate"]["reasons"], [])

    def test_a_release_on_an_unswept_version_is_no_go(self):
        rec = self.run_gate("v0.9.0", "0.9.0", rows=[sem("tst-core")], release=True)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(self.semver_reasons(rec), [
            "semver-checks: the workspace version still says 0.9.0, the version of the previous release tag "
            "v0.9.0; a release needs its version sweep"])
        self.assertIs(rec["semver_gate"]["candidate"], True)

    def test_a_release_numbered_below_the_previous_tag_is_no_go(self):
        rec = self.run_gate("v0.10.0", "0.9.1", rows=[sem("tst-core")], release=True)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(self.semver_reasons(rec), [
            "semver-checks: the workspace version 0.9.1 is lower than the previous release tag v0.10.0"])
        # Outside release mode the same tree is an old commit under qualification, not a release.
        self.assertEqual(self.run_gate("v0.10.0", "0.9.1", rows=[sem("tst-core")])["verdict"], "GO")

    def test_a_candidate_without_a_report_is_no_go(self):
        for rows in (None, []):
            with self.subTest(rows=rows):
                rec = self.run_gate("v0.9.0", "0.10.0", rows=rows, conclusion="failure")
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: failure",
                    "semver-checks: no report (semver-checks.json names no crate); a report that did not run "
                    "is not a report of no breaks"])

    def test_a_candidate_whose_leg_did_not_succeed_is_no_go_even_with_a_clean_report(self):
        for conclusion in ("failure", "skipped", "cancelled"):
            with self.subTest(conclusion=conclusion):
                rec = self.run_gate("v0.9.0", "0.10.0", rows=[sem("tst-core")], conclusion=conclusion)
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), ["semver-checks: " + conclusion])
        def m(f):
            del f["legs.json"]["semver-checks"]
        rec = collect(m)
        self.assertEqual(self.semver_reasons(rec), ["semver-checks: missing"])

    def test_a_candidate_with_an_unanalysed_crate_is_no_go(self):
        rows = [sem("tst-core"), sem("tst-srt", analysed=False), sem("tst-rist", analysed=False)]
        rec = self.run_gate("v0.9.0", "0.10.0", rows=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(self.semver_reasons(rec), [
            "semver-checks: crate tst-srt was not analysed (exit 1)",
            "semver-checks: crate tst-rist was not analysed (exit 1)"])

    THREE = ["tst-core", "tst-hls", "tst-udp"]

    @staticmethod
    def raw(crate, exit, failed=None, analysed=True):
        """A row whose fields need not agree, as a broken or foreign report could hold."""
        row = {"crate": crate, "exit": exit, "analysed": analysed}
        if failed is not None:
            row["failed_checks"] = failed
        return row

    def test_a_candidate_report_names_every_crate_with_a_baseline_exactly_once(self):
        for release in (True, False):
            with self.subTest(release=release):
                rec = self.run_gate("v0.9.0", "0.10.0", rows=[sem("tst-core", 2)], roster=self.THREE,
                                    release=release)
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: crate tst-hls has no row in the report",
                    "semver-checks: crate tst-udp has no row in the report"])
                self.assertEqual(rec["semver_gate"]["expected_crates"], self.THREE)
                # One crate named as often as there are crates is not a report on each.
                rec = self.run_gate("v0.9.0", "0.10.0", rows=[sem("tst-core")] * 3, roster=self.THREE,
                                    release=release)
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: crate tst-core has 3 rows in the report",
                    "semver-checks: crate tst-hls has no row in the report",
                    "semver-checks: crate tst-udp has no row in the report"])
                rec = self.run_gate("v0.9.0", "0.10.0", rows=BREAKS + [sem("tst-extra"), sem("tst-extra")],
                                    roster=self.THREE, release=release)
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: the report names tst-extra, which has no public-api baseline at %s" % SHA[:12]])
                self.assertEqual(self.run_gate("v0.9.0", "0.10.0", roster=self.THREE, release=release)["verdict"],
                                 "GO")

    def test_a_candidate_whose_crates_cannot_be_listed_is_no_go(self):
        rec = self.run_gate("v0.9.0", "0.10.0", roster=None)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(self.semver_reasons(rec), [
            "semver-checks: the crates with a public-api baseline at %s could not be listed, so the report "
            "cannot be shown to name each of them" % SHA[:12]])
        self.assertIsNone(rec["semver_gate"]["expected_crates"])

    def test_an_exit_status_of_100_is_a_break_whatever_the_count_says(self):
        for failed in (0, None):
            with self.subTest(failed=failed):
                rows = [sem("tst-core"), self.raw("tst-udp", 100, failed)]
                rec = self.run_gate("v0.10.0", "0.10.1", rows=rows)
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: crate tst-udp ended with exit 100 but the report counts 0 failed check(s); "
                    "a break is exit 100 with at least one",
                    "semver-checks: a break (exit 100) in tst-udp but 0.10.1 stays in the 0.10 line of v0.10.0; "
                    "a break needs a new minor"])
                # A report that contradicts itself is not evidence under a new minor either.
                rec = self.run_gate("v0.10.0", "0.11.0", rows=rows)
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: crate tst-udp ended with exit 100 but the report counts 0 failed check(s); "
                    "a break is exit 100 with at least one"])
        # The other way round: a count without the exit status.
        rec = self.run_gate("v0.10.0", "0.10.1", rows=[sem("tst-core"), self.raw("tst-udp", 0, 2)])
        self.assertEqual(self.semver_reasons(rec), [
            "semver-checks: crate tst-udp ended with exit 0 but the report counts 2 failed check(s); "
            "a break is exit 100 with at least one",
            "semver-checks: 2 breaking change(s) in tst-udp but 0.10.1 stays in the 0.10 line of v0.10.0; "
            "a break needs a new minor"])

    def test_a_crate_is_analysed_only_when_the_row_says_true_and_the_tool_ended_0_or_100(self):
        for analysed in ("false", "true", 1, None):
            with self.subTest(analysed=analysed):
                rec = self.run_gate("v0.9.0", "0.10.0", rows=[self.raw("tst-core", 0, 0, analysed)])
                self.assertEqual(self.semver_reasons(rec), ["semver-checks: crate tst-core was not analysed (exit 0)"])
                self.assertIs(rec["semver_checks"][0]["analysed"], False)
        row = {"crate": "tst-core", "exit": 0, "failed_checks": 0}
        self.assertEqual(self.semver_reasons(self.run_gate("v0.9.0", "0.10.0", rows=[row])),
                         ["semver-checks: crate tst-core was not analysed (exit 0)"])
        rec = self.run_gate("v0.9.0", "0.10.0", rows=[self.raw("tst-core", 101, 0)])
        self.assertEqual(self.semver_reasons(rec), ["semver-checks: crate tst-core was not analysed (exit 101)"])

    def test_a_malformed_report_ends_the_run_with_its_reason(self):
        good = sem("tst-core")
        bad = {"no exit": {"crate": "a", "failed_checks": 0, "analysed": True},
               "no crate": {"exit": 0, "failed_checks": 0, "analysed": True},
               "crate not a name": dict(good, crate=7),
               "exit a string": dict(good, exit="0"),
               "exit a boolean": dict(good, exit=True),
               "count a string": dict(good, failed_checks="2"),
               "count null": dict(good, failed_checks=None),
               "count negative": dict(good, failed_checks=-1),
               "not an object": "tst-core"}
        for version in ("0.10.0", "0.9.0"):
            for name, row in bad.items():
                with self.subTest(version=version, row=name):
                    with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                        self.run_gate("v0.9.0", version, rows=[good, row], roster=["tst-core"])
                    self.assertEqual(e.exception.code, 2)
                    self.assertIn("semver-checks.json row 1 is malformed", err.getvalue())
            with self.subTest(version=version, report="an object"):
                with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                    self.run_gate("v0.9.0", version, rows={"crate": "tst-core"}, roster=["tst-core"])
                self.assertEqual(e.exception.code, 2)
                self.assertIn("semver-checks.json is not a list of rows", err.getvalue())

    def test_the_report_and_the_abi_comparison_name_the_same_previous_tag(self):
        for release in (True, False):
            with self.subTest(release=release):
                rec = self.run_gate("v0.9.0", "0.10.0", abi_tag="v0.8.0", release=release)
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: the report compares with v0.9.0 but the C ABI comparison with v0.8.0; "
                    "both compare with the previous release tag"])
        # A record whose ABI file names no tag has nothing to compare.
        def m(f):
            del f["abi.json"]["previous_tag"]
        self.assertEqual(self.semver_reasons(collect(m)), [])

    def test_from_1_0_a_break_needs_a_new_major(self):
        rec = self.run_gate("v1.2.0", "1.3.0")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(self.semver_reasons(rec), [
            "semver-checks: 3 breaking change(s) in tst-core, tst-hls but 1.3.0 stays in the 1.x line "
            "of v1.2.0; a break needs a new major"])
        self.assertEqual(self.run_gate("v1.2.0", "2.0.0")["verdict"], "GO")
        self.assertEqual(self.run_gate("v1.2.0", "1.3.0", rows=[sem("tst-core")])["verdict"], "GO")
        # 1.0 itself opens a line: the last 0.x release does not share it.
        rec = self.run_gate("v0.12.0", "1.0.0")
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertIs(rec["semver_gate"]["same_line"], False)

    def test_without_a_previous_tag_the_report_cannot_be_judged(self):
        for release in (True, False):
            with self.subTest(release=release):
                rec = self.run_gate(None, "0.10.0", rows=[sem("tst-core")], release=release)
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: no previous release tag is recorded (semver-baseline.json), so the report "
                    "cannot be judged against a version; fetch the tags (git fetch --tags) and run the "
                    "semver step again"])
                self.assertIsNone(rec["semver_gate"]["previous_tag"])
                self.assertIsNone(rec["semver_gate"]["same_line"])
                self.assertIs(rec["semver_gate"]["candidate"], True)
        for bad in ("v0.9", "v0.9.0-rc1", "0.9.0", 9):
            with self.subTest(bad=bad):
                rec = self.run_gate(bad, "0.10.0", rows=[sem("tst-core")])
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: the recorded previous tag %r is not vMAJOR.MINOR.PATCH" % (bad,)])

    def test_an_unreadable_workspace_version_cannot_be_judged(self):
        for bad in (None, "0.10", "0.10.0-dev"):
            with self.subTest(bad=bad):
                rec = self.run_gate("v0.9.0", bad, rows=[sem("tst-core")])
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(self.semver_reasons(rec), [
                    "semver-checks: the workspace version at %s is %r, not MAJOR.MINOR.PATCH "
                    "([workspace.package] version in Cargo.toml)" % (SHA[:12], bad)])

    def test_the_version_is_read_from_the_qualified_commit(self):
        # No stand-in for git here: the repository's own Cargo.toml at the commit decides.
        for version, verdict in (("0.10.0", "GO"), ("0.9.1", "NO-GO")):
            with self.subTest(version=version), tempfile.TemporaryDirectory() as d:
                root = os.path.join(d, "root")
                os.makedirs(root)
                git(root, "init", "-q", "-b", "main")
                spit(os.path.join(root, "Cargo.toml"),
                     '[workspace]\nmembers = []\n\n[workspace.package]\nversion      = "%s"\n' % version)
                for row in BREAKS:
                    crate_with_baseline(root, "crates/" + row["crate"], row["crate"])
                git(root, "add", ".")
                git(root, "commit", "-q", "-m", "A")
                sha = git(root, "rev-parse", "HEAD")
                # A later, uncommitted edit of the file is not the qualified version.
                spit(os.path.join(root, "Cargo.toml"), '[workspace.package]\nversion = "7.7.7"\n')

                def mutate(f):
                    f["context.json"].update(source=dict(CONTEXT["source"], sha=sha, workflow_sha=sha))
                    f["ci.json"]["head_sha"] = sha
                    f["semver-checks.json"] = json.loads(json.dumps(BREAKS))
                    f["semver-baseline.json"] = {"previous_tag": "v0.9.0"}
                    f["abi.json"] = dict(ABI, previous_tag="v0.9.0")
                art, _ = build(os.path.join(d, "a"), mutate)
                put(os.path.join(root, "tests/coverage/fuzz-targets.toml"), FUZZ_TOML)
                put(os.path.join(root, "tests/coverage/evidence-archives.toml"), ARCHIVES)
                rec = q.collect(art, root)
                self.assertEqual(rec["verdict"], verdict, rec["verdict_reasons"])
                self.assertEqual(rec["semver_gate"]["workspace_version"], version)
                self.assertEqual(rec["semver_gate"]["expected_crates"], ["tst-core", "tst-hls", "tst-udp"])

    def test_the_crates_are_those_with_a_public_api_baseline_at_the_commit(self):
        with tempfile.TemporaryDirectory() as d:
            root = os.path.join(d, "root")
            os.makedirs(root)
            self.assertIsNone(q.public_api_crates(root, "HEAD"))
            git(root, "init", "-q", "-b", "main")
            # The package name is the manifest's, not the directory's.
            crate_with_baseline(root, "crates/rist-sys", "tstrans-rist-sys")
            crate_with_baseline(root, "bindings/c/core", "tst-c-core")
            crate_with_baseline(root, "crates/tst-core", "tst-core")
            put(os.path.join(root, "crates/tst-examples/Cargo.toml"), '[package]\nname = "tst-examples"\n')
            git(root, "add", ".")
            git(root, "commit", "-q", "-m", "A")
            sha = git(root, "rev-parse", "HEAD")
            # The commit decides, not the working tree.
            crate_with_baseline(root, "crates/tst-new", "tst-new")
            os.remove(os.path.join(root, "crates/tst-core/public-api.txt"))
            self.assertEqual(q.public_api_crates(root, sha), ["tst-c-core", "tst-core", "tstrans-rist-sys"])
            self.assertIsNone(q.public_api_crates(root, "f" * 40))
            # A baseline beside a manifest that names no package cannot be mapped to a crate.
            put(os.path.join(root, "crates/tst-new/Cargo.toml"), "[workspace]\n")
            git(root, "add", ".")
            git(root, "commit", "-q", "-m", "B")
            self.assertIsNone(q.public_api_crates(root, "HEAD"))

    def line(self, rec):
        return [l for l in q.render_block(rec).splitlines() if l.startswith("cargo-semver-checks")]

    def test_the_rendered_line_says_whether_the_report_gated_and_with_which_versions(self):
        rows = "tst-core 2 breaking; tst-hls 1 breaking; tst-udp 0 breaking."
        self.assertEqual(self.line(self.run_gate("v0.9.0", "0.10.0")), [
            "cargo-semver-checks against v0.9.0, gating (the workspace version 0.10.0 opens a new compatibility "
            "line, so breaks are admitted): " + rows])
        self.assertEqual(self.line(self.run_gate("v0.9.0", "0.9.1")), [
            "cargo-semver-checks against v0.9.0, gating (the workspace version 0.9.1 stays in the 0.9 line, "
            "so no break is admitted): " + rows])
        self.assertEqual(self.line(self.run_gate("v0.9.0", "0.9.0")), [
            "cargo-semver-checks against v0.9.0, informational (the workspace version is still 0.9.0: a "
            "development tree before its version sweep): " + rows])
        self.assertEqual(self.line(self.run_gate("v0.9.0", "0.10.0", rows=None, conclusion="failure")), [
            "cargo-semver-checks against v0.9.0, gating (the workspace version 0.10.0 opens a new compatibility "
            "line, so breaks are admitted): no report."])
        self.assertEqual(self.line(self.run_gate(None, "0.10.0")), [
            "cargo-semver-checks, gating (the previous release tag or the workspace version is not recorded): "
            + rows])

    def test_the_leg_line_says_informational_only_when_the_report_did_not_gate(self):
        def leg_line(rec):
            return [l for l in q.render_block(rec).splitlines() if l.startswith("- `semver-checks`")]
        self.assertEqual(leg_line(self.run_gate("v0.9.0", "0.10.0")), ["- `semver-checks`: success."])
        self.assertEqual(leg_line(self.run_gate("v0.9.0", "0.9.0")), ["- `semver-checks`: success, informational."])

    def test_a_record_written_before_the_gate_renders_as_it_did(self):
        rec = self.run_gate("v0.9.0", "0.9.0")
        del rec["semver_gate"]
        self.assertEqual(self.line(rec), [
            "cargo-semver-checks, informational: tst-core 2 breaking; tst-hls 1 breaking; tst-udp 0 breaking."])
        rec["semver_checks"] = []
        self.assertEqual(self.line(rec), [])

    def test_the_gate_is_a_function_of_its_inputs(self):
        gate = q.semver_gate(True, "0.10.0", "v0.9.0", q.semver_rows(BREAKS), SHA, self.THREE, "v0.9.0")
        self.assertEqual(gate["reasons"], [])
        gate = q.semver_gate(False, "0.9.0", "v0.9.0", [], SHA, None)
        self.assertEqual((gate["candidate"], gate["reasons"]), (False, []))


class CiRunTests(unittest.TestCase):
    def _ci(self, label=None, **ci):
        def m(f):
            f["ci.json"] = dict(CI, **ci)
            if label:
                f["context.json"] = dict(CONTEXT, label=label)
        return collect(m)

    def test_ci_fields_are_recorded(self):
        rec = self._ci(event="push", run_id=41, run_attempt=2)
        self.assertEqual(rec["ci"], {"event": "push", "run_id": 41, "run_attempt": 2, "head_sha": SHA})
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def test_a_pull_request_ci_run_is_ineligible_for_a_main_record(self):
        rec = self._ci(event="pull_request")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(leg(rec, "ci (on this sha)")["conclusion"], "ineligible: pull_request")
        self.assertIn("ci (on this sha): ineligible: pull_request", rec["verdict_reasons"])

    def test_a_pull_request_ci_run_is_eligible_for_a_pr_rehearsal_record(self):
        rec = self._ci(label="PR #7 at 1a2b3c4d", event="pull_request")
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def test_a_ci_run_without_an_event_is_ineligible(self):
        def m(f):
            f["ci.json"] = {"conclusion": "success", "run_url": "https://example.test/run/ci"}
        rec = collect(m)
        self.assertEqual(leg(rec, "ci (on this sha)")["conclusion"], "ineligible: event missing")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIsNone(rec["ci"]["event"])

    def test_a_ci_run_on_another_commit_is_ineligible(self):
        other = "f" * 40
        rec = self._ci(head_sha=other)
        self.assertEqual(leg(rec, "ci (on this sha)")["conclusion"],
                         "ineligible: head_sha %s is not the qualified commit" % other[:12])
        self.assertEqual(rec["verdict"], "NO-GO")

    def test_missing_ci_json_is_still_missing(self):
        def m(f):
            f["ci.json"] = None
        rec = collect(m)
        self.assertEqual(leg(rec, "ci (on this sha)")["conclusion"], "missing")
        self.assertIsNone(rec["ci"])


class HoleTests(unittest.TestCase):
    def test_dirty_tree_is_no_go(self):
        def m(f):
            f["context.json"]["source"] = dict(CONTEXT["source"], dirty=True)
        rec = collect(m)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("uncommitted" in r for r in rec["verdict_reasons"]))

    def test_undeclared_census_is_no_go(self):
        def m(f):
            r = f["interop-evidence/results.json"]
            del r["summary"]["total"]
            del r["inventory"]["expected_full_cells"]
        rec = collect(m)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("undeclared" in r for r in rec["verdict_reasons"]))

    def test_missing_inventory_is_missing_interop(self):
        def m(f):
            f["interop-evidence/inventory.json"] = None
        rec = collect(m)
        self.assertEqual(leg(rec, "interop")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")

    def test_abi_missing_or_not_compatible_is_no_go(self):
        rec = collect(lambda f: f.__setitem__("abi.json", None))
        self.assertEqual(leg(rec, "c-abi")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")
        rec = collect(lambda f: f["abi.json"].update(verdict="breaking"))
        self.assertEqual(leg(rec, "c-abi")["conclusion"], "failure")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("breaking" in r for r in rec["verdict_reasons"]))

    def test_abi_exit_zero_is_go(self):
        self.assertEqual(collect(lambda f: f["abi.json"].update(abidiff_exit=0))["verdict"], "GO")

    def test_a_changed_abi_report_before_1_0_cannot_be_compatible(self):
        rec = collect(lambda f: f["abi.json"].update(abidiff_exit=4, verdict="compatible"))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any("abidiff exit 4" in r and "compatible" in r for r in rec["verdict_reasons"]))

    def test_a_failed_abi_leg_is_no_go_whatever_abi_json_says(self):
        def m(f):
            f["legs.json"]["c-abi"]["conclusion"] = "failure"
            f["abi.json"].update(abidiff_exit=0, verdict="compatible")
        self.assertEqual(collect(m)["verdict"], "NO-GO")


class RenderTests(unittest.TestCase):
    def setUp(self):
        self.rec = collect()

    def test_block_heading_and_census(self):
        text = q.render_block(self.rec)
        self.assertEqual(text.splitlines()[0], "## Evidence for the main at 1a2b3c4d tree")
        self.assertIn("159 / 94 / 0 / 65 / 0", text)
        self.assertIn("GO", text)
        self.assertIn("overall_pass=false", text)
        self.assertIn("The SRT leg passed; the RIST leg failed attribution.", text)

    def test_abi_line_carries_how_the_previous_library_was_obtained(self):
        for how in ("attested", "built: attestation verify failed", "built: no package for v0.8.0"):
            rec = collect(lambda f: f["abi.json"].update(previous_source=how))
            self.assertEqual(rec["abi"]["previous_source"], how)
            self.assertIn("compared with v0.8.0 (%s): abidiff exit 0" % how, q.render_block(rec))

    def test_abi_line_prints_the_recorded_exit_and_verdict(self):
        rec = collect(lambda f: f["abi.json"].update(abidiff_exit=12, verdict="incompatible"))
        self.assertIn("abidiff exit 12, incompatible", q.render_block(rec))

    def test_bench_ir_missing_or_failing_is_no_go(self):
        rec = collect(lambda f: f.__setitem__("bench-ir.json", None))
        self.assertEqual(leg(rec, "bench-ir")["conclusion"], "missing")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("The instruction-count comparison is not recorded.", q.render_block(rec))

        def fail(f):
            f["bench-ir.json"]["verdict"] = "fail"
            f["bench-ir.json"]["workloads"][1].update(delta_percent=4.5, status="over the threshold")
        rec = collect(fail)
        self.assertEqual(leg(rec, "bench-ir")["conclusion"], "failure")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("failing: muxer_new.", q.render_block(rec))

    def test_bench_ir_line_names_the_base_and_the_accepted_growth(self):
        rec = collect()
        self.assertEqual(leg(rec, "bench-ir")["conclusion"], "success")
        self.assertIn(
            "Instruction counts of 2 tst-core workloads against v0.8.0 (a workload may grow by 3 %): pass; "
            "largest change st0601_decode +25.47 %; accepted growth: st0601_decode +25.47 %.",
            q.render_block(rec))

    def test_a_record_without_the_bench_ir_key_renders_no_line_for_it(self):
        rec = collect()
        del rec["bench_ir"]
        self.assertNotIn("Instruction count", q.render_block(rec))
        self.assertNotIn("instruction-count", q.render_block(rec))

    def test_no_go_block_names_the_leg(self):
        def m(f):
            f["legs.json"]["jvm-jar"]["conclusion"] = "skipped"
        text = q.render_block(collect(m))
        self.assertIn("NO-GO", text)
        self.assertIn("jvm-jar", text)

    def _page(self, tmp, block=None):
        page = os.path.join(tmp, "docs/project/validation-evidence.md")
        body = "# Evidence\n\nintro\n\n"
        if block is not None:
            body += block + "\n\n"
        body += "## Evidence for the 0.8.0 tree\n\nold text\n"
        put(page, body)
        exit_page = os.path.join(tmp, q.EXIT_PAGE)
        put(exit_page, "# Exit\n\n" + q.exit_wrapped(None, [], [], None) + "\n\nrest\n")
        return page

    def test_check_fails_when_the_exit_criteria_block_is_stale_and_write_fixes_it(self):
        tmp = tempfile.mkdtemp()
        self._page(tmp)
        jf = os.path.join(tmp, "q.json")
        put(jf, self.rec)
        rc, _, err = self.run_cli(["render", "--json", jf, "--root", tmp, "--write"])
        self.assertEqual(rc, 0, err)
        exit_page = os.path.join(tmp, q.EXIT_PAGE)
        self.assertIn("**The release soak today.**", slurp(exit_page))
        self.assertEqual(self.run_cli(["render", "--json", jf, "--root", tmp, "--check"])[0], 0)
        spit(exit_page, slurp(exit_page).replace("Status:", "State:", 1))
        rc, _, err = self.run_cli(["render", "--json", jf, "--root", tmp, "--check"])
        self.assertEqual(rc, 1)
        self.assertIn(q.EXIT_PAGE, err)

    def run_cli(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                rc = q.main(argv)
            except SystemExit as e:
                rc = e.code
        return rc, out.getvalue(), err.getvalue()

    def test_write_inserts_above_the_old_block_then_check_passes(self):
        tmp = tempfile.mkdtemp()
        page = self._page(tmp)
        jf = os.path.join(tmp, "q.json")
        put(jf, self.rec)
        rc, _, err = self.run_cli(["render", "--json", jf, "--root", tmp, "--write"])
        self.assertEqual(rc, 0, err)
        text = slurp(page)
        self.assertLess(text.index(q.BEGIN), text.index("## Evidence for the 0.8.0 tree"))
        self.assertIn("## Evidence for the main at 1a2b3c4d tree", text)
        rc, _, _ = self.run_cli(["render", "--json", jf, "--root", tmp, "--check"])
        self.assertEqual(rc, 0)
        spit(page, text.replace("159 / 94", "159 / 95"))
        rc, _, err = self.run_cli(["render", "--json", jf, "--root", tmp, "--check"])
        self.assertEqual(rc, 1)

    def test_check_refuses_a_no_go_or_pr_labelled_record(self):
        tmp = tempfile.mkdtemp()
        self._page(tmp)
        jf = os.path.join(tmp, "q.json")
        for patch in ({"verdict": "NO-GO"}, {"label": "PR " + "#12 at dab1a51a"}):
            put(jf, dict(self.rec, **patch))
            rc, _, err = self.run_cli(["render", "--json", jf, "--root", tmp, "--check"])
            self.assertEqual(rc, 1)
            self.assertIn("must hold a GO record", err)

    def test_render_check_accepts_a_record_without_a_workflow_sha(self):
        tmp = tempfile.mkdtemp()
        self._page(tmp)
        jf = os.path.join(tmp, "q.json")
        rec = json.loads(json.dumps(self.rec))
        del rec["source"]["workflow_sha"]
        put(jf, rec)
        self.assertEqual(self.run_cli(["render", "--json", jf, "--root", tmp, "--write"])[0], 0)
        rc, _, err = self.run_cli(["render", "--json", jf, "--root", tmp, "--check"])
        self.assertEqual(rc, 0, err)

    def test_replace_block_inserts_above_the_anchor_it_is_given(self):
        text = "# P\n\n## Other heading\n"
        out = q.replace_block(text, "BLOCK", "<b>", "<e>", "p.md", "## Other heading")
        self.assertEqual(out, "# P\n\nBLOCK\n\n## Other heading\n")

    def test_check_on_empty_block_without_json_skips(self):
        tmp = tempfile.mkdtemp()
        self._page(tmp, q.EMPTY_BLOCK)
        rc, out, _ = self.run_cli(["render", "--json", os.path.join(tmp, "none.json"),
                                   "--root", tmp, "--check"])
        self.assertEqual(rc, 0)
        self.assertEqual(len(out.strip().splitlines()), 1)
        self.assertIn("SKIP", out)

    def test_check_without_json_fails_on_a_non_empty_block(self):
        tmp = tempfile.mkdtemp()
        self._page(tmp, q.BEGIN + "\n## stale\n" + q.END)
        rc, _, _ = self.run_cli(["render", "--json", os.path.join(tmp, "none.json"),
                                 "--root", tmp, "--check"])
        self.assertEqual(rc, 1)

    def test_write_without_json_writes_the_empty_block(self):
        tmp = tempfile.mkdtemp()
        page = self._page(tmp)
        rc, _, _ = self.run_cli(["render", "--json", os.path.join(tmp, "none.json"),
                                 "--root", tmp, "--write"])
        self.assertEqual(rc, 0)
        self.assertIn(q.EMPTY_BLOCK, slurp(page))


class ArchiveTests(unittest.TestCase):
    def test_validate_archives(self):
        good = q.parse_archives(ARCHIVES)
        self.assertEqual(q.validate_archives(good), [])
        bad = q.parse_archives(ARCHIVES + ARCHIVES.split("\n", 9)[9].replace("soak-x", "soak-x"))
        self.assertTrue(any("duplicate" in p for p in q.validate_archives(bad)))
        bad_kind = q.parse_archives(ARCHIVES.replace('"soak"', '"drill"'))
        self.assertTrue(any("kind" in p for p in q.validate_archives(bad_kind)))
        bad_tree = q.parse_archives(ARCHIVES.replace("d" * 40, "abc"))
        self.assertTrue(any("tree" in p for p in q.validate_archives(bad_tree)))


    def test_validate_archives_rejects_bad_legs(self):
        def problems(extra, kind="soak"):
            rows = archives_toml(archive_row("r", kind, SHA, counts=COUNTS if kind == "corpus" else None))
            rows += extra
            return q.validate_archives(q.parse_archives(rows))
        self.assertEqual(problems('legs = ["srt", "whep"]\n'), [])
        self.assertTrue(any("legs" in p for p in problems('legs = ["srt"]\n', "corpus")))
        self.assertTrue(any("legs" in p for p in problems('legs = ["srt", "dash"]\n')))
        self.assertTrue(any("legs" in p for p in problems('legs = ["srt", "srt"]\n')))
        self.assertTrue(any("legs" in p for p in problems('legs = "srt"\n')))
        self.assertTrue(any("legs" in p for p in problems('legs = [1]\n')))

    def test_soak_row_requires_expected_duration(self):
        missing = q.parse_archives(ARCHIVES.replace("expected_duration_s = 259200\n", ""))
        self.assertTrue(any("expected_duration_s" in p for p in q.validate_archives(missing)))
        self.assertEqual(q.validate_archives(q.parse_archives(ARCHIVES)), [])
        zero = q.parse_archives(ARCHIVES.replace("259200", "0"))
        self.assertTrue(any("expected_duration_s" in p for p in q.validate_archives(zero)))
        bad = q.parse_archives(ARCHIVES.replace('kind = "soak"', 'kind = "stress"'))
        self.assertTrue(any("expected_duration_s" in p for p in q.validate_archives(bad)))

    def test_render_names_the_declared_soak_duration(self):
        rec = collect()
        line = [l for l in q.render_block(rec).splitlines() if "`soak-x`" in l][0]
        self.assertIn("259200 s declared", line)


COUNTS = dict(files=260, identical=258, changed_explained=2, invariant_failures=0,
              parse_failures=0, replay_files=12, replay_paths=5, replay_failed=0)


BASELINE = "b" * 64
PIN = "c" * 64
# The fixtures' `[corpus] expected_baseline_digests_sha256`: the decoded results a release
# corpus row's baseline must hold; DIG the decoded results a fixture sweep wrote.
BDIG = "a" * 64
DIG = "9" * 64


def release_record(corpus):
    """A committed release record, as far as the decoded-results check reads it."""
    return json.dumps({"verdict": "GO", "release_vm": {"release_mode": True, "corpus": corpus}}) + "\n"


# The record at the fixtures' previous tag: its corpus entry predates `digests_sha256`.
PREVIOUS_RECORD = release_record({"id": "corpus-rel", "tree": "d" * 40})
_DEFAULT = object()


def appendix_text(changed=0, new=0, removed=0):
    """An acceptance appendix as `corpus report --acceptances` writes it: one line per
    acceptance, sorted by kind, then by capture SHA."""
    lines = []
    for kind, n in (("changed", changed), ("new", new), ("removed", removed)):
        lines += ["%s %064x accepted %s %d\n" % (kind, k + 1, kind, k + 1) for k in range(n)]
    return "".join(lines)


def sha256_text(text):
    return hashlib.sha256(text.encode()).hexdigest()


# Every appendix a fixture row names, by its SHA-256: `build` commits the one a corpus row
# names at tests/coverage/corpus-acceptances/<id>.txt.
APPENDICES = {}


def archive_row(id, kind, tree, overall_pass=True, date="2026-10-18", duration=259200, counts=None, legs=None, arch=None,
                baseline=_DEFAULT, manifest=_DEFAULT, judge=_DEFAULT, profile=_DEFAULT, digests=_DEFAULT,
                bdigests=_DEFAULT, new=None, removed=None, acceptances=_DEFAULT, producer=_DEFAULT):
    """One `[[archive]]` row. A soak row is by default the release profile judged by its own
    tree's build (`judge`, `profile`); a corpus row by default was produced by its own tree's
    build (`producer`), compared with the pinned decoded results BDIG, wrote DIG (`bdigests`,
    `digests`) and names the appendix its counts describe (`acceptances`, the text or its
    SHA-256; `new` and `removed` write those counts). None leaves a key out."""
    row = ('\n[[archive]]\nid = "%s"\nkind = "%s"\ntree = "%s"\noverall_pass = %s\n'
           'note = "n"\ndate = "%s"\n' % (id, kind, tree, "true" if overall_pass else "false", date))
    if kind == "soak":
        row += "expected_duration_s = %d\n" % duration
        if legs is not None:
            row += "legs = [%s]\n" % ", ".join('"%s"' % l for l in legs)
        if judge is _DEFAULT:
            judge = tree
        if judge is not None:
            row += 'judge_commit = "%s"\n' % judge
        if profile is _DEFAULT:
            profile = True
        if profile is not None:
            row += "release_profile = %s\n" % ("true" if profile else "false")
    if arch is not None:
        row += 'arch = "%s"\n' % arch
    if baseline is _DEFAULT:
        baseline = BASELINE if kind == "corpus" else None
    if baseline is not None:
        row += 'baseline_manifest_sha256 = "%s"\n' % baseline
    if manifest is _DEFAULT:
        manifest = PIN if kind == "corpus" else None
    if manifest is not None:
        row += 'manifest_sha256 = "%s"\n' % manifest
    if kind == "corpus":
        for key, value, default in (("digests_sha256", digests, DIG), ("baseline_digests_sha256", bdigests, BDIG)):
            value = default if value is _DEFAULT else value
            if value is not None:
                row += '%s = "%s"\n' % (key, value)
        for key, value in (("new_explained", new), ("removed_explained", removed)):
            if value is not None:
                row += "%s = %d\n" % (key, value)
        if acceptances is _DEFAULT:
            acceptances = appendix_text((counts or {}).get("changed_explained", 0), new or 0, removed or 0)
        if acceptances is not None and not re.fullmatch(r"[0-9a-f]{64}", acceptances):
            APPENDICES[sha256_text(acceptances)] = acceptances
            acceptances = sha256_text(acceptances)
        if acceptances is not None:
            row += 'acceptances_sha256 = "%s"\n' % acceptances
        if producer is _DEFAULT:
            producer = tree
        if producer is not None:
            row += 'producer_commit = "%s"\n' % producer
    for k, v in (counts or {}).items():
        row += "%s = %s\n" % (k, str(v).lower() if isinstance(v, bool) else v)
    return row


FIVE = q.RELEASE_SOAK_LEGS
ARM_OK = archive_row("soak-arm-ok", "soak", SHA, legs=FIVE, arch="aarch64")


def archives_toml(*rows):
    return ("schema_version = 0\n\n[corpus]\nexpected_files = %d\nexpected_manifest_sha256 = \"%s\"\n"
            "expected_baseline_manifest_sha256 = \"%s\"\nexpected_baseline_digests_sha256 = \"%s\"\n\n"
            "[soak]\nrequired_duration_s = 172800\n" % (COUNTS["files"], PIN, BASELINE, BDIG) + "".join(rows))


NO_SOAK = archives_toml(archive_row("corpus-rel", "corpus", SHA))
# The older soak row comes LAST in the file: the newest archive is chosen by date.
RELEASE_OK = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                           archive_row("corpus-rel", "corpus", SHA, counts=COUNTS),
                           archive_row("soak-old", "soak", "d" * 40, False, "2026-10-04", 3600))
OLD_TREE = "e" * 40
SOAKED_EARLIER = archives_toml(archive_row("soak-rel", "soak", OLD_TREE, legs=FIVE),
                               archive_row("corpus-rel", "corpus", OLD_TREE, counts=COUNTS))


def crate_with_baseline(root, rel, package):
    """A crate directory under `root` with a manifest naming `package` and a public-api baseline."""
    put(os.path.join(root, rel, "Cargo.toml"), '[package]\nname = "%s"\n' % package)
    put(os.path.join(root, rel, "public-api.txt"), "pub mod x\n")


def git(cwd, *args):
    env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.test",
               GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.test")
    out = subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]
                         + list(args), cwd=cwd, env=env, check=True, capture_output=True, text=True)
    return out.stdout.strip()


class CorpusCountTests(unittest.TestCase):
    def rows(self, kind="corpus", **counts):
        return q.parse_archives(archives_toml(archive_row("c", kind, SHA, counts=counts)))

    def test_all_eight_validate(self):
        self.assertEqual(q.validate_archives(self.rows(**COUNTS)), [])

    def test_partial_counts_name_the_missing_fields(self):
        probs = q.validate_archives(self.rows(files=3))
        self.assertTrue(any("replay_failed" in p and "identical" in p for p in probs), probs)

    def test_counts_belong_to_corpus_rows(self):
        probs = q.validate_archives(self.rows(kind="stress", replay_failed=0))
        self.assertTrue(any("belongs to corpus rows only" in p for p in probs), probs)

    def test_a_bool_or_negative_count_is_rejected(self):
        self.assertTrue(q.validate_archives(self.rows(**dict(COUNTS, files=True))))
        self.assertTrue(q.validate_archives(self.rows(**dict(COUNTS, files=-1))))

    def test_release_vm_exposes_note_and_render_prints_the_corpus_line(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["release_vm"]["corpus"]["note"], "n")
        text = q.render_block(rec)
        self.assertIn("Release-only checks", text)
        self.assertIn("real-capture corpus: n (files 260, identical 258, changed+explained 2, "
                      "invariant failures 0, parse failures 0; replay 12 files \u00d7 5 paths, 0 failed)", text)

    def test_new_explained_is_recorded_and_rendered_when_the_row_has_it(self):
        row = archive_row("corpus-rel", "corpus", SHA, counts=dict(COUNTS, identical=257), new=1)
        rec = collect(release=True, archives=archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE), row))
        self.assertEqual(rec["release_vm"]["corpus"]["new_explained"], 1)
        self.assertIn("changed+explained 2, new+explained 1, invariant failures 0", q.render_block(rec))

    def test_a_row_without_new_explained_records_and_renders_none(self):
        rec = collect(release=True, archives=archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                                                           archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)))
        self.assertNotIn("new_explained", rec["release_vm"]["corpus"])
        self.assertNotIn("new+explained", q.render_block(rec))

    def test_removed_explained_and_the_appendix_are_recorded_and_rendered_when_the_row_has_them(self):
        row = archive_row("corpus-rel", "corpus", SHA, counts=dict(COUNTS, identical=257), new=1, removed=1)
        rec = collect(release=True, archives=archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE), row))
        self.assertEqual(rec["release_vm"]["corpus"]["removed_explained"], 1)
        text = q.render_block(rec)
        self.assertIn("changed+explained 2, new+explained 1, removed+explained 1, invariant failures 0", text)
        self.assertIn("0 failed). Every acceptance and its reason: "
                      "`tests/coverage/corpus-acceptances/corpus-rel.txt`.", text)

    def test_a_row_without_removed_explained_or_an_appendix_renders_neither(self):
        row = archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, acceptances=None)
        rec = collect(archives=archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE), row), release=True)
        self.assertNotIn("removed_explained", rec["release_vm"]["corpus"])
        line = [l for l in q.render_block(rec).splitlines() if l.startswith("real-capture corpus:")]
        self.assertEqual(len(line), 1)
        self.assertNotIn("removed+explained", line[0])
        self.assertTrue(line[0].endswith("0 failed)"), line[0])

    def test_a_record_without_the_new_keys_renders_as_before(self):
        repo = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../.."))
        path = os.path.join(repo, "docs/project/qualification.json")
        if not os.path.isfile(path):
            self.skipTest("no qualification record is committed")
        with open(path) as f:
            rec = json.load(f)
        gate = rec["release_vm"]
        new_keys = set(q.SOAK_EMITTED + q.CORPUS_EMITTED + (q.COMPLETED_KEY,))
        self.assertFalse(new_keys & set(gate["corpus"]) or new_keys & set(gate["soak"]),
                         "the committed record carries a key this test assumes it predates")
        with open(os.path.join(repo, q.PAGE)) as f:
            page = f.read()
        self.assertEqual(q.replace_block(page, q.wrapped(rec)), page)
        args = argparse.Namespace(root=repo, json=path, write=False)
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(q.cmd_render(args), 0, err.getvalue())

    def test_non_release_record_prints_neither(self):
        text = q.render_block(collect())
        self.assertNotIn("Release-only checks", text)
        self.assertNotIn("real-capture corpus:", text)

    def test_a_passing_corpus_row_with_failures_is_rejected(self):
        for field in ("parse_failures", "invariant_failures", "replay_failed"):
            with self.subTest(field=field):
                probs = q.validate_archives(self.rows(**dict(COUNTS, **{field: 2})))
                self.assertTrue(any(field in p and "passes" in p and "row c " in p for p in probs), probs)

    def test_a_failing_corpus_row_with_failure_counts_is_valid(self):
        rows = q.parse_archives(archives_toml(archive_row(
            "c", "corpus", SHA, overall_pass=False, counts=dict(COUNTS, parse_failures=3, replay_failed=1))))
        self.assertEqual(q.validate_archives(rows), [])


class CorpusBaselineTests(unittest.TestCase):
    def test_the_baseline_digest_is_hex_and_corpus_only(self):
        ok = q.parse_archives(archives_toml(archive_row("c", "corpus", SHA, counts=COUNTS)))
        self.assertEqual(q.validate_archives(ok), [])
        for row, msg in ((archive_row("c", "corpus", SHA, counts=COUNTS, baseline="ABC"),
                          "c: baseline_manifest_sha256 must be 64 lowercase hex characters"),
                         (archive_row("s", "stress", SHA, baseline=BASELINE),
                          "s: baseline_manifest_sha256 belongs to corpus rows only")):
            with self.subTest(msg=msg):
                probs = q.validate_archives(q.parse_archives(archives_toml(row)))
                self.assertIn(msg, probs)

    def test_release_mode_refuses_a_corpus_row_that_compared_no_baseline(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, baseline=None))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("corpus: archive corpus-rel names no baseline (baseline_manifest_sha256): "
                      "a release corpus run compares with the previous release's baseline",
                      rec["verdict_reasons"])
        self.assertIsNone(rec["release_vm"]["corpus"]["baseline_manifest_sha256"])
        mid = collect(archives=rows)
        self.assertEqual(mid["verdict"], "GO", mid["verdict_reasons"])

    def test_release_mode_records_the_baseline_digest(self):
        rec = collect(release=True, archives=RELEASE_OK)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["corpus"]["baseline_manifest_sha256"], BASELINE)


class CorpusFingerprintTests(unittest.TestCase):
    """A release corpus row compared with the decoded results the table pins (the previous
    release's), not only with a baseline of the same capture set, and names the ones it wrote."""

    PIN_LINE = 'expected_baseline_digests_sha256 = "%s"\n' % BDIG

    def reasons(self, release=True, pin=BDIG, **corpus):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, **corpus))
        rec = collect(release=release, archives=rows.replace(
            self.PIN_LINE, 'expected_baseline_digests_sha256 = "%s"\n' % pin))
        return rec

    def test_a_row_that_compared_with_the_pinned_results_is_go_and_recorded(self):
        rec = self.reasons()
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["corpus"]["baseline_digests_sha256"], BDIG)
        self.assertEqual(rec["release_vm"]["corpus"]["digests_sha256"], DIG)

    def test_an_empty_pin_is_valid_in_the_table_and_no_go_for_a_release(self):
        rec = self.reasons(pin="")
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], [
            "corpus: [corpus] expected_baseline_digests_sha256 in tests/coverage/evidence-archives.toml is empty, "
            "so archive corpus-rel's baseline cannot be checked against the previous release's decoded results; "
            "the release-prep pull request sets it with `tst-interop corpus fingerprint` on the previous "
            "release's digests (docs/project/releasing.md, step 2)"])
        self.assertEqual(self.reasons(release=False, pin="")["verdict"], "GO")

    def test_a_baseline_that_held_other_decoded_results_is_no_go(self):
        # Same capture set (the manifest pins match), other digest files: another release's baseline.
        rec = self.reasons(bdigests="f" * 64)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], [
            "corpus: archive corpus-rel compared with the decoded results %s, not the pinned %s; the baseline is "
            "the previous release's digests, `[corpus] expected_baseline_digests_sha256` in "
            "tests/coverage/evidence-archives.toml" % ("f" * 64, BDIG)])
        self.assertEqual(self.reasons(release=False, bdigests="f" * 64)["verdict"], "GO")

    def test_a_row_that_names_no_baseline_results_is_no_go(self):
        rec = self.reasons(bdigests=None)
        self.assertEqual(rec["verdict_reasons"], [
            "corpus: archive corpus-rel records no baseline_digests_sha256; a release corpus row names the "
            "decoded results its baseline held"])
        self.assertIsNone(rec["release_vm"]["corpus"]["baseline_digests_sha256"])

    def test_a_row_that_names_no_results_of_its_own_is_no_go(self):
        rec = self.reasons(digests=None)
        self.assertEqual(rec["verdict_reasons"], [
            "corpus: archive corpus-rel records no digests_sha256; a release corpus row names the decoded "
            "results it wrote, the next release's baseline"])
        self.assertIsNone(rec["release_vm"]["corpus"]["digests_sha256"])


class AcceptanceAppendixTests(unittest.TestCase):
    """Every acceptance of a corpus row and its reason is committed beside the archive table,
    at tests/coverage/corpus-acceptances/<id>.txt, tied to the row by its SHA-256 and by the
    per-kind counts; a release corpus row names one."""

    PATH = "tests/coverage/corpus-acceptances/corpus-rel.txt"
    # A removed capture is one the baseline held and the sweep did not: not one of the files.
    COUNTS = dict(COUNTS, identical=257)

    def rows(self, **corpus):
        corpus.setdefault("new", 1)
        corpus.setdefault("removed", 1)
        return archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=self.COUNTS, **corpus))

    def problems(self, archives, appendices=None):
        """The `archives` problems load_archives reports; "" when it loads."""
        _, root = build(tempfile.mkdtemp(), archives=archives, appendices=appendices)
        with contextlib.redirect_stderr(io.StringIO()) as err:
            try:
                q.load_archives(root)
            except SystemExit as e:
                self.assertEqual(e.code, 1)
                return err.getvalue()
        return ""

    def test_a_row_with_its_appendix_is_go_and_recorded(self):
        rec = collect(release=True, archives=self.rows())
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["corpus"]["acceptances_sha256"], sha256_text(appendix_text(2, 1, 1)))
        # Nothing accepted: the appendix is an empty file, still committed.
        none = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=dict(COUNTS, identical=260,
                                                                                  changed_explained=0)))
        self.assertEqual(collect(release=True, archives=none)["verdict"], "GO")
        self.assertEqual(self.problems(none), "")

    def test_a_release_row_without_an_appendix_is_no_go(self):
        rec = collect(release=True, archives=self.rows(acceptances=None))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], [
            "corpus: archive corpus-rel records no acceptances_sha256; a release corpus row commits its "
            "acceptance appendix at %s" % self.PATH])
        self.assertIsNone(rec["release_vm"]["corpus"]["acceptances_sha256"])
        self.assertEqual(collect(archives=self.rows(acceptances=None))["verdict"], "GO")

    def test_a_named_appendix_that_is_not_committed_is_an_archives_problem(self):
        self.assertIn("corpus-rel: no acceptance appendix at %s" % self.PATH,
                      self.problems(self.rows(), {"corpus-rel": None}))

    def test_an_appendix_path_that_cannot_be_read_is_an_archives_problem(self):
        def problems(make):
            _, root = build(tempfile.mkdtemp(), archives=self.rows(), appendices={"corpus-rel": None})
            path = os.path.join(root, self.PATH)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            make(path)
            try:
                with contextlib.redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit):
                    q.load_archives(root)
            finally:
                if os.path.isfile(path):
                    os.chmod(path, 0o644)
            return err.getvalue()
        self.assertIn("corpus-rel: cannot read the acceptance appendix at %s: Is a directory" % self.PATH,
                      problems(os.mkdir))
        if os.geteuid() != 0:
            def unreadable(path):
                spit(path, appendix_text(2, 1, 1))
                os.chmod(path, 0)
            self.assertIn("corpus-rel: cannot read the acceptance appendix at %s: Permission denied" % self.PATH,
                          problems(unreadable))

    def test_an_edited_appendix_is_an_archives_problem(self):
        text = appendix_text(2, 1, 1)
        edited = text.replace("accepted removed 1", "accepted removed one")
        self.assertIn("corpus-rel: %s has SHA-256 %s, not the row's acceptances_sha256 %s"
                      % (self.PATH, sha256_text(edited), sha256_text(text)),
                      self.problems(self.rows(), {"corpus-rel": edited}))

    def test_an_appendix_is_split_into_lines_at_newlines_only(self):
        # U+2028, U+2029, NEL and a form feed break a line for str.splitlines; the appendix's
        # lines end at "\n" only, and a reason holding any of them is refused, as the corpus
        # tool refuses it.
        good = appendix_text(2, 1, 1)
        for sep in ("\u2028", "\u2029", "\x85", "\x0c"):
            with self.subTest(sep=repr(sep)):
                text = good.replace("accepted removed 1", "accepted%sremoved 1" % sep)
                rows = self.rows(acceptances=sha256_text(text))
                problems = self.problems(rows, {"corpus-rel": text})
                self.assertIn("corpus-rel: %s line 4 is not" % self.PATH, problems)
                self.assertNotIn("line 5", problems)
                self.assertIn("lists 0 removed acceptance(s)", problems)
        # A reason may hold any other character, a non-breaking space or a letter of any script.
        text = good.replace("accepted removed 1", "accepted\u00a0removed \u00e9t\u00e9 1")
        self.assertEqual(self.problems(self.rows(acceptances=sha256_text(text)), {"corpus-rel": text}), "")

    def test_a_reason_the_corpus_tool_refuses_is_an_archives_problem(self):
        # The control characters end at U+001F, run from DEL to U+009F, and a reason is never
        # empty: one appendix per character at each edge of the two ranges.
        good = appendix_text(2, 1, 1)
        for ch in ("\x1f", "\x7f", "\x9f"):
            with self.subTest(ch=repr(ch)):
                text = good.replace("accepted removed 1", "accepted%sremoved 1" % ch)
                self.assertIn("corpus-rel: %s line 4 is not" % self.PATH,
                              self.problems(self.rows(acceptances=sha256_text(text)), {"corpus-rel": text}))
        for ch in ("\x20", "\x7e", "\xa0"):
            with self.subTest(ch=repr(ch)):
                text = good.replace("accepted removed 1", "accepted%sremoved 1" % ch)
                self.assertEqual(self.problems(self.rows(acceptances=sha256_text(text)), {"corpus-rel": text}), "")
        text = good.replace(" accepted removed 1\n", " \n")
        self.assertIn("corpus-rel: %s line 4 is not" % self.PATH,
                      self.problems(self.rows(acceptances=sha256_text(text)), {"corpus-rel": text}))

    def test_a_reason_of_white_space_only_is_an_archives_problem(self):
        # The corpus tool trims a reason before it judges it empty (Unicode White_Space).
        good = appendix_text(2, 1, 1)
        for reason in ("   ", "\u00a0", "\u3000 \u2003"):
            with self.subTest(reason=repr(reason)):
                text = good.replace(" accepted removed 1\n", " %s\n" % reason)
                self.assertIn("corpus-rel: %s line 4 is not" % self.PATH,
                              self.problems(self.rows(acceptances=sha256_text(text)), {"corpus-rel": text}))
        # White space around a reason is kept, as the tool keeps it.
        text = good.replace(" accepted removed 1\n", " \u00a0accepted removed 1 \n")
        self.assertEqual(self.problems(self.rows(acceptances=sha256_text(text)), {"corpus-rel": text}), "")

    def test_an_appendix_whose_counts_are_not_the_rows_is_an_archives_problem(self):
        for text, want in ((appendix_text(1, 1, 1), "lists 1 changed acceptance(s); the row's changed_explained is 2"),
                           (appendix_text(2, 0, 1), "lists 0 new acceptance(s); the row's new_explained is 1"),
                           (appendix_text(2, 1, 2), "lists 2 removed acceptance(s); the row's removed_explained is 1")):
            with self.subTest(want=want):
                self.assertIn("corpus-rel: %s %s" % (self.PATH, want), self.problems(self.rows(acceptances=text)))
        # A count the row does not carry is 0.
        self.assertIn("corpus-rel: %s lists 1 removed acceptance(s); the row's removed_explained is 0" % self.PATH,
                      self.problems(self.rows(removed=None, acceptances=appendix_text(2, 1, 1))))

    def test_a_line_that_is_not_an_acceptance_is_an_archives_problem(self):
        sha = "1a" * 32
        for line in ("changed %s\n" % sha, "renamed %s why\n" % sha, "changed %s why" % sha,
                     "changed %s why\tnot\n" % sha, "changed %s why\r\n" % sha, "changed abc why\n",
                     "changed %s why\n" % sha.upper()):
            with self.subTest(line=line):
                self.assertIn("corpus-rel: %s line 1 is not `<changed|new|removed> <64-hex sha> <reason>`" % self.PATH,
                              self.problems(self.rows(new=None, removed=None, acceptances=line)))

    def test_an_appendix_that_is_not_utf8_is_an_archives_problem(self):
        _, root = build(tempfile.mkdtemp(), archives=self.rows(new=None, removed=None, acceptances="d" * 64))
        os.makedirs(os.path.dirname(os.path.join(root, self.PATH)), exist_ok=True)
        with open(os.path.join(root, self.PATH), "wb") as f:
            f.write(b"changed " + b"1" * 64 + b" \xff\n")
        with open(os.path.join(root, self.PATH), "rb") as f:
            text_sha = hashlib.sha256(f.read()).hexdigest()
        with open(os.path.join(root, "tests/coverage/evidence-archives.toml")) as f:
            table = f.read().replace("d" * 64, text_sha)
        put(os.path.join(root, "tests/coverage/evidence-archives.toml"), table)
        with contextlib.redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit):
            q.load_archives(root)
        self.assertIn("corpus-rel: %s is not UTF-8" % self.PATH, err.getvalue())

    def test_an_id_that_names_an_appendix_is_a_plain_file_name(self):
        rows = archives_toml(archive_row("a/b", "corpus", SHA, counts=COUNTS))
        self.assertIn("a/b: an archive id that names an acceptance appendix is a plain file name",
                      self.problems(rows, {"a/b": None}))
        # Nor a hidden one.
        rows = archives_toml(archive_row(".hidden", "corpus", SHA, counts=COUNTS))
        self.assertIn(".hidden: an archive id that names an acceptance appendix is a plain file name",
                      self.problems(rows, {".hidden": None}))


class CorpusProducerTests(unittest.TestCase):
    """A release corpus row was swept and replayed by the build of the tree it names: the
    corpus tool's results from another build never qualify."""

    def rows(self, tree=SHA, **corpus):
        return archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", tree, counts=COUNTS, **corpus))

    def test_a_row_produced_by_its_trees_build_is_go_and_recorded(self):
        rec = collect(release=True, archives=self.rows())
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["corpus"]["producer_commit"], SHA)

    def test_a_row_that_names_no_producer_is_no_go(self):
        rec = collect(release=True, archives=self.rows(producer=None))
        self.assertEqual(rec["verdict_reasons"], [
            "corpus: archive corpus-rel names no producer_commit; a release corpus row names the build that "
            "swept and replayed it"])
        self.assertIsNone(rec["release_vm"]["corpus"]["producer_commit"])

    def test_a_row_produced_by_another_build_is_no_go(self):
        for producer in ("f" * 40, "unknown"):
            with self.subTest(producer=producer):
                rec = collect(release=True, archives=self.rows(producer=producer))
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(rec["verdict_reasons"], [
                    "corpus: archive corpus-rel was produced by the build of %s, not of its tree %s; a corpus "
                    "result from another build never qualifies" % (producer, SHA)])
                self.assertEqual(collect(archives=self.rows(producer=producer))["verdict"], "GO")

    def test_the_producer_is_the_corpus_rows_own_tree_not_the_soaks(self):
        # The corpus ran on an earlier tree the qualified commit differs from in release documents only.
        with mock.patch.object(q, "changed_paths", return_value=[]), \
                mock.patch.object(q, "changed_release_documents", return_value=["CHANGELOG.md"]), \
                mock.patch.object(q, "admitted_changes", return_value={"changed_generators": [], "version_sweep": None}):
            ok = collect(release=True, archives=self.rows(tree=OLD_TREE))
            soaks = collect(release=True, archives=self.rows(tree=OLD_TREE, producer=SHA))
        self.assertEqual(ok["verdict"], "GO", ok["verdict_reasons"])
        self.assertEqual(soaks["verdict_reasons"], [
            "corpus: archive corpus-rel was produced by the build of %s, not of its tree %s; a corpus result "
            "from another build never qualifies" % (SHA, OLD_TREE)])


class AdvisoryDbPinTests(unittest.TestCase):
    REASON = "advisory-db pin not set at the freeze"

    def test_an_empty_pin_is_no_go_in_release_mode(self):
        rec = collect(release=True, archives=RELEASE_OK, pin=PIN_EMPTY)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], [self.REASON])

    def test_a_missing_pin_file_is_not_set(self):
        rec = collect(release=True, archives=RELEASE_OK, pin=None)
        self.assertEqual(rec["verdict_reasons"], [self.REASON])

    def test_a_set_pin_gives_no_such_reason(self):
        rec = collect(release=True, archives=RELEASE_OK, pin=PIN_SET)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def test_a_pin_that_is_not_40_hex_is_no_go_in_release_mode(self):
        rec = collect(release=True, archives=RELEASE_OK, pin='rev = "abc123"\n')
        self.assertEqual(rec["verdict_reasons"], ["advisory-db pin 'abc123' is not a 40-hex commit"])

    def test_a_pin_file_that_is_not_toml_is_no_go_in_release_mode(self):
        rec = collect(release=True, archives=RELEASE_OK, pin='rev = "\n')
        self.assertEqual(rec["verdict_reasons"], ["advisory-db pin file is not valid TOML"])

    def test_outside_release_mode_the_pin_is_not_read(self):
        for pin in (PIN_EMPTY, None, 'rev = "abc123"\n', 'rev = "\n'):
            rec = collect(pin=pin)
            self.assertEqual(rec["verdict"], "GO", (pin, rec["verdict_reasons"]))


class SoakRequirementTests(unittest.TestCase):
    def load(self, text):
        with tempfile.TemporaryDirectory() as d:
            put_archives(d, text)
            return q.load_archives(d)

    def test_load_archives_returns_the_required_duration(self):
        rows, expected_files, required, pin = self.load(RELEASE_OK)
        self.assertEqual(required, 172800)

    def test_parse_soak_requirement_is_none_without_the_table(self):
        self.assertIsNone(q.parse_soak_requirement("schema_version = 0\n[corpus]\nexpected_files = 1\n"))

    def test_load_archives_dies_on_a_missing_or_malformed_requirement(self):
        for bad in ("", "0", "true", '"172800"', "-1"):
            with self.subTest(bad=bad):
                text = (RELEASE_OK.replace("[soak]\nrequired_duration_s = 172800\n", "") if bad == ""
                        else RELEASE_OK.replace("required_duration_s = 172800", "required_duration_s = " + bad))
                with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                    self.load(text)
                self.assertEqual(e.exception.code, 1)
                self.assertIn("[soak] required_duration_s is required, an integer above 0", err.getvalue())


class ArchTests(unittest.TestCase):
    def load(self, text):
        with tempfile.TemporaryDirectory() as d:
            put_archives(d, text)
            return q.load_archives(d)

    def test_arch_is_kept_on_soak_and_stress_rows(self):
        rows = archives_toml(archive_row("soak-arm", "soak", SHA, legs=FIVE, arch="aarch64"),
                             archive_row("stress-arm", "stress", SHA, arch="aarch64"),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        loaded, *_ = self.load(rows)
        self.assertEqual([r.get("arch") for r in loaded], ["aarch64", "aarch64", None])

    def test_arch_is_validated(self):
        for row, msg in ((archive_row("soak-bad", "soak", SHA, legs=FIVE, arch="arm64"),
                          "soak-bad: arch must be one of x86_64, aarch64"),
                         (archive_row("corpus-bad", "corpus", SHA, counts=COUNTS, arch="x86_64"),
                          "corpus-bad: arch belongs to soak and stress rows only")):
            with self.subTest(msg=msg):
                with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                    self.load(archives_toml(row))
                self.assertEqual(e.exception.code, 1)
                self.assertIn(msg, err.getvalue())

    def test_a_soak_or_stress_row_from_2026_11_04_must_name_its_arch(self):
        for kind, extra in (("soak", {"legs": FIVE}), ("stress", {})):
            with self.subTest(kind=kind):
                row = archive_row("new-" + kind, kind, SHA, date="2026-11-04", **extra)
                with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                    self.load(archives_toml(row))
                self.assertEqual(e.exception.code, 1)
                self.assertIn("new-%s: a soak or stress row dated 2026-11-04 or later must name its arch "
                              "(x86_64, aarch64)" % kind, err.getvalue())
                loaded, *_ = self.load(archives_toml(
                    archive_row("new-" + kind, kind, SHA, date="2026-11-04", arch="x86_64", **extra)))
                self.assertEqual(loaded[0]["arch"], "x86_64")
        # An older row keeps the x86_64 default, and a corpus row never carries arch.
        loaded, *_ = self.load(archives_toml(archive_row("old", "soak", SHA, legs=FIVE, date="2026-11-03"),
                                             archive_row("c", "corpus", SHA, date="2026-11-05", counts=COUNTS)))
        self.assertEqual([r.get("arch") for r in loaded], [None, None])

    def test_soak_desc_and_block_name_the_arch_only_when_present(self):
        self.assertTrue(q._soak_desc(dict(ROW, arch="aarch64", legs=["srt"])).endswith(", legs srt, aarch64)"))
        self.assertTrue(q._soak_desc(dict(ROW, legs=["srt"])).endswith(", legs srt)"))


def toml_rows(*rows):
    """The archive table holding `rows`, each a dict of a row's keys (JSON values are TOML values here)."""
    return archives_toml(*("\n[[archive]]\n" + "".join("%s = %s\n" % (k, json.dumps(v)) for k, v in r.items())
                           for r in rows))


SOAK_ROW = dict(id="s", kind="soak", tree=SHA, overall_pass=True, note="n", date="2026-10-18",
                expected_duration_s=172800, legs=list(FIVE))
CORPUS_ROW = dict(id="c", kind="corpus", tree=SHA, overall_pass=True, note="n", date="2026-10-18", **COUNTS)


class EmittedKeyTests(unittest.TestCase):
    """The keys the two row emitters write (`tst-interop report soak-row`, `corpus report
    --archive-row`): typed, each on its own kind of row, and a row's date is its completion time's."""

    def problems(self, *rows):
        return q.validate_archives(q.parse_archives(toml_rows(*rows)))

    def load(self, text):
        with tempfile.TemporaryDirectory() as d:
            put_archives(d, text)
            return q.load_archives(d)

    def test_well_formed_keys_validate(self):
        for row in (dict(SOAK_ROW, judge_commit=SHA, release_profile=True),
                    dict(SOAK_ROW, judge_commit="unknown", release_profile=False),
                    dict(SOAK_ROW, completed_utc="2026-10-18T23:59:59Z"),
                    dict(CORPUS_ROW, digests_sha256="9" * 64, baseline_digests_sha256="a" * 64,
                         removed_explained=0, producer_commit=SHA, completed_utc="2026-10-18T00:00:00Z")):
            with self.subTest(row=row):
                self.assertEqual(self.problems(row), [])

    def test_a_time_or_date_is_written_in_ascii_digits_and_has_a_year_after_0(self):
        # One rule with the corpus tool's and the soak judge's time checks.
        for t in ("\uff12\uff10\uff12\uff16-12-20T10:00:00Z", "\u0662\u0660\u0662\u0666-12-20T10:00:00Z",
                  "2026-12-20T1\u0660:00:00Z", "0000-01-01T00:00:00Z"):
            with self.subTest(t=t):
                self.assertFalse(q._is_utc_time(t))
                self.assertIn("s: completed_utc must be a UTC time YYYY-MM-DDTHH:MM:SSZ",
                              self.problems(dict(SOAK_ROW, completed_utc=t)))
        self.assertTrue(q._is_utc_time("0001-01-01T00:00:00Z"))
        waiver = dict(verdicts=["srt"], reason="r", reviewer="w", date="2026-10-19", fixed_in="0.11.0")
        failed = dict(SOAK_ROW, overall_pass=False)
        self.assertEqual(q.validate_archives([dict(failed, waiver=waiver)]), [])
        for d in ("\uff12\uff10\uff12\uff16-10-18", "\u0662\u0660\u0662\u0666-10-18", "2026-1\u0660-18"):
            with self.subTest(d=d):
                self.assertIn("s: note and a YYYY-MM-DD date are required", self.problems(dict(SOAK_ROW, date=d)))
                self.assertEqual(q.validate_archives([dict(failed, waiver=dict(waiver, date=d))]), [
                    "s: waiver needs verdicts, reason, reviewer, date and fixed_in"])

    def test_unchanged_decoded_results_with_an_acceptance_are_refused(self):
        # An accepted change, new or removed capture always changes the decoded results, so a
        # row whose two fingerprints agree while it counts an acceptance was edited by hand.
        same = dict(CORPUS_ROW, digests_sha256="9" * 64, baseline_digests_sha256="9" * 64)
        none = dict(same, identical=260, changed_explained=0)
        self.assertEqual(self.problems(none), [])
        self.assertEqual(self.problems(dict(none, new_explained=0, removed_explained=0)), [])
        for row, n in ((same, 2), (dict(none, new_explained=1), 1), (dict(none, removed_explained=3), 3)):
            with self.subTest(n=n):
                self.assertEqual(self.problems(row), [
                    "c: digests_sha256 is baseline_digests_sha256 while the row counts %d acceptance(s); an "
                    "accepted change, new or removed capture always changes the decoded results" % n])
        # Either fingerprint absent, or the two different: nothing to compare.
        self.assertEqual(self.problems(dict(same, digests_sha256="8" * 64)), [])
        del same["baseline_digests_sha256"]
        self.assertEqual(self.problems(same), [])

    def test_a_malformed_key_is_named(self):
        for row, want in (
                (dict(SOAK_ROW, judge_commit="abc"), "s: judge_commit must be a 40-hex commit or unknown"),
                (dict(SOAK_ROW, judge_commit=SHA.upper()), "s: judge_commit must be a 40-hex commit or unknown"),
                (dict(SOAK_ROW, release_profile="true"), "s: release_profile must be true or false"),
                (dict(SOAK_ROW, release_profile=1), "s: release_profile must be true or false"),
                (dict(SOAK_ROW, completed_utc="2026-10-18 23:59:59"),
                 "s: completed_utc must be a UTC time YYYY-MM-DDTHH:MM:SSZ"),
                (dict(SOAK_ROW, completed_utc="2026-10-18T24:00:00Z"),
                 "s: completed_utc must be a UTC time YYYY-MM-DDTHH:MM:SSZ"),
                (dict(SOAK_ROW, completed_utc=20261018), "s: completed_utc must be a UTC time YYYY-MM-DDTHH:MM:SSZ"),
                (dict(CORPUS_ROW, digests_sha256="ABC"), "c: digests_sha256 must be 64 lowercase hex characters"),
                (dict(CORPUS_ROW, baseline_digests_sha256="9" * 63),
                 "c: baseline_digests_sha256 must be 64 lowercase hex characters"),
                (dict(CORPUS_ROW, removed_explained=-1), "c: removed_explained must be an integer, 0 or more"),
                (dict(CORPUS_ROW, removed_explained=True), "c: removed_explained must be an integer, 0 or more"),
                (dict(CORPUS_ROW, producer_commit="HEAD"), "c: producer_commit must be a 40-hex commit or unknown")):
            with self.subTest(want=want):
                self.assertIn(want, self.problems(row))

    def test_each_key_belongs_to_its_own_kind_of_row(self):
        for row, want in (
                (dict(CORPUS_ROW, judge_commit=SHA), "c: judge_commit belongs to soak rows only"),
                (dict(CORPUS_ROW, release_profile=True), "c: release_profile belongs to soak rows only"),
                (dict(SOAK_ROW, digests_sha256="9" * 64), "s: digests_sha256 belongs to corpus rows only"),
                (dict(SOAK_ROW, baseline_digests_sha256="9" * 64),
                 "s: baseline_digests_sha256 belongs to corpus rows only"),
                (dict(SOAK_ROW, removed_explained=0), "s: removed_explained belongs to corpus rows only"),
                (dict(SOAK_ROW, producer_commit=SHA), "s: producer_commit belongs to corpus rows only"),
                (dict(id="t", kind="stress", tree=SHA, overall_pass=True, note="n", date="2026-10-18",
                      completed_utc="2026-10-18T01:00:00Z"),
                 "t: completed_utc belongs to soak and corpus rows only")):
            with self.subTest(want=want):
                self.assertIn(want, self.problems(row))

    def test_a_row_is_dated_by_the_utc_day_its_run_completed(self):
        for kind_row in (SOAK_ROW, CORPUS_ROW):
            with self.subTest(kind=kind_row["kind"]):
                self.assertEqual(self.problems(dict(kind_row, completed_utc="2026-10-18T00:00:00Z")), [])
                self.assertIn("%s: date 2026-10-18 is not the date of completed_utc 2026-10-19T00:00:01Z"
                              % kind_row["id"],
                              self.problems(dict(kind_row, completed_utc="2026-10-19T00:00:01Z")))
        # A hand-typed row for a stopped run has no completion time; its date stands alone.
        self.assertEqual(self.problems(SOAK_ROW), [])

    def test_load_archives_keeps_the_emitted_keys(self):
        soak = dict(SOAK_ROW, judge_commit=SHA, release_profile=True, completed_utc="2026-10-18T01:02:03Z")
        corpus = dict(CORPUS_ROW, id="c2", digests_sha256="9" * 64, baseline_digests_sha256="a" * 64,
                      removed_explained=3, producer_commit=SHA, completed_utc="2026-10-18T04:05:06Z")
        loaded, *_ = self.load(toml_rows(soak, corpus))
        for got, want in zip(loaded, (soak, corpus)):
            self.assertEqual({k: got[k] for k in want}, want)
        # A row without them gains none.
        loaded, *_ = self.load(toml_rows(SOAK_ROW))
        self.assertFalse(set(loaded[0]) & {"judge_commit", "release_profile", "completed_utc"})

    def test_the_baseline_digests_pin_is_empty_or_64_hex(self):
        line = 'expected_baseline_digests_sha256 = "%s"\n' % BDIG
        self.assertIn(line, archives_toml())
        _, _, _, pins = self.load(archives_toml())
        self.assertEqual(pins, (PIN, BASELINE, BDIG))
        _, _, _, pins = self.load(archives_toml().replace(line, 'expected_baseline_digests_sha256 = ""\n'))
        self.assertEqual(pins[2], "")
        for text in (archives_toml().replace(line, ""),
                     archives_toml().replace(line, 'expected_baseline_digests_sha256 = "xyz"\n'),
                     archives_toml().replace(line, "expected_baseline_digests_sha256 = 0\n")):
            with self.subTest(text=text):
                with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                    self.load(text)
                self.assertEqual(e.exception.code, 1)
                self.assertIn('[corpus] expected_baseline_digests_sha256 is required, "" or 64 lowercase hex '
                              'characters', err.getvalue())



class ArchiveDateTests(unittest.TestCase):
    """The table is judged newest first by `date`, and on one date by file order: so on one
    date, rows of one kind that both record when their run completed are in that order, and
    no row is dated after the current UTC day."""

    TODAY = "2026-12-20"

    def problems(self, *rows):
        with mock.patch.object(q, "_utc_today", return_value=self.TODAY):
            return q.validate_archives(q.parse_archives(toml_rows(*rows)))

    @staticmethod
    def soak(i, completed=None, date="2026-12-19", **keys):
        row = dict(SOAK_ROW, id=i, date=date, arch="x86_64", **keys)
        if completed:
            row["completed_utc"] = "%sT%sZ" % (date, completed)
        return row

    def test_rows_of_one_date_in_the_order_their_runs_completed_validate(self):
        self.assertEqual(self.problems(self.soak("a", "10:00:00"), self.soak("b", "20:00:00")), [])
        # The same second: the file's order settles it.
        self.assertEqual(self.problems(self.soak("a", "10:00:00"), self.soak("b", "10:00:00")), [])

    def test_a_row_above_a_later_run_of_its_kind_on_its_date_is_refused(self):
        late, early = self.soak("late", "20:00:00", overall_pass=False), self.soak("early", "10:00:00")
        self.assertEqual(self.problems(late, early), [
            "early: completed_utc 2026-12-19T10:00:00Z is before that of late above it on the same date "
            "(2026-12-19T20:00:00Z); rows of one date are in the order their runs completed"])
        # Against the latest above it, not only the row just above it.
        self.assertEqual(len(self.problems(late, self.soak("mid", "15:00:00", date="2026-12-19"), early)), 2)

    def test_the_order_is_kept_per_kind_and_per_arch_and_only_where_both_times_are_known(self):
        late, early = self.soak("late", "20:00:00"), self.soak("early", "10:00:00")
        for rows in ((late, dict(early, arch="aarch64")),
                     (dict(late, arch="aarch64"), early),
                     (late, dict(CORPUS_ROW, id="c", date="2026-12-19", completed_utc="2026-12-19T10:00:00Z")),
                     (late, dict(early, date="2026-12-18", completed_utc="2026-12-18T10:00:00Z")),
                     (late, self.soak("untimed")),
                     (self.soak("untimed"), late)):
            with self.subTest(rows=[r["id"] for r in rows]):
                self.assertEqual(self.problems(*rows), [])
        # A soak without an arch (one dated before arch was required) is an x86_64 soak, as
        # the gate reads it.
        old = self.soak("late", "20:00:00", date="2026-11-01")
        del old["arch"]
        self.assertEqual(self.problems(old, self.soak("early", "10:00:00", date="2026-11-01")), [
            "early: completed_utc 2026-11-01T10:00:00Z is before that of late above it on the same date "
            "(2026-11-01T20:00:00Z); rows of one date are in the order their runs completed"])

    def test_a_row_dated_after_the_current_utc_day_is_refused(self):
        self.assertEqual(self.problems(self.soak("today", "23:59:59", date=self.TODAY)), [])
        self.assertEqual(self.problems(self.soak("typo", date="2027-12-20")), [
            "typo: date 2027-12-20 is after the current UTC day %s" % self.TODAY])
        self.assertEqual(self.problems(dict(CORPUS_ROW, date="2026-12-21")), [
            "c: date 2026-12-21 is after the current UTC day %s" % self.TODAY])
        self.assertIn("typo: completed_utc 2027-12-20T10:00:00Z is after the current UTC day %s" % self.TODAY,
                      self.problems(self.soak("typo", "10:00:00", date="2027-12-20")))

    def test_the_current_utc_day_is_the_clocks(self):
        with mock.patch.object(q.datetime, "datetime", wraps=q.datetime.datetime) as dt:
            dt.now.return_value = q.datetime.datetime(2026, 12, 20, 23, 30, tzinfo=q.datetime.timezone.utc)
            self.assertEqual(q._utc_today(), "2026-12-20")
            dt.now.assert_called_once_with(q.datetime.timezone.utc)


class ReleaseModeTests(unittest.TestCase):
    def arm_rows(self, arm_pass=True, with_x86=True):
        rows = []
        if with_x86:
            rows.append(archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01"))
        rows.append(archive_row("soak-arm", "soak", SHA, legs=FIVE, arch="aarch64", date="2026-11-02",
                                overall_pass=arm_pass))
        rows.append(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        return archives_toml(*rows)

    def test_an_arm_row_is_never_the_x86_release_soak_and_is_judged_beside_it(self):
        rec = collect(release=True, archives=self.arm_rows())
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-x86")
        self.assertEqual(rec["release_vm"]["arm_soak"]["id"], "soak-arm")
        self.assertIs(rec["release_vm"]["arm_soak_gates"], True)

    def test_a_failed_arm_row_is_recorded_and_is_a_reason(self):
        rec = collect(release=True, archives=self.arm_rows(arm_pass=False))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIs(rec["release_vm"]["arm_soak"]["overall_pass"], False)
        self.assertEqual(rec["verdict_reasons"], ["soak (aarch64): archive soak-arm recorded overall_pass=false"])

    def test_gate_line_and_archive_list_carry_the_arm_verdict_and_arch(self):
        for passed, word in ((True, "PASS"), (False, "FAIL")):
            with self.subTest(passed=passed):
                text = q.render_block(collect(release=True, archives=self.arm_rows(arm_pass=passed)))
                self.assertIn("; arm64 soak soak-arm (tree %s, 259200 s, legs srt, rist, rtsp-publish, "
                              "rtsp-publish-es, whep, %s) (gating, as the x86_64 soak)." % (SHA[:12], word), text)
                self.assertIn("- `soak-arm` (soak, aarch64, 2026-11-02, tree", text)
                self.assertIn("`overall_pass=%s`" % str(passed).lower(), text)

    def test_gate_line_says_none_without_an_arm_row(self):
        rec = collect(release=True, archives=RELEASE_OK, arm=False)
        self.assertIn("corpus corpus-rel (PASS); arm64 soak none (gating, as the x86_64 soak).", q.render_block(rec))

    def test_the_newer_of_two_arm_rows_is_judged_even_when_it_failed(self):
        rows = archives_toml(archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01"),
                             archive_row("soak-arm-1", "soak", SHA, legs=FIVE, arch="aarch64", date="2026-11-02"),
                             archive_row("soak-arm-2", "soak", SHA, legs=FIVE, arch="aarch64", date="2026-11-03",
                                         overall_pass=False),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["release_vm"]["arm_soak"]["id"], "soak-arm-2")
        self.assertEqual(rec["verdict_reasons"], ["soak (aarch64): archive soak-arm-2 recorded overall_pass=false"])

    def test_an_arm_row_on_a_non_equivalent_tree_is_superseded(self):
        rows = archives_toml(archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01"),
                             archive_row("soak-arm", "soak", OLD_TREE, legs=FIVE, arch="aarch64", date="2026-11-02"),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        with mock.patch.object(q, "changed_paths", return_value=["crates/tst-core/src/lib.rs"]):
            rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["release_vm"]["arm_soak"]["changed_paths"], 1)
        self.assertEqual(rec["verdict_reasons"], [
            "soak (aarch64): archive soak-arm is superseded by 1 changed path(s) outside the release documents"])

    def test_outside_release_mode_there_is_no_arm_soak_key(self):
        self.assertNotIn("arm_soak", collect(archives=self.arm_rows())["release_vm"])

    def test_only_an_arm_row_means_no_release_soak(self):
        rec = collect(release=True, archives=self.arm_rows(with_x86=False))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: no release soak archive for this tree (%s)" % SHA[:12], rec["verdict_reasons"])

    def test_mid_cycle_record_is_go_without_a_soak(self):
        rec = collect()
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertIs(rec["release_vm"]["release_mode"], False)
        self.assertEqual(rec["release_vm"]["reasons"], [])
        with mock.patch.object(q, "changed_paths", side_effect=AssertionError("git called")):
            rec = collect(archives=NO_SOAK)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertIsNone(rec["release_vm"]["soak"])

    def test_release_mode_requires_a_soak_archive_for_the_tree(self):
        rec = collect(release=True, archives=NO_SOAK)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: no release soak archive for this tree (%s)" % SHA[:12], rec["verdict_reasons"])

    def test_release_mode_requires_the_five_soak_legs(self):
        corpus = archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)
        for legs in (None, [l for l in FIVE if l != "whep"]):
            rec = collect(release=True, archives=archives_toml(
                archive_row("soak-rel", "soak", SHA, legs=legs), corpus))
            self.assertEqual(rec["verdict"], "NO-GO")
            self.assertTrue(any(r.startswith("soak: archive soak-rel ran legs") and "needs" in r
                                for r in rec["verdict_reasons"]), rec["verdict_reasons"])
        rec = collect(release=True, archives=archives_toml(
            archive_row("soak-rel", "soak", SHA, legs=FIVE), corpus))
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["legs"], list(FIVE))
        self.assertIn("legs srt, rist, rtsp-publish, rtsp-publish-es, whep", q.render_block(rec))

    def test_release_mode_passes_with_matching_soak_and_corpus(self):
        with mock.patch.object(q, "changed_paths", side_effect=AssertionError("git called")):
            rec = collect(release=True, archives=RELEASE_OK)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertIs(rec["release_vm"]["release_mode"], True)
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-rel")
        self.assertEqual(rec["release_vm"]["corpus"]["id"], "corpus-rel")
        self.assertEqual(rec["release_vm"]["reasons"], [])

    def test_release_mode_accepts_a_soaked_tree_with_only_doc_changes_since(self):
        with mock.patch.object(q, "changed_paths", return_value=[]) as cp, \
                mock.patch.object(q, "changed_release_documents", return_value=["CHANGELOG.md"]) as cd, \
                mock.patch.object(q, "admitted_changes", return_value={"changed_generators": [], "version_sweep": None}) as ad:
            rec = collect(release=True, archives=SOAKED_EARLIER)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(cp.call_args.args[1:], (OLD_TREE, SHA))
        self.assertEqual(cd.call_args.args[1:], (OLD_TREE, SHA))
        self.assertEqual(ad.call_args.args[1:], (OLD_TREE, SHA))
        self.assertEqual(rec["release_vm"]["soak"]["changed_paths"], 0)
        self.assertEqual(rec["release_vm"]["soak"]["equivalence"]["changed_release_documents"], ["CHANGELOG.md"])

    def test_release_mode_rejects_a_soaked_tree_with_code_changes_since(self):
        with mock.patch.object(q, "changed_paths", return_value=["crates/tst-core/src/lib.rs"]):
            rec = collect(release=True, archives=SOAKED_EARLIER)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn(
            "soak: archive soak-rel is superseded by 1 changed path(s) outside the release documents",
            rec["verdict_reasons"])

    def test_release_mode_rejects_a_failed_or_short_soak(self):
        failed = archives_toml(archive_row("soak-rel", "soak", SHA, overall_pass=False, legs=FIVE),
                               archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=failed)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: archive soak-rel recorded overall_pass=false", rec["verdict_reasons"])
        short = archives_toml(archive_row("soak-rel", "soak", SHA, duration=3600, legs=FIVE),
                              archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=short)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: archive soak-rel declares 3600 s, below the required 172800", rec["verdict_reasons"])

    def test_release_mode_is_no_go_for_a_pass_contradicting_its_counts(self):
        for field in ("parse_failures", "invariant_failures", "replay_failed"):
            with self.subTest(field=field):
                toml = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                                     archive_row("corpus-rel", "corpus", SHA, counts=dict(COUNTS, **{field: 1})))
                with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()) as err:
                    collect(release=True, archives=toml)
                self.assertIn(field, err.getvalue())
                rows = q.parse_archives(toml)
                gate = q.release_vm("/nonexistent", SHA, rows, True, COUNTS["files"], 172800)
                self.assertTrue(any(("failed replay" if field == "replay_failed" else field) in r
                                    for r in gate["reasons"]),
                                gate["reasons"])

    def test_release_mode_requires_the_corpus_archive(self):
        rec = collect(release=True, archives=archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE)))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("corpus: no corpus archive on a tree equivalent to the qualified commit %s" % SHA[:12], rec["verdict_reasons"])
        failed = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                               archive_row("corpus-rel", "corpus", SHA, overall_pass=False))
        rec = collect(release=True, archives=failed)
        self.assertIn("corpus: archive corpus-rel recorded overall_pass=false", rec["verdict_reasons"])

    def test_release_mode_requires_the_counts_on_the_cited_corpus_row(self):
        bare = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA))
        rec = collect(release=True, archives=bare)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("corpus: archive corpus-rel records no counts; the release gate needs the "
                      "eight the corpus tool's archive row carries", rec["verdict_reasons"])
        # A legacy row without counts stays valid for a tree no release cites.
        self.assertEqual(q.validate_archives(q.parse_archives(bare)), [])
        mid = collect(archives=bare)
        self.assertEqual(mid["verdict"], "GO", mid["verdict_reasons"])

    def test_unresolvable_soak_tree_is_no_go(self):
        with mock.patch.object(q, "changed_paths", side_effect=q.QualificationError("fatal: bad object")):
            rec = collect(release=True, archives=SOAKED_EARLIER)
            self.assertEqual(rec["verdict"], "NO-GO")
            self.assertIn("soak: git could not resolve %s: fatal: bad object" % OLD_TREE, rec["verdict_reasons"])
            mid = collect(archives=SOAKED_EARLIER)
        self.assertEqual(mid["verdict"], "GO", mid["verdict_reasons"])
        self.assertEqual(mid["release_vm"]["reasons"], [])

    def test_changed_paths_runs_git(self):
        with tempfile.TemporaryDirectory() as d:
            git(d, "init", "-q", "-b", "main")
            spit(os.path.join(d, "README"), "a\n")
            git(d, "add", "README")
            git(d, "commit", "-q", "-m", "A")
            a = git(d, "rev-parse", "HEAD")
            os.makedirs(os.path.join(d, "crates"))
            spit(os.path.join(d, "crates/x.rs"), "fn x() {}\n")
            git(d, "add", "crates/x.rs")
            git(d, "commit", "-q", "-m", "B")
            b = git(d, "rev-parse", "HEAD")
            git(d, "checkout", "-q", a)
            os.makedirs(os.path.join(d, "docs"))
            spit(os.path.join(d, "docs/y.md"), "y\n")
            git(d, "add", "docs/y.md")
            git(d, "commit", "-q", "-m", "C")
            c = git(d, "rev-parse", "HEAD")
            self.assertEqual(q.changed_paths(d, a, b), ["crates/x.rs"])
            self.assertEqual(q.changed_paths(d, a, c), [])
            with self.assertRaises(q.QualificationError) as e:
                q.changed_paths(d, "f" * 40, b)
            self.assertIn("bad object", str(e.exception))

    def test_changed_paths_compares_the_whole_tree(self):
        with tempfile.TemporaryDirectory() as d:
            git(d, "init", "-q", "-b", "main")
            for f in ("Cargo.lock", "rust-toolchain.toml", "CHANGELOG.md"):
                spit(os.path.join(d, f), "1\n")
            os.makedirs(os.path.join(d, "docs"))
            spit(os.path.join(d, "docs/p.md"), "1\n")
            git(d, "add", ".")
            git(d, "commit", "-q", "-m", "A")
            a = git(d, "rev-parse", "HEAD")

            def commit_change(f, text="2\n"):
                git(d, "checkout", "-q", a)
                os.makedirs(os.path.dirname(os.path.join(d, f)) or d, exist_ok=True)
                spit(os.path.join(d, f), text)
                git(d, "add", f)
                git(d, "commit", "-q", "-m", "x")
                return git(d, "rev-parse", "HEAD")
            self.assertEqual(q.changed_paths(d, a, commit_change("Cargo.lock")), ["Cargo.lock"])
            self.assertEqual(q.changed_paths(d, a, commit_change("rust-toolchain.toml")),
                             ["rust-toolchain.toml"])
            self.assertEqual(q.changed_paths(d, a, commit_change("CHANGELOG.md")), [])
            self.assertEqual(q.changed_paths(d, a, commit_change("docs/p.md")), [])
            self.assertEqual(q.changed_paths(d, a, commit_change("tests/coverage/evidence-archives.toml")), [])
            git(d, "checkout", "-q", a)
            git(d, "update-index", "--add", "--cacheinfo", "160000,%s,vendor/sub" % a)
            git(d, "commit", "-q", "-m", "gitlink")
            self.assertEqual(q.changed_paths(d, a, git(d, "rev-parse", "HEAD")), ["vendor/sub"])

    SWEEP_BASE = {
        "Cargo.toml": '[workspace]\nmembers = ["a"]\n\n[workspace.package]\nversion      = "1.2.0"\n',
        "a/Cargo.toml": ('[package]\nname = "a"\nversion.workspace = true\n\n[dependencies]\n'
                         'b   = { path = "../b", version = "1.2.0" }\next = "1.2.0"\n'),
        "Cargo.lock": ('version = 4\n\n[[package]]\nname = "a"\nversion = "1.2.0"\n\n[[package]]\nname = "ext"\n'
                       'version = "1.2.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n'),
        "m/Cargo.toml": '[package]\nname = "m"\nversion = "1.2.0+3.6.7"\n',
        "pyproject.toml": '[project]\nname = "p"\nversion = "1.2.0"\n',
        "src/lib.rs": "pub const TST_VERSION_MINOR: c_int = 2;\npub const TST_VERSION_PATCH: c_int = 0;\n",
        "include/x.h": "#define TST_VERSION_MINOR 2\n#define TST_VERSION_PATCH 0\n",
        "tests/test_version.py": 'assert v == "1.2.0"\n',
        "scripts/gen/g.py": "1\n",
    }

    def sweep_repo(self, d):
        """A repo at workspace 1.2.0 and a function committing a variant of it on that base."""
        git(d, "init", "-q", "-b", "main")
        for f, text in self.SWEEP_BASE.items():
            os.makedirs(os.path.dirname(os.path.join(d, f)) or d, exist_ok=True)
            spit(os.path.join(d, f), text)
        git(d, "add", ".")
        git(d, "commit", "-q", "-m", "base")
        base = git(d, "rev-parse", "HEAD")

        def variant(edits):
            git(d, "checkout", "-q", base)
            for f, text in edits.items():
                spit(os.path.join(d, f), text)
            git(d, "commit", "-q", "-am", "variant")
            return git(d, "rev-parse", "HEAD")
        return base, variant

    def swept(self, **extra):
        """Every base file moved from 1.2.0 to 1.2.1 as the release sweep moves it, plus `extra`."""
        b = self.SWEEP_BASE
        out = {
            "Cargo.toml": b["Cargo.toml"].replace("1.2.0", "1.2.1"),
            "a/Cargo.toml": b["a/Cargo.toml"].replace('version = "1.2.0" }', 'version = "1.2.1" }'),
            "Cargo.lock": b["Cargo.lock"].replace('name = "a"\nversion = "1.2.0"', 'name = "a"\nversion = "1.2.1"'),
            "m/Cargo.toml": b["m/Cargo.toml"].replace("1.2.0", "1.2.1"),
            "pyproject.toml": b["pyproject.toml"].replace("1.2.0", "1.2.1"),
            "src/lib.rs": b["src/lib.rs"].replace("PATCH: c_int = 0", "PATCH: c_int = 1"),
            "include/x.h": b["include/x.h"].replace("PATCH 0", "PATCH 1"),
            "tests/test_version.py": b["tests/test_version.py"].replace("1.2.0", "1.2.1"),
        }
        out.update(extra)
        return out

    def test_a_version_sweep_and_generator_changes_leave_an_archive_standing(self):
        with tempfile.TemporaryDirectory() as d:
            base, variant = self.sweep_repo(d)
            head = variant(self.swept(**{"scripts/gen/g.py": "2\n"}))
            self.assertEqual(q.changed_paths(d, base, head), [])
            self.assertEqual(q.admitted_changes(d, base, head), {
                "changed_generators": ["scripts/gen/g.py"],
                "version_sweep": {"from": "1.2.0", "to": "1.2.1", "paths": sorted(
                    ["Cargo.toml", "a/Cargo.toml", "Cargo.lock", "m/Cargo.toml", "pyproject.toml",
                     "src/lib.rs", "include/x.h", "tests/test_version.py"])}})

    def test_a_version_sweep_admits_nothing_but_its_versions(self):
        b = self.SWEEP_BASE
        cases = {
            # A third-party dependency at the workspace's version is not swept.
            "a/Cargo.toml": self.swept()["a/Cargo.toml"].replace('ext = "1.2.0"', 'ext = "1.2.1"'),
            "Cargo.lock": self.swept()["Cargo.lock"] + "",
            "src/lib.rs": self.swept()["src/lib.rs"] + "pub fn x() {}\n",
            "m/Cargo.toml": self.swept()["m/Cargo.toml"] + "# note\n",
            "include/x.h": b["include/x.h"].replace("MINOR 2", "MINOR 3"),
        }
        lock = self.swept()["Cargo.lock"]
        cases["Cargo.lock"] = lock[:lock.rindex('version = "1.2.0"')] + 'version = "1.2.1"' + lock[
            lock.rindex('version = "1.2.0"') + len('version = "1.2.0"'):]
        with tempfile.TemporaryDirectory() as d:
            base, variant = self.sweep_repo(d)
            for f, text in cases.items():
                with self.subTest(path=f):
                    head = variant(self.swept(**{f: text}))
                    self.assertEqual(q.changed_paths(d, base, head), [f])

    def test_without_a_workspace_version_move_nothing_is_a_sweep(self):
        with tempfile.TemporaryDirectory() as d:
            base, variant = self.sweep_repo(d)
            head = variant({"tests/test_version.py": 'assert v == "1.2.1"\n', "scripts/gen/g.py": "2\n"})
            self.assertEqual(q.changed_paths(d, base, head), ["tests/test_version.py"])
            self.assertEqual(q.admitted_changes(d, base, head),
                             {"changed_generators": ["scripts/gen/g.py"], "version_sweep": None})

    def test_changed_paths_counts_the_whep_player_as_code(self):
        with tempfile.TemporaryDirectory() as d:
            git(d, "init", "-q", "-b", "main")
            os.makedirs(os.path.join(d, "docs/webrtc/test"))
            for f in ("docs/webrtc/whep-player.js", "docs/webrtc/test/player.test.js"):
                spit(os.path.join(d, f), "1\n")
            git(d, "add", ".")
            git(d, "commit", "-q", "-m", "A")
            a = git(d, "rev-parse", "HEAD")
            for f in ("docs/webrtc/whep-player.js", "docs/webrtc/test/player.test.js"):
                spit(os.path.join(d, f), "2\n")
            git(d, "commit", "-q", "-am", "B")
            b = git(d, "rev-parse", "HEAD")
            self.assertEqual(sorted(q.changed_paths(d, a, b)),
                             ["docs/webrtc/test/player.test.js", "docs/webrtc/whep-player.js"])
        with mock.patch.object(q, "changed_paths", return_value=["docs/webrtc/whep-player.js"]):
            rec = collect(release=True, archives=SOAKED_EARLIER)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn(
            "soak: archive soak-rel is superseded by 1 changed path(s) outside the release documents",
            rec["verdict_reasons"])

    def test_changed_paths_allows_markdown_under_docs_webrtc(self):
        with tempfile.TemporaryDirectory() as d:
            git(d, "init", "-q", "-b", "main")
            os.makedirs(os.path.join(d, "docs/webrtc"))
            spit(os.path.join(d, "docs/webrtc/README.md"), "1\n")
            git(d, "add", ".")
            git(d, "commit", "-q", "-m", "A")
            a = git(d, "rev-parse", "HEAD")
            spit(os.path.join(d, "docs/webrtc/README.md"), "2\n")
            git(d, "commit", "-q", "-am", "B")
            self.assertEqual(q.changed_paths(d, a, git(d, "rev-parse", "HEAD")), [])

    def test_changed_paths_sees_a_rename_into_docs(self):
        with tempfile.TemporaryDirectory() as d:
            git(d, "init", "-q", "-b", "main")
            os.makedirs(os.path.join(d, "crates"))
            os.makedirs(os.path.join(d, "docs"))
            spit(os.path.join(d, "crates/x.rs"), "fn x() {}\n" * 20)
            git(d, "add", ".")
            git(d, "commit", "-q", "-m", "A")
            a = git(d, "rev-parse", "HEAD")
            git(d, "mv", "crates/x.rs", "docs/x.rs")
            git(d, "commit", "-q", "-m", "move")
            self.assertEqual(q.changed_paths(d, a, git(d, "rev-parse", "HEAD")), ["crates/x.rs"])
        with mock.patch.object(q, "changed_paths", return_value=["crates/x.rs"]):
            rec = collect(release=True, archives=SOAKED_EARLIER)
        self.assertEqual(rec["verdict"], "NO-GO")

    def test_release_mode_rejects_a_one_path_corpus_row(self):
        for bad in (dict(COUNTS, replay_paths=1), dict(COUNTS, replay_files=0)):
            rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                                 archive_row("corpus-rel", "corpus", SHA, counts=bad))
            rec = collect(release=True, archives=rows)
            self.assertEqual(rec["verdict"], "NO-GO", bad)
            self.assertTrue(any(r.startswith("corpus: archive corpus-rel") for r in rec["verdict_reasons"]), bad)

    def _parts_reasons(self, counts, new=None):
        row = archive_row("corpus-rel", "corpus", SHA, counts=counts, new=new)
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE), row)
        return [r for r in collect(release=True, archives=rows)["verdict_reasons"] if "explained" in r]

    def test_a_corpus_row_whose_parts_cover_its_files_passes(self):
        self.assertEqual(self._parts_reasons(COUNTS), [])
        self.assertEqual(self._parts_reasons(COUNTS, new=0), [])

    def test_an_accepted_new_capture_counts_toward_the_files(self):
        self.assertEqual(self._parts_reasons(dict(COUNTS, identical=257), new=1), [])

    def test_a_row_with_new_explained_and_a_short_sum_is_refused(self):
        self.assertEqual(self._parts_reasons(dict(COUNTS, identical=256), new=1),
                         ["corpus: archive corpus-rel: 256 identical + 2 explained + 1 new != 260 files"])

    def test_a_row_without_new_explained_may_fall_short_but_not_overshoot(self):
        # Rows written before the key existed cannot say how many captures were accepted as new.
        self.assertEqual(self._parts_reasons(dict(COUNTS, identical=257)), [])
        self.assertEqual(self._parts_reasons(dict(COUNTS, identical=259)),
                         ["corpus: archive corpus-rel: 259 identical + 2 explained + 0 new != 260 files"])

    def test_the_parts_may_not_overshoot_the_files_with_the_key_either(self):
        self.assertEqual(len(self._parts_reasons(dict(COUNTS, identical=259), new=1)), 1)

    def test_a_row_without_any_counts_gains_no_sum_reason(self):
        bare = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA))
        self.assertFalse([r for r in collect(release=True, archives=bare)["verdict_reasons"] if "explained" in r])

    def test_new_explained_is_a_non_negative_integer_on_corpus_rows_only(self):
        for tail, want in (("new_explained = -1\n", "new_explained must be an integer, 0 or more"),
                           ('new_explained = "1"\n', "new_explained must be an integer, 0 or more")):
            text = archives_toml(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)) + tail
            self.assertTrue(any(want in p for p in q.validate_archives(q.parse_archives(text))), tail)
        soak = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE)) + "new_explained = 1\n"
        self.assertTrue(any("belongs to corpus rows only" in p for p in q.validate_archives(q.parse_archives(soak))))

    def _manifest_reasons(self, *corpus_rows, release=True):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE), *corpus_rows)
        rec = collect(release=release, archives=rows)
        return [r for r in rec["verdict_reasons"] if "manifest_sha256" in r or "capture set" in r or "baseline" in r]

    def test_a_corpus_row_with_the_pinned_manifest_digest_is_accepted(self):
        self.assertEqual(self._manifest_reasons(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)), [])

    def test_a_corpus_row_that_swept_another_capture_set_is_refused(self):
        got = self._manifest_reasons(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, manifest="d" * 64))
        self.assertEqual(len(got), 1)
        self.assertTrue(got[0].startswith("corpus: archive corpus-rel swept the capture set %s, not the pinned %s;"
                                          % ("d" * 64, PIN)))

    def test_release_mode_refuses_a_corpus_row_without_a_manifest_digest(self):
        got = self._manifest_reasons(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, manifest=None))
        self.assertEqual(got, ["corpus: archive corpus-rel records no manifest_sha256; a release corpus row "
                               "names the capture set it swept"])

    def test_a_corpus_row_without_a_manifest_digest_is_accepted_outside_release_mode(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, manifest=None))
        rec = collect(archives=rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def test_a_baseline_that_is_not_the_pinned_set_is_refused(self):
        got = self._manifest_reasons(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, baseline="f" * 64))
        self.assertEqual(len(got), 1)
        self.assertIn("compared with the baseline %s, not the pinned %s" % ("f" * 64, BASELINE), got[0])
        self.assertIn("expected_baseline_manifest_sha256", got[0])
        self.assertEqual(self._manifest_reasons(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)), [])

    def test_a_baseline_that_differs_is_accepted_outside_release_mode(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, baseline="f" * 64))
        self.assertEqual(collect(archives=rows)["verdict"], "GO")

    def test_the_two_refusals_name_the_key_to_update(self):
        got = self._manifest_reasons(archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, manifest="d" * 64))
        self.assertIn("expected_manifest_sha256", got[0])
        self.assertIn("expected_files", got[0])

    def test_a_row_without_a_baseline_digest_is_refused_by_the_existing_rule_alone(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, baseline=None))
        reasons = collect(release=True, archives=rows)["verdict_reasons"]
        self.assertEqual([r for r in reasons if "baseline" in r and "pinned" in r], [])
        self.assertTrue(any("names no baseline" in r for r in reasons))

    def test_a_longer_than_required_row_qualifies_as_the_release_soak(self):
        rows = archives_toml(archive_row("soak-72", "soak", SHA, duration=259200, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-72")
        self.assertEqual(rec["release_vm"]["required_duration_s"], 172800)

    def test_a_shorter_row_is_no_go_naming_both_durations(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, duration=86400, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: archive soak-rel declares 86400 s, below the required 172800", rec["verdict_reasons"])

    def test_the_picker_prefers_a_release_length_row_over_a_newer_short_pass(self):
        rows = archives_toml(archive_row("soak-48", "soak", SHA, date="2026-10-10", duration=172800, legs=FIVE),
                             archive_row("soak-1h", "soak", SHA, date="2026-10-18", duration=3600, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-48")

    def test_a_newer_failed_soak_on_the_same_tree_is_a_reason(self):
        for dur in (3600, 172800, 259200):
            rows = archives_toml(archive_row("soak-72", "soak", SHA, date="2026-10-17", legs=FIVE),
                                 archive_row("soak-bad", "soak", SHA, date="2026-10-18",
                                             duration=dur, overall_pass=False),
                                 archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
            rec = collect(release=True, archives=rows)
            self.assertEqual(rec["verdict"], "NO-GO", dur)
            # A newer failed release-length row is itself the chosen archive.
            want = ("soak: archive soak-bad, a newer run on an equivalent tree, recorded overall_pass=false"
                    if dur == 3600 else "soak: archive soak-bad recorded overall_pass=false")
            self.assertIn(want, rec["verdict_reasons"])

    def _diffs(self, diffs, rows):
        with mock.patch.object(q, "changed_paths", side_effect=lambda root, tree, sha: diffs[tree]) as m:
            return collect(release=True, archives=rows), m

    def test_a_newer_failed_soak_on_an_equivalent_tree_is_a_reason(self):
        D = "d" * 40
        rows = archives_toml(archive_row("soak-72", "soak", SHA, date="2026-10-17", legs=FIVE),
                             archive_row("soak-bad", "soak", D, date="2026-10-18", duration=3600,
                                         overall_pass=False),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec, _ = self._diffs({D: []}, rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: archive soak-bad, a newer run on an equivalent tree, recorded overall_pass=false",
                      rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-72")

    def test_a_newer_failed_soak_on_a_non_equivalent_tree_does_not_count(self):
        D = "d" * 40
        rows = archives_toml(archive_row("soak-72", "soak", SHA, date="2026-10-17", legs=FIVE),
                             archive_row("soak-bad", "soak", D, date="2026-10-18", duration=3600,
                                         overall_pass=False),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec, _ = self._diffs({D: ["crates/x.rs"]}, rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def _corpus_rows(self, D, bad_order=False):
        a = archive_row("corpus-rel", "corpus", SHA, date="2026-10-17", counts=COUNTS)
        b = archive_row("corpus-bad", "corpus", D, date="2026-10-18", overall_pass=False, counts=COUNTS)
        return archives_toml(archive_row("soak-72", "soak", SHA, legs=FIVE), a, b)

    def test_a_newer_failed_corpus_on_an_equivalent_tree_is_a_reason(self):
        D = "d" * 40
        rec, _ = self._diffs({D: []}, self._corpus_rows(D))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["release_vm"]["corpus"]["id"], "corpus-bad")
        self.assertIn("corpus: archive corpus-bad recorded overall_pass=false", rec["verdict_reasons"])

    def test_a_newer_failed_corpus_on_a_non_equivalent_tree_does_not_count(self):
        D = "d" * 40
        rec, _ = self._diffs({D: ["crates/x.rs"]}, self._corpus_rows(D))
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["corpus"]["id"], "corpus-rel")

    def test_an_unresolvable_newer_soak_tree_is_a_reason(self):
        D = "d" * 40
        rows = archives_toml(archive_row("soak-72", "soak", SHA, date="2026-10-17", legs=FIVE),
                             archive_row("soak-bad", "soak", D, date="2026-10-18", duration=3600,
                                         overall_pass=False),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        with mock.patch.object(q, "changed_paths", side_effect=q.QualificationError("fatal: bad object")):
            rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: git could not resolve %s: fatal: bad object" % D, rec["verdict_reasons"])

    def _unresolvable(self, rows):
        with mock.patch.object(q, "changed_paths", side_effect=q.QualificationError("fatal: bad object")):
            return collect(release=True, archives=rows)

    def test_an_unresolvable_corpus_tree_is_a_reason(self):
        D = "d" * 40
        rec = self._unresolvable(self._corpus_rows(D))
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("corpus: git could not resolve %s: fatal: bad object" % D, rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["corpus"]["id"], "corpus-rel")

    def test_an_unresolvable_older_corpus_row_is_ignored(self):
        D = "d" * 40
        rows = archives_toml(archive_row("soak-72", "soak", SHA, legs=FIVE),
                             archive_row("corpus-old", "corpus", D, date="2026-10-10", overall_pass=False,
                                         counts=COUNTS),
                             archive_row("corpus-rel", "corpus", SHA, date="2026-10-17", counts=COUNTS))
        rec = self._unresolvable(rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def test_an_unresolvable_passing_corpus_row_is_ignored(self):
        D = "d" * 40
        rows = archives_toml(archive_row("soak-72", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, date="2026-10-17", counts=COUNTS),
                             archive_row("corpus-new", "corpus", D, date="2026-10-18", counts=COUNTS))
        rec = self._unresolvable(rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        rows = archives_toml(archive_row("soak-72", "soak", SHA, legs=FIVE),
                             archive_row("corpus-bad", "corpus", SHA, date="2026-10-17", overall_pass=False,
                                         counts=COUNTS),
                             archive_row("corpus-new", "corpus", D, date="2026-10-18", counts=COUNTS))
        rec = self._unresolvable(rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("corpus: archive corpus-bad recorded overall_pass=false", rec["verdict_reasons"])
        self.assertFalse(any("could not resolve" in r for r in rec["verdict_reasons"]))

    def test_an_unresolvable_newer_passing_corpus_row_that_fails_a_release_requirement_is_a_reason(self):
        # Had git resolved it, it could have been the chosen row and the release would fail on it.
        D = "d" * 40
        for name, newer in (("one path", archive_row("corpus-new", "corpus", D, date="2026-10-18",
                                                     counts=dict(COUNTS, replay_paths=1))),
                            ("no replay", archive_row("corpus-new", "corpus", D, date="2026-10-18",
                                                      counts=dict(COUNTS, replay_files=0))),
                            ("too few files", archive_row("corpus-new", "corpus", D, date="2026-10-18",
                                                          counts=dict(COUNTS, files=3, identical=1))),
                            ("no counts", archive_row("corpus-new", "corpus", D, date="2026-10-18")),
                            ("no baseline", archive_row("corpus-new", "corpus", D, date="2026-10-18",
                                                        counts=COUNTS, baseline=None))):
            with self.subTest(name=name):
                rec = self._unresolvable(archives_toml(
                    archive_row("soak-72", "soak", SHA, legs=FIVE),
                    archive_row("corpus-rel", "corpus", SHA, date="2026-10-17", counts=COUNTS), newer))
                self.assertEqual(rec["verdict"], "NO-GO")
                self.assertEqual(rec["verdict_reasons"], ["corpus: git could not resolve %s: fatal: bad object" % D])
                self.assertEqual(rec["release_vm"]["corpus"]["id"], "corpus-rel")

    def test_equal_date_rows_are_ordered_by_file_position(self):
        for kind in ("corpus", "soak"):
            def row(i, ok):
                extra = dict(counts=COUNTS) if kind == "corpus" else dict(legs=FIVE)
                return archive_row(i, kind, SHA, overall_pass=ok, **extra)
            other = (archive_row("soak-rel", "soak", SHA, legs=FIVE) if kind == "corpus"
                     else archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
            fail_last = collect(release=True, archives=archives_toml(other, row("a", True), row("b", False)))
            self.assertEqual(fail_last["verdict"], "NO-GO", kind)
            fail_first = collect(release=True, archives=archives_toml(other, row("b", False), row("a", True)))
            self.assertEqual(fail_first["verdict"], "GO", (kind, fail_first["verdict_reasons"]))

    def test_git_runs_once_per_archive_tree(self):
        D = "d" * 40
        rows = archives_toml(archive_row("soak-72", "soak", SHA, date="2026-10-17", legs=FIVE),
                             archive_row("soak-x", "soak", D, date="2026-10-18", duration=3600, overall_pass=False),
                             archive_row("soak-y", "soak", D, date="2026-10-19", duration=3600, overall_pass=False),
                             archive_row("corpus-rel", "corpus", SHA, date="2026-10-17", counts=COUNTS),
                             archive_row("corpus-bad", "corpus", D, date="2026-10-18", overall_pass=False,
                                         counts=COUNTS))
        _, m = self._diffs({D: []}, rows)
        self.assertEqual([c.args[1] for c in m.call_args_list].count(D), 1)

    def test_a_newer_short_soak_does_not_hide_the_72_hour_one(self):
        rows = archives_toml(archive_row("soak-72", "soak", SHA, date="2026-10-17", legs=FIVE),
                             archive_row("soak-1h", "soak", SHA, date="2026-10-18", duration=3600),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-72")

    def test_an_older_standing_72_hour_soak_wins_over_a_newer_superseded_one(self):
        newer, older = "a" * 40, "b" * 40
        rows = archives_toml(archive_row("soak-new", "soak", newer, date="2026-10-18", legs=FIVE),
                             archive_row("soak-old", "soak", older, date="2026-10-10", legs=FIVE),
                             archive_row("corpus-old", "corpus", older, counts=COUNTS))
        diffs = {newer: ["crates/tst-core/src/lib.rs"], older: []}
        with mock.patch.object(q, "changed_paths", side_effect=lambda root, tree, sha: diffs[tree]), \
                mock.patch.object(q, "changed_release_documents", return_value=[]), \
                mock.patch.object(q, "admitted_changes", return_value={"changed_generators": [], "version_sweep": None}):
            rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-old")
        self.assertEqual(rec["release_vm"]["corpus"]["id"], "corpus-old")

    def test_a_superseded_soak_records_no_release_document_list(self):
        newer = "a" * 40
        rows = archives_toml(archive_row("soak-new", "soak", newer, legs=FIVE),
                             archive_row("corpus-new", "corpus", newer, counts=COUNTS))
        with mock.patch.object(q, "changed_paths", return_value=["crates/tst-core/src/lib.rs"]):
            rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIsNone(rec["release_vm"]["soak"]["equivalence"]["changed_release_documents"])
        self.assertIsNone(rec["release_vm"]["soak"]["equivalence"]["changed_generators"])
        self.assertIsNone(rec["release_vm"]["soak"]["equivalence"]["version_sweep"])

    def test_only_short_soaks_name_the_declared_duration(self):
        rows = archives_toml(archive_row("soak-1h", "soak", SHA, duration=3600),
                             archive_row("soak-2h", "soak", SHA, date="2026-10-10", duration=7200),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: archive soak-1h declares 3600 s, below the required 172800", rec["verdict_reasons"])

    def test_release_mode_rejects_a_corpus_row_with_fewer_files_than_declared(self):
        small = dict(COUNTS, files=3)
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=small))
        rec = collect(release=True, archives=rows)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("corpus: archive corpus-rel swept 3 files; the release corpus has %d" % COUNTS["files"],
                      rec["verdict_reasons"])

    def test_archives_requires_the_corpus_expectation(self):
        text = RELEASE_OK.replace("[corpus]\nexpected_files = %d\n" % COUNTS["files"], "")
        self.assertIsNone(q.parse_corpus_expectation(text))
        self.assertEqual(q.parse_corpus_expectation(RELEASE_OK), COUNTS["files"])
        with tempfile.TemporaryDirectory() as d:
            put_archives(d, text)
            with self.assertRaises(SystemExit) as e:
                q.load_archives(d)
            self.assertEqual(e.exception.code, 1)

    def test_archives_require_the_pins_and_validate_the_manifest_key(self):
        pin_line = 'expected_manifest_sha256 = "%s"\n' % PIN
        base_line = 'expected_baseline_manifest_sha256 = "%s"\n' % BASELINE
        cases = [(RELEASE_OK.replace(pin_line, ""), "expected_manifest_sha256 is required"),
                 (RELEASE_OK.replace(PIN, "xyz", 1), "expected_manifest_sha256 is required"),
                 (RELEASE_OK.replace(base_line, ""), "expected_baseline_manifest_sha256 is required"),
                 (RELEASE_OK.replace(BASELINE, "xyz", 1), "expected_baseline_manifest_sha256 is required"),
                 (RELEASE_OK + '\n[[archive]]\nid = "s"\nkind = "soak"\ntree = "%s"\n'
                  'overall_pass = true\nnote = "n"\ndate = "2026-10-18"\nexpected_duration_s = 1\n'
                  'manifest_sha256 = "%s"\n' % (SHA, PIN), "belongs to corpus rows only")]
        for text, want in cases:
            with tempfile.TemporaryDirectory() as d:
                put_archives(d, text)
                with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()) as err:
                    q.load_archives(d)
                self.assertIn(want, err.getvalue())

    def test_archives_rejects_a_malformed_corpus_expectation(self):
        for bad in ("0", "true", "2.5", '"253"'):
            text = RELEASE_OK.replace("expected_files = %d" % COUNTS["files"], "expected_files = " + bad)
            with tempfile.TemporaryDirectory() as d:
                put_archives(d, text)
                with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()) as err:
                    q.load_archives(d)
                self.assertEqual(e.exception.code, 1, bad)
                self.assertIn("[corpus] expected_files", err.getvalue(), bad)

    def test_a_malformed_sha_never_reaches_git(self):
        rows = q.parse_archives(SOAKED_EARLIER)
        with mock.patch.object(q, "changed_paths", side_effect=AssertionError("git called")):
            for bad in ("HEAD", "--output=/tmp/x", SHA.upper()):
                with self.assertRaises(q.QualificationError) as e:
                    q.release_vm("/nonexistent", bad, rows, True, COUNTS["files"], 172800)
                self.assertIn("source.sha", str(e.exception))
            with self.assertRaises(SystemExit) as e:
                collect(mutate=lambda f: f["context.json"].update(
                    source=dict(CONTEXT["source"], sha="HEAD")), archives=SOAKED_EARLIER)
            self.assertEqual(e.exception.code, 2)

    def test_a_malformed_sha_fails_the_same_way_without_a_soak(self):
        with self.assertRaises(SystemExit) as e:
            collect(mutate=lambda f: f["context.json"].update(
                source=dict(CONTEXT["source"], sha="HEAD")), archives=NO_SOAK)
        self.assertEqual(e.exception.code, 2)

    def test_render_release_gate_lines(self):
        with mock.patch.object(q, "changed_paths", side_effect=AssertionError("git called")):
            rel = q.render_block(collect(release=True, archives=RELEASE_OK))
            mid = q.render_block(collect(archives=NO_SOAK))
        self.assertIn("Release gate: soak soak-rel (tree %s, 259200 s, legs srt, rist, rtsp-publish, "
                      "rtsp-publish-es, whep, PASS), corpus corpus-rel (PASS); arm64 soak soak-arm-ok (tree "
                      % SHA[:12], rel)
        self.assertIn("Release gate: not applied (not a release qualification); "
                      "newest soak archive for this tree: none.", mid)
        with mock.patch.object(q, "changed_paths", return_value=["crates/a.rs", "bindings/b.rs"]):
            sup = q.render_block(collect(archives=SOAKED_EARLIER))
        self.assertIn("newest soak archive for this tree: soak-rel (superseded by 2 code changes).", sup)
        old = collect(archives=NO_SOAK)
        del old["release_vm"]
        self.assertIn("Release gate: not applied (not a release qualification); "
                      "newest soak archive for this tree: none.", q.render_block(old))


class ArmSoakGateTests(unittest.TestCase):
    """A release needs an aarch64 soak that stands for the qualified tree under the rules
    the x86_64 release soak obeys; its reasons name the architecture."""

    X86 = archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01", arch="x86_64")
    CORPUS = archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)

    def rows(self, *arm_rows):
        return archives_toml(self.X86, self.CORPUS, *arm_rows)

    def arm(self, id="soak-arm", tree=SHA, date="2026-11-02", **kw):
        kw.setdefault("legs", FIVE)
        return archive_row(id, "soak", tree, arch="aarch64", date=date, **kw)

    def no_go(self, archives, *reasons, **patches):
        rec = collect(release=True, archives=archives, arm=False)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], list(reasons))
        self.assertEqual(rec["release_vm"]["reasons"], list(reasons))
        return rec

    def test_both_architectures_passing_is_go_and_the_record_says_the_arm_soak_gated(self):
        rec = collect(release=True, archives=self.rows(self.arm()), arm=False)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        gate = rec["release_vm"]
        self.assertIs(gate["arm_soak_gates"], True)
        self.assertEqual(gate["arm_soak"]["id"], "soak-arm")
        self.assertEqual(gate["disposition"], "pass")
        self.assertEqual(gate["arm_soak"]["equivalence"],
                         {"soaked": SHA, "qualified": SHA, "changed_release_documents": [],
                          "changed_generators": [], "version_sweep": None})

    def test_the_x86_entry_keeps_its_fields(self):
        rec = collect(release=True, archives=self.rows(self.arm()), arm=False)
        self.assertEqual(sorted(rec["release_vm"]["soak"]), sorted([
            "id", "tree", "date", "overall_pass", "expected_duration_s", "legs", "arch", "waiver",
            "disposition", "changed_paths", "git_error", "equivalence",
            "judge_commit", "release_profile", "completed_utc"]))
        self.assertEqual(sorted(rec["release_vm"]), sorted([
            "release_mode", "soak", "corpus", "disposition", "reasons", "required_duration_s",
            "arm_soak", "arm_soak_gates"]))

    def test_a_release_without_an_arm_soak_is_no_go(self):
        rec = self.no_go(self.rows(), "soak (aarch64): no release soak archive for this tree (%s)" % SHA[:12])
        self.assertIsNone(rec["release_vm"]["arm_soak"])
        self.assertEqual(rec["release_vm"]["disposition"], "fail")

    def test_a_failed_arm_soak_is_no_go(self):
        self.no_go(self.rows(self.arm(overall_pass=False)),
                   "soak (aarch64): archive soak-arm recorded overall_pass=false")

    def test_a_waived_arm_soak_is_no_go(self):
        waived = self.arm(overall_pass=False) + (
            '[archive.waiver]\nverdicts = ["a", "b"]\nreason = "harness"\n'
            'reviewer = "maintainer"\ndate = "2026-11-03"\nfixed_in = "9.9.1"\n')
        rec = self.no_go(self.rows(waived),
                         "soak (aarch64): archive soak-arm is waived (2 verdicts), and a release needs a raw pass")
        self.assertEqual(rec["release_vm"]["disposition"], "waived")

    def test_a_short_arm_soak_is_no_go(self):
        self.no_go(self.rows(self.arm(duration=3600)),
                   "soak (aarch64): archive soak-arm declares 3600 s, below the required 172800")

    def test_an_arm_soak_without_the_release_legs_is_no_go(self):
        no_whep = [l for l in FIVE if l != "whep"]
        self.no_go(self.rows(self.arm(legs=no_whep)),
                   "soak (aarch64): archive soak-arm ran legs %s; the release soak needs %s"
                   % (", ".join(no_whep), ", ".join(FIVE)))

    def test_an_arm_soak_on_a_superseded_tree_is_no_go(self):
        with mock.patch.object(q, "changed_paths", return_value=["crates/tst-core/src/lib.rs"]):
            rec = self.no_go(self.rows(self.arm(tree=OLD_TREE)),
                             "soak (aarch64): archive soak-arm is superseded by 1 changed path(s) outside "
                             "the release documents")
        self.assertIsNone(rec["release_vm"]["arm_soak"]["equivalence"]["changed_release_documents"])

    def test_an_arm_soak_on_an_earlier_tree_stands_across_release_documents(self):
        with mock.patch.object(q, "changed_paths", return_value=[]), \
                mock.patch.object(q, "changed_release_documents", return_value=["CHANGELOG.md"]), \
                mock.patch.object(q, "admitted_changes", return_value={"changed_generators": [],
                                                                        "version_sweep": None}):
            rec = collect(release=True, archives=self.rows(self.arm(tree=OLD_TREE)), arm=False)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["arm_soak"]["equivalence"]["changed_release_documents"], ["CHANGELOG.md"])

    def test_a_newer_failed_arm_run_on_an_equivalent_tree_is_no_go(self):
        D = "d" * 40
        rows = self.rows(self.arm(), self.arm("soak-arm-bad", tree=D, date="2026-11-03", duration=3600,
                                              overall_pass=False))
        with mock.patch.object(q, "changed_paths", return_value=[]):
            rec = self.no_go(rows, "soak (aarch64): archive soak-arm-bad, a newer run on an equivalent tree, "
                                   "recorded overall_pass=false")
        self.assertEqual(rec["release_vm"]["arm_soak"]["id"], "soak-arm")
        # On a tree that is not equivalent it is no evidence about this one.
        with mock.patch.object(q, "changed_paths", return_value=["crates/x.rs"]):
            rec = collect(release=True, archives=rows, arm=False)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def test_an_unresolvable_arm_tree_is_no_go(self):
        with mock.patch.object(q, "changed_paths", side_effect=q.QualificationError("fatal: bad object")):
            self.no_go(self.rows(self.arm(tree=OLD_TREE)),
                       "soak (aarch64): git could not resolve %s: fatal: bad object" % OLD_TREE)

    def test_each_architecture_is_judged_on_its_own_rows(self):
        # A newer failed x86_64 run counts against the x86_64 soak only, and the other way round.
        x86_bad = archive_row("soak-x86-bad", "soak", SHA, date="2026-11-05", duration=3600, overall_pass=False,
                              arch="x86_64")
        rec = collect(release=True, archives=self.rows(self.arm(), x86_bad), arm=False)
        self.assertEqual(rec["verdict_reasons"], [
            "soak: archive soak-x86-bad, a newer run on an equivalent tree, recorded overall_pass=false"])
        arm_bad = self.arm("soak-arm-bad", date="2026-11-05", duration=3600, overall_pass=False)
        rec = collect(release=True, archives=self.rows(self.arm(), arm_bad), arm=False)
        self.assertEqual(rec["verdict_reasons"], [
            "soak (aarch64): archive soak-arm-bad, a newer run on an equivalent tree, recorded overall_pass=false"])
        # A release-length arm64 row is preferred over a newer short pass, as for x86_64.
        short = self.arm("soak-arm-1h", date="2026-11-05", duration=3600)
        rec = collect(release=True, archives=self.rows(self.arm(), short), arm=False)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["arm_soak"]["id"], "soak-arm")

    def test_arm_reasons_follow_the_x86_and_corpus_ones(self):
        rows = archives_toml(archive_row("soak-x86", "soak", SHA, legs=FIVE, overall_pass=False, arch="x86_64"),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS, overall_pass=False),
                             self.arm(overall_pass=False))
        self.no_go(rows, "soak: archive soak-x86 recorded overall_pass=false",
                   "corpus: archive corpus-rel recorded overall_pass=false",
                   "soak (aarch64): archive soak-arm recorded overall_pass=false")

    def test_outside_release_mode_nothing_about_the_arm_soak_gates(self):
        for arm_rows in ((), (self.arm(overall_pass=False),), (self.arm(duration=3600),)):
            rec = collect(archives=self.rows(*arm_rows))
            self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
            self.assertEqual(rec["release_vm"]["reasons"], [])
            self.assertNotIn("arm_soak", rec["release_vm"])
            self.assertNotIn("arm_soak_gates", rec["release_vm"])
            self.assertEqual(rec["release_vm"]["disposition"], "pass")

    def test_a_record_written_while_the_arm_soak_was_recorded_only_renders_as_it_did(self):
        rec = collect(release=True, archives=self.rows(self.arm()), arm=False)
        new = [l for l in q.render_block(rec).splitlines() if l.startswith("Release gate:")][0]
        self.assertTrue(new.endswith(
            "corpus corpus-rel (PASS); arm64 soak soak-arm (tree %s, 259200 s, legs srt, rist, rtsp-publish, "
            "rtsp-publish-es, whep, PASS) (gating, as the x86_64 soak)." % SHA[:12]), new)
        del rec["release_vm"]["arm_soak_gates"]
        old = [l for l in q.render_block(rec).splitlines() if l.startswith("Release gate:")][0]
        self.assertTrue(old.endswith(
            "corpus corpus-rel (PASS); arm64 soak `soak-arm` (tree `%s`, 259200 s, legs srt, rist, rtsp-publish, "
            "rtsp-publish-es, whep, aarch64), PASS (recorded, not gating)." % SHA[:12]), old)
        rec["release_vm"]["arm_soak"] = None
        self.assertNotIn("arm64 soak", q.render_block(rec))

    def test_the_committed_record_stays_release_eligible(self):
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../docs/project/qualification.json")
        if not os.path.isfile(path):
            self.skipTest("no qualification record is committed")
        with open(path) as f:
            rec = json.load(f)
        # git is stood in for: the rules the record itself decides are what is under test.
        with mock.patch.object(q, "_diff_names", return_value=[]):
            self.assertEqual(q.release_eligible(rec, ".", rec["source"]["sha"], "0" * 64, None), [])


class SoakProfileGateTests(unittest.TestCase):
    """A release soak, on each architecture, ran the release experiment and was judged by the
    build of the tree it tested: a result judged again by another build never qualifies."""

    KIND = {"x86_64": "soak", "aarch64": "soak (aarch64)"}

    def test_a_newer_release_length_run_outside_the_profile_is_the_judged_soak_and_refused(self):
        # The gate judges the newest release-length soak on an equivalent tree, so such a run
        # in the table hides an older release-profile pass (it fails closed). A run that is not
        # the release experiment is launched under TSTRANS_NOT_A_RELEASE=1 and gets no row.
        def gate(duration):
            return collect(release=True, archives=archives_toml(
                archive_row("soak-rel", "soak", SHA, legs=FIVE, arch="x86_64", date="2026-12-01"),
                archive_row("soak-other", "soak", SHA, legs=FIVE, arch="x86_64", date="2026-12-02",
                            duration=duration, profile=False),
                archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)))
        rec = gate(172800)
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-other")
        self.assertEqual(rec["verdict_reasons"], [
            "soak: archive soak-other did not run the release profile (release_profile = false)"])
        # A shorter one is not release-length, and a pass is no negative evidence.
        rec = gate(180)
        self.assertEqual(rec["release_vm"]["soak"]["id"], "soak-rel")
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])

    def collect(self, arch, **row):
        rows = [archive_row("soak-" + a, "soak", SHA, legs=FIVE, arch=a, **(row if a == arch else {}))
                for a in q.ARCHES]
        return collect(release=True, archives=archives_toml(
            *rows, archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)), arm=False)

    def assert_no_go(self, arch, want, **row):
        rec = self.collect(arch, **row)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertEqual(rec["verdict_reasons"], [want % (self.KIND[arch], "soak-" + arch)])

    def test_a_release_soak_that_ran_the_profile_and_was_judged_by_its_build_is_go(self):
        rec = self.collect("x86_64")
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        for key in ("soak", "arm_soak"):
            self.assertEqual(rec["release_vm"][key]["judge_commit"], SHA)
            self.assertIs(rec["release_vm"][key]["release_profile"], True)

    def test_a_soak_that_does_not_say_whether_it_ran_the_profile_is_no_go(self):
        for arch in q.ARCHES:
            with self.subTest(arch=arch):
                self.assert_no_go(arch, "%s: archive %s does not say whether it ran the release profile "
                                        "(release_profile)", profile=None)

    def test_a_soak_outside_the_release_profile_is_no_go(self):
        for arch in q.ARCHES:
            with self.subTest(arch=arch):
                self.assert_no_go(arch, "%s: archive %s did not run the release profile (release_profile = false)",
                                  profile=False)

    def test_a_soak_that_names_no_judge_is_no_go(self):
        for arch in q.ARCHES:
            with self.subTest(arch=arch):
                self.assert_no_go(arch, "%s: archive %s names no judge_commit; a release soak names the build "
                                        "that judged it", judge=None)

    def test_a_soak_judged_by_another_build_is_no_go(self):
        for arch in q.ARCHES:
            for judge in ("f" * 40, "unknown"):
                with self.subTest(arch=arch, judge=judge):
                    self.assert_no_go(arch, "%%s: archive %%s was judged by the build of %s, not of its tree %s; a "
                                            "result judged by another build never qualifies" % (judge, SHA),
                                      judge=judge)

    def test_outside_release_mode_the_profile_and_the_judge_are_recorded_only(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, legs=FIVE, judge="f" * 40, profile=False),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(archives=rows)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["release_vm"]["soak"]["judge_commit"], "f" * 40)
        self.assertIs(rec["release_vm"]["soak"]["release_profile"], False)


WAIVER = {"verdicts": ["a", "b"], "reason": "harness", "reviewer": "maintainer", "date": "2026-10-28",
          "fixed_in": "0.9.1"}
# Parsed archive rows, as load_archives returns them.
ROW = {"id": "soak-x", "kind": "soak", "tree": SHA, "overall_pass": True, "note": "n",
       "date": "2026-10-27", "expected_duration_s": 3600}
SOAK72 = dict(ROW, id="soak-rel", expected_duration_s=259200, legs=list(FIVE), judge_commit=SHA,
              release_profile=True)
ARM72 = dict(SOAK72, id="soak-arm-rel", arch="aarch64")
CORPUS = dict(ROW, id="corpus-rel", kind="corpus", expected_duration_s=None,
              baseline_manifest_sha256=BASELINE, manifest_sha256=PIN, digests_sha256=DIG,
              baseline_digests_sha256=BDIG, acceptances_sha256=sha256_text(appendix_text(2)),
              producer_commit=SHA, **dict(COUNTS, files=251, identical=249))


class WaiverTests(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp()
        self.sha = SHA

    def record_with(self, **patch):
        return dict(collect(), **patch)

    def test_a_waiver_is_accepted_only_on_a_failed_row(self):
        ok = dict(ROW, overall_pass=False, waiver=WAIVER)
        self.assertEqual(q.validate_archives([ok]), [])
        bad = dict(ROW, overall_pass=True, waiver=WAIVER)
        self.assertIn("a waiver belongs to a failed row only", q.validate_archives([bad])[0])
        short = dict(ROW, overall_pass=False, waiver={"reason": "x"})
        self.assertIn("waiver needs", q.validate_archives([short])[0])

    def test_a_waiver_needs_a_dated_non_empty_verdict_list(self):
        for bad in (dict(WAIVER, verdicts=[]), dict(WAIVER, verdicts=[1]), dict(WAIVER, date="28 Oct"),
                    dict(WAIVER, fixed_in=91)):
            row = dict(ROW, overall_pass=False, waiver=bad)
            self.assertEqual(q.validate_archives([row]),
                             ["soak-x: waiver needs verdicts, reason, reviewer, date and fixed_in"], bad)

    def test_release_mode_refuses_a_waived_soak(self):
        rows = [dict(SOAK72, overall_pass=False, waiver=WAIVER), CORPUS]
        gate = q.release_vm(self.root, self.sha, rows, True, 251, 172800)
        self.assertEqual(gate["soak"]["disposition"], "waived")
        self.assertTrue(any("needs a raw pass" in r for r in gate["reasons"]))
        self.assertIn("soak: archive soak-rel is waived (2 verdicts), and a release needs a raw pass",
                      gate["reasons"])

    def test_a_non_release_collect_reports_a_waived_soak_with_no_reasons(self):
        rows = [dict(SOAK72, overall_pass=False, waiver=WAIVER), CORPUS]
        gate = q.release_vm(self.root, self.sha, rows, False, 251, 172800)
        self.assertEqual(gate["reasons"], [])
        self.assertEqual(gate["soak"]["disposition"], "waived")
        self.assertEqual(gate["disposition"], "waived")

    def test_collect_has_no_flag_that_admits_a_waiver(self):
        tmp = tempfile.mkdtemp()
        art, root = build(tmp)
        rc, _, err = RenderTests.run_cli(None, ["collect", "--artifacts", art, "--out", os.path.join(tmp, "q.json"),
                                                "--root", root, "--release", "--allow-waiver"])
        self.assertEqual(rc, 2)
        self.assertIn("unrecognized arguments: --allow-waiver", err)

    def test_a_waived_corpus_row_needs_a_raw_pass_too(self):
        rows = [SOAK72, ARM72, dict(CORPUS, overall_pass=False, waiver=WAIVER)]
        gate = q.release_vm(self.root, self.sha, rows, True, 251, 172800)
        self.assertEqual(gate["corpus"]["disposition"], "waived")
        self.assertEqual(gate["reasons"],
                         ["corpus: archive corpus-rel is waived (2 verdicts), and a release needs a raw pass"])
        self.assertEqual(q.release_vm(self.root, self.sha, rows, False, 251, 172800)["reasons"], [])

    def test_an_unwaived_failure_is_the_worse_disposition(self):
        rows = [dict(SOAK72, overall_pass=False, waiver=WAIVER), dict(CORPUS, overall_pass=False)]
        gate = q.release_vm(self.root, self.sha, rows, True, 251, 172800)
        self.assertEqual(gate["corpus"]["disposition"], "fail")
        self.assertEqual(gate["disposition"], "fail")
        both = [SOAK72, ARM72, CORPUS]
        self.assertEqual(q.release_vm(self.root, self.sha, both, True, 251, 172800)["disposition"], "pass")

    def test_collect_records_the_waiver_in_both_modes(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, overall_pass=False, legs=FIVE)
                             + '[archive.waiver]\nverdicts = ["a", "b"]\nreason = "harness"\n'
                               'reviewer = "maintainer"\ndate = "2026-10-28"\nfixed_in = "0.9.1"\n',
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS), ARM_OK)
        tmp = tempfile.mkdtemp()
        art, root = build(tmp, archives=rows)
        with at_version():
            rec = q.collect(art, root, release=True)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("soak: archive soak-rel is waived (2 verdicts), and a release needs a raw pass",
                      rec["verdict_reasons"])
        self.assertEqual(rec["archives"][0]["waiver"], WAIVER)
        self.assertEqual(rec["release_vm"]["disposition"], "waived")
        with at_version():
            rec = q.collect(art, root, release=False)
        self.assertEqual(rec["release_vm"]["reasons"], [])
        self.assertEqual(rec["release_vm"]["disposition"], "waived")
        self.assertEqual(rec["archives"][0]["waiver"], WAIVER)

    def test_render_prints_the_waiver_on_the_archive_line(self):
        rec = self.record_with(archives=[dict(ROW, overall_pass=False, waiver=WAIVER)])
        self.assertIn("overall_pass=false, waived: 2 verdict(s) by maintainer on 2026-10-28, fixed in 0.9.1",
                      q.render_block(rec))


class ExitCriteriaTests(unittest.TestCase):
    def test_a_newer_arm_row_is_not_the_newest_release_soak(self):
        rows = archives_toml(archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01"),
                             archive_row("soak-arm", "soak", SHA, legs=FIVE, arch="aarch64", date="2026-11-02"))
        rec = collect(archives=rows)
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        self.assertIn("`soak-x86`", text.split("**The corpus today.**")[0])
        self.assertNotIn("the newest soak archive is `soak-arm`", text)

    def test_exit_criteria_arm_paragraph_names_the_arm_soak(self):
        rows = archives_toml(archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01"),
                             archive_row("soak-arm", "soak", SHA, legs=FIVE, arch="aarch64", date="2026-11-02"),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = collect(release=True, archives=rows)
        self.assertIn("The arm64 release soak, a gate beside the x86_64 one: `soak-arm`",
                      q.render_exit_criteria(rec, rec["archives"], [], 172800))
        # A record written while the arm64 soak was recorded only reads as it did.
        del rec["release_vm"]["arm_soak_gates"]
        self.assertIn("An arm64 soak is recorded: `soak-arm`",
                      q.render_exit_criteria(rec, rec["archives"], [], 172800))
        del rec["release_vm"]["arm_soak"]
        self.assertIn("No arm64 soak is recorded for this tree.",
                      q.render_exit_criteria(rec, rec["archives"], [], 172800))

    def release_record(self, archives):
        return collect(release=True, archives=archives)

    def test_exit_criteria_block_says_not_met_with_the_gates_first_reason(self):
        rows = archives_toml(archive_row("soak-rel", "soak", SHA, overall_pass=False, legs=FIVE),
                             archive_row("corpus-rel", "corpus", SHA, counts=COUNTS))
        rec = self.release_record(rows)
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        self.assertIn("**The release soak today.**", text)
        self.assertIn("Status: not met: soak: archive soak-rel recorded overall_pass=false.", text)
        self.assertIn("**The corpus today.**", text)
        self.assertIn("`corpus-rel`", text)

    def test_exit_criteria_block_says_met_for_a_raw_pass(self):
        rec = self.release_record(RELEASE_OK)
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        soak = [l for l in text.splitlines() if l.startswith("**The release soak today.**")][0]
        self.assertIn("`soak-rel`", soak)
        self.assertIn("harness verdict PASS", soak)
        self.assertTrue(soak.endswith(" Status: met."), soak)
        corpus = [l for l in text.splitlines() if l.startswith("**The corpus today.**")][0]
        self.assertTrue(corpus.endswith(" Status: met."), corpus)

    def test_the_soak_paragraph_prints_the_required_duration_from_the_table(self):
        rec = self.release_record(RELEASE_OK)
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        soak = [l for l in text.splitlines() if l.startswith("**The release soak today.**")][0]
        self.assertIn("The gate requires at least 172800 s (48 hours).", soak)
        self.assertIn('<a id="the-release-soak-today"></a>', text)
        self.assertNotIn("72-hour", text)

    def test_a_record_without_required_duration_s_still_renders(self):
        rec = self.release_record(RELEASE_OK)
        rec["release_vm"].pop("required_duration_s", None)
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        self.assertIn("**The release soak today.**", text)

    def waived_record(self, soak_id="soak-9.9.0-2026-10-27", tag=None):
        """A release record collected on a raw pass whose soak the maintainer waived
        afterwards; the record's archive list is the table as it stands now."""
        corpus = archive_row("corpus-rel", "corpus", SHA, counts=COUNTS) + ARM_OK
        art, root = build(tempfile.mkdtemp(),
                          archives=archives_toml(archive_row(soak_id, "soak", SHA, legs=FIVE), corpus))
        with at_version():
            rec = q.collect(art, root, release=True, tag=tag)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        put(os.path.join(root, "tests/coverage/evidence-archives.toml"),
            archives_toml(archive_row(soak_id, "soak", SHA, overall_pass=False, legs=FIVE)
                          + '[archive.waiver]\nverdicts = ["a", "b"]\nreason = "harness"\n'
                            'reviewer = "maintainer"\ndate = "2026-10-28"\nfixed_in = "9.9.1"\n', corpus))
        rec["archives"] = q.load_archives(root)[0]
        return rec

    def test_a_waiver_names_the_release_its_soak_archive_stood_for(self):
        rec = self.waived_record()
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        self.assertIn("harness verdict FAIL, waived: 2 verdict(s) by maintainer on 2026-10-28, "
                      "fixed in 9.9.1", text)
        self.assertIn("Status: met by waiver (9.9.0); a raw pass is required from 9.9.1.", text)
        # A tag on the record names the release instead.
        rec = self.waived_record(tag="v9.9.5")
        self.assertIn("met by waiver (9.9.5);", q.render_exit_criteria(rec, rec["archives"], [], 172800))
        # An archive id that names no release, and no tag: no version is claimed.
        rec = self.waived_record(soak_id="soak-rel")
        self.assertIn("Status: met by waiver; a raw pass is required from 9.9.1.",
                      q.render_exit_criteria(rec, rec["archives"], [], 172800))

    def test_a_waiver_recorded_after_collection_reads_as_met_by_waiver(self):
        rec = self.release_record(RELEASE_OK)
        archives = [dict(a, overall_pass=False, waiver=dict(WAIVER, fixed_in="9.9.1"))
                    if a["id"] == "soak-rel" else a for a in rec["archives"]]
        self.assertIn("Status: met by waiver; a raw pass is required from 9.9.1.",
                      q.render_exit_criteria(rec, archives, [], 172800))

    def test_a_dated_changelog_section_leaves_the_block_unchanged(self):
        tmp = tempfile.mkdtemp()
        RenderTests._page(None, tmp)
        jf = os.path.join(tmp, "q.json")
        put(jf, self.waived_record())
        rc, _, err = RenderTests.run_cli(None, ["render", "--json", jf, "--root", tmp, "--write"])
        self.assertEqual(rc, 0, err)
        before = slurp(os.path.join(tmp, q.EXIT_PAGE))
        self.assertIn("met by waiver (9.9.0); a raw pass is required from 9.9.1", before)
        put(os.path.join(tmp, "CHANGELOG.md"), "# Changelog\n\n## [9.9.1] \u2014 2099-01-01\n\n## [9.9.0] \u2014 2098-01-01\n")
        rc, _, err = RenderTests.run_cli(None, ["render", "--json", jf, "--root", tmp, "--check"])
        self.assertEqual(rc, 0, err)
        self.assertEqual(slurp(os.path.join(tmp, q.EXIT_PAGE)), before)

    def test_a_mid_cycle_record_names_the_newest_archives(self):
        rec = collect(archives=RELEASE_OK)
        text = q.render_exit_criteria(rec, rec["archives"], [], 172800)
        self.assertIn("no release qualification is recorded on this tree; the newest soak archive is "
                      "`soak-rel`", text)
        self.assertIn("the newest corpus archive is `corpus-rel`", text)
        none = q.render_exit_criteria(None, rec["archives"], [], 172800)
        self.assertIn("no release qualification is recorded on this tree", none)

    def test_the_arm64_subset_is_met_only_by_a_clean_aarch64_census(self):
        rec = collect(release=True, archives=RELEASE_OK, arm=False)
        self.assertIn("**The ARM64 subset today.** No arm64 soak is recorded for this tree. Status: open: the committed qualification record carries no "
                      "linux-aarch64 census.",
                      q.render_exit_criteria(rec, rec["archives"], [], 172800))
        arm = {"arch": "linux-aarch64", "shape": "subset-arm64", "total": 80, "pass": 70, "fail": 0,
               "skipped": 10, "stale": 0}
        text = q.render_exit_criteria(rec, rec["archives"], [arm], 172800)
        self.assertIn("**The ARM64 subset today.** No arm64 soak is recorded for this tree. The linux-aarch64 census (subset-arm64) reads "
                      "80 / 70 / 0 / 10: total, pass, fail, skipped. Status: met, with 10 cell(s) skipped for "
                      "a missing peer tool.", text)
        self.assertIn("Status: met.", q.render_exit_criteria(rec, rec["archives"], [dict(arm, skipped=0)], 172800))
        text = q.render_exit_criteria(rec, rec["archives"], [dict(arm, fail=1)], 172800)
        self.assertIn("Status: open: the linux-aarch64 census has 1 failure(s).", text)


class TagAndEquivalenceTests(unittest.TestCase):
    def test_collect_records_the_tag_and_the_changed_release_documents(self):
        with tempfile.TemporaryDirectory() as d:
            root = os.path.join(d, "root")
            os.makedirs(os.path.join(root, "docs"))
            git(root, "init", "-q", "-b", "main")
            # The previous release (the fixture's semver baseline) and the record it committed.
            put(os.path.join(root, q.QUALIFICATION_RECORD), PREVIOUS_RECORD)
            git(root, "add", ".")
            git(root, "commit", "-q", "-m", "previous release")
            git(root, "tag", SEMVER_BASELINE["previous_tag"])
            for f in ("CHANGELOG.md", "docs/x.md", "README"):
                spit(os.path.join(root, f), "1\n")
            spit(os.path.join(root, "Cargo.toml"), CARGO_TOML)
            crate_with_baseline(root, "crates/tst-core", "tst-core")
            git(root, "add", ".")
            git(root, "commit", "-q", "-m", "A")
            soaked = git(root, "rev-parse", "HEAD")
            for f in ("CHANGELOG.md", "docs/x.md"):
                spit(os.path.join(root, f), "2\n")
            git(root, "commit", "-q", "-am", "B")
            qualified = git(root, "rev-parse", "HEAD")
            # The archive table and the fuzz manifest stay untracked, so the diff is the two documents.
            def mutate(f):
                f["context.json"].update(source=dict(CONTEXT["source"], sha=qualified, workflow_sha=qualified))
                f["ci.json"]["head_sha"] = qualified
            art, _ = build(os.path.join(d, "a"), mutate)
            put(os.path.join(root, "tests/coverage/fuzz-targets.toml"), FUZZ_TOML)
            put(os.path.join(root, "tests/coverage/advisory-db-pin.toml"), PIN_SET)
            put_archives(root, archives_toml(
                archive_row("soak-rel", "soak", soaked, legs=FIVE),
                archive_row("soak-arm-rel", "soak", soaked, legs=FIVE, arch="aarch64"),
                archive_row("corpus-rel", "corpus", soaked, counts=COUNTS)))
            rec = q.collect(art, root, release=True, tag="v9.9.9")
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["source"]["tag"], "v9.9.9")
        self.assertEqual(rec["label"], "tag v9.9.9")
        self.assertEqual(rec["release_vm"]["soak"]["equivalence"],
                         {"soaked": soaked, "qualified": qualified,
                          "changed_release_documents": ["CHANGELOG.md", "docs/x.md"],
                          "changed_generators": [], "version_sweep": None})

    def test_without_a_tag_the_source_has_none_and_a_same_tree_soak_changed_nothing(self):
        with mock.patch.object(q, "changed_paths", side_effect=AssertionError("git called")):
            rec = collect(release=True, archives=RELEASE_OK)
        self.assertNotIn("tag", rec["source"])
        self.assertEqual(rec["label"], CONTEXT["label"])
        self.assertEqual(rec["release_vm"]["soak"]["equivalence"],
                         {"soaked": SHA, "qualified": SHA, "changed_release_documents": [],
                          "changed_generators": [], "version_sweep": None})


class TreeEquivalenceTextTests(unittest.TestCase):
    """TREE-EQUIVALENCE.txt prints the record's decision, under headings that say what each list is."""

    DOCS = ["CHANGELOG.md", "docs/x.md"]
    GENERATORS = ["scripts/gen/qualification.py"]
    SWEEP = {"from": "1.2.0", "to": "1.3.0", "paths": ["Cargo.lock", "Cargo.toml"]}

    def standing(self, release=True):
        """A record whose soak ran on an earlier tree and stands across documents, a generator and a sweep."""
        with mock.patch.object(q, "changed_paths", return_value=[]), \
                mock.patch.object(q, "changed_release_documents", return_value=self.DOCS), \
                mock.patch.object(q, "admitted_changes", return_value={"changed_generators": self.GENERATORS,
                                                                        "version_sweep": self.SWEEP}):
            return collect(release=release, archives=SOAKED_EARLIER)

    def section(self, text, heading):
        """The lines under the heading that starts with `heading`, up to the next blank line."""
        lines = text.splitlines()
        at = next(i for i, l in enumerate(lines) if l.startswith(heading))
        body = []
        for l in lines[at + 1:]:
            if not l:
                break
            body.append(l)
        return lines[at], body

    def block(self, text, arch):
        """The lines of one soak's block: from its `<arch> soak` title to the next soak's title."""
        lines = text.splitlines()
        at = lines.index("%s soak" % arch)
        end = lines.index("aarch64 soak") if arch == "x86_64" and "aarch64 soak" in lines else len(lines)
        return "\n".join(lines[at:end])

    X86 = archive_row("soak-x86", "soak", SHA, legs=FIVE, date="2026-11-01", arch="x86_64")
    CORPUS = archive_row("corpus-rel", "corpus", SHA, counts=COUNTS)

    def arm_earlier(self, **mocks):
        """A release record whose x86_64 soak ran on the qualified commit and whose aarch64
        soak ran on an earlier tree; `mocks` replace what git would say about that tree."""
        archives = archives_toml(self.X86, self.CORPUS,
                                 archive_row("soak-arm", "soak", OLD_TREE, legs=FIVE, arch="aarch64"))
        mocks.setdefault("changed_paths", mock.Mock(return_value=[]))
        mocks.setdefault("changed_release_documents", mock.Mock(return_value=self.DOCS))
        mocks.setdefault("admitted_changes", mock.Mock(return_value={"changed_generators": self.GENERATORS,
                                                                    "version_sweep": self.SWEEP}))
        with contextlib.ExitStack() as stack:
            for name, m in mocks.items():
                stack.enter_context(mock.patch.object(q, name, m))
            return collect(release=True, archives=archives, arm=False)

    def test_a_standing_soak_lists_what_was_admitted_under_its_own_heading(self):
        every = sorted(self.DOCS + self.GENERATORS + self.SWEEP["paths"])
        text = q.tree_equivalence_text(self.standing(), every)
        self.assertEqual(text.splitlines()[:5], ["qualified " + SHA, "tag -", "", "x86_64 soak", "soaked " + OLD_TREE])
        self.assertIn("soak archive soak-rel (harness verdict PASS), judged by the release gate", text)
        self.assertEqual(self.section(text, "paths that supersede the x86_64 soak archive"),
                         ("paths that supersede the x86_64 soak archive: none", []))
        head, body = self.section(text, "admitted: generators")
        self.assertIn("scripts/gen/", head)
        self.assertTrue(head.endswith(": 1"), head)
        self.assertEqual(body, self.GENERATORS)
        head, body = self.section(text, "admitted: version sweep")
        self.assertIn("1.2.0 -> 1.3.0", head)
        self.assertTrue(head.endswith(": 2"), head)
        self.assertEqual(body, self.SWEEP["paths"])
        head, body = self.section(text, "release documents that changed")
        self.assertTrue(head.endswith(": 2"), head)
        self.assertEqual(body, self.DOCS)
        head, body = self.section(text, "all paths that differ")
        self.assertTrue(head.endswith(": 5"), head)
        self.assertEqual(body, every)
        # An admitted path is never printed as if it were a violation.
        self.assertNotIn("outside the release documents", text)

    def test_the_tag_is_named_on_a_tag_record(self):
        rec = self.standing()
        rec["source"]["tag"] = "v1.3.0"
        self.assertEqual(q.tree_equivalence_text(rec, []).splitlines()[1], "tag v1.3.0")

    def test_a_soak_on_the_qualified_commit_changed_nothing(self):
        text = q.tree_equivalence_text(collect(release=True, archives=RELEASE_OK), [])
        self.assertEqual(text.splitlines()[:5], ["qualified " + SHA, "tag -", "", "x86_64 soak", "soaked " + SHA])
        self.assertIn("paths that supersede the x86_64 soak archive: none", text)
        self.assertIn("admitted: generators under scripts/gen/", text)
        for heading in ("admitted: generators", "admitted: version sweep", "release documents that changed",
                        "all paths that differ"):
            head, body = self.section(text, heading)
            self.assertTrue(head.endswith(": none"), head)
            self.assertEqual(body, [])

    def test_a_superseded_soak_states_the_count_and_never_says_none_for_lists_it_does_not_have(self):
        code = ["crates/tst-core/src/lib.rs", "bindings/c/src/lib.rs"]
        with mock.patch.object(q, "changed_paths", return_value=code):
            rec = collect(release=True, archives=SOAKED_EARLIER)
        text = q.tree_equivalence_text(rec, code + ["CHANGELOG.md"])
        self.assertIn("paths that supersede the x86_64 soak archive: 2", text)
        for heading in ("admitted: generators", "admitted: version sweep", "release documents that changed"):
            head, _ = self.section(text, heading)
            self.assertIn("not listed", head)
            self.assertNotIn("none", head)
        head, body = self.section(text, "all paths that differ")
        self.assertTrue(head.endswith(": 3"), head)
        self.assertEqual(body, code + ["CHANGELOG.md"])

    def test_a_record_without_a_soak_says_so(self):
        for release, why in ((True, "the release gate found no soak archive for this tree"),
                             (False, "no soak archive is recorded for this tree")):
            with self.subTest(release=release):
                text = q.tree_equivalence_text(collect(release=release, archives=NO_SOAK, arm=False), None)
                self.assertEqual(text.splitlines()[:5], ["qualified " + SHA, "tag -", "", "x86_64 soak", why])
                self.assertNotIn("soaked", text)
                self.assertNotIn("none", text)
                self.assertNotIn("all paths that differ", text)
        old = collect(archives=NO_SOAK)
        del old["release_vm"]
        self.assertIn("no soak archive is recorded for this tree", q.tree_equivalence_text(old, None))

    def test_an_unresolved_soaked_tree_says_nothing_was_compared(self):
        with mock.patch.object(q, "changed_paths", side_effect=q.QualificationError("fatal: bad object")):
            rec = collect(release=True, archives=SOAKED_EARLIER)
        text = self.block(q.tree_equivalence_text(rec, None), "x86_64")
        self.assertEqual(text.splitlines()[1], "soaked " + OLD_TREE)
        self.assertIn("git could not resolve the soaked tree (fatal: bad object), so nothing was compared", text)
        self.assertNotIn("none", text)

    def test_outside_release_mode_the_soak_is_named_as_recorded_only(self):
        text = q.tree_equivalence_text(self.standing(release=False), [])
        self.assertIn("soak archive soak-rel (harness verdict PASS), recorded for information: "
                      "this is not a release qualification", text)

    def test_a_record_written_before_the_lists_existed_says_they_are_not_recorded(self):
        rec = self.standing()
        eq = rec["release_vm"]["soak"]["equivalence"]
        del eq["changed_generators"], eq["version_sweep"]
        text = q.tree_equivalence_text(rec, [])
        for heading in ("admitted: generators", "admitted: version sweep"):
            self.assertIn("not recorded", self.section(text, heading)[0])
        del rec["release_vm"]["soak"]["equivalence"]
        self.assertIn("the record does not say what changed between the two commits",
                      self.block(q.tree_equivalence_text(rec, []), "x86_64"))

    def test_a_null_list_under_a_standing_soak_is_missing_not_empty(self):
        rec = self.standing()
        eq = rec["release_vm"]["soak"]["equivalence"]
        eq.update(changed_generators=None, changed_release_documents=None,
                  version_sweep=dict(self.SWEEP, paths=None))
        text = q.tree_equivalence_text(rec, [])
        for heading in ("admitted: generators", "admitted: version sweep", "release documents that changed"):
            head, body = self.section(text, heading)
            self.assertIn("not recorded", head)
            self.assertNotIn("none", head)
            self.assertEqual(body, [])
        # No sweep at all is a decision the record made: none was admitted.
        eq["version_sweep"] = None
        head, _ = self.section(q.tree_equivalence_text(rec, []), "admitted: version sweep")
        self.assertTrue(head.endswith(": none"), head)
        # A count the record does not hold is not a count of zero.
        rec["release_vm"]["soak"]["changed_paths"] = None
        self.assertIn("paths that supersede the x86_64 soak archive: not recorded",
                      q.tree_equivalence_text(rec, []))

    def test_each_gating_soak_has_its_own_block(self):
        every = sorted(self.DOCS + self.GENERATORS + self.SWEEP["paths"])
        text = q.tree_equivalence_text(self.arm_earlier(), [], every)
        x86, arm = self.block(text, "x86_64"), self.block(text, "aarch64")
        self.assertEqual(x86.splitlines()[:3], [
            "x86_64 soak", "soaked " + SHA,
            "soak archive soak-x86 (harness verdict PASS), judged by the release gate"])
        self.assertIn("paths that supersede the x86_64 soak archive: none", x86)
        for heading in ("admitted: generators", "admitted: version sweep", "release documents that changed",
                        "all paths that differ"):
            self.assertTrue(self.section(x86, heading)[0].endswith(": none"), x86)
        self.assertEqual(arm.splitlines()[:3], [
            "aarch64 soak", "soaked " + OLD_TREE,
            "soak archive soak-arm (harness verdict PASS), judged by the release gate"])
        self.assertEqual(self.section(arm, "paths that supersede the aarch64 soak archive"),
                         ("paths that supersede the aarch64 soak archive: none", []))
        head, body = self.section(arm, "admitted: generators")
        self.assertTrue(head.endswith(": 1"), head)
        self.assertEqual(body, self.GENERATORS)
        head, body = self.section(arm, "admitted: version sweep")
        self.assertIn("1.2.0 -> 1.3.0", head)
        self.assertEqual(body, self.SWEEP["paths"])
        head, body = self.section(arm, "release documents that changed")
        self.assertTrue(head.endswith(": 2"), head)
        self.assertEqual(body, self.DOCS)
        head, body = self.section(arm, "all paths that differ")
        self.assertTrue(head.endswith(": 5"), head)
        self.assertEqual(body, every)

    def test_a_superseded_arm_soak_says_so_in_its_own_block(self):
        code = ["crates/x.rs", "crates/y.rs"]
        text = q.tree_equivalence_text(self.arm_earlier(changed_paths=mock.Mock(return_value=code)), [], code)
        self.assertIn("paths that supersede the x86_64 soak archive: none", self.block(text, "x86_64"))
        arm = self.block(text, "aarch64")
        self.assertIn("paths that supersede the aarch64 soak archive: 2", arm)
        for heading in ("admitted: generators", "admitted: version sweep", "release documents that changed"):
            head, _ = self.section(arm, heading)
            self.assertIn("not listed", head)
            self.assertNotIn("none", head)
        self.assertEqual(self.section(arm, "all paths that differ")[1], code)

    def test_an_unresolved_arm_tree_says_nothing_was_compared(self):
        bad = mock.Mock(side_effect=q.QualificationError("fatal: bad object"))
        arm = self.block(q.tree_equivalence_text(self.arm_earlier(changed_paths=bad), [], None), "aarch64")
        self.assertEqual(arm.splitlines()[1], "soaked " + OLD_TREE)
        self.assertIn("git could not resolve the soaked tree (fatal: bad object), so nothing was compared", arm)
        self.assertNotIn("none", arm)

    def test_a_release_record_without_an_arm_soak_says_so(self):
        rec = collect(release=True, archives=archives_toml(self.X86, self.CORPUS), arm=False)
        arm = self.block(q.tree_equivalence_text(rec, []), "aarch64")
        self.assertEqual(arm.splitlines(), ["aarch64 soak",
                                            "the release gate found no aarch64 soak archive for this tree"])
        # A record from before the arm64 soak gated found none to record.
        del rec["release_vm"]["arm_soak_gates"]
        arm = self.block(q.tree_equivalence_text(rec, []), "aarch64")
        self.assertEqual(arm.splitlines(), ["aarch64 soak", "no aarch64 soak archive is recorded for this tree"])

    def test_an_arm_soak_that_did_not_gate_is_named_as_recorded_and_lists_nothing(self):
        rec = self.arm_earlier()
        del rec["release_vm"]["arm_soak_gates"], rec["release_vm"]["arm_soak"]["equivalence"]
        arm = self.block(q.tree_equivalence_text(rec, [], None), "aarch64")
        self.assertEqual(arm.splitlines(), [
            "aarch64 soak", "soaked " + OLD_TREE,
            "soak archive soak-arm (harness verdict PASS), recorded beside the x86_64 soak, not gating",
            "", "the record does not say what changed between the two commits"])

    def test_a_record_that_read_no_arm_soak_has_no_arm_block(self):
        self.assertNotIn("aarch64", q.tree_equivalence_text(self.standing(release=False), []))

    def test_paths_the_caller_did_not_list_are_said_to_be_missing(self):
        arm = self.block(q.tree_equivalence_text(self.arm_earlier(), []), "aarch64")
        self.assertEqual(self.section(arm, "all paths that differ"),
                         ("all paths that differ between the two commits: not listed", []))

    def test_the_committed_record_prints_its_admitted_changes(self):
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../docs/project/qualification.json")
        if not os.path.isfile(path):
            self.skipTest("no qualification record is committed")
        with open(path) as f:
            rec = json.load(f)
        text = q.tree_equivalence_text(rec, [], [])
        self.assertEqual(text.splitlines()[0], "qualified " + rec["source"]["sha"])
        for arch, key in (("x86_64", "soak"), ("aarch64", "arm_soak")):
            soak = rec["release_vm"][key]
            block = self.block(text, arch)
            self.assertEqual(block.splitlines()[1], "soaked " + soak["tree"])
            eq = soak.get("equivalence")
            if eq is None:
                # The 0.10.0 record: the arm64 soak was recorded, not judged, with no lists.
                self.assertTrue(block.endswith("the record does not say what changed between the two commits"),
                                block)
                self.assertNotIn("none", block)
                continue
            self.assertIn("paths that supersede the %s soak archive: none" % arch, block)
            self.assertEqual(self.section(block, "admitted: generators")[1], eq["changed_generators"])
            self.assertEqual(self.section(block, "admitted: version sweep")[1],
                             (eq["version_sweep"] or {}).get("paths", []))
            self.assertEqual(self.section(block, "release documents that changed")[1],
                             eq["changed_release_documents"])

    def run_cli(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                rc = q.main(["tree-equivalence"] + list(argv))
            except SystemExit as e:
                rc = e.code
        return rc, out.getvalue(), err.getvalue()

    def test_the_command_lists_every_path_git_says_differs(self):
        with tempfile.TemporaryDirectory() as d:
            root = os.path.join(d, "root")
            os.makedirs(os.path.join(root, "docs"))
            git(root, "init", "-q", "-b", "main")
            for f in ("CHANGELOG.md", "docs/x.md", "README"):
                spit(os.path.join(root, f), "1\n")
            git(root, "add", ".")
            git(root, "commit", "-q", "-m", "A")
            arm_soaked = git(root, "rev-parse", "HEAD")
            spit(os.path.join(root, "docs/x.md"), "2\n")
            git(root, "commit", "-q", "-am", "B")
            soaked = git(root, "rev-parse", "HEAD")
            spit(os.path.join(root, "CHANGELOG.md"), "2\n")
            git(root, "commit", "-q", "-am", "C")
            qualified = git(root, "rev-parse", "HEAD")
            rec = self.standing()
            rec["release_vm"]["soak"]["equivalence"].update(soaked=soaked, qualified=qualified)
            rec["release_vm"]["arm_soak"]["equivalence"].update(soaked=arm_soaked, qualified=qualified)
            jf = os.path.join(d, "q.json")
            put(jf, rec)
            rc, out, err = self.run_cli("--json", jf, "--root", root)
            self.assertEqual(rc, 0, err)
            self.assertEqual(self.section(self.block(out, "x86_64"), "all paths that differ"),
                             ("all paths that differ between the two commits: 1", ["CHANGELOG.md"]))
            self.assertEqual(self.section(self.block(out, "aarch64"), "all paths that differ"),
                             ("all paths that differ between the two commits: 2", ["CHANGELOG.md", "docs/x.md"]))
            self.assertEqual(out, q.tree_equivalence_text(rec, ["CHANGELOG.md"], ["CHANGELOG.md", "docs/x.md"]))
            # A commit git cannot resolve is an error, never an empty list.
            for key in ("arm_soak", "soak"):
                rec["release_vm"][key]["equivalence"]["soaked"] = "f" * 40
                put(jf, rec)
                rc, out, err = self.run_cli("--json", jf, "--root", root)
                self.assertEqual(rc, 2)
                self.assertEqual(out, "")
                self.assertIn("bad object", err)
            # No record at all is an error too.
            rc, _, err = self.run_cli("--json", os.path.join(d, "none.json"), "--root", root)
            self.assertEqual(rc, 2)


class WorkflowBindingTests(unittest.TestCase):
    def _repo(self, d):
        root = os.path.join(d, "root")
        os.makedirs(root)
        git(root, "init", "-q", "-b", "main")
        for f in (".github/workflows/x.yml", ".github/dependabot.yml", "scripts/gen/q.py", "README"):
            os.makedirs(os.path.dirname(os.path.join(root, f)), exist_ok=True)
            spit(os.path.join(root, f), "1\n")
        spit(os.path.join(root, "Cargo.toml"), CARGO_TOML)
        crate_with_baseline(root, "crates/tst-core", "tst-core")
        git(root, "add", ".")
        git(root, "commit", "-q", "-m", "A")
        a = git(root, "rev-parse", "HEAD")
        spit(os.path.join(root, "README"), "2\n")
        git(root, "commit", "-q", "-am", "B")
        return root, a, git(root, "rev-parse", "HEAD")

    def _run(self, d, root, sha, workflow_sha, label=None):
        def mutate(f):
            src = dict(CONTEXT["source"], sha=sha, workflow_sha=workflow_sha)
            f["context.json"].update(source=src)
            if label:
                f["context.json"]["label"] = label
            f["ci.json"]["head_sha"] = sha
        art, _ = build(os.path.join(d, "a"), mutate)
        put(os.path.join(root, "tests/coverage/fuzz-targets.toml"), FUZZ_TOML)
        put(os.path.join(root, "tests/coverage/evidence-archives.toml"), ARCHIVES)
        return q.collect(art, root)

    def _differs(self, path):
        with tempfile.TemporaryDirectory() as d:
            root, a, b = self._repo(d)
            spit(os.path.join(root, path), "changed\n")
            git(root, "commit", "-q", "-am", "W")
            w = git(root, "rev-parse", "HEAD")
            # B is the qualified commit; W (a descendant) is the dispatched ref's tip.
            rec = self._run(d, root, b, w)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertIn("source: workflow definitions at %s differ from the qualified commit "
                      "(1 path(s) under .github/ or scripts/gen/)" % w[:12], rec["verdict_reasons"])

    def test_collect_requires_a_workflow_sha(self):
        def m(f):
            del f["context.json"]["source"]["workflow_sha"]
        err = io.StringIO()
        with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(err):
            collect(m)
        self.assertEqual(e.exception.code, 2)
        self.assertIn("source.workflow_sha", err.getvalue())

    def test_a_matching_workflow_commit_is_a_go(self):
        with tempfile.TemporaryDirectory() as d:
            root, a, b = self._repo(d)
            rec = self._run(d, root, b, a)
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertEqual(rec["source"]["workflow_sha"], a)

    def test_a_differing_workflow_definition_is_a_reason(self):
        self._differs(".github/workflows/x.yml")

    def test_a_workflow_definition_change_outside_workflows_still_counts(self):
        self._differs(".github/dependabot.yml")

    def test_a_collector_change_counts(self):
        self._differs("scripts/gen/q.py")

    def test_an_unresolvable_workflow_sha_is_a_reason(self):
        with tempfile.TemporaryDirectory() as d:
            root, a, b = self._repo(d)
            rec = self._run(d, root, b, "f" * 40)
        self.assertEqual(rec["verdict"], "NO-GO")
        self.assertTrue(any(r.startswith("source: git could not resolve " + "f" * 12)
                            for r in rec["verdict_reasons"]), rec["verdict_reasons"])

    def test_a_pr_rehearsal_skips_the_workflow_comparison(self):
        with tempfile.TemporaryDirectory() as d:
            root, a, b = self._repo(d)
            with mock.patch.object(q, "changed_workflow_definitions", side_effect=AssertionError("git called")):
                rec = self._run(d, root, b, "e" * 40, label="PR #7 at " + b[:8])
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        self.assertFalse(any(r.startswith("source:") for r in rec["verdict_reasons"]))


ARM_CENSUS = {"arch": "linux-aarch64", "shape": "subset", "total": 70, "pass": 60, "fail": 2,
              "expected_unsupported": 4, "skipped": 4, "stale": 0}


class ArmCensusTests(unittest.TestCase):
    def test_interop_accepts_a_second_census_and_go_reads_the_x86_64_one(self):
        rec = collect(lambda f: f.__setitem__("interop-census-aarch64.json", dict(ARM_CENSUS)))
        self.assertEqual(rec["verdict"], "GO", rec["verdict_reasons"])
        censuses = rec["interop"]["censuses"]
        self.assertEqual([c["arch"] for c in censuses], ["linux-x86_64", "linux-aarch64"])
        self.assertEqual(censuses[0]["total"], 159)
        self.assertEqual(censuses[1], ARM_CENSUS)
        self.assertIn("The linux-aarch64 census (subset) reads 70 / 60 / 2 / 4 / 4: total, pass, fail, "
                      "expected-unsupported, skipped. Stale expectations: 0.", q.render_block(rec))
        # A failing x86_64 census still decides the verdict.
        def m(f):
            f["interop-census-aarch64.json"] = dict(ARM_CENSUS, fail=0)
            f["interop-evidence/results.json"]["summary"]["fail"] = 1
        self.assertEqual(collect(m)["verdict"], "NO-GO")

    def test_without_an_aarch64_census_only_the_x86_64_one_is_recorded(self):
        rec = collect()
        self.assertEqual([c["arch"] for c in rec["interop"]["censuses"]], ["linux-x86_64"])
        self.assertNotIn("linux-aarch64 census", q.render_block(rec))

    def test_a_malformed_aarch64_census_fails_the_collect(self):
        with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()):
            collect(lambda f: f.__setitem__("interop-census-aarch64.json", {"arch": "linux-aarch64"}))
        self.assertEqual(e.exception.code, 2)


def make_attestation(digest, path=".github/workflows/release-qualify.yml", repo="o/r",
                     ref="refs/heads/main", predicate_type="https://slsa.dev/provenance/v1"):
    import base64
    stmt = {"_type": "https://in-toto.io/Statement/v1", "predicateType": predicate_type,
            "subject": [{"name": "qualification.json", "digest": {"sha256": digest}}],
            "predicate": {"buildDefinition": {"externalParameters": {"workflow": {
                "path": path, "repository": "https://github.com/" + repo, "ref": ref}}}}}
    payload = base64.b64encode(json.dumps(stmt).encode()).decode()
    return json.dumps({"attestations": [{"bundle": {"dsseEnvelope": {"payload": payload}}}]})


class ReleaseEligibleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp()
        root = cls.root = os.path.join(cls.tmp, "root")
        os.makedirs(os.path.join(root, "docs"))
        git(root, "init", "-q", "-b", "main")
        for f in ("CHANGELOG.md", "docs/x.md", "README"):
            spit(os.path.join(root, f), "1\n")
        git(root, "add", ".")
        git(root, "commit", "-q", "-m", "A")
        cls.record_sha = git(root, "rev-parse", "HEAD")
        spit(os.path.join(root, "docs/x.md"), "2\n")
        git(root, "commit", "-q", "-am", "B")
        cls.tag_sha = git(root, "rev-parse", "HEAD")
        spit(os.path.join(root, "README"), "2\n")
        git(root, "commit", "-q", "-am", "C")
        cls.code_sha = git(root, "rev-parse", "HEAD")
        rec = collect(release=True, archives=RELEASE_OK)
        rec["source"]["sha"] = cls.record_sha
        cls.rec = rec
        cls.json_path = os.path.join(cls.tmp, "docs/project/qualification.json")
        os.makedirs(os.path.dirname(cls.json_path))
        text = json.dumps(rec, indent=2) + "\n"
        spit(cls.json_path, text)
        import hashlib
        cls.digest = hashlib.sha256(text.encode()).hexdigest()

    def rec_with(self, **top):
        r = json.loads(json.dumps(self.rec))
        for k, v in top.items():
            if k == "release_mode":
                r["release_vm"]["release_mode"] = v
            else:
                r[k] = v
        return r

    def att(self, **kw):
        return q.attestation_statements(make_attestation(kw.pop("digest", self.digest), **kw))

    def check(self, rec=None, sha=None, attestations=None):
        return q.release_eligible(rec or self.rec, self.root, sha or self.tag_sha, self.digest,
                                  self.att() if attestations is None else attestations, repo="o/r")

    def test_release_eligible_passes_for_a_docs_only_tag_commit(self):
        self.assertEqual(self.check(), [])

    def test_release_eligible_refuses_a_mid_cycle_record(self):
        r = self.check(self.rec_with(release_mode=False))
        self.assertIn("the record is not a release qualification (`release_vm.release_mode` is false)", r)

    def test_release_eligible_refuses_a_no_go(self):
        self.assertIn("the record's verdict is NO-GO", self.check(self.rec_with(verdict="NO-GO")))

    def test_release_eligible_refuses_a_pr_rehearsal(self):
        self.assertIn("the record is a pull-request rehearsal", self.check(self.rec_with(label="PR #9 at abc")))

    def test_release_eligible_refuses_a_tag_on_a_different_tree(self):
        r = self.check(sha=self.code_sha)
        self.assertEqual(len(r), 1)
        self.assertIn("differs from %s outside the release documents (1 path(s))" % self.code_sha[:12], r[0])
        self.assertIn(self.record_sha[:12], r[0])

    def test_release_eligible_reports_an_unresolvable_commit(self):
        r = self.check(sha="f" * 40)
        self.assertTrue(r[0].startswith("git could not resolve"), r)

    BYTE_FOR_BYTE = "no build-provenance attestation by release-qualify.yml covers sha256:%s; " \
                    "commit the bundle's qualification.json byte for byte"

    def test_release_eligible_refuses_a_record_whose_digest_has_no_attestation(self):
        r = self.check(attestations=self.att(digest="0" * 64))
        self.assertEqual(r, [self.BYTE_FOR_BYTE % self.digest])

    def test_release_eligible_refuses_an_attestation_by_another_workflow(self):
        r = self.check(attestations=self.att(path=".github/workflows/ci.yml"))
        self.assertEqual(r, [self.BYTE_FOR_BYTE % self.digest])

    def test_release_eligible_refuses_an_attestation_by_another_repository(self):
        r = self.check(attestations=self.att(repo="evil/r"))
        self.assertEqual(r, [self.BYTE_FOR_BYTE % self.digest])

    def test_release_eligible_refuses_another_predicate_type(self):
        r = self.check(attestations=self.att(predicate_type="https://example.test/other"))
        self.assertEqual(r, [self.BYTE_FOR_BYTE % self.digest])

    def test_release_eligible_names_an_attestation_from_another_ref(self):
        r = self.check(attestations=self.att(ref="refs/heads/feature-x"))
        self.assertEqual(len(r), 1)
        self.assertIn("from main or a release tag covers sha256:" + self.digest, r[0])
        self.assertIn("found ref refs/heads/feature-x", r[0])

    def test_release_eligible_accepts_an_attestation_from_a_release_tag(self):
        self.assertEqual(self.check(attestations=self.att(ref="refs/tags/v1.2.3")), [])
        self.assertNotEqual(self.check(attestations=self.att(ref="refs/tags/v1.2.3-rc1")), [])

    def gh_cli(self, **gh):
        rec_path = os.path.join(self.tmp, "cli3", "qualification.json")
        os.makedirs(os.path.dirname(rec_path), exist_ok=True)
        spit(rec_path, json.dumps(self.rec, indent=2) + "\n")
        base = ["--sha", self.tag_sha, "--json", rec_path, "--root", self.root, "--repo", "o/r"]
        with mock.patch.object(q, "run_gh", **gh), contextlib.redirect_stderr(io.StringIO()):
            return self.run_cli(*base)

    def test_release_eligible_cli_a_404_is_a_reason_and_other_gh_failures_exit_2(self):
        e404 = subprocess.CalledProcessError(1, ["gh"], stderr="gh: Not Found (HTTP 404)")
        rc, err = self.gh_cli(side_effect=e404)
        self.assertEqual(rc, 1)
        e500 = subprocess.CalledProcessError(1, ["gh"], stderr="HTTP 500")
        with self.assertRaises(SystemExit) as e:
            self.gh_cli(side_effect=e500)
        self.assertEqual(e.exception.code, 2)

    def test_release_eligible_cli_malformed_gh_output_exits_2(self):
        for bad in ('{"attestations": [{"bundle": null}]}', '[]', '{"attestations": [{"bundle": {"dsseEnvelope": {"payload": null}}}]}'):
            with self.assertRaises(SystemExit, msg=bad) as e:
                self.gh_cli(return_value=bad)
            self.assertEqual(e.exception.code, 2)

    def test_release_eligible_cli_a_statement_with_a_null_predicate_exits_2(self):
        import base64
        payload = base64.b64encode(json.dumps({"predicate": None}).encode()).decode()
        bad = json.dumps({"attestations": [{"bundle": {"dsseEnvelope": {"payload": payload}}}]})
        with self.assertRaises(SystemExit) as e:
            self.gh_cli(return_value=bad)
        self.assertEqual(e.exception.code, 2)

    def test_release_eligible_cli_a_non_object_record_exits_2(self):
        p = os.path.join(self.tmp, "cli4.json")
        spit(p, "[1]")
        with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()):
            self.run_cli("--sha", self.tag_sha, "--json", p, "--root", self.root, "--skip-attestation")
        self.assertEqual(e.exception.code, 2)

    def run_cli(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = q.main(["release-eligible"] + list(argv))
        return rc, err.getvalue()

    def test_release_eligible_cli_exit_codes(self):
        rec_path = os.path.join(self.tmp, "cli", "qualification.json")
        os.makedirs(os.path.dirname(rec_path))
        spit(rec_path, json.dumps(self.rec, indent=2) + "\n")
        base = ["--json", rec_path, "--root", self.root, "--skip-attestation"]
        self.assertEqual(self.run_cli("--sha", self.tag_sha, *base)[0], 0)
        rc, err = self.run_cli("--sha", self.code_sha, *base)
        self.assertEqual(rc, 1)
        self.assertIn("qualification: not release-eligible: ", err)
        with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()):
            self.run_cli("--sha", self.tag_sha, "--json", os.path.join(self.tmp, "nope.json"),
                         "--root", self.root, "--skip-attestation")
        self.assertEqual(e.exception.code, 2)
        with self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()):
            self.run_cli("--sha", "abc", *base)
        self.assertEqual(e.exception.code, 2)

    def test_release_eligible_cli_checks_the_attestation_through_gh(self):
        rec_path = os.path.join(self.tmp, "cli2", "qualification.json")
        os.makedirs(os.path.dirname(rec_path))
        text = json.dumps(self.rec, indent=2) + "\n"
        spit(rec_path, text)
        base = ["--sha", self.tag_sha, "--json", rec_path, "--root", self.root, "--repo", "o/r"]
        with mock.patch.object(q, "run_gh", return_value=make_attestation(self.digest)) as gh:
            self.assertEqual(self.run_cli(*base)[0], 0)
        self.assertIn("repos/o/r/attestations/sha256:" + self.digest, gh.call_args[0][0])
        with mock.patch.object(q, "run_gh", return_value=make_attestation("0" * 64)):
            rc, err = self.run_cli(*base)
        self.assertEqual(rc, 1)
        self.assertIn("byte for byte", err)
        with mock.patch.object(q, "run_gh", side_effect=OSError("no gh")), \
                self.assertRaises(SystemExit) as e, contextlib.redirect_stderr(io.StringIO()):
            self.run_cli(*base)
        self.assertEqual(e.exception.code, 2)


class ReleaseEligibleArchiveTableTests(unittest.TestCase):
    """A row added to the archive table after the record (a newer failed soak,
    a raised required duration) is evidence the record never judged."""

    @classmethod
    def setUpClass(cls):
        tmp = tempfile.mkdtemp()
        root = cls.root = os.path.join(tmp, "root")
        os.makedirs(os.path.join(root, "tests/coverage"))
        git(root, "init", "-q", "-b", "main")
        spit(os.path.join(root, "tests/coverage/evidence-archives.toml"), "schema_version = 0\n")
        spit(os.path.join(root, "CHANGELOG.md"), "1\n")
        git(root, "add", ".")
        git(root, "commit", "-q", "-m", "A")
        cls.record_sha = git(root, "rev-parse", "HEAD")
        spit(os.path.join(root, "CHANGELOG.md"), "2\n")
        git(root, "commit", "-q", "-am", "B")
        cls.docs_sha = git(root, "rev-parse", "HEAD")
        spit(os.path.join(root, "tests/coverage/evidence-archives.toml"), "schema_version = 0\n# a row\n")
        git(root, "commit", "-q", "-am", "C")
        cls.table_sha = git(root, "rev-parse", "HEAD")
        rec = collect(release=True, archives=RELEASE_OK)
        rec["source"]["sha"] = cls.record_sha
        cls.rec = rec

    def check(self, sha):
        return q.release_eligible(self.rec, self.root, sha, "0" * 64, None)

    def test_a_docs_only_tag_commit_stays_eligible(self):
        self.assertEqual(self.check(self.docs_sha), [])

    def test_an_archive_table_change_since_the_record_is_refused(self):
        why = self.check(self.table_sha)
        self.assertEqual(len(why), 1, why)
        self.assertEqual(
            why[0],
            "tests/coverage/evidence-archives.toml changed between the record's commit %s and %s; "
            "the record judged the archive table at its own commit, so qualify the commit again"
            % (self.record_sha[:12], self.table_sha[:12]))



class ArchiveEntryWalkTests(unittest.TestCase):
    """The runbook's commits after the freeze, on a real repository, no diff mocked: the
    frozen commit F (code, the table with its pins), the archive-entry pull request G (the
    x86_64 and aarch64 soak rows and the corpus row, the corpus row's acceptance appendix,
    the evidence and benchmark pages), the date commit H (CHANGELOG.md, the release findings
    ledger), then the record commit (the committed record and its page)."""

    @classmethod
    def setUpClass(cls):
        tmp = tempfile.mkdtemp()
        d = cls.root = os.path.join(tmp, "root")
        os.makedirs(d)
        git(d, "init", "-q", "-b", "main")
        put(os.path.join(d, "crates/x/src/lib.rs"), "pub fn x() {}\n")
        put(os.path.join(d, "CHANGELOG.md"), "## [Unreleased]\n")
        put(os.path.join(d, "docs/project/validation-evidence.md"), "runs\n")
        put_archives(d, archives_toml())
        git(d, "add", ".")
        git(d, "commit", "-q", "-m", "frozen")
        f = cls.frozen = git(d, "rev-parse", "HEAD")
        put_archives(d, archives_toml(
            archive_row("soak-x86", "soak", f, legs=FIVE, arch="x86_64", date="2026-12-01"),
            archive_row("soak-arm", "soak", f, legs=FIVE, arch="aarch64", date="2026-12-01"),
            archive_row("corpus-rel", "corpus", f, counts=COUNTS, date="2026-11-29")))
        put(os.path.join(d, "docs/project/validation-evidence.md"), "runs\nsoak-x86\n")
        put(os.path.join(d, "docs/project/benchmarks.md"), "ceilings\n")
        git(d, "add", ".")
        git(d, "commit", "-q", "-m", "archive entry")
        cls.entry = git(d, "rev-parse", "HEAD")
        put(os.path.join(d, "CHANGELOG.md"), "## [1.0.0] - 2026-12-02\n")
        put(os.path.join(d, "docs/project/release-findings.md"), "ledger\n")
        git(d, "add", ".")
        git(d, "commit", "-q", "-m", "date")
        cls.dated = git(d, "rev-parse", "HEAD")
        put(os.path.join(d, "docs/project/qualification.json"), "{}\n")
        git(d, "add", ".")
        git(d, "commit", "-q", "-m", "record")
        cls.recorded = git(d, "rev-parse", "HEAD")
        put(os.path.join(d, "tests/coverage/corpus-acceptances/corpus-rel.txt"),
            appendix_text(2).replace("accepted changed 2", "accepted again"))
        git(d, "commit", "-q", "-am", "appendix edited")
        cls.edited = git(d, "rev-parse", "HEAD")
        git(d, "checkout", "-q", cls.dated)

    def gate(self, sha):
        archives, expected, required, pins = q.load_archives(self.root)
        return q.release_vm(self.root, sha, archives, True, expected, required, pins)

    def test_the_frozen_runs_stand_for_the_dated_commit(self):
        gate = self.gate(self.dated)
        self.assertEqual(gate["reasons"], [])
        self.assertEqual(gate["disposition"], "pass")
        self.assertEqual(gate["corpus"]["id"], "corpus-rel")
        for soak in (gate["soak"], gate["arm_soak"]):
            self.assertEqual(soak["changed_paths"], 0)
            self.assertEqual(soak["equivalence"]["changed_release_documents"], [
                "CHANGELOG.md", "docs/project/benchmarks.md", "docs/project/release-findings.md",
                "docs/project/validation-evidence.md", "tests/coverage/corpus-acceptances/corpus-rel.txt",
                "tests/coverage/evidence-archives.toml"])

    def test_the_record_commit_is_eligible_and_an_appendix_edited_after_the_record_is_refused(self):
        rec = {"release_vm": {"release_mode": True}, "verdict": "GO", "source": {"sha": self.dated}}
        self.assertEqual(q.release_eligible(rec, self.root, self.recorded, "0" * 64, None), [])
        self.assertEqual(q.release_eligible(rec, self.root, self.edited, "0" * 64, None), [
            "tests/coverage/corpus-acceptances/corpus-rel.txt changed between the record's commit %s and %s; "
            "the record judged the acceptance appendices at its own commit, so qualify the commit again"
            % (self.dated[:12], self.edited[:12])])


class ChecksumTests(unittest.TestCase):
    def test_checksums_cover_the_files_not_the_sums_file(self):
        tmp = tempfile.mkdtemp()
        path = os.path.join(tmp, "a.txt")
        put(path, "hello\n")
        q.write_checksums(tmp)
        lines = slurp(os.path.join(tmp, "SHA256SUMS")).splitlines()
        self.assertEqual(len(lines), 1)
        self.assertEqual(lines[0], "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03  a.txt")
        q.write_checksums(tmp)  # rerun: SHA256SUMS itself is never listed
        self.assertEqual(len(slurp(os.path.join(tmp, "SHA256SUMS")).splitlines()), 1)
        put(path, "goodbye\n")
        q.write_checksums(tmp)
        changed = slurp(os.path.join(tmp, "SHA256SUMS")).splitlines()
        self.assertEqual(changed, [hashlib.sha256(b"goodbye\n").hexdigest() + "  a.txt"])


class PreviousReleasePinTests(unittest.TestCase):
    """The decoded-results pin against the previous release: the digests a release's corpus
    run wrote are the next release's baseline, and the release's committed record names their
    fingerprint. Real tags on a real repository, no git output mocked."""

    TAGS = (("v0.1.0", None), ("v0.2.0", "not json\n"), ("v0.3.0", "[]\n"),
            ("v0.4.0", release_record({"id": "corpus-rel"})),
            ("v0.5.0", release_record({"id": "corpus-rel", "digests_sha256": BDIG})),
            ("v0.6.0", release_record({"id": "corpus-rel", "digests_sha256": DIG})))

    @classmethod
    def setUpClass(cls):
        d = cls.root = os.path.join(tempfile.mkdtemp(), "root")
        os.makedirs(d)
        git(d, "init", "-q", "-b", "main")
        for tag, record in cls.TAGS:
            put(os.path.join(d, "README"), tag + "\n")
            if record is not None:
                put(os.path.join(d, "docs/project/qualification.json"), record)
            git(d, "add", ".")
            git(d, "commit", "-q", "-m", tag)
            git(d, "tag", tag)

    def reasons(self, tag, pin=BDIG):
        return q.previous_release_pin_reasons(self.root, tag, pin)

    def test_a_pin_equal_to_the_previous_release_adds_nothing(self):
        self.assertEqual(self.reasons("v0.5.0"), [])

    def test_a_pin_unlike_the_previous_release_is_refused(self):
        self.assertEqual(self.reasons("v0.6.0"), [
            "corpus: [corpus] expected_baseline_digests_sha256 is %s, but the previous release v0.6.0 "
            "recorded its corpus run's decoded results as %s (release_vm.corpus.digests_sha256 in "
            "docs/project/qualification.json at the tag); the pin is the fingerprint of the previous "
            "release's digests (docs/project/releasing.md, step 2)" % (BDIG, DIG)])

    def test_a_previous_record_without_the_fingerprint_adds_nothing(self):
        # 0.10.0's record, the previous release of the first release with the check.
        self.assertEqual(self.reasons("v0.4.0"), [])

    def test_a_previous_record_that_cannot_be_read_is_refused(self):
        # As the semver report's missing previous tag: an input that is missing is no pass.
        for tag in ("v0.1.0", "v0.2.0", "v0.3.0", "v9.9.9"):
            with self.subTest(tag=tag):
                self.assertEqual(self.reasons(tag), [
                    "corpus: the previous release %s has no readable docs/project/qualification.json, "
                    "so [corpus] expected_baseline_digests_sha256 cannot be checked against the decoded "
                    "results that release recorded" % tag])

    def test_no_previous_tag_is_refused(self):
        self.assertEqual(self.reasons(None), [
            "corpus: no previous release tag is recorded (semver-baseline.json), so [corpus] "
            "expected_baseline_digests_sha256 cannot be checked against the previous release's record"])

    def test_an_empty_pin_is_left_to_its_own_reason(self):
        self.assertEqual(self.reasons("v0.6.0", pin=""), [])

    def test_a_release_record_carries_the_reason_and_another_record_reads_nothing(self):
        unlike = release_record({"id": "corpus-rel", "digests_sha256": DIG})
        rec = collect(release=True, archives=RELEASE_OK, previous=unlike)
        self.assertEqual(rec["verdict"], "NO-GO")
        want = [r for r in rec["verdict_reasons"] if "recorded its corpus run's decoded results" in r]
        self.assertEqual(len(want), 1, rec["verdict_reasons"])
        self.assertIn("previous release v0.8.0", want[0])
        self.assertIn(want[0], rec["release_vm"]["reasons"])
        self.assertEqual(collect(release=True, archives=RELEASE_OK)["verdict"], "GO")
        with mock.patch.object(q, "previous_release_record") as read:
            art, root = build(tempfile.mkdtemp(), None, ARCHIVES, PIN_SET, None)
            with mock.patch.object(q, "workspace_version", return_value=VERSION), \
                    mock.patch.object(q, "public_api_crates", return_value=ROSTER):
                self.assertEqual(q.collect(art, root, release=False)["verdict"], "GO")
            read.assert_not_called()


# The rows tst-interop's tests compare `report soak-row` and `corpus report` with, byte for byte.
EMITTED_ROWS = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
                            "crates/tst-interop/tests/fixtures/archive-rows")


class EmittedRowJoinTests(unittest.TestCase):
    """The rows the tools emit, pasted into the archive table as the runbook's step 7 says:
    each JSON copied into TOML with `id` added and a `note` on the soak row, the corpus row's
    appendix committed beside the table, the table's pins set to the corpus run's. A key that
    an emitter renames or retypes, or that the collector reads under another name or type,
    fails here; the emitters' own tests keep the files equal to what the tools write."""

    def table(self):
        def load(name):
            with open(os.path.join(EMITTED_ROWS, name)) as f:
                return json.load(f)
        soak = {"id": "soak-emitted", **load("soak.json"), "note": "The five-leg fixture."}
        corpus = {"id": "corpus-emitted", **load("corpus.json")}
        text = ("schema_version = 0\n\n[corpus]\nexpected_files = %d\nexpected_manifest_sha256 = %s\n"
                "expected_baseline_manifest_sha256 = %s\nexpected_baseline_digests_sha256 = %s\n\n"
                "[soak]\nrequired_duration_s = 172800\n"
                % (corpus["files"], json.dumps(corpus["manifest_sha256"]),
                   json.dumps(corpus["baseline_manifest_sha256"]), json.dumps(corpus["baseline_digests_sha256"])))
        text += "".join("\n[[archive]]\n" + "".join("%s = %s\n" % (k, json.dumps(v)) for k, v in r.items())
                        for r in (soak, corpus))
        root = tempfile.mkdtemp()
        put(os.path.join(root, "tests/coverage/evidence-archives.toml"), text)
        with open(os.path.join(EMITTED_ROWS, "corpus-acceptances.txt"), "rb") as f:
            appendix = f.read()
        os.makedirs(os.path.join(root, q.ACCEPTANCES_DIR))
        with open(os.path.join(root, q.ACCEPTANCES_DIR, "corpus-emitted.txt"), "wb") as f:
            f.write(appendix)
        return root, text

    def test_the_emitted_rows_load_and_are_judged_by_their_keys(self):
        root, text = self.table()
        with mock.patch.object(q, "_utc_today", return_value="2026-12-31"):
            self.assertEqual(q.validate_archives(q.parse_archives(text), root), [])
            rows, expected, required, pins = q.load_archives(root)
        soak, corpus = rows
        # The five-leg fixture failed, ran ten minutes, outside the release profile, and was
        # judged by another build than its tree's: one reason per key the gate reads.
        _, reasons = q._judge_soak(root, soak["tree"], [soak], {}, required, "soak")
        self.assertEqual(reasons, [
            "soak: archive soak-emitted recorded overall_pass=false",
            "soak: archive soak-emitted declares 600 s, below the required 172800",
            "soak: archive soak-emitted did not run the release profile (release_profile = false)",
            "soak: archive soak-emitted was judged by the build of %s, not of its tree %s; a result "
            "judged by another build never qualifies" % (soak["judge_commit"], soak["tree"]),
        ])
        # The corpus run is release-shaped: its own tree's build, the pinned baseline and
        # capture set, the appendix its counts describe.
        self.assertEqual(q._corpus_release_reasons(corpus, expected, pins), [])
        self.assertEqual((corpus["files"], corpus["changed_explained"], corpus["producer_commit"]),
                         (12, 2, corpus["tree"]))


if __name__ == "__main__":
    unittest.main()
