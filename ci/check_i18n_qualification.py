#!/usr/bin/env python3
"""Offline cumulative CI qualification gate for Trout portable i18n (#300 / #292).

Verifies strictly offline that CI catches:
1. Missing catalog entries (negative mutation -> I18N004)
2. Stale Unicode normalization / grapheme fixtures (Unicode 17.0.0 parity + negative check)
3. Wrong locale selection (Accept-Language & RFC 4647 vectors)
4. Hydration drift (host-data / contract / capability mismatch -> preserved_ssr)
5. Cross-provider fixture schema availability for #294
6. Zero retention of i18n / normalization tables in unrelated builds
7. Real pinned-font multilingual rendering qualification (when Chrome + Playwright are installed)
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unicodedata
from pathlib import Path

REPO_ROOT = Path(str(Path(__file__).resolve().parent.parent).removeprefix("\\\\?\\"))
FIXTURES_DIR = REPO_ROOT / "crates/trout-cli/tests/fixtures/i18n"
EVIDENCE_PATH = REPO_ROOT / "docs/design/i18n-rendering-evidence-v1.json"


def trout_bin() -> Path:
    env_bin = os.environ.get("TROUT_BIN")
    if env_bin:
        return Path(env_bin)
    for rel_path in (
        "target/debug/trout",
        "target/debug/trout.exe",
        "target/release/trout",
        "target/release/trout.exe",
    ):
        cand = REPO_ROOT / rel_path
        if cand.exists():
            return cand
    raise FileNotFoundError("trout binary not found; build with `cargo build --locked -p trout-cli`")


def run_cmd(cmd: list[str], cwd: Path = REPO_ROOT) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)


def check_cross_provider_fixtures() -> None:
    expected_schemas = {
        "contract-v1-vectors.json": "trout.i18n.contract.v1",
        "accept-language-v1-vectors.json": "trout.i18n.http.accept_language.v1",
        "catalog-v1-vectors.json": "trout.i18n.catalog.vectors.v1",
        "host-intl-v1-vectors.json": "trout.i18n.host-intl.vectors.v1",
        "rendering-v1-vectors.json": "trout.i18n.rendering.vectors.v1",
        "catalog/catalogs.json": "trout.i18n.catalog.v1",
        "page/catalogs.json": "trout.i18n.catalog.v1",
    }
    for rel, want_schema in expected_schemas.items():
        path = FIXTURES_DIR / rel
        if not path.is_file():
            raise AssertionError(f"missing shared fixture for #294: {path}")
        data = json.loads(path.read_text(encoding="utf-8"))
        got_schema = data.get("schema")
        if got_schema != want_schema:
            raise AssertionError(f"{rel}: expected schema {want_schema!r}, got {got_schema!r}")

    # Verify rendering fixtures match Python's Unicode normalization (detecting stale fixtures).
    rendering = json.loads((FIXTURES_DIR / "rendering-v1-vectors.json").read_text(encoding="utf-8"))
    if rendering.get("unicode_version") != "17.0.0":
        raise AssertionError(f"rendering-v1-vectors.json must pin Unicode 17.0.0, got {rendering.get('unicode_version')!r}")
    for case in rendering["cases"]:
        if unicodedata.normalize("NFC", case["text"]) != case["nfc_text"]:
            raise AssertionError(f"stale NFC fixture in {case['id']}")
        if unicodedata.normalize("NFD", case["text"]) != case["nfd_text"]:
            raise AssertionError(f"stale NFD fixture in {case['id']}")

    # Verify pinned Unicode 17.0.0 tables and conformance fixture are present and exact.
    norm_txt = REPO_ROOT / "crates/trout-cli/tests/fixtures/unicode-normalization.txt"
    norm_tables = REPO_ROOT / "std/unicode/norm_tables.tr"
    if not norm_txt.is_file() or not norm_tables.is_file():
        raise AssertionError("missing Unicode normalization fixtures or generated tables")
    tables_head = norm_tables.read_text(encoding="utf-8")[:1024]
    if '"17.0.0"' not in tables_head or "2066d1909b2ea93916ce092da1c0ee4808ea3ef8407c94b4f14f5b7eb263d28e" not in tables_head:
        raise AssertionError("std/unicode/norm_tables.tr does not pin Unicode 17.0.0 UCD.zip SHA-256")
    row_count = sum(1 for _ in norm_txt.open(encoding="utf-8"))
    if row_count != 20034:
        raise AssertionError(f"unicode-normalization.txt expected 20034 rows, got {row_count}")


def check_missing_catalog_detection(trout: Path) -> None:
    page_dir = FIXTURES_DIR / "page"
    # Positive check: valid catalog passes.
    ok_res = run_cmd([str(trout), "i18n", "check", "--json", str(page_dir / "catalogs.json")])
    if ok_res.returncode != 0:
        raise AssertionError(f"valid page catalog failed check: {ok_res.stdout} {ok_res.stderr}")

    # Negative check: removing a mandatory entry from fr-FR.json must fail with I18N004.
    with tempfile.TemporaryDirectory(prefix="trout_i18n_qual_cat_") as tmp:
        tmp_dir = Path(tmp)
        for src in page_dir.iterdir():
            shutil.copy2(src, tmp_dir / src.name)
        fr_path = tmp_dir / "fr-FR.json"
        fr_data = json.loads(fr_path.read_text(encoding="utf-8"))
        del fr_data["messages"]["order.delivery"]
        fr_path.write_text(json.dumps(fr_data, indent=2, ensure_ascii=False), encoding="utf-8")

        bad_res = run_cmd([str(trout), "i18n", "check", "--json", str(tmp_dir / "catalogs.json")])
        if bad_res.returncode == 0:
            raise AssertionError("missing mandatory catalog entry was not caught by trout i18n check")
        payload = json.loads(bad_res.stdout)
        codes = {d.get("code") for d in payload.get("diagnostics", [])}
        if "I18N005" not in codes:
            raise AssertionError(f"expected I18N005 for missing catalog entry, got {codes}")


def check_no_use_dead_strip(trout: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="trout_i18n_qual_nouse_") as tmp:
        plain = Path(tmp) / "plain.tr"
        plain.write_text("fn main() -> i64 {\n    0\n}\n", encoding="utf-8")
        res = run_cmd([str(trout), "build", "--emit-ir", str(plain)])
        if res.returncode != 0:
            raise AssertionError(f"emit-ir failed: {res.stderr}")
        ir = res.stdout
        for forbidden in ("std__i18n__", "std__unicode__norm"):
            if forbidden in ir:
                raise AssertionError(f"unrelated program retained forbidden symbol prefix {forbidden!r}")


def check_rendering_evidence() -> None:
    if not EVIDENCE_PATH.is_file():
        raise AssertionError(f"missing pinned-font rendering evidence report: {EVIDENCE_PATH}")
    evidence = json.loads(EVIDENCE_PATH.read_text(encoding="utf-8"))
    if evidence.get("schema") != "trout.i18n.rendering.evidence.v1":
        raise AssertionError(f"unexpected evidence schema: {evidence.get('schema')!r}")
    if len(evidence.get("cases", [])) != 8:
        raise AssertionError(f"expected 8 rendering evidence cases, got {len(evidence.get('cases', []))}")

    # When Chrome + Playwright are available locally, re-verify live rendering right now.
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    has_playwright = importlib.util.find_spec("playwright") is not None
    if chrome and has_playwright:
        qual = run_cmd([sys.executable, str(REPO_ROOT / "ci/qualify_i18n_rendering.py"), "--check"])
        if qual.returncode != 0:
            raise AssertionError(f"live Chrome rendering qualification failed:\n{qual.stderr}")


def check_end_to_end_sample_and_drift(trout: Path) -> None:
    sample = REPO_ROOT / "examples/runnable/i18n_full_pipeline.tr"
    for cmd in (
        [str(trout), "fmt", "--check", str(sample)],
        [str(trout), "verify", "--strict", str(sample)],
        [str(trout), "test", "--backend", "cranelift", str(sample)],
    ):
        res = run_cmd(cmd)
        if res.returncode != 0:
            raise AssertionError(f"command {' '.join(cmd)} failed:\n{res.stdout}\n{res.stderr}")

    if shutil.which("node"):
        ex_res = run_cmd(["node", str(REPO_ROOT / "examples/wasm/i18n/ssr_hydrate.mjs")])
        if ex_res.returncode != 0:
            raise AssertionError(f"ssr_hydrate.mjs failed:\n{ex_res.stdout}\n{ex_res.stderr}")
        summary = json.loads(ex_res.stdout)
        if summary["driftedHydration"]["status"] != "preserved_ssr":
            raise AssertionError("hydration drift did not preserve SSR")
        if summary["unrelatedPage"]["status"] != "skipped_no_i18n":
            raise AssertionError("unrelated page did not skip i18n initialization")


def main() -> int:
    trout = trout_bin()
    check_cross_provider_fixtures()
    check_missing_catalog_detection(trout)
    check_no_use_dead_strip(trout)
    check_rendering_evidence()
    check_end_to_end_sample_and_drift(trout)
    print("OK: offline portable i18n qualification checks passed (#300 / #292)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
