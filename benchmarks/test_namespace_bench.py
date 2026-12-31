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

    def test_loader_requires_all_modules_and_matching_probe_sources(self):
        r = self.report
        for lane in ("base", "candidate"):
            r[lane].update(loader="a" * 64, loader_source="b" * 64)
        for settings in (r["meta"], r["base"]["configuration"], r["candidate"]["configuration"]):
            settings.update(load_only=True, aa=False, base_layout="unique", repeated=False)
        _, _, files, _, _ = next(bench.namespaces.fanout(1, 1, bench.SEED, ["unique"]))
        row = dict(phases={"cold-load": dict(wall_ms=5, load_ms=2, maxrss_kib=1024)},
                   commands={"cold-load": ["namespace_load", "inputs"]}, loaded_units=2,
                   output="2\n", input_sha256=bench.digest(files))
        pair = dict(order=["base", "candidate"], base=row, candidate=copy.deepcopy(row))
        r["cases"] = {"1/1": [pair]}
        self.assertEqual(bench.compare(r)["1/1/cold-load/load_ms"]["status"], "smoke")
        pair["candidate"]["loaded_units"] = 1
        with self.assertRaisesRegex(ValueError, "incomplete module load"):
            bench.compare(r)
        r["candidate"]["loader_source"] = "c" * 64
        with self.assertRaisesRegex(ValueError, "incompatible loader probes"):
            bench.compare(r)
