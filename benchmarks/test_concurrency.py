#!/usr/bin/env python3
"""Fixture and contract tests for benchmarks/run.py (#208) and benchmarks/concurrency.py (#230)."""
from __future__ import annotations

import copy
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent
sys.path.insert(0, str(ROOT))

import concurrency as conc  # noqa: E402
import run as bench_run  # noqa: E402


def make_synthetic_report(
    *,
    samples: list[float] | None = None,
    profile: str = "release",
    os_name: str = "Linux",
    arch: str = "x86_64",
    workers: int = 1,
    seed: int = 42,
    trace_mode: str = "native",
    telemetry_mode: str = "off",
    rss_source: str = "launcher",
    stale: bool = False,
    checksum: str = "133544064",
    pairs: int = 1000,
    schema_version: int = 1,
) -> dict:
    s = list(samples) if samples is not None else [10.0, 10.1, 9.9, 10.0, 10.05, 9.95, 10.0, 10.02, 9.98, 10.01]
    return {
        "schema_version": schema_version,
        "suite": "concurrency",
        "timestamp_utc": "2026-12-29T00:00:00Z",
        "git": {"commit": "a" * 40, "branch": "main", "dirty": False},
        "host": {
            "os": os_name,
            "os_release": "6.8.0",
            "arch": arch,
            "cpu_model": "Test CPU",
            "cpu_count": 4,
            "rlimit_nofile_soft": 1024,
            "rlimit_nofile_hard": 65536,
        },
        "toolchain": {
            "trout_bin": "/tmp/trout",
            "trout_version": "trout 0.2.0",
            "trout_sha256": "0" * 64,
            "trout_mtime_utc": "2026-12-29 00:00 UTC",
            "trout_stale": stale,
            "trout_rt_archive": "/tmp/libtrout_rt.a",
            "trout_rt_sha256": "1" * 64,
            "trout_rt_stale": False,
            "rss_source": rss_source,
        },
        "config": {
            "profile": profile,
            "suite_tier": "smoke",
            "runs": len(s),
            "warmup": 2,
            "telemetry_mode": telemetry_mode,
            "trace_mode": trace_mode,
            "seed": seed,
            "workers": workers,
            "capacities": {"spawn_completions": {"in_flight_bound": 2}},
            "load": {"spawn_completions": {"pairs": pairs}},
        },
        "workloads": {
            "spawn_completions": {
                "status": "ok",
                "kind": "spawn",
                "config": {"pairs": pairs, "cumulative_completions": pairs * 2, "in_flight_bound": 2},
                "build": {"cold_ms": 100.0, "incremental_ms": 10.0, "raw_bytes": 50000, "stripped_bytes": 20000},
                "correctness": {
                    "checksum": checksum,
                    "expected_checksum": checksum,
                    "verified": True,
                },
                "metrics": {
                    "wall_ms": conc.summarize_samples(s) if s else {"samples": []},
                    "maxrss_kib": {"median": 2048, "max": 2048, "samples": [2048] * len(s)},
                },
                "telemetry": None,
            },
            "dynamic_task_group_completions": {
                "status": "pending",
                "blocked_by": "#231",
                "reason": "pending dynamic task groups",
                "kind": "spawn",
            },
        },
    }


