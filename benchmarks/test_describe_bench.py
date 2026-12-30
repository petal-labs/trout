#!/usr/bin/env python3
"""Fixture and regression-gate tests for benchmarks/describe_bench.py (Epic #269 / D01 #270)."""
from __future__ import annotations

import copy
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

import concurrency as conc  # noqa: E402
import describe_bench as db  # noqa: E402


def _make_entry(
    samples: list[float],
    *,
    digest: str = "a" * 64,
    verified: bool = True,
    extra: dict | None = None,
) -> dict:
    entry = {
        "status": "ok",
        "args": ["describe", "--json"],
        "first_run_ms": samples[0] if samples else 0.0,
        "output_bytes": 160,
        "correctness": {
            "verified": verified,
            "expected_exit": 0,
            "digest": digest,
            "detail": "ok" if verified else "bad output",
        },
        "metrics": {
            "wall_ms": conc.summarize_samples(samples) if samples else {"samples": []},
            "maxrss_kib": conc.summarize_samples([4096.0] * len(samples)) if samples else {"samples": []},
        },
    }
    if extra:
        entry.update(extra)
    return entry


def make_report(
    *,
    schema_version: int = 1,
    suite: str = "describe",
    os_name: str = "Linux",
    arch: str = "x86_64",
    rss_source: str = "launcher",
    trout_sha256: str | None = "1" * 64,
    stale: bool = False,
    cli_stripped_bytes: int = 66_000_000,
    pre_d01: bool = False,
    describe_samples: list[float] | None = None,
    control_samples: list[float] | None = None,
    sieve_samples: list[float] | None = None,
    sieve_stripped_bytes: int = 24_000,
    control_digest: str = "b" * 64,
    control_verified: bool = True,
) -> dict:
    d_samples = [4.0, 4.1, 3.9, 4.05, 3.95, 4.02, 3.98, 4.01, 3.99, 4.0] if describe_samples is None else describe_samples
    c_samples = [20.0, 20.1, 19.9, 20.05, 19.95, 20.02, 19.98, 20.01, 19.99, 20.0] if control_samples is None else control_samples
    s_samples = [50.0, 50.2, 49.8, 50.1, 49.9, 50.05, 49.95, 50.0, 50.1, 49.9] if sieve_samples is None else sieve_samples

    if pre_d01:
        new_commands = {
            "describe_index_json": {
                "status": "unsupported",
                "category": "new_command",
                "format": "json",
                "kind": "list",
                "budget_p95_ms": 25.0,
                "reason": "pre-D01",
            },
            "describe_unknown_topic_json": {
                "status": "unsupported",
                "category": "new_command",
                "format": "json",
                "kind": "error",
                "budget_p95_ms": 10.0,
                "reason": "pre-D01",
            },
        }
    else:
        new_commands = {
            "describe_index_json": _make_entry(
                d_samples,
                digest="c" * 64,
                extra={"category": "new_command", "format": "json", "kind": "list", "budget_p95_ms": 25.0},
            ),
            "describe_unknown_topic_json": _make_entry(
                d_samples,
                digest="d" * 64,
                extra={"category": "new_command", "format": "json", "kind": "error", "budget_p95_ms": 10.0},
            ),
        }

    controls = {
        "startup_version": _make_entry(c_samples, digest=control_digest, verified=control_verified),
        "verify_prefix_sums": _make_entry(c_samples, digest="e" * 64, verified=True),
        "exec_control_sieve": _make_entry(
            s_samples,
            digest="f" * 64,
            verified=True,
            extra={
                "compiler": {"build_ms": 120.0, "build_maxrss_kib": 40_000},
                "generated_program": {
                    "raw_bytes": sieve_stripped_bytes + 4096,
                    "stripped_bytes": sieve_stripped_bytes,
                    "first_run_ms": 50.0,
                },
            },
        ),
    }

    return {
        "schema_version": schema_version,
        "suite": suite,
        "label": "test",
        "timestamp_utc": "2026-12-30T00:00:00Z",
        "git": {"commit": "a" * 40, "branch": "issue-269-trout-describe", "dirty": False},
        "host": {
            "os": os_name,
            "os_release": "6.8.0",
            "arch": arch,
            "cpu_model": "Test CPU",
            "cpu_count": 4,
        },
        "toolchain": {
            "trout_bin": "/tmp/trout",
            "trout_version": "trout 0.2.0+test",
            "trout_sha256": trout_sha256,
            "trout_stale": stale,
            "trout_rt_archive": "/tmp/libtrout_rt.a",
            "trout_rt_sha256": "2" * 64,
            "trout_rt_stale": False,
            "rss_source": rss_source,
            "cli_raw_bytes": cli_stripped_bytes + 3_000_000,
            "cli_stripped_bytes": cli_stripped_bytes,
        },
        "config": {
            "suite_tier": "controlled",
            "describe_runs": len(d_samples),
            "control_runs": len(c_samples),
            "warmup": 2,
        },
        "new_commands": new_commands,
        "controls": controls,
    }


