#!/usr/bin/env python3
import unittest

from change_scope import changed_paths, scope


class ScopeTests(unittest.TestCase):
    def test_documentation_skips_the_suite(self):
        self.assertEqual(scope(["README.md", "docs/cli.md", "docs/design/a.svg", ""]),
                         {"code": False, "book": False})
        self.assertEqual(scope(["docs/book/src/intro.md"]), {"code": False, "book": True})

    def test_anything_else_runs_the_suite(self):
        for path in ("skills/trout/SKILL.md", "examples/apps/tjson/README.md", "Cargo.toml",
                     ".github/workflows/ci.yml", "std/http.tr", "LICENSE", "documents/x.md"):
            self.assertTrue(scope(["README.md", path])["code"], path)
        self.assertEqual(scope(["std/http.tr", "docs/book/src/intro.md"]), {"code": True, "book": True})

    def test_an_unknown_base_runs_the_suite(self):
        for base in ("", "0" * 40, "not-a-commit"):
            self.assertTrue(scope(changed_paths(base))["code"], base)


if __name__ == "__main__":
    unittest.main()
