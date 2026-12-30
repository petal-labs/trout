"""Contracts for the native child launchers and Windows report compatibility."""
from __future__ import annotations

import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import concurrency as conc
import run
import windows_baseline


class ChildMeasurementTests(unittest.TestCase):
    def test_child_peak_and_cpu(self):
        code = """
import sys, time
memory = bytearray(int(sys.argv[1]) << 20)
for i in range(0, len(memory), 4096):
    memory[i] = 1
end = time.process_time() + 0.1
while time.process_time() < end:
    pass
print(sum(memory[::4096]))
"""
        def measure(mib):
            rc, text, wall, peak, user, kernel = run.run_timed_child_rusage(
                [sys.executable, "-c", code, str(mib)]
            )
            self.assertEqual((rc, text), (0, str(mib * 256)))
            self.assertGreater(wall, 0)
            self.assertGreater(user + kernel, 0)
            return peak

        low = measure(1)
        high = measure(64)
        self.assertGreater(high - low, 40 * 1024)

    def test_status_pipes_and_command_quoting(self):
        launcher = run.ensure_launcher()
        if launcher is None:
            self.skipTest("no native launcher")
        with tempfile.TemporaryDirectory(prefix="測 試 ") as tmp:
            stats = Path(tmp) / "child counters"
            code = """
import json, sys
print('x' * 200000, flush=True)
print('y' * 200000, file=sys.stderr, flush=True)
print(json.dumps(sys.argv[1:]))
sys.exit(37)
"""
            args = ["", "a b", 'a"b', "Trout 雪", "trailing slash\\", "& | > %temp%"]
            cmd = run.launcher_command(launcher, stats, [sys.executable, "-c", code, *args])
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
            self.assertEqual(proc.returncode, 37, proc.stderr[:500])
            self.assertEqual(run.read_usage(stats)[0], 37)
            stdout, argv = proc.stdout.splitlines()
            self.assertEqual(stdout, "x" * 200000)
            self.assertEqual(json.loads(argv), args)
            self.assertEqual(proc.stderr.strip(), "y" * 200000)

    @unittest.skipUnless(sys.platform == "win32", "Windows kill-on-close job")
    def test_timeout_terminates_process_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            lock = Path(tmp) / "grandchild.lock"
            code = """
import sys, time, subprocess
subprocess.Popen([sys.executable, "-c", "import sys,time; lock=open(sys.argv[1],'w'); time.sleep(60)", sys.argv[1]])
time.sleep(60)
"""
            cmd = [sys.executable, "-c", code, str(lock)]
            with self.assertRaisesRegex(RuntimeError, r"124.*(?s:.*)timeout"):
                run.run_timed_child_rusage(cmd, timeout_s=3)
            # An open file in the grandchild cannot be unlinked under Windows.
            lock.unlink()

    def test_missing_counters_are_not_zeros(self):
        with tempfile.TemporaryDirectory() as tmp:
            stats = Path(tmp) / "stats"
            with self.assertRaisesRegex(RuntimeError, "missing child counters"):
                run.read_usage(stats)
            stats.write_text("0 100 300")
            with self.assertRaises(ValueError):
                run.read_usage(stats)


class HostTests(unittest.TestCase):
    def test_windows_discovery_and_overrides(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(sys, "platform", "win32"), patch.dict(os.environ):
            root = Path(tmp)
            exe = root / "target/debug/trout.exe"
            lib = root / "target/runtime/trout_rt.lib"
            for path in (exe, lib):
                path.parent.mkdir(parents=True)
                path.touch()
            os.environ.pop("TROUT_BIN", None)
            os.environ.pop("TROUT_RT_ARCHIVE", None)
            self.assertEqual(run.discover_trout(root), exe)
            self.assertEqual(run.discover_trout_rt_archive(root), lib)
            exe = exe.rename(root / "my trout.exe")
            lib = lib.rename(root / "my runtime.lib")
            os.environ.update(TROUT_BIN=str(exe), TROUT_RT_ARCHIVE=str(lib))
            self.assertEqual(run.discover_trout(root), exe.resolve())
            self.assertEqual(run.discover_trout_rt_archive(root), lib.resolve())
            with patch.object(run.windows_host, "linker", return_value="lld-link.exe"):
                self.assertEqual(run.native_flags(lib), ["--linker", "lld-link.exe", "--runtime-archive", str(lib)])
            lib.unlink()
            with self.assertRaises(SystemExit):
                run.discover_trout_rt_archive(root)

    def test_same_revision_noise_detects_synthetic_slowdown(self):
        pairs = [{"A": 10.0, "B": 11.2} for _ in range(30)]
        with patch.object(windows_baseline, "observations", lambda value: [("runtime", value)]):
            self.assertNotIn("paired_delta", windows_baseline.noise(pairs[:1])["runtime"])
            summary = windows_baseline.noise(pairs)["runtime"]
        self.assertEqual(summary["paired_delta"]["median"]["delta_pct"], 12.0)
        self.assertGreater(summary["paired_delta"]["p95"]["ci95_low_pct"], 5.0)

    def test_report_compatibility(self):
        meta = {
            "platform": "Windows AMD64",
            "rss_source": "win32-peak-working-set",
            "trout_sha256": "0" * 64,
            "windows": dict(windows_build="10.0.26100", sdk="10", vc_tools="14", cpu="A",
                            power_scheme="balanced", tools={"lld-link": "19"}, metrics=run.windows_host.METRICS),
        }
        with tempfile.TemporaryDirectory() as tmp:
            a, b = Path(tmp) / "a", Path(tmp) / "b"
            a.write_text(json.dumps({"meta": meta, "benchmarks": {}}))
            for key, value in (("platform", "Linux x86_64"), ("trout_bin_stale", True),
                               ("windows", {}), ("windows", dict(meta["windows"], sdk="11"))):
                b.write_text(json.dumps({"meta": dict(meta, **{key: value}), "benchmarks": {}}))
                with self.assertRaises(ValueError):
                    run.compare_reports(a, b)
        report = {"schema_version": 1, "suite": "concurrency", "host": {"os": "Windows"}, "toolchain": meta}
        self.assertEqual(conc.validate_report_pair(report, report), [])
        candidate = copy.deepcopy(report)
        candidate["toolchain"]["trout_stale"] = True
        self.assertTrue(any("stale" in e for e in conc.validate_report_pair(report, candidate, reject_stale=False)))
        candidate = copy.deepcopy(report)
        candidate["toolchain"]["windows"]["power_scheme"] = "other"
        self.assertIn("Windows power_scheme mismatch", conc.validate_report_pair(report, candidate))

    def test_missing_provenance_names_fields(self):
        full = {"sdk": "10", "vc_tools": "14", "power_scheme": "p", "cpu": "c",
                "windows_build": "b", "tools": {"clang": {}}, "metrics": {"m": "d"}}
        partial = dict(full, sdk=None, vc_tools=None)
        errors = run.windows_host.compatibility({"windows": partial}, {"windows": partial})
        self.assertEqual(len(errors), 1)
        self.assertIn("sdk, vc_tools", errors[0])
        self.assertIn("Developer PowerShell", errors[0])


if __name__ == "__main__":
    unittest.main()