class DescribeBenchGateTests(unittest.TestCase):
    def test_identical_reports_pass_and_separate_new_commands_from_controls(self):
        base = make_report()
        cand = make_report()
        comp = db.compare_reports(base, cand)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "pass")
        self.assertEqual(db.exit_code_for_comparison(comp, strict_gate=True), 0)
        self.assertIn("describe_index_json", comp["new_commands"])
        self.assertIn("startup_version", comp["controls"])
        self.assertEqual(comp["new_commands"]["describe_index_json"]["mode"], "paired_and_budget")

    def test_pre_d01_baseline_evaluates_new_commands_against_absolute_budget(self):
        base = make_report(pre_d01=True)
        cand = make_report(pre_d01=False, describe_samples=[5.0] * 10)
        comp = db.compare_reports(base, cand)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "pass")
        self.assertEqual(comp["new_commands"]["describe_index_json"]["mode"], "introduced_budget_only")
        self.assertEqual(comp["new_commands"]["describe_unknown_topic_json"]["verdict"], "pass")

        # Breaching the <10 ms lookup/error budget fails the gate.
        slow_cand = make_report(pre_d01=False, describe_samples=[12.0] * 10)
        slow_comp = db.compare_reports(base, slow_cand)
        self.assertTrue(slow_comp["compatible"])
        self.assertEqual(slow_comp["verdict"], "regression")
        self.assertEqual(slow_comp["new_commands"]["describe_unknown_topic_json"]["verdict"], "regression")
        self.assertEqual(slow_comp["new_commands"]["describe_index_json"]["verdict"], "pass")
        self.assertEqual(db.exit_code_for_comparison(slow_comp, strict_gate=True), 1)

    def test_rejects_deliberately_slowed_control_candidate(self):
        base = make_report()
        slow = make_report(control_samples=[23.0, 23.1, 22.9, 23.05, 22.95, 23.02, 22.98, 23.01, 22.99, 23.0])
        comp = db.compare_reports(base, slow)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "regression")
        self.assertEqual(comp["controls"]["startup_version"]["verdict"], "regression")
        self.assertEqual(db.exit_code_for_comparison(comp, strict_gate=True), 1)

    def test_rejects_bad_output_and_digest_mismatch(self):
        base = make_report()
        unverified = make_report(control_verified=False)
        comp_bad = db.compare_reports(base, unverified)
        self.assertFalse(comp_bad["compatible"])
        self.assertEqual(comp_bad["verdict"], "invalid")
        self.assertTrue(any("correctness check not verified" in e for e in comp_bad["errors"]))

        mismatch = make_report(control_digest="9" * 64)
        comp_mis = db.compare_reports(base, mismatch)
        self.assertFalse(comp_mis["compatible"])
        self.assertTrue(any("output/checksum mismatch" in e for e in comp_mis["errors"]))

    def test_rejects_missing_samples(self):
        base = make_report()
        missing_ctrl = make_report(control_samples=[])
        comp_ctrl = db.compare_reports(base, missing_ctrl, min_samples=3)
        self.assertFalse(comp_ctrl["compatible"])
        self.assertTrue(any("missing samples" in e for e in comp_ctrl["errors"]))

        missing_desc = make_report(describe_samples=[4.0, 4.1])
        comp_desc = db.compare_reports(base, missing_desc, min_samples=3)
        self.assertFalse(comp_desc["compatible"])
        self.assertTrue(any("missing samples" in e for e in comp_desc["errors"]))

    def test_rejects_mismatched_provenance_and_stale_toolchain(self):
        base = make_report()
        cases = [
            ("schema_version", make_report(schema_version=2)),
            ("suite", make_report(suite="concurrency")),
            ("host.os", make_report(os_name="Windows")),
            ("host.arch", make_report(arch="aarch64")),
            ("rss_source", make_report(rss_source="python-wait4")),
            ("trout_sha256", make_report(trout_sha256=None)),
        ]
        for label, bad in cases:
            with self.subTest(label=label):
                comp = db.compare_reports(base, bad)
                self.assertFalse(comp["compatible"], f"expected failure for {label}")
                self.assertEqual(db.exit_code_for_comparison(comp, strict_gate=False), 1)

        stale = make_report(stale=True)
        comp_stale = db.compare_reports(base, stale, reject_stale=True)
        self.assertFalse(comp_stale["compatible"])
        self.assertTrue(any("stale toolchain" in e for e in comp_stale["errors"]))

    def test_enforces_cli_and_generated_size_caps(self):
        base = make_report(cli_stripped_bytes=66_000_000, sieve_stripped_bytes=24_000)
        # +1.5% CLI growth passes the 2% cap.
        ok_growth = make_report(cli_stripped_bytes=66_990_000, sieve_stripped_bytes=24_000)
        comp_ok = db.compare_reports(base, ok_growth)
        self.assertEqual(comp_ok["cli_size"]["verdict"], "pass")
        self.assertEqual(comp_ok["verdict"], "pass")

        # +2.5% CLI growth fails.
        too_big = make_report(cli_stripped_bytes=67_650_000, sieve_stripped_bytes=24_000)
        comp_big = db.compare_reports(base, too_big)
        self.assertEqual(comp_big["cli_size"]["verdict"], "regression")
        self.assertEqual(comp_big["verdict"], "regression")

        # Unexplained generated-code growth fails.
        gen_big = make_report(cli_stripped_bytes=66_000_000, sieve_stripped_bytes=26_000)
        comp_gen = db.compare_reports(base, gen_big)
        self.assertEqual(comp_gen["controls"]["exec_control_sieve"]["verdict"], "regression")
        self.assertEqual(comp_gen["verdict"], "regression")

    def test_inconclusive_precision_returns_exit_code_2_under_strict_gate(self):
        base = make_report(control_samples=[18.0, 22.0, 18.2, 21.8, 18.4, 21.6, 18.1, 21.9])
        noisy = make_report(control_samples=[22.0, 18.0, 21.8, 18.2, 21.6, 18.4, 21.9, 18.1])
        comp = db.compare_reports(base, noisy)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "inconclusive")
        self.assertEqual(db.exit_code_for_comparison(comp, strict_gate=True), 2)
        self.assertEqual(db.exit_code_for_comparison(comp, strict_gate=False), 0)

    def test_missing_control_or_corrupted_json_entry_fails(self):
        base = make_report()
        cand = copy.deepcopy(base)
        del cand["controls"]["verify_prefix_sums"]
        comp = db.compare_reports(base, cand)
        self.assertFalse(comp["compatible"])
        self.assertTrue(any("verify_prefix_sums" in e for e in comp["errors"]))


if __name__ == "__main__":
    unittest.main()