class ToolchainDiscoveryTests(unittest.TestCase):
    def test_discover_prefers_newer_mtime_between_release_and_debug(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_repo = Path(tmp)
            rel = fake_repo / "target/release" / bench_run.executable("trout")
            dbg = fake_repo / "target/debug" / bench_run.executable("trout")
            rel.parent.mkdir(parents=True)
            dbg.parent.mkdir(parents=True)
            rel.write_text("old-release")
            dbg.write_text("new-debug")
            os.utime(rel, (1_700_000_000, 1_700_000_000))
            os.utime(dbg, (1_700_001_000, 1_700_001_000))

            old_env = os.environ.pop("TROUT_BIN", None)
            try:
                self.assertEqual(bench_run.discover_trout(fake_repo), dbg)
                os.utime(rel, (1_700_002_000, 1_700_002_000))
                self.assertEqual(bench_run.discover_trout(fake_repo), rel)
            finally:
                if old_env is not None:
                    os.environ["TROUT_BIN"] = old_env

    def test_staleness_detects_binary_older_than_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_repo = Path(tmp)
            src = fake_repo / "crates/trout-runtime/src/lib.rs"
            src.parent.mkdir(parents=True)
            src.write_text("// src")
            art = fake_repo / "target/release" / bench_run.executable("trout")
            art.parent.mkdir(parents=True)
            art.write_text("bin")
            os.utime(art, (1_700_000_000, 1_700_000_000))
            os.utime(src, (1_700_001_000, 1_700_001_000))

            stale, newest = bench_run.check_artifact_staleness(art, fake_repo)
            self.assertTrue(stale)
            self.assertEqual(newest, src)

            os.utime(art, (1_700_002_000, 1_700_002_000))
            stale2, _ = bench_run.check_artifact_staleness(art, fake_repo)
            self.assertFalse(stale2)


class RegressionGateAndCompatibilityTests(unittest.TestCase):
    def test_identical_baseline_passes(self):
        base = make_synthetic_report()
        cand = make_synthetic_report()
        comp = conc.compare_reports(base, cand)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "pass")
        self.assertEqual(comp["workloads"]["spawn_completions"]["verdict"], "pass")

    def test_detects_deliberate_slowdown(self):
        base = make_synthetic_report(samples=[10.0, 10.05, 9.95, 10.02, 9.98, 10.01, 9.99, 10.0, 10.03, 9.97])
        slow = make_synthetic_report(samples=[11.2, 11.25, 11.15, 11.22, 11.18, 11.21, 11.19, 11.2, 11.23, 11.17])
        comp = conc.compare_reports(base, slow)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "regression")
        self.assertEqual(comp["workloads"]["spawn_completions"]["verdict"], "regression")

    def test_detects_noisy_inconclusive_comparison(self):
        base = make_synthetic_report(samples=[9.2, 10.8, 9.4, 10.6, 9.5, 10.5, 9.3, 10.7])
        noisy = make_synthetic_report(samples=[10.7, 9.3, 10.6, 9.4, 10.5, 9.5, 10.8, 9.2])
        comp = conc.compare_reports(base, noisy, median_limit_pct=2.0)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "inconclusive")

    def test_detects_wrong_output_checksum_mismatch(self):
        base = make_synthetic_report(checksum="133544064")
        bad = make_synthetic_report(checksum="999999999")
        comp = conc.compare_reports(base, bad)
        self.assertFalse(comp["compatible"])
        self.assertTrue(any("checksum mismatch" in e for e in comp["errors"]))

    def test_detects_missing_samples(self):
        base = make_synthetic_report()
        missing = make_synthetic_report(samples=[])
        comp = conc.compare_reports(base, missing, min_samples=3)
        self.assertFalse(comp["compatible"])
        self.assertTrue(any("missing samples" in e for e in comp["errors"]))

    def test_detects_stale_toolchain(self):
        base = make_synthetic_report(stale=False)
        stale = make_synthetic_report(stale=True)
        comp = conc.compare_reports(base, stale, reject_stale=True)
        self.assertFalse(comp["compatible"])
        self.assertTrue(any("stale toolchain" in e for e in comp["errors"]))

    def test_rejects_incompatible_settings(self):
        base = make_synthetic_report()
        cases = [
            ("schema_version", make_synthetic_report(schema_version=99)),
            ("host.os", make_synthetic_report(os_name="Darwin")),
            ("host.arch", make_synthetic_report(arch="aarch64")),
            ("config.profile", make_synthetic_report(profile="dev")),
            ("config.workers", make_synthetic_report(workers=4)),
            ("config.seed", make_synthetic_report(seed=999)),
            ("config.trace_mode", make_synthetic_report(trace_mode="sim")),
            ("config.telemetry_mode", make_synthetic_report(telemetry_mode="on")),
            ("rss_source", make_synthetic_report(rss_source="python-wait4")),
            ("workload", make_synthetic_report(pairs=2000)),
        ]
        for label, other in cases:
            with self.subTest(mismatch=label):
                comp = conc.compare_reports(base, other)
                self.assertFalse(comp["compatible"], f"expected mismatch for {label}")
                self.assertTrue(any(label in e for e in comp["errors"]), f"{label}: {comp['errors']}")

    def test_forward_compatible_when_future_issue_adds_or_promotes_workloads(self):
        base = make_synthetic_report()
        cand = copy.deepcopy(base)
        # Promote pending #231 workload to active ok and add a brand-new #235 workload
        cand["workloads"]["dynamic_task_group_completions"] = copy.deepcopy(base["workloads"]["spawn_completions"])
        cand["workloads"]["fairness_starvation_check"] = copy.deepcopy(base["workloads"]["spawn_completions"])
        comp = conc.compare_reports(base, cand)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "pass")
        self.assertIn("dynamic_task_group_completions", comp["promoted_workloads"])
        self.assertIn("fairness_starvation_check", comp["added_workloads"])

    def test_telemetry_validator_catches_leaks_and_time_domain_mixing(self):
        good = {
            "schema_version": 1,
            "enabled": True,
            "reconciled": True,
            "time_domain": "native",
            "tasks_admitted": 10,
            "slots_reclaimed": 10,
            "live_tasks": 0,
            "live_scopes": 0,
            "outstanding_io_current": 0,
            "handles_live": 0,
            "threads_live": 0,
            "sim_time": {"elapsed_ns": 0},
            "wall_time": {"elapsed_ns": 12345},
        }
        self.assertEqual(conc.validate_telemetry_snapshot(good, expected_domain="native"), [])

        leaked = copy.deepcopy(good)
        leaked["handles_live"] = 2
        self.assertTrue(any("handles_live" in e for e in conc.validate_telemetry_snapshot(leaked)))

        mixed = copy.deepcopy(good)
        mixed["sim_time"]["elapsed_ns"] = 500
        self.assertTrue(any("sim_time" in e for e in conc.validate_telemetry_snapshot(mixed)))

    def test_compare_cli_exit_codes(self):
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            base_p = t / "base.json"
            pass_p = t / "pass.json"
            slow_p = t / "slow.json"
            noisy_p = t / "noisy.json"
            bad_p = t / "bad.json"

            base_p.write_text(json.dumps(make_synthetic_report()))
            pass_p.write_text(json.dumps(make_synthetic_report()))
            slow_p.write_text(json.dumps(make_synthetic_report(samples=[12.0] * 10)))
            noisy_base_p = t / "noisy_base.json"
            noisy_base_p.write_text(json.dumps(make_synthetic_report(samples=[9.2, 10.8, 9.4, 10.6, 9.5, 10.5, 9.3, 10.7])))
            noisy_p.write_text(json.dumps(make_synthetic_report(samples=[10.7, 9.3, 10.6, 9.4, 10.5, 9.5, 10.8, 9.2])))
            bad_p.write_text(json.dumps(make_synthetic_report(profile="dev")))

            self.assertEqual(conc.main(["compare", str(base_p), str(pass_p), "--strict-gate"]), 0)
            self.assertEqual(conc.main(["compare", str(base_p), str(slow_p), "--strict-gate"]), 1)
            self.assertEqual(conc.main(["compare", str(base_p), str(bad_p), "--strict-gate"]), 1)
            self.assertEqual(conc.main(["compare", str(noisy_base_p), str(noisy_p), "--strict-gate"]), 2)

    def test_explicit_skip_reports_reason_without_synthetic_zeros(self):
        base = make_synthetic_report()
        cand = make_synthetic_report()
        cand["workloads"]["idle_loopback_sockets"] = {
            "status": "skipped",
            "reason": "RLIMIT_NOFILE soft limit (1024) is below required 10064 descriptors",
            "kind": "sockets",
        }
        base["workloads"]["idle_loopback_sockets"] = copy.deepcopy(cand["workloads"]["idle_loopback_sockets"])
        comp = conc.compare_reports(base, cand)
        self.assertTrue(comp["compatible"])
        self.assertEqual(comp["verdict"], "pass")
        self.assertIn("idle_loopback_sockets", comp["skipped_workloads"])
        self.assertNotIn("metrics", cand["workloads"]["idle_loopback_sockets"])


