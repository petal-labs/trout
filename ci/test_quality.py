import tempfile
import unittest
from pathlib import Path

from quality import CORE, ROOT, check_coverage, check_tcb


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
