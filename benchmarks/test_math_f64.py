#!/usr/bin/env python3
"""Comparator and harness tests for benchmarks/math_f64.py (Epic #280 / #282).

Synthetic cases need no toolchain. Integration cases run only when TROUT_BIN points at a built
`trout` (they are skipped otherwise, so hosted CI stays toolchain-light).
"""
from __future__ import annotations

import copy
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT))

import math_f64 as mf  # noqa: E402

STEADY = [10.0 + 0.01 * (i % 5) for i in range(30)]


def entry(samples, digest="d1", family="powi", verified=True, src="s1", size=1000, kind="workload"):
    return {
        "spec": {"id": "x", "kind": kind, "family": family, "source_sha256": src},
        "correctness": {"verified": verified, "digest": digest, "detail": "ok" if verified else "bad"},
        "size": {"stripped_bytes": size},
        "metrics": {"wall_ms": mf.conc.summarize_samples(samples),
                    "maxrss_kib": mf.conc.summarize_samples([4096.0] * len(samples))},
    }


def report(cases, *, trout="t" * 64, std="s" * 64, cpu="cpu", verified=True, suite="controlled"):
    return {
        "schema": mf.SCHEMA, "schema_version": mf.SCHEMA_VERSION, "suite": suite,
        "config": {"iters": 10, "backends": ["llvm"], "modes": ["latency"]},
        "host": {"os": "Linux", "arch": "x86_64", "cpu_model": cpu},
        "side": {"trout_sha256": trout, "rt_sha256": "r" * 64, "std_digest": std, "git": {"commit": "c"}},
        "std_binding": {"verified": verified},
        "cases": cases,
    }


class ComparatorTests(unittest.TestCase):
    def cmp(self, base_samples, cand_samples, **kw):
        base = report({"a": entry(base_samples)})
        cand = report({"a": entry(cand_samples, **kw.pop("entry_kw", {}))}, **kw.pop("report_kw", {}))
        return mf.compare_reports(base, cand, **kw)

    def test_identical_passes(self):
        self.assertEqual(self.cmp(STEADY, STEADY)["verdict"], mf.PASS)

    def test_sustained_slowdown_is_regression(self):
        self.assertEqual(self.cmp(STEADY, [x * 1.10 for x in STEADY])["verdict"], mf.REGRESSION)

    def test_noisy_samples_are_inconclusive(self):
        noisy = [4.0 if i % 2 else 16.0 for i in range(30)]
        self.assertEqual(self.cmp(noisy, list(reversed(noisy[1:])) + [4.0])["verdict"], mf.INCONCLUSIVE)

    def test_aa_regression_becomes_noise(self):
        slow = [x * 1.10 for x in STEADY]
        self.assertEqual(self.cmp(STEADY, slow, aa=True)["verdict"], mf.INCONCLUSIVE)

    def test_invalid_output_unverified_and_changed(self):
        self.assertEqual(self.cmp(STEADY, STEADY, entry_kw={"verified": False})["verdict"], mf.INVALID)
        self.assertEqual(self.cmp(STEADY, STEADY, entry_kw={"digest": "d2"})["verdict"], mf.INVALID)

    def test_documented_output_change_allowed_only_for_family(self):
        ok = self.cmp(STEADY, STEADY, entry_kw={"digest": "d2"}, allow_output_change={"powi"})
        self.assertEqual(ok["verdict"], mf.PASS)
        self.assertTrue(ok["cases"]["a"]["documented_output_change"])
        other = self.cmp(STEADY, STEADY, entry_kw={"digest": "d2"}, allow_output_change={"powf"})
        self.assertEqual(other["verdict"], mf.INVALID)

    def test_missing_case_and_source_mismatch(self):
        base = report({"a": entry(STEADY), "b": entry(STEADY)})
        cand = report({"a": entry(STEADY)})
        self.assertEqual(mf.compare_reports(base, cand)["verdict"], mf.INVALID)
        cand = report({"a": entry(STEADY, src="other"), "b": entry(STEADY)})
        self.assertEqual(mf.compare_reports(base, cand)["cases"]["a"]["verdict"], mf.INVALID)

    def test_provenance_mismatches_are_invalid(self):
        base = report({"a": entry(STEADY)})
        for kw in ({"cpu": "other"}, {"verified": False}):
            self.assertEqual(mf.compare_reports(base, report({"a": entry(STEADY)}, **kw))["verdict"], mf.INVALID)
        broken = report({"a": entry(STEADY)})
        broken["side"]["std_digest"] = ""
        self.assertEqual(mf.compare_reports(base, broken)["verdict"], mf.INVALID)

    def test_same_std_rejected_when_change_expected_and_aa_needs_identity(self):
        base, cand = report({"a": entry(STEADY)}), report({"a": entry(STEADY)})
        self.assertEqual(mf.compare_reports(base, cand, expect_std_change=True)["verdict"], mf.INVALID)
        cand = report({"a": entry(STEADY)}, std="z" * 64)
        self.assertEqual(mf.compare_reports(base, cand, aa=True)["verdict"], mf.INVALID)

    def test_too_few_samples_is_invalid(self):
        self.assertEqual(self.cmp(STEADY[:5], STEADY[:5])["verdict"], mf.INVALID)

    def test_control_size_growth_is_regression(self):
        base = report({"a": entry(STEADY, kind="control")})
        base["cases"] = {"control/noop/llvm": entry(STEADY, kind="control")}
        cand = report({"control/noop/llvm": entry(STEADY, size=1100, kind="control")})
        self.assertEqual(mf.compare_reports(base, cand)["verdict"], mf.REGRESSION)


