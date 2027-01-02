#!/usr/bin/env python3
"""Unit tests for benchmarks/i18n_bench.py statistics, gate classification, and provenance."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

import i18n_bench as ib  # noqa: E402


class TestI18nBench(unittest.TestCase):
    def test_summarize_samples_metrics(self) -> None:
        samples = [10.0, 12.0, 11.0, 15.0, 10.5, 11.5, 12.5, 13.0, 10.2, 20.0]
        rss = [2048] * 10
        s = ib.summarize_samples(samples, rss, ops_per_run=1000)
        self.assertEqual(s["trials"], 10)
        self.assertEqual(s["ops_per_run"], 1000)
        self.assertAlmostEqual(s["median_ms"], 11.75, places=3)
        self.assertEqual(s["p95_ms"], 20.0)
        self.assertEqual(s["peak_rss_kib"], 2048)
        self.assertGreater(s["ops_per_sec"], 0.0)

    def test_compare_reports_pass_and_regression(self) -> None:
        base_ms = [10.0 + (i % 3) * 0.01 for i in range(30)]
        same_ms = [10.0 + (i % 3) * 0.01 for i in range(30)]
        slow_ms = [11.0 + (i % 3) * 0.01 for i in range(30)]

        def mk(ms: list[float], size: int = 1000, out: str = "42") -> dict:
            d = ib.summarize_samples(ms, [2048] * len(ms), 100)
            d["stdout"] = out
            d["build"] = {"stripped_bytes": size, "raw_bytes": size + 100, "build_ms": 50.0}
            return d

        pass_cmp = ib.compare_reports({"llvm": {"noop": mk(base_ms)}}, {"llvm": {"noop": mk(same_ms)}})
        self.assertEqual(pass_cmp["overall_verdict"], "pass")
        self.assertEqual(pass_cmp["backends"]["llvm"]["noop"]["verdict"], "pass")
        self.assertEqual(pass_cmp["backends"]["llvm"]["noop"]["stripped_bytes_delta"], 0)

        reg_cmp = ib.compare_reports({"llvm": {"noop": mk(base_ms)}}, {"llvm": {"noop": mk(slow_ms, 1200)}})
        self.assertEqual(reg_cmp["overall_verdict"], "regression")
        self.assertEqual(reg_cmp["backends"]["llvm"]["noop"]["verdict"], "regression")
        self.assertEqual(reg_cmp["backends"]["llvm"]["noop"]["stripped_bytes_delta"], 200)

    def test_compare_reports_rejects_stdout_mismatch(self) -> None:
        ms = [10.0] * 10
        base = {
            "llvm": {
                "noop": {
                    **ib.summarize_samples(ms, [1024] * 10, 1),
                    "stdout": "100",
                    "build": {"stripped_bytes": 520},
                }
            }
        }
        cand = {
            "llvm": {
                "noop": {
                    **ib.summarize_samples(ms, [1024] * 10, 1),
                    "stdout": "101",
                    "build": {"stripped_bytes": 520},
                }
            }
        }
        with self.assertRaises(RuntimeError):
            ib.compare_reports(base, cand)

    def test_gzip_json_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "report.json.gz"
            payload = {"schema": ib.SCHEMA, "schema_version": ib.SCHEMA_VERSION, "ok": True}
            ib.write_json(p, payload)
            loaded = ib.read_json(p)
            self.assertEqual(loaded, payload)


if __name__ == "__main__":
    unittest.main()