class EndToEndSmokeTests(unittest.TestCase):
    def test_smoke_suite_runs_validates_and_reconciles_telemetry(self):
        trout_bin = bench_run.discover_trout(REPO)
        if trout_bin is None:
            self.skipTest("trout binary not built yet")
        with tempfile.TemporaryDirectory() as tmp:
            out_json = Path(tmp) / "smoke.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "concurrency.py"),
                    "run",
                    "--profile", "dev",
                    "--suite", "smoke",
                    "--runs", "1",
                    "--warmup", "0",
                    "--telemetry", "both",
                    "--trout-bin", str(trout_bin),
                    "--out", str(out_json),
                ],
                cwd=str(REPO),
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}")
            report = json.loads(out_json.read_text())
            self.assertEqual(report["schema_version"], 1)
            self.assertEqual(report["suite"], "concurrency")
            self.assertIn("telemetry_overhead", report)
            self.assertTrue(report["telemetry_overhead"]["compatible"])

            for name in conc.ACTIVE_WORKLOAD_ORDER:
                entry = report["workloads"][name]
                self.assertIn(entry["status"], ("ok", "skipped"), f"{name}: {entry}")
                if entry["status"] == "skipped":
                    self.assertTrue(entry.get("reason"), f"skipped {name} must report a reason")
                    self.assertNotIn("metrics", entry, f"skipped {name} must not emit synthetic zeros")
                else:
                    self.assertTrue(entry["correctness"]["verified"], f"{name} correctness not verified")
                    self.assertGreaterEqual(len(entry["metrics"]["wall_ms"]["samples"]), 1)

            # Verify pending dynamic workloads are explicitly marked pending
            for pname in conc.PENDING_WORKLOADS:
                self.assertEqual(report["workloads"][pname]["status"], "pending")


if __name__ == "__main__":
    unittest.main()
