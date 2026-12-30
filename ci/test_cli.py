"""Exercise the public CLI, including the JSON contract seen by agent clients."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
TROUT = Path(os.environ.get("TROUT_BIN", ROOT / "target/debug/trout")).resolve()
EXAMPLES = ROOT / "examples"
PREFIX = EXAMPLES / "prefix_sums"
SPEC = PREFIX / "prefix.spec.tr"
IMPL = PREFIX / "prefix.tr"
MUTANTS = EXAMPLES / "mutants"
PUBLISH_DEMO = ROOT / "crates/trout-cli/tests/fixtures/publish/pub-demo"
FEED = ROOT / "crates/trout-registry/tests/fixtures/feed"


def run(*args, cwd=ROOT, status=0):
    proc = subprocess.run([TROUT, *args], cwd=cwd, capture_output=True, text=True, check=False)
    if proc.returncode != status:
        raise AssertionError(f"{args}: exit {proc.returncode}\n{proc.stderr}\n{proc.stdout}")
    return proc.stdout


def invoke(*args, **kwargs):
    return json.loads(run(*args, "--json", **kwargs))


def schema(value):
    """Keep field names, primitive types and distinct array element shapes."""
    if isinstance(value, dict):
        return {k: schema(v) for k, v in sorted(value.items())}
    if isinstance(value, list):
        shapes = {json.dumps(schema(v), sort_keys=True) for v in value}
        return [json.loads(shape) for shape in sorted(shapes)]
    return {bool: "boolean", int: "integer", float: "number",
            str: "string", type(None): "null"}[type(value)]


class CliContracts(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.tmp = Path(temp.name)
        self.taint = self.tmp / "boundary.tr"
        self.taint.write_text(
            "pub ghost fn positive(x: i64) -> bool { x > 0 }\n"
            "@unverified\nfn raw(x: i64) -> i64 ens positive(ret) { x }\n"
            "fn caller(x: i64) -> i64 { raw(x) }\n"
        )

    def cli_schemas(self):
        demo = EXAMPLES / "project_demo/trout.toml"
        planner = EXAMPLES / "fetch_context"
        cases = {
            "check": invoke("check", self.taint, status=1),
            "describe_index": invoke("describe", cwd=self.tmp),
            "describe_diagnostics": invoke("describe", "diagnostics", cwd=self.tmp),
            "describe_diagnostics_item": invoke("describe", "diagnostics", "V0104", cwd=self.tmp),
            "describe_features": invoke("describe", "features", cwd=self.tmp),
            "describe_features_item": invoke("describe", "features", "contracts", cwd=self.tmp),
            "describe_syntax": invoke("describe", "syntax", cwd=self.tmp),
            "describe_syntax_construct": invoke("describe", "syntax", "match", cwd=self.tmp),
            "describe_syntax_keyword": invoke("describe", "syntax", "while", cwd=self.tmp),
            "describe_syntax_operator": invoke("describe", "syntax", "+%", cwd=self.tmp),
            "describe_types": invoke("describe", "types", cwd=self.tmp),
            "describe_types_item": invoke("describe", "types", "i64", cwd=self.tmp),
            "describe_unknown_topic": invoke("describe", "__nonexistent__", cwd=self.tmp, status=1),
            "verify": invoke("verify", SPEC, IMPL),
            "verify_refuted": invoke("verify", SPEC, MUTANTS / "prefix_sums_wrong_len.tr", status=1),
            "verify_unknown": invoke("verify", "--rlimit", "0", SPEC, IMPL, status=1),
            "test": invoke("test", EXAMPLES / "runnable/stdlib_dyn_and_tests.tr"),
            "run": invoke("run", "--manifest", demo),
            "build": invoke("build", "-o", self.tmp / "demo.o", "--manifest", demo),
            "sim": invoke("sim", "--seed", "42"),
            "bench": invoke("bench", "--iters", "1", EXAMPLES / "runnable/bench_matrix_pool.tr"),
            "query_surface": invoke("query", "surface", SPEC, IMPL),
            "query_effects": invoke("query", "effects", SPEC, IMPL),
            "query_proof": invoke("query", "proof", SPEC, IMPL),
            "query_trust": invoke("query", "trust-audit", self.taint),
            "query_layout": invoke("query", "layout", planner / "planner.spec.tr", planner / "planner.tr"),
            "publish_dry_run": invoke("publish", "--dry-run", "--manifest", PUBLISH_DEMO / "trout.toml"),
            "registry_admit_listed": self.admit("v0.3.0"),
            "registry_admit_rejected": self.admit("v9.9.9", status=1),
        }
        return schema(cases)

    def admit(self, tag, status=0):
        """`trout registry admit` on a release the example feed already lists."""
        release = FEED / "releases/trout-http"
        record = json.loads((release / "0.3.0.json").read_text())
        digest = record["archive"]["sha256"]
        registrations = self.tmp / "registrations"
        registrations.mkdir(exist_ok=True)
        return json.loads(run(
            "registry", "admit", "--feed", FEED, "--registrations", registrations,
            "--record", release / "0.3.0.json",
            "--bundle", release / "0.3.0.sigstore.json",
            "--archive", FEED / "blobs/sha256" / digest[:2] / digest,
            "--tag", tag, "--gates", "static", status=status))

    def test_json_schemas(self):
        expected = json.loads(Path(__file__).with_name("snapshots").joinpath("cli.json").read_text())
        self.maxDiff = None
        self.assertEqual(self.cli_schemas(), expected)

    def test_spec_lock_mutations(self):
        approved = self.tmp / "approved.lock"
        run("spec", "lock", SPEC, IMPL, "-o", approved)
        project = self.tmp / "project"
        project.mkdir()
        manifest = project / "trout.toml"
        manifest.write_text('[package]\nentry = "prefix.tr"\n')
        for src in (SPEC, IMPL):
            shutil.copy(src, project)
        args = ("verify", "--lock-baseline", approved, "--manifest", manifest)
        self.assertTrue(invoke(*args)["verified"])

        def codes(report):
            return {v["code"] for v in report["lock_violations"]}

        with manifest.open("a") as out:
            out.write('[trust]\nmodules = ["extra.tr"]\n')
        self.assertEqual(codes(invoke(*args, status=1)), {"L0102"})
        local = project / "trout.lock.spec"
        run("spec", "lock", "--manifest", manifest, "-o", local)
        self.assertEqual(codes(invoke(*args, status=1)), {"L0102", "L0103"})
        manifest.write_text('[package]\nentry = "prefix.tr"\n')
        self.assertEqual(codes(invoke(*args, status=1)), {"L0103"})
        # Retaining the old root hash cannot hide an edited entry.
        local.write_text(approved.read_text().replace("spec.math.prefix", "spec.other"))
        self.assertEqual(codes(invoke(*args, status=1)), {"L0103"})
        shutil.copy(approved, local)
        spec = project / SPEC.name
        spec.write_text(spec.read_text().replace("xs.len <= 1_000_000", "xs.len <= 100"))
        self.assertIn("L0101", codes(invoke(*args, status=1)))

    def test_verifier_mutations(self):
        vacuous = self.tmp / "vacuous.tr"
        vacuous.write_text("fn impossible(x: i64) -> i64 req x > 5 && x < 3 ens ret == 0 { 0 }")
        for code, args in [
            ("V0101", [SPEC, MUTANTS / "prefix_sums_pool_too_small.tr"]),
            ("V0104", [SPEC, MUTANTS / "prefix_sums_wrong_len.tr"]),
            ("V0108", [MUTANTS / "prefix_sums_overflow.tr"]),
            ("V0201", [vacuous]),
            ("V0401", ["--rlimit", "0", SPEC, IMPL]),
        ]:
            with self.subTest(code=code):
                report = invoke("verify", *args, status=1)
                self.assertFalse(report["verified"])
                self.assertIn(code, {o["code"] for r in report["reports"] for o in r["obligations"]
                                     if o["status"] in ("unknown", "refuted")})
        diag = invoke("verify", self.taint, status=1)["check_diagnostics"]
        self.assertEqual({d["code"] for d in diag}, {"V0301", "V0302"})

    def test_zero_obligation_reporting(self):
        mixed = self.tmp / "mixed.tr"
        mixed.write_text(
            "pub fn clamp(x: i64, lo: i64, hi: i64) -> i64\n"
            "  req lo <= hi\n"
            "  ens ret >= lo && ret <= hi\n"
            "{\n"
            "    if x < lo { lo } else if x > hi { hi } else { x }\n"
            "}\n"
            "pub fn helper(a: i64, b: i64) -> i64 { a + b }\n"
        )
        text = run("verify", mixed)
        self.assertIn("clamp -> proven (", text)
        self.assertIn("helper -> checked (0 obligations)", text)
        self.assertIn("summary: 1 symbol with obligations (1 proven, 0 refuted, 0 unknown), 1 symbol with 0 obligations", text)

        data = invoke("verify", mixed)
        self.assertTrue(data["verified"])
        self.assertEqual(data["symbols_with_obligations"], 1)
        self.assertEqual(data["symbols_without_obligations"], 1)
        self.assertGreaterEqual(data["total_obligations"], 1)
        by_sym = {r["symbol"]: r for r in data["reports"]}
        self.assertTrue(by_sym["clamp"]["has_obligations"])
        self.assertGreaterEqual(by_sym["clamp"]["obligation_count"], 1)
        self.assertFalse(by_sym["helper"]["has_obligations"])
        self.assertEqual(by_sym["helper"]["obligation_count"], 0)
        self.assertEqual(by_sym["helper"]["status"], "proven")

        qproof = invoke("query", "proof", mixed)
        q_by_sym = {r["symbol"]: r for r in qproof}
        self.assertTrue(q_by_sym["clamp"]["has_obligations"])
        self.assertFalse(q_by_sym["helper"]["has_obligations"])
        self.assertEqual(q_by_sym["helper"]["obligation_count"], 0)


if __name__ == "__main__":
    unittest.main()
