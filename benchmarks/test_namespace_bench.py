import copy
import json
import unittest
from pathlib import Path

from benchmarks import namespace_bench as bench


class GateTests(unittest.TestCase):
    def setUp(self):
        path = Path(__file__).parent / "baselines/issue-393-linux-x86_64-paired-smoke.json"
        self.report = json.loads(path.read_text())

    def test_smoke(self):
        decisions = bench.compare(self.report)
        self.assertEqual(decisions["workflow/edit-body/first_test_ms"]["status"], "smoke")

    def test_rejects_wrong_result_and_provenance(self):
        for key, value in [("output", "99\n"), ("input_sha256", "0" * 64)]:
            row = copy.deepcopy(self.report)
            row["cases"]["workflow"][0]["candidate"][key] = value
            with self.assertRaises(ValueError):
                bench.compare(row)
        self.report["candidate"]["configuration"]["backend"] = "other"
        with self.assertRaises(ValueError):
            bench.compare(self.report)

    def test_paired_regression_and_noise(self):
        r = self.report
        original, = r["cases"]["workflow"]
        pairs = []
        for i in range(30):
            pair = copy.deepcopy(original)
            if i % 2:
                pair["order"].reverse()
            pair["base"]["phases"]["cold-check"]["wall_ms"] = 10
            pair["candidate"]["phases"]["cold-check"]["wall_ms"] = 11
            pairs.append(pair)
        r["cases"]["workflow"] = pairs
        for aa, expected in [(False, "regression"), (True, "noise")]:
            for settings in (r["meta"], r["base"]["configuration"], r["candidate"]["configuration"]):
                settings.update(aa=aa, warmups=2, pairs=30)
            self.assertEqual(bench.compare(r)["workflow/cold-check/wall_ms"]["status"], expected)

    def test_checks_program_exports_against_the_fixture(self):
        pair, = self.report["cases"]["workflow"]
        for lane in ("base", "candidate"):
            pair[lane]["artifact"]["exports"] = ["trout_main"]
        with self.assertRaisesRegex(ValueError, "incorrect program exports"):
            bench.compare(self.report)
