"""Exercise the public CLI, including the JSON contract seen by agent clients."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tomllib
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
        self.mutant_spec = self.tmp / "prefix.spec.tr"
        shutil.copyfile(SPEC, self.mutant_spec)
        for fixture in ("prefix_sums_wrong_len.tr", "prefix_sums_pool_too_small.tr"):
            shutil.copyfile(MUTANTS / fixture, self.tmp / fixture)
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
            "describe_builtins": invoke("describe", "builtins", cwd=self.tmp),
            "describe_builtins_item": invoke("describe", "builtins", "rotate_left", cwd=self.tmp),
            "describe_builtins_qualified": invoke("describe", "builtins", "core::rotate_left", cwd=self.tmp),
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
            "verify_refuted": invoke("verify", self.mutant_spec, self.tmp / "prefix_sums_wrong_len.tr", status=1),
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

    def test_proof_replay_tracks_declaration_owners(self):
        def verify(root, cache, selected):
            (root / "main.tr").write_text(
                f"use {selected}::value as selected\n"
                "fn caller() -> i64 ens ret == 7 { selected() }\n"
            )
            good = selected == "left"
            report = invoke("verify", "--strict", "--cache-dir", cache,
                            "main.tr", "left.tr", "right.tr", cwd=root, status=0 if good else 1)
            self.assertEqual(report["verified"], good)
            caller = next(r for r in report["reports"] if r["symbol"] == "caller")
            self.assertEqual(caller["status"], "proven" if good else "refuted")
            return report

        original = self.tmp / "project"
        original.mkdir()
        for module, value in [("left", 7), ("right", 11)]:
            (original / f"{module}.tr").write_text(
                f"pub fn value() -> i64 ens ret == {value} {{ {value} }}\n")
        relocated = self.tmp / "moved"
        shutil.copytree(original, relocated)
        for first, second in [("left", "right"), ("right", "left")]:
            cache = self.tmp / f"proofs-{first}"
            verify(original, cache, first)
            verify(original, cache, second)
            good = verify(original, cache, "left")
            warm = verify(relocated, cache, "left")
            self.assertEqual(warm["reports"], good["reports"])
            self.assertEqual(warm["disk_proof_hits"], len(good["reports"]))
            verify(relocated, cache, "right")
            mixed = verify(relocated, cache, "right")
            self.assertEqual(mixed["disk_proof_hits"], len(mixed["reports"]) - 1)
            self.assertEqual(mixed["disk_proof_writes"], 0)

    def test_proof_replay_after_local_edits_matches_a_clean_verification(self):
        root = self.tmp / "edits"
        root.mkdir()
        main = root / "main.tr"
        leaf = root / "leaf.tr"
        other = root / "other.tr"
        source = ("use leaf::identity as pick\n"
                  "fn caller() -> i64 ens ret == 0 { pick(0) }\n")
        main.write_text(source)
        contract = "pub fn identity(x: i64) -> i64 req x == 0 ens ret == x { x }\n"
        leaf.write_text(contract)
        other.write_text("fn independent() -> i64 ens ret == 4 { 4 }\n")
        args = ("verify", "--strict", main, leaf, other)

        def check(hits, writes, status=0):
            edited = invoke(*args, "--cache-dir", root / "shared", status=status)
            with tempfile.TemporaryDirectory() as empty:
                fresh = invoke(*args, "--cache-dir", empty, status=status)
            self.assertEqual(edited["reports"], fresh["reports"])
            self.assertEqual(edited["disk_proof_hits"], hits)
            self.assertEqual(edited["disk_proof_writes"], writes)
            return {r["symbol"]: r["status"] for r in edited["reports"]}

        check(0, 3)
        check(3, 0)
        main.write_text(source.replace("pick", "read"))
        check(3, 0)
        main.write_text(source.replace("pick", "renamed"))
        check(2, 1)  # caller's diagnostic spans shifted
        with other.open("a") as out:
            out.write("fn extra() -> i64 { 5 }\n")
        check(3, 1)
        leaf.write_text(contract.replace("x == 0", "x == 1"))
        self.assertEqual(check(2, 1, status=1)["caller"], "refuted")
        self.assertEqual(check(3, 0, status=1)["caller"], "refuted")
        leaf.write_text(contract)
        check(4, 0)

    def test_new_callable_invalidates_an_earlier_missing_lookup(self):
        main = self.tmp / "main.tr"
        other = self.tmp / "other.tr"
        main.write_text("fn caller(x: i64) -> i64 ens ret == x { x }\n")
        other.write_text("fn spare() -> i64 { 1 }\n")
        args = ("verify", "--strict", main, other, "--cache-dir", self.tmp / "shared")
        self.assertEqual(invoke(*args)["disk_proof_hits"], 0)
        self.assertEqual(invoke(*args)["disk_proof_hits"], 2)
        with other.open("a") as out:
            out.write("fn x(v: i64) -> i64 req v > 1 { v }\n")
        isolated = invoke(*args)
        self.assertEqual(isolated["disk_proof_hits"], 2)
        self.assertEqual(isolated["disk_proof_writes"], 1)
        with main.open("a") as out:
            out.write("fn x(v: i64) -> i64 req v > 1 { v }\n")
        changed = invoke(*args)
        self.assertEqual(changed["disk_proof_hits"], 2)
        self.assertEqual(changed["disk_proof_writes"], 2)
        clean = invoke("verify", "--strict", main, other, "--cache-dir", self.tmp / "empty")
        self.assertEqual(changed["reports"], clean["reports"])

    def test_private_spec_helper_replays_its_own_contract(self):
        path = self.tmp / "helper.tr"
        path.write_text("spec Api { pub fn public_value() -> i64 ens ret == 7 }\n"
                        "impl Api { pub fn public_value() -> i64 { 7 }\n"
                        "    fn helper() -> i64 ens ret == 11 { 11 } }\n")
        args = ("verify", "--strict", "--cache-dir", self.tmp / "helper-cache", path)
        cold = invoke(*args)
        warm = invoke(*args)
        self.assertEqual(cold["reports"], warm["reports"])
        self.assertEqual(warm["disk_proof_hits"], 2)
        self.assertEqual(warm["disk_proof_writes"], 0)

    def test_spec_scoped_ghost_imports_bind_lock_and_verdict(self):
        root = self.tmp
        main = root / "main.tr"
        left, right = (root / f"{side}.tr" for side in ("left", "right"))
        good = "tok.len == 64 && key.len == 32"
        helper = "pub ghost fn allowed(tok: Bytes, key: Bytes) -> bool"
        left.write_text(f"{helper} {{ {good} }}\n")
        right.write_text(f"{helper} {{ true }}\n")

        def select(module, alias):
            main.write_text(f"spec Api {{ use {module}::allowed as {alias}\n"
                            f"pub fn read(tok: Bytes, key: Bytes) -> bool ens ret == {alias}(tok, key) }}\n"
                            f"impl Api {{ pub fn read(tok: Bytes, key: Bytes) -> bool {{ {good} }} }}\n")

        def lock(*additional):
            run("spec", "lock", main, *additional, "-o", root / "actual.lock")
            return (root / "actual.lock").read_bytes()

        def verify(*args, status=0):
            return invoke("verify", "--strict", "--cache-dir", root / "cache", main, *args, status=status)

        select("left", "predicate")
        baseline = lock()  # discovery starts from just main.tr
        self.assertTrue(verify()["verified"])
        (root / "approved.lock").write_bytes(baseline)
        self.assertEqual(lock(right, left), baseline)
        self.assertEqual(verify(right, left)["disk_proof_hits"], 1)
        select("left", "renamed")
        self.assertEqual(lock(left, right), baseline)
        right.write_text(f"{helper} {{ false }}\n")
        self.assertEqual(lock(right), baseline)
        select("right", "renamed")
        right.write_text(left.read_text())
        self.assertNotEqual(lock(left), baseline)  # identical bodies, different owners
        right.write_text(f"{helper} {{ true }}\n")
        self.assertEqual(verify(left, status=1)["reports"][0]["status"], "refuted")
        verify(left, "--lock-baseline", root / "approved.lock", status=1)
        select("missing", "renamed")
        bad = subprocess.run([TROUT, "check", main, left, right], capture_output=True, text=True)
        self.assertEqual(bad.returncode, 1)
        self.assertIn("missing", bad.stderr)

    def test_spec_ghost_helpers_preserve_package_visibility_and_local_scope(self):
        root = self.tmp
        (root / "trout.toml").write_text('[workspace]\nmembers = ["app", "library"]\n')
        for package in ("app", "library"):
            folder = root / package
            (folder / "src").mkdir(parents=True)
            manifest = f'[package]\nname = "{package}"\nversion = "1.0.0"\nentry = "src/main.tr"\n'
            if package == "app":
                manifest += '[dependencies]\nremote = { package = "library", path = "../library" }\n'
            (folder / "trout.toml").write_text(manifest)
        (root / "library/src/main.tr").write_text("pub fn version() -> i64 { 1 }\n")
        helper_path = root / "library/src/policy.tr"
        sig = "(tok: Bytes, key: Bytes) -> bool"
        body = "{ tok.len == 64 && key.len == 32 }"
        helper_path.write_text(f"pub ghost fn allowed{sig} {body}\n")
        source = (f"spec Api {{ use remote::policy::allowed as selected\n"
                  f"pub fn read{sig} ens ret == selected(tok, key) }}\n"
                  f"impl Api {{ pub fn read{sig} {body} }}\n")
        app = root / "app/src/main.tr"
        args = ("--manifest", root / "app/trout.toml")
        app.write_text(source)
        self.assertTrue(invoke("verify", "--strict", *args)["verified"])
        helper_path.write_text(f"ghost fn allowed{sig} {body}\n")
        private = subprocess.run([TROUT, "check", *args], capture_output=True, text=True)
        self.assertNotEqual(private.returncode, 0)
        self.assertIn("private", private.stderr)
        app.write_text(source.replace("use remote::policy::allowed as selected", f"ghost fn selected{sig} {body}")
                       + f"spec Other {{ ghost fn selected{sig} {{ true }} }}\n")
        self.assertTrue(invoke("verify", "--strict", *args)["verified"])

    def test_spec_import_chain_is_lexical_and_transitive(self):
        main, mid, leaf = (self.tmp / f"{s}.tr" for s in ("main", "mid", "leaf"))
        main.write_text("spec A { use mid::B as dependency }\n"
                        "spec Unrelated { ghost fn helper() -> i64 { 7 } }\n")
        mid.write_text("pub(package) spec B { use leaf::C as dependency }\n")

        def locks(value, reverse=False):
            leaf.write_text(f"pub(package) spec C {{ ghost fn helper() -> i64 {{ {value} }} }}\n")
            path = self.tmp / "closure.lock"
            extra = [leaf, mid] if reverse else []
            run("spec", "lock", main, *extra, "-o", path)
            return tomllib.loads(path.read_text())["spec"]

        original = locks(7)
        self.assertEqual(original, locks(7, reverse=True))
        changed = locks(8)
        self.assertEqual(original["Unrelated"], changed["Unrelated"])
        self.assertEqual(set(original), {"Unrelated", "A", "pkg__7x3c6c6f6f73653e__mid__B",
                                         "pkg__7x3c6c6f6f73653e__leaf__C"})
        for name in original.keys() - {"Unrelated"}:
            self.assertNotEqual(original[name], changed[name], name)

    def test_lock_uses_the_same_std_surface_for_item_and_module_aliases(self):
        main = self.tmp / "main.tr"
        lock = self.tmp / "surface.lock"

        def surface(import_path, reference):
            main.write_text(f"use {import_path} as selected\n"
                            f"spec Api {{ fn read() -> f64 ens ret == {reference} }}\n")
            run("spec", "lock", main, "-o", lock)
            return lock.read_bytes()

        self.assertEqual(surface("std::math", "selected::PI"), surface("std::math::PI", "selected"))

    def test_loose_spec_lock_tracks_the_only_discovered_provider(self):
        main = self.tmp / "main.tr"
        lock = self.tmp / "api.lock"
        for module in ("left", "right"):
            (self.tmp / f"{module}.tr").write_text(
                "pub struct Packet { n: i64 }\npub const LIMIT: i64 = 3\npub(package) spec Reader { pub(package) struct Context { n: i64 }\nfn get(self) -> i64 }\n")

        def surface(module, name, contract, alias="Selected", extra=()):
            main.write_text(f"use {module}::{name} as {alias}\nspec Api {{ {contract.format(alias)} }}\n")
            run("spec", "lock", main, *extra, "-o", lock)
            return tomllib.loads(lock.read_text())["spec"]["Api"]

        for name, contract in [("Packet", "fn read(x: {}) -> i64"), ("LIMIT", "fn read() -> i64 ens ret == {}"),
                               ("Reader", "fn read(x: dyn {}) -> i64"), ("Reader", "fn read(x: {}::Context) -> i64")]:
            for first, second in (("left", "right"), ("right", "left")):
                baseline = surface(first, name, contract)
                self.assertEqual(baseline, surface(first, name, contract, "Renamed"))
                self.assertEqual(baseline, surface(first, name, contract, extra=[self.tmp / f"{second}.tr"]))
                self.assertNotEqual(baseline, surface(second, name, contract))

    def test_lock_follows_selected_constants_and_nested_layouts(self):
        project = self.tmp / "transitive"
        project.mkdir()

        def library(module, limit, field_type):
            (project / f"{module}.tr").write_text(
                f"pub const N: i64 = {limit}\npub struct Leaf {{ n: {field_type} }}\n")

        def spec(module="left", alias="limit"):
            (project / "main.tr").write_text(
                f"use {module}::N as {alias}\nuse {module}::Leaf as L\n"
                f"const LIMIT: i64 = {alias}\nstruct Envelope {{ leaf: L }}\n"
                "spec Api { fn read(p: Envelope) -> i64 ens ret == LIMIT }\n")

        def lock():
            run("spec", "lock", "main.tr", "left.tr", "right.tr", "-o", "out.lock", cwd=project)
            return (project / "out.lock").read_text()

        library("left", 7, "i64")
        library("right", 7, "i64")
        spec()
        initial = lock()
        spec(alias="renamed")
        self.assertEqual(lock(), initial)
        library("right", 11, "bool")
        self.assertEqual(lock(), initial)
        library("left", 11, "i64")
        self.assertNotEqual(lock(), initial)
        library("left", 7, "bool")
        self.assertNotEqual(lock(), initial)
        library("right", 7, "i64")
        spec("right")
        self.assertNotEqual(lock(), initial)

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
            ("V0101", [self.mutant_spec, self.tmp / "prefix_sums_pool_too_small.tr"]),
            ("V0104", [self.mutant_spec, self.tmp / "prefix_sums_wrong_len.tr"]),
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


# Extensible topic matrix for `trout describe`. P1 topics (such as `builtins`) register here.
DESCRIBE_TOPIC_MATRIX = (
    {
        "topic": "builtins",
        "text_marker": "PUBLIC BUILTINS & INTRINSICS",
        "list_keys": ("builtins", "excluded_internal_categories"),
        "item": "rotate_left",
        "item_entry_kind": "builtin",
        "alias": "core::rotate_left",
        "unknown": "core::fs_open",
    },
    {
        "topic": "features",
        "text_marker": "TARGETS:",
        "list_keys": ("compiler", "language_specs", "advertised_topics", "features", "targets"),
        "item": "contracts",
        "item_entry_kind": "feature",
        "alias": "wasm",
        "unknown": "__no_such_feature__",
    },
    {
        "topic": "syntax",
        "text_marker": "RESERVED KEYWORDS",
        "list_keys": ("keywords", "contextual_forms", "operators", "constructs"),
        "item": "match",
        "item_entry_kind": "construct",
        "alias": "contracts",
        "unknown": "__no_such_syntax__",
    },
    {
        "topic": "types",
        "text_marker": "TROUT TYPES",
        "list_keys": ("types", "target_word_comparison", "pool_slice_overhead_bytes"),
        "item": "i64",
        "item_entry_kind": "type",
        "alias": "str",
        "unknown": "__no_such_type__",
    },
    {
        "topic": "diagnostics",
        "text_marker": "ACTIVE DIAGNOSTIC CODES",
        "list_keys": ("diagnostics", "retired_exclusions"),
        "item": "V0104",
        "item_entry_kind": "diagnostic",
        "alias": "E0305",
        "unknown": "E9999",
    },
)


def _minimal_isolated_env(missing_root: Path) -> dict:
    """Build an offline, tool-free environment while preserving required OS loader variables."""
    env = {
        "PATH": "",
        "HOME": str(missing_root / "home"),
        "TROUT_HOME": str(missing_root / "trout_home"),
        "TROUT_CACHE_DIR": str(missing_root / "cache"),
        "TROUT_STD_PATH": str(missing_root / "missing_std"),
        "TROUT_RT_ARCHIVE": str(missing_root / "missing_rt.a"),
        "HTTP_PROXY": "http://127.0.0.1:1",
        "HTTPS_PROXY": "http://127.0.0.1:1",
        "NO_PROXY": "",
    }
    if os.name == "nt":
        for key in ("SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP"):
            if key in os.environ:
                env[key] = os.environ[key]
    else:
        for key in ("LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH"):
            if key in os.environ:
                env[key] = os.environ[key]
    return env


def _snapshot_tree(root: Path) -> dict:
    entries = {}
    for p in sorted(root.rglob("*")):
        rel = str(p.relative_to(root))
        st = p.lstat()
        entries[rel] = (p.is_dir(), st.st_size, st.st_mtime_ns)
    return entries


class DescribeOfflineContract(unittest.TestCase):
    """P0/P1 offline CLI contract matrix for `trout describe` (reuses TROUT_BIN)."""

    def _exec(self, binary: Path, args, cwd: Path, env=None):
        return subprocess.run(
            [str(binary), *args],
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )

    def _assert_v1_json(self, proc, expected_rc: int):
        self.assertEqual(
            proc.returncode,
            expected_rc,
            f"unexpected rc={proc.returncode}\nstdout={proc.stdout}\nstderr={proc.stderr}",
        )
        self.assertEqual(proc.stderr, "", f"stderr must be empty in --json mode: {proc.stderr!r}")
        doc = json.loads(proc.stdout)
        self.assertIsInstance(doc, dict)
        self.assertEqual(doc.get("schema_version"), 1)
        self.assertIsInstance(doc.get("toolchain"), str)
        self.assertTrue(doc["toolchain"].startswith("trout "))
        return doc

    def test_isolated_binary_unicode_space_broken_manifest_and_zero_writes(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            bin_dir = base / "trout テスト bin"
            work_parent = base / "parent テスト manifest"
            work_child = work_parent / "leaf dir"
            bin_dir.mkdir(parents=True)
            work_child.mkdir(parents=True)
            (work_parent / "trout.toml").write_text("[[[ malformed toml !!!\n", encoding="utf-8")

            iso_bin = bin_dir / TROUT.name
            shutil.copy2(TROUT, iso_bin)
            env = _minimal_isolated_env(base / "nonexistent")
            before = _snapshot_tree(base)

            commands = [
                (["describe"], 0, False),
                (["describe", "--json"], 0, True),
                (["describe", "--help"], 0, False),
                (["describe", "--help", "--json"], 0, True),
                (["describe", "__nonexistent__", "--json"], 1, True),
            ]
            for spec in DESCRIBE_TOPIC_MATRIX:
                topic = spec["topic"]
                commands.extend([
                    (["describe", topic], 0, False),
                    (["describe", topic, "--json"], 0, True),
                    (["describe", topic, spec["item"], "--json"], 0, True),
                    (["describe", topic, spec["alias"], "--json"], 0, True),
                    (["describe", topic, spec["unknown"], "--json"], 1, True),
                ])

            for args, expected_rc, is_json in commands:
                with self.subTest(args=args):
                    repo_proc = self._exec(TROUT, args, cwd=ROOT)
                    iso_proc = self._exec(iso_bin, args, cwd=work_child, env=env)
                    self.assertEqual(iso_proc.returncode, expected_rc)
                    self.assertEqual(iso_proc.returncode, repo_proc.returncode)
                    self.assertEqual(iso_proc.stdout, repo_proc.stdout)
                    self.assertEqual(iso_proc.stderr, repo_proc.stderr)
                    if is_json:
                        self._assert_v1_json(iso_proc, expected_rc)

            after = _snapshot_tree(base)
            self.assertEqual(before, after, "isolated describe execution must not write to disk")

    def test_flag_order_errors_escaping_and_repeatability(self):
        with tempfile.TemporaryDirectory() as td:
            cwd = Path(td)
            # Flag order invariance across all registered topics and item lookups.
            for args_a, args_b in [
                (["describe", "--json"], ["describe", "--json"]),
                (["describe", "--json", "features"], ["describe", "features", "--json"]),
                (
                    ["describe", "--json", "features", "contracts"],
                    ["describe", "features", "contracts", "--json"],
                ),
                (
                    ["describe", "features", "--json", "contracts"],
                    ["describe", "features", "contracts", "--json"],
                ),
                (["describe", "--help", "--json"], ["describe", "--json", "--help"]),
            ]:
                p1 = self._exec(TROUT, args_a, cwd=cwd)
                p2 = self._exec(TROUT, args_b, cwd=cwd)
                self._assert_v1_json(p1, 0)
                self.assertEqual(p1.stdout, p2.stdout)

            # Help shorthand -h works.
            help_short = self._exec(TROUT, ["describe", "-h"], cwd=cwd)
            self.assertEqual(help_short.returncode, 0)
            self.assertIn("USAGE:", help_short.stdout)

            # Unknown flag -> exit 1, error.code == unknown_flag.
            bad_flag = self._assert_v1_json(
                self._exec(TROUT, ["describe", "--no-such-flag", "--json"], cwd=cwd), 1
            )
            self.assertEqual(bad_flag["error"]["code"], "unknown_flag")

            # Extra positional argument -> exit 1, error.code == unexpected_argument.
            extra_arg = self._assert_v1_json(
                self._exec(TROUT, ["describe", "features", "contracts", "extra", "--json"], cwd=cwd),
                1,
            )
            self.assertEqual(extra_arg["error"]["code"], "unexpected_argument")

            # Escaped content (quotes, backslashes, newlines, Unicode) survives JSON encoding intact.
            tricky = 'bad"quote\\slash\nline テスト'
            esc_doc = self._assert_v1_json(
                self._exec(TROUT, ["describe", tricky, "--json"], cwd=cwd), 1
            )
            self.assertEqual(esc_doc["error"]["code"], "unknown_topic")
            self.assertEqual(esc_doc["error"]["topic"], tricky)

            # Ambiguous operator lookup (`-` is both unary and binary) returns deterministic candidates.
            ambig = self._assert_v1_json(
                self._exec(TROUT, ["describe", "syntax", "--json", "--", "-"], cwd=cwd), 1
            )
            self.assertEqual(ambig["error"]["code"], "ambiguous_alias")
            self.assertEqual(ambig["error"]["candidates"], ["op.neg", "op.sub"])

            # Repeatability check across every registered topic.
            for spec in DESCRIBE_TOPIC_MATRIX:
                topic = spec["topic"]
                r1 = self._exec(TROUT, ["describe", topic, "--json"], cwd=cwd)
                r2 = self._exec(TROUT, ["describe", topic, "--json"], cwd=cwd)
                doc = self._assert_v1_json(r1, 0)
                self.assertEqual(r1.stdout, r2.stdout)
                self.assertEqual(doc["kind"], "topic")
                self.assertEqual(doc["topic"], topic)
                for key in spec["list_keys"]:
                    self.assertIn(key, doc["results"])
                item_doc = self._assert_v1_json(
                    self._exec(TROUT, ["describe", topic, spec["item"], "--json"], cwd=cwd), 0
                )
                self.assertEqual(item_doc["kind"], "item")
                self.assertEqual(item_doc["results"]["entry_kind"], spec["item_entry_kind"])
                txt = self._exec(TROUT, ["describe", topic], cwd=cwd)
                self.assertEqual(txt.returncode, 0)
                self.assertIn(spec["text_marker"], txt.stdout)

    def test_advertised_topics_and_cross_links(self):
        index_doc = self._assert_v1_json(self._exec(TROUT, ["describe", "--json"], cwd=ROOT), 0)
        index_topics = [t["id"] for t in index_doc["results"]["topics"]]
        expected_matrix_topics = sorted(spec["topic"] for spec in DESCRIBE_TOPIC_MATRIX)
        self.assertEqual(index_topics, expected_matrix_topics)

        features_doc = self._assert_v1_json(
            self._exec(TROUT, ["describe", "features", "--json"], cwd=ROOT), 0
        )
        self.assertEqual(features_doc["results"]["advertised_topics"], index_topics)
        for feat in features_doc["results"]["features"]:
            for rel in feat["related_topics"]:
                self.assertIn(rel, index_topics, f"feature {feat['id']} references unknown topic {rel}")

        diag_doc = self._assert_v1_json(
            self._exec(TROUT, ["describe", "diagnostics", "--json"], cwd=ROOT), 0
        )
        active_codes = {d["code"] for d in diag_doc["results"]["diagnostics"]}
        retired_codes = {r["code"] for r in diag_doc["results"]["retired_exclusions"]}
        self.assertGreaterEqual(len(active_codes), 88)
        self.assertTrue(active_codes.isdisjoint(retired_codes))
        for d in diag_doc["results"]["diagnostics"]:
            for rel in d["related_codes"]:
                self.assertIn(rel, active_codes, f"diagnostic {d['code']} references unknown {rel}")

        syntax_doc = self._assert_v1_json(
            self._exec(TROUT, ["describe", "syntax", "--json"], cwd=ROOT), 0
        )
        self.assertEqual(len(syntax_doc["results"]["keywords"]), 40)
        for construct in syntax_doc["results"]["constructs"]:
            for rel in construct["related_ids"]:
                res = self._exec(TROUT, ["describe", "syntax", rel, "--json"], cwd=ROOT)
                self._assert_v1_json(res, 0)

        types_doc = self._assert_v1_json(
            self._exec(TROUT, ["describe", "types", "--json"], cwd=ROOT), 0
        )
        known_type_ids = {t["id"] for t in types_doc["results"]["types"]}
        builtins_doc = self._assert_v1_json(
            self._exec(TROUT, ["describe", "builtins", "--json"], cwd=ROOT), 0
        )
        for b in builtins_doc["results"]["builtins"]:
            for tid in b["referenced_type_ids"]:
                self.assertIn(tid, known_type_ids, f"builtin {b['id']} references unknown type {tid}")

    def test_live_check_and_verify_diagnostics_round_trip(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bad_check = tmp / "bad_check.tr"
            bad_check.write_text(
                "pub ghost fn positive(x: i64) -> bool { x > 0 }\n"
                "@unverified\nfn raw(x: i64) -> i64 ens positive(ret) { x }\n"
                "fn caller(x: i64) -> i64 { raw(x) }\n",
                encoding="utf-8",
            )
            check_diags = invoke("check", bad_check, status=1)
            self.assertGreaterEqual(len(check_diags), 1)
            for diag in check_diags:
                code = diag["code"]
                lookup = self._assert_v1_json(
                    self._exec(TROUT, ["describe", "diagnostics", code, "--json"], cwd=tmp), 0
                )
                self.assertEqual(lookup["results"]["diagnostic"]["code"], code)
                self.assertTrue(lookup["results"]["diagnostic"]["guidance"])

            # Proven obligations (`prefix_sums`) and refuted obligations (`prefix_sums_wrong_len`).
            proven_rep = invoke("verify", SPEC, IMPL, status=0)
            spec = tmp / SPEC.name
            mutant = tmp / "prefix_sums_wrong_len.tr"
            shutil.copyfile(SPEC, spec)
            shutil.copyfile(MUTANTS / mutant.name, mutant)
            refuted_rep = invoke("verify", spec, mutant, status=1)
            observed = set()
            for rep in (proven_rep, refuted_rep):
                for r in rep["reports"]:
                    for ob in r["obligations"]:
                        observed.add((ob["code"], ob["status"]))
            self.assertIn(("V0104", "proven"), observed)
            self.assertIn(("V0104", "refuted"), observed)

            for code, status in sorted(observed):
                lookup = self._assert_v1_json(
                    self._exec(TROUT, ["describe", "diagnostics", code, "--json"], cwd=tmp), 0
                )
                entry = lookup["results"]["diagnostic"]
                self.assertEqual(entry["code"], code)
                variant_statuses = {v["status"] for v in entry["variants"] if v["status"] is not None}
                self.assertIn(
                    status,
                    variant_statuses,
                    f"diagnostic {code} missing variant status {status!r}: {entry['variants']}",
                )


if __name__ == "__main__":
    unittest.main()