class ModelTests(unittest.TestCase):
    def test_every_workload_renders_and_models_are_deterministic(self):
        for wl in mf.WORKLOADS:
            for mode in ("latency", "throughput"):
                self.assertIn("kernel(", mf.render_source(wl, mode, 10))
                self.assertEqual(mf.model_digest(wl, mode, 50), mf.model_digest(wl, mode, 50))


TROUT = os.environ.get("TROUT_BIN")
STD = ROOT.parent / "std"


@unittest.skipUnless(TROUT and Path(TROUT).is_file(), "TROUT_BIN not set")
class IntegrationTests(unittest.TestCase):
    def side(self, std: Path) -> "mf.Side":
        return mf.Side("t", Path(TROUT), mf.bench_run.discover_trout_rt_archive(), std)

    def test_exact_models_match_compiled_programs(self):
        side = self.side(STD)
        with tempfile.TemporaryDirectory() as t:
            for name in ("control_loop", "sqrt", "mul_add", "floor", "ceil"):
                wl = mf.WORKLOAD_BY_NAME[name]
                for mode in ("latency", "throughput"):
                    for be in ("cranelift", "llvm"):
                        spec = mf.case_specs("smoke", [name], [be], [mode], 3000, False)[0]
                        bc = mf.build_case(side, spec, Path(t) / f"{name}{mode}{be}")
                        self.assertTrue(bc.record["correctness"]["verified"], bc.record["correctness"])
                        self.assertEqual(bc.record["correctness"]["digest"], str(mf.model_digest(wl, mode, 3000)))

    def test_compiler_uses_matching_std_tree(self):
        with tempfile.TemporaryDirectory() as t:
            fake = Path(t) / "std"
            shutil.copytree(STD, fake)
            with (fake / "math.tr").open("a") as f:
                f.write("\npub fn sqrt_marker() -> i64 {\n    7\n}\n")
            src = Path(t) / "p.tr"
            src.write_text("use std::math\n\npub fn main() -> i64 ! IO {\n    println(math::sqrt_marker())\n    0\n}\n")
            exe = Path(t) / mf.bench_run.executable("p")
            mf.build(self.side(fake), src, exe, mf.BACKENDS["cranelift"], Path(t) / "c1")
            self.assertEqual(mf.db.measure_command([str(exe)])["stdout"].strip(), "7")
            with self.assertRaises(RuntimeError):
                mf.build(self.side(STD), src, exe, mf.BACKENDS["cranelift"], Path(t) / "c2")
            self.assertTrue(mf.verify_std_binding(self.side(fake))["verified"])


if __name__ == "__main__":
    unittest.main()
