"""Determinism and oracle checks for the namespace benchmark corpus."""

import hashlib
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from benchmarks import namespaces as ns


class NamespaceCorpusTests(unittest.TestCase):
    def test_relocation_preserves_all_inputs_and_oracles(self):
        with tempfile.TemporaryDirectory() as tmp:
            left, right = [Path(tmp) / name for name in ("left", "right")]
            index = ns.generate(left, ns.corpus())
            self.assertEqual(index, ns.generate(right, ns.corpus()))
            self.assertEqual((left / "index.json").read_bytes(), (right / "index.json").read_bytes())
            for name, case in index.items():
                for path, digest in case["sha256"].items():
                    data = (left / name / path).read_bytes()
                    self.assertEqual(hashlib.sha256(data).hexdigest(), digest)
                    self.assertEqual(data, (right / name / path).read_bytes())
                for path in case["inputs"]:
                    self.assertIn(path, case["sha256"])
            first = index["loose-json-html"]
            second = index["loose-html-json"]
            self.assertEqual(first["inputs"][1:], list(reversed(second["inputs"][1:])))
            self.assertEqual(first["expected"], second["expected"])

    def test_comparable_controls_match_pre_series_capture(self):
        baseline = Path(__file__).parent / "baselines" / "issue-393-linux-x86_64-controls.json"
        cases = json.loads(baseline.read_text())["cases"]
        with tempfile.TemporaryDirectory() as tmp:
            index = ns.generate(Path(tmp), ns.corpus(public_fields=False))
        for name, captured in cases.items():
            with self.subTest(case=name):
                self.assertEqual(index[name], {k: v for k, v in captured.items() if k != "results"})

    def test_scale(self):
        for depth in (1, 4, 16):
            flat, nested = ns.fanout(10, depth, 391)
            files = nested[2]
            leaves = [Path(path) for path in files if path != "main.tr"]
            self.assertEqual(len(leaves), 10)
            for path in leaves:
                self.assertEqual(len(path.parts), depth)
                self.assertEqual(files[path.as_posix()].count("pub fn "), 10)
            self.assertEqual(nested[-1], flat[-1])
            self.assertNotEqual(nested[-1], list(ns.fanout(10, depth, 392))[1][-1])
            self.assertEqual((flat, nested), tuple(ns.fanout(10, depth, 391)))

    def test_negative_case_requires_a_checker_error_naming_the_target(self):
        case = {"inputs": ["main.tr"], "expected": {"diagnostic": "jsno"}}
        for message, matches in [("unknown qualifier jsno", True), ("duplicate encode", False)]:
            output = json.dumps([{"severity": "error", "message": message}]).encode()
            result = subprocess.CompletedProcess([], 1, output, b"")
            with self.subTest(message=message), patch.object(subprocess, "run", return_value=result):
                if matches:
                    results = ns.run_case("trout", Path("."), case, {})
                    self.assertEqual([row["args"] for row in results], [["check", "--json", "main.tr"]])
                else:
                    with self.assertRaises(ValueError):
                        ns.run_case("trout", Path("."), case, {})

    def test_wrong_output_and_failed_check_never_pass(self):
        case = {"inputs": ["main.tr"], "expected": {"stdout": "42\n"}}
        for code in (0, 1):
            result = subprocess.CompletedProcess([], code, b"41\n", b"")
            with self.subTest(code=code), patch.object(subprocess, "run", return_value=result):
                with self.assertRaises(ValueError):
                    ns.run_case("trout", Path("."), case, {})


if __name__ == "__main__":
    unittest.main()
