import tempfile
import unittest
from pathlib import Path

from quality import CORE, ROOT, check_abi, check_coverage, check_tcb


class QualityGates(unittest.TestCase):
    def test_each_core_crate_needs_measured_lines_at_the_floor(self):
        def row(crate, covered):
            return {"filename": str(ROOT / "crates" / crate / "src/lib.rs"),
                    "summary": {"lines": {"covered": covered, "count": 100}}}

        files = [row(crate, 85) for crate in CORE]
        self.assertEqual(check_coverage(files), [])
        self.assertTrue(check_coverage(files[1:]))
        # A high-coverage sibling cannot hide one below the floor.
        self.assertTrue(check_coverage([row(CORE[0], 84), row(CORE[1], 100), *files[2:]]))

    def test_abi_exception_is_limited_to_the_reviewed_sources(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            abi = root / "crates/trout-rt-abi"
            abi.mkdir(parents=True)
            manifest = {"lib": {"name": "trout_rt", "crate-type": ["staticlib"]},
                        "lints": {"rust": {"unsafe_op_in_unsafe_fn": "deny"},
                                  "clippy": {"undocumented_unsafe_blocks": "deny"}}}
            package = {"dependencies": [{"name": "trout-runtime", "path": str(root / "crates/trout-runtime")}]}
            self.assertEqual(check_abi(abi, manifest, package), [])
            (abi / "extra.c").write_text("// padding\n" * 351)
            self.assertEqual(check_abi(abi, manifest, package), [])
            (abi / "extra.c").unlink()
            self.assertTrue(check_abi(abi, {**manifest, "lints": {}}, package))
            self.assertTrue(check_abi(abi, {**manifest, "lib": {}}, package))
            self.assertTrue(check_abi(abi, manifest, {"dependencies": []}))

    def test_dependency_loc_and_lint_regressions(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            krate = root / "crates/trout-kernel"
            (krate / "src").mkdir(parents=True)
            manifest = krate / "Cargo.toml"
            manifest.write_text("[lints]\nworkspace = true\n")
            (root / "Cargo.toml").write_text('[workspace.lints.rust]\nunsafe_code = "forbid"\n')
            lock = root / "Cargo.lock"
            lock.write_text('[[package]]\nname = "trout-kernel"\n')
            packages = [{"name": "trout-kernel", "dependencies": [], "manifest_path": str(manifest)}]
            source = krate / "src/lib.rs"
            source.write_text("// trusted code\n")
            self.assertEqual(check_tcb(root, packages), [])
            self.assertTrue(check_tcb(root, [{**packages[0], "dependencies": [{"name": "extra"}]}]))
            with lock.open("a") as out:
                out.write('dependencies = ["external"]\n')
            source.write_text("//\n" * 5000)
            manifest.write_text('[lints.rust]\nunsafe_code = "warn"\n')
            self.assertEqual(len(check_tcb(root, packages)), 3)


if __name__ == "__main__":
    unittest.main()
