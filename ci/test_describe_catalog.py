"""Mutation and fixture tests proving ci/check_describe_catalog.py catches every drift class."""
import copy
import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_describe_catalog as cdc


class DescribeCatalogDriftMutationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.facts = cdc.extract_compiler_facts(cdc.ROOT)
        cls.catalogs = cdc.collect_cli_catalogs(cdc.DEFAULT_TROUT)

    def _clone(self):
        return copy.deepcopy(self.catalogs), copy.deepcopy(self.facts)

    def test_live_catalog_passes_cleanly(self):
        errors = cdc.validate_catalogs(self.catalogs, self.facts, run_example_fn=None)
        self.assertEqual(errors, [])

    def test_detects_missing_keyword(self):
        cats, facts = self._clone()
        kws = cats["topics"]["syntax"]["results"]["keywords"]
        cats["topics"]["syntax"]["results"]["keywords"] = [k for k in kws if k["word"] != "while"]
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("while" in e for e in errors), f"expected `while` in {errors}")

    def test_detects_changed_operator_precedence(self):
        cats, facts = self._clone()
        for op in cats["topics"]["syntax"]["results"]["operators"]:
            if op["id"] == "op.mul":
                op["left_bp"] = 99
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("op.mul" in e for e in errors), f"expected `op.mul` in {errors}")

    def test_detects_wrong_layout(self):
        cats, facts = self._clone()
        for t in cats["topics"]["types"]["results"]["types"]:
            if t["id"] == "i64":
                t["layout"]["size_bytes"] = 4
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("i64" in e and "layout" in e for e in errors), f"expected `i64` layout in {errors}")

    def test_detects_undocumented_diagnostic_variant_and_missing_enum_code(self):
        cats, facts = self._clone()
        for d in cats["topics"]["diagnostics"]["results"]["diagnostics"]:
            if d["code"] == "V0104":
                d["variants"] = [v for v in d["variants"] if v.get("status") != "refuted"]
        cats["topics"]["diagnostics"]["results"]["diagnostics"] = [
            d for d in cats["topics"]["diagnostics"]["results"]["diagnostics"] if d["code"] != "E0521"
        ]
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("V0104" in e and "refuted" in e for e in errors), f"expected V0104 in {errors}")
        self.assertTrue(any("E0521" in e for e in errors), f"expected E0521 in {errors}")

    def test_detects_unclassified_intrinsic(self):
        cats, facts = self._clone()
        facts["builtins"]["required_public_builtins"].append("bit_test")
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("bit_test" in e for e in errors), f"expected `bit_test` in {errors}")

    def test_detects_stale_feature_restriction(self):
        cats, facts = self._clone()
        for t in cats["topics"]["features"]["results"]["targets"]:
            if t["triple"] == "wasm32-unknown-unknown":
                t["sim_test"] = "supported"
        for b in cats["topics"]["builtins"]["results"]["builtins"]:
            if b["id"] == "StackPool::virtual":
                b["target_restrictions"] = []
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(
            any("wasm32-unknown-unknown" in e for e in errors),
            f"expected wasm32-unknown-unknown in {errors}",
        )
        self.assertTrue(
            any("StackPool::virtual" in e for e in errors),
            f"expected StackPool::virtual in {errors}",
        )

    def test_detects_exposed_private_symbol(self):
        cats, facts = self._clone()
        sample = copy.deepcopy(cats["topics"]["builtins"]["results"]["builtins"][0])
        sample["id"] = "trout_rt_input"
        sample["aliases"] = ["core::fs_open"]
        cats["topics"]["builtins"]["results"]["builtins"].append(sample)
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("trout_rt_input" in e for e in errors), f"expected trout_rt_input in {errors}")
        self.assertTrue(any("core::fs_open" in e for e in errors), f"expected core::fs_open in {errors}")

    def test_detects_broken_cross_link(self):
        cats, facts = self._clone()
        cats["topics"]["builtins"]["results"]["builtins"][0]["referenced_type_ids"].append("NoSuchType")
        cats["topics"]["diagnostics"]["results"]["diagnostics"][0]["related_codes"].append("E9999")
        cats["topics"]["features"]["results"]["features"][0]["related_topics"].append("no_such_topic")
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("NoSuchType" in e for e in errors), f"expected NoSuchType in {errors}")
        self.assertTrue(any("E9999" in e for e in errors), f"expected E9999 in {errors}")
        self.assertTrue(any("no_such_topic" in e for e in errors), f"expected no_such_topic in {errors}")

    def test_detects_incompatible_json_field(self):
        cats, facts = self._clone()
        cats["topics"]["features"]["schema_version"] = 2
        for t in cats["topics"]["types"]["results"]["types"]:
            if t["id"] == "i64":
                t["layout"]["size_bytes"] = "8"
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("schema_version" in e for e in errors), f"expected schema_version in {errors}")
        self.assertTrue(any("i64" in e and "size_bytes" in e for e in errors), f"expected i64 size_bytes in {errors}")

    def test_detects_invalid_example(self):
        cats, facts = self._clone()
        # Mutate expected_code of a negative builtin example and use a stub runner.
        for b in cats["topics"]["builtins"]["results"]["builtins"]:
            if b["id"] == "count_ones":
                for ex in b["examples"]:
                    if ex["kind"] == "standalone_check_fail":
                        ex["expected_code"] = "E9999"

        def fake_runner(kind, code, expected="", wrapper=None):
            if kind in ("check_fail", "standalone_check_fail", "parse_fail", "verify_fail") or expected in (
                "parse_fail",
                "check_fail",
                "verify_fail",
                "error",
            ):
                return False, ["E0216"], "emitted E0216"
            return True, [], "ok"

        errors = cdc.validate_catalogs(cats, facts, run_example_fn=fake_runner)
        self.assertTrue(
            any("builtins.count_ones" in e and "E9999" in e for e in errors),
            f"expected count_ones E9999 failure in {errors}",
        )

    def test_detects_item_list_parity_drift(self):
        cats, facts = self._clone()
        cats["items"][("types", "i64")]["results"]["type"]["summary"] = "drifted summary"
        errors = cdc.validate_catalogs(cats, facts)
        self.assertTrue(any("parity.types.i64" in e for e in errors), f"expected parity.types.i64 in {errors}")


if __name__ == "__main__":
    unittest.main()
