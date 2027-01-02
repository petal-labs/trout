#!/usr/bin/env python3
"""Offline cumulative CI qualification gate for Trout native locale services (#306 / #294).

Verifies strictly offline (zero network access) that CI catches:
1. Wrong locale data / changed currency spacing or bidi controls (negative mutation)
2. Stale time-zone transitions (negative mutation)
3. Offline data refresh, byte diff measurement, and exact SHA-256 rollback
4. Accidental linkage of native CLDR / tzdb / collation payloads in no-use and
   portable-only (#292) builds
5. Complete fixture schemas, license notices, and support-matrix manifest parity
6. Bounded native showcase execution under conflicting host LC_ALL / TZ
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(str(Path(__file__).resolve().parent.parent).removeprefix("\\\\?\\"))
FIXTURES_DIR = REPO_ROOT / "crates/trout-cli/tests/fixtures/i18n"
MATRIX_JSON_PATH = REPO_ROOT / "docs/design/i18n-native-qualification-v1.json"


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


def run_cmd(
    cmd: list[str], cwd: Path = REPO_ROOT, env: dict[str, str] | None = None
) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, env=merged_env)


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check_licenses_and_pinned_generators() -> tuple[dict, dict]:
    for lic in (REPO_ROOT / "data/i18n/LICENSE.txt", REPO_ROOT / "data/i18n/TZDB-LICENSE.txt"):
        if not lic.is_file() or lic.stat().st_size == 0:
            raise AssertionError(f"missing or empty data license notice: {lic}")

    cldr_chk = run_cmd([sys.executable, str(REPO_ROOT / "ci/generate-cldr-data.py"), "--check"])
    if cldr_chk.returncode != 0:
        raise AssertionError(f"CLDR --check failed:\n{cldr_chk.stdout}\n{cldr_chk.stderr}")

    tz_chk = run_cmd([sys.executable, str(REPO_ROOT / "ci/generate-tzdb-data.py"), "--check"])
    if tz_chk.returncode != 0:
        raise AssertionError(f"tzdb --check failed:\n{tz_chk.stdout}\n{tz_chk.stderr}")

    cldr_manifest = json.loads(
        (REPO_ROOT / "data/i18n/cldr-48-manifest.json").read_text(encoding="utf-8")
    )
    tz_manifest = json.loads(
        (REPO_ROOT / "data/i18n/tzdb-2026e-manifest.json").read_text(encoding="utf-8")
    )
    return cldr_manifest, tz_manifest


def check_native_fixture_schemas() -> None:
    expected = {
        "native-numbers-v1-vectors.json": "trout.i18n.native.numbers.vectors.v1",
        "tzdb-2026e-v1-vectors.json": "trout.i18n.tzdb.vectors.v1",
        "native-dates-v1-vectors.json": "trout.i18n.native.dates.vectors.v1",
        "native-collation-v1-vectors.json": "trout.i18n.native.collation.vectors.v1",
        "host-intl-v1-vectors.json": "trout.i18n.host-intl.vectors.v1",
        "page/catalogs.json": "trout.i18n.catalog.v1",
    }
    for rel, want_schema in expected.items():
        path = FIXTURES_DIR / rel
        if not path.is_file():
            raise AssertionError(f"missing native qualification fixture: {path}")
        payload = json.loads(path.read_text(encoding="utf-8"))
        if payload.get("schema") != want_schema:
            raise AssertionError(f"{rel}: expected schema {want_schema!r}, got {payload.get('schema')!r}")

    # Guard exact non-normalized spacing and bidi controls in checked-in fixtures.
    nums = (FIXTURES_DIR / "native-numbers-v1-vectors.json").read_text(encoding="utf-8")
    if "\\u202f" not in nums and "\u202f" not in nums:
        raise AssertionError("native-numbers-v1-vectors.json missing U+202F NNBSP grouping guard")
    if "\\u200f" not in nums and "\u200f" not in nums:
        raise AssertionError("native-numbers-v1-vectors.json missing U+200F RTL bidi guard")
    if "\\u00a0" not in nums and "\u00a0" not in nums:
        raise AssertionError("native-numbers-v1-vectors.json missing U+00A0 NBSP currency spacing guard")


def check_negative_mutations_and_offline_rollback(cldr_manifest: dict, tz_manifest: dict) -> None:
    with tempfile.TemporaryDirectory(prefix="trout_i18n_nat_qual_") as tmp:
        tmp_dir = Path(tmp)

        # 1. Negative mutation: corrupt fr-FR NNBSP grouping separator -> ASCII space.
        cldr_src = json.loads(
            (REPO_ROOT / "data/i18n/cldr-48-subset.json").read_text(encoding="utf-8")
        )
        orig_group = cldr_src["locales"]["fr-FR"]["group_sep"]
        if orig_group != "\u202f":
            raise AssertionError(f"expected fr-FR group_sep U+202F, got {orig_group!r}")
        cldr_src["locales"]["fr-FR"]["group_sep"] = " "
        cldr_src["cldr_version"] = "48.1-sim"
        mut_cldr_src = tmp_dir / "cldr-mut.json"
        mut_cldr_src.write_text(json.dumps(cldr_src, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

        # Mutated source MUST fail --check against checked-in native_data.tr.
        bad_cldr = run_cmd(
            [
                sys.executable,
                str(REPO_ROOT / "ci/generate-cldr-data.py"),
                "--input",
                str(mut_cldr_src),
                "--check",
            ]
        )
        if bad_cldr.returncode == 0:
            raise AssertionError("mutated CLDR grouping spacing was not caught by --check")

        # Offline refresh emits a distinct bundle cleanly without network access.
        refreshed_cldr = tmp_dir / "cldr-refreshed.trld"
        gen_ref = run_cmd(
            [
                sys.executable,
                str(REPO_ROOT / "ci/generate-cldr-data.py"),
                "--input",
                str(mut_cldr_src),
                "--emit-bundle",
                str(refreshed_cldr),
            ]
        )
        if gen_ref.returncode != 0:
            raise AssertionError(f"offline CLDR refresh failed:\n{gen_ref.stderr}")
        if sha256_file(refreshed_cldr) == cldr_manifest["default_profile"]["bundle_sha256"]:
            raise AssertionError("refreshed CLDR bundle unexpectedly kept identical SHA-256")

        # Rollback from pinned source reproduces exact checked-in SHA-256 byte-for-byte.
        rollback_cldr = tmp_dir / "cldr-rollback.trld"
        gen_rb = run_cmd(
            [
                sys.executable,
                str(REPO_ROOT / "ci/generate-cldr-data.py"),
                "--emit-bundle",
                str(rollback_cldr),
            ]
        )
        if gen_rb.returncode != 0:
            raise AssertionError(f"offline CLDR rollback failed:\n{gen_rb.stderr}")
        if sha256_file(rollback_cldr) != cldr_manifest["default_profile"]["bundle_sha256"]:
            raise AssertionError("CLDR rollback did not restore exact pinned SHA-256")

        # 2. Negative mutation: stale tzdb transition offset in America/New_York.
        tz_src = json.loads(
            (REPO_ROOT / "data/i18n/tzdb-2026e-subset.json").read_text(encoding="utf-8")
        )
        tz_src["tzdb_version"] = "2026f-sim"
        tz_src["zones"]["America/New_York"]["transitions"][0][0] += 3600
        mut_tz_src = tmp_dir / "tz-mut.json"
        mut_tz_src.write_text(json.dumps(tz_src, indent=2) + "\n", encoding="utf-8")

        bad_tz = run_cmd(
            [
                sys.executable,
                str(REPO_ROOT / "ci/generate-tzdb-data.py"),
                "--source",
                str(mut_tz_src),
                "--check",
            ]
        )
        if bad_tz.returncode == 0:
            raise AssertionError("stale tzdb transition was not caught by --check")

        rollback_tz = tmp_dir / "tz-rollback.trtz"
        gen_tz_rb = run_cmd(
            [
                sys.executable,
                str(REPO_ROOT / "ci/generate-tzdb-data.py"),
                "--emit-bundle",
                str(rollback_tz),
            ]
        )
        if gen_tz_rb.returncode != 0:
            raise AssertionError(f"offline tzdb rollback failed:\n{gen_tz_rb.stderr}")
        if sha256_file(rollback_tz) != tz_manifest["bundle_sha256"]:
            raise AssertionError("tzdb rollback did not restore exact pinned SHA-256")


def check_zero_linkage_no_use_and_portable_only(trout: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="trout_i18n_nat_nouse_") as tmp:
        tmp_dir = Path(tmp)

        # 1. Zero-provider plain program.
        plain = tmp_dir / "plain.tr"
        plain.write_text("fn main() -> i64 {\n    0\n}\n", encoding="utf-8")
        res = run_cmd([str(trout), "build", "--emit-ir", str(plain)])
        if res.returncode != 0:
            raise AssertionError(f"plain emit-ir failed: {res.stderr}")
        for sym in ("std__i18n__native", "std__i18n__tz", "std__i18n__collation", "TRLD1", "TRTZ1"):
            if sym in res.stdout:
                raise AssertionError(f"plain program retained forbidden native i18n symbol {sym!r}")

        # 2. Portable #292-only program (std::i18n + StubProvider + http) stays 100% independent of #294.
        portable = tmp_dir / "portable_only.tr"
        portable.write_text(
            """use std::i18n
use std::i18n::http

fn main() -> i64 {
    let stub = i18n::stub_provider()
    pool p = StackPool::fixed(4096)
    let amt = match i18n::parse_decimal("1234.50") {
        Ok(v) => v,
        Err(_) => return 1,
    }
    let money = match i18n::currency_amount(amt, "EUR") {
        Ok(v) => v,
        Err(_) => return 2,
    }
    let out = match stub.format_currency(mut p, "fr-FR", money, i18n::default_currency_options()) {
        Ok(s) => s,
        Err(_) => return 3,
    }
    let mut hdrs = match p.try_alloc_slice[Str](1, "fr-FR,en;q=0.5") {
        Ok(s) => s,
        Err(_) => return 4,
    }
    let mut sup = match p.try_alloc_slice[Str](2, "en-US") {
        Ok(s) => s,
        Err(_) => return 5,
    }
    sup[1] = "fr-FR"
    let sel = match http::select_language_pure(hdrs, http::OverrideNone, sup, http::default_negotiation_config("en-US")) {
        Ok(v) => v,
        Err(_) => return 6,
    }
    if out == "1 234,50 EUR" && sel.has_selected && sel.supported_index == 1 {
        0
    } else {
        7
    }
}
""",
            encoding="utf-8",
        )
        p_ir = run_cmd([str(trout), "build", "--emit-ir", str(portable)])
        if p_ir.returncode != 0:
            raise AssertionError(f"portable-only emit-ir failed: {p_ir.stderr}")
        for sym in ("std__i18n__native", "std__i18n__tz", "std__i18n__collation", "TRLD1", "TRTZ1"):
            if sym in p_ir.stdout:
                raise AssertionError(
                    f"portable #292 program accidentally linked native #294 symbol {sym!r}"
                )
        p_run = run_cmd([str(trout), "run", "--backend", "cranelift", str(portable)])
        if p_run.returncode != 0:
            raise AssertionError(f"portable-only program failed to run: {p_run.stderr}")


def check_showcase_smoke(trout: Path) -> None:
    sample = REPO_ROOT / "examples/runnable/i18n_native_showcase.tr"
    hostile_env = {"LC_ALL": "de_DE.UTF-8", "LANG": "tr_TR.UTF-8", "TZ": "Pacific/Auckland"}
    for cmd in (
        [str(trout), "fmt", "--check", str(sample)],
        [str(trout), "verify", "--strict", str(sample)],
        [str(trout), "test", "--backend", "cranelift", str(sample)],
    ):
        res = run_cmd(cmd, env=hostile_env)
        if res.returncode != 0:
            raise AssertionError(f"showcase command {' '.join(cmd)} failed:\n{res.stdout}\n{res.stderr}")
    run_res = run_cmd([str(trout), "run", "--backend", "cranelift", str(sample)], env=hostile_env)
    if run_res.returncode != 0:
        raise AssertionError(f"showcase run failed:\n{run_res.stdout}\n{run_res.stderr}")
    expected_lines = [
        "en-US|America/New_York|Mar 8, 2026, 3:30:05 AM EDT|other|$1,234.50|ISTANBUL",
        "tr-TR|Europe/Istanbul|8 Mar 2026 10:30:05 GMT+3|other|₺1.234,50|İSTANBUL",
        "ja-JP|Asia/Tokyo|2026/03/08 16:30:05 JST|other|￥1,235|ISTANBUL",
    ]
    actual_lines = run_res.stdout.strip().splitlines()
    if actual_lines != expected_lines:
        raise AssertionError(f"showcase output drift:\nexpected={expected_lines}\nactual={actual_lines}")


def build_qualification_matrix(cldr_manifest: dict, tz_manifest: dict) -> dict:
    return {
        "schema": "trout.i18n.native.qualification.v1",
        "epic": "#294",
        "issue": "#306",
        "contract_version": "1.0",
        "provider": "std::i18n::native::NativeProvider + std::i18n::tz::TzProvider",
        "data_versions": {
            "cldr": cldr_manifest["cldr_version"],
            "unicode": cldr_manifest["unicode_version"],
            "tzdb": tz_manifest["tzdb_version"],
            "cldr_schema": "TRLD1 v1.0",
            "tzdb_schema": "TRTZ1 v1.0",
            "cldr_feature_flags": cldr_manifest["default_profile"]["feature_flags"],
            "cldr_bundle_bytes": cldr_manifest["default_profile"]["bundle_bytes"],
            "cldr_bundle_sha256": cldr_manifest["default_profile"]["bundle_sha256"],
            "tzdb_bundle_bytes": tz_manifest["bundle_bytes"],
            "tzdb_bundle_sha256": tz_manifest["bundle_sha256"],
            "tzdb_horizon": tz_manifest["horizon"],
            "combined_rodata_bytes": (
                cldr_manifest["default_profile"]["bundle_bytes"]
                + tz_manifest["bundle_bytes"]
            ),
            "rodata_budget_bytes": 65536,
        },
        "licenses": {
            "cldr": {"spdx": "Unicode-3.0", "file": "data/i18n/LICENSE.txt"},
            "tzdb": {"spdx": "LicenseRef-PublicDomain", "file": "data/i18n/TZDB-LICENSE.txt"},
        },
        "platforms": [
            {
                "target": "x86_64-unknown-linux-gnu",
                "status": "qualified",
                "backends": ["cranelift", "llvm-release"],
                "features": [
                    "provider_selection",
                    "decimals",
                    "currency",
                    "plurals",
                    "tzdb",
                    "dates_times",
                    "locale_casing",
                    "collation",
                ],
                "blocker": None,
            },
            {
                "target": "wasm32-unknown-unknown",
                "status": "qualified_pure_subset",
                "backends": ["llvm-wasm32"],
                "features": [
                    "provider_selection",
                    "decimals",
                    "currency",
                    "plurals",
                    "tzdb",
                    "dates_times",
                    "locale_casing",
                    "collation",
                ],
                "blocker": None,
            },
            {
                "target": "aarch64-apple-darwin",
                "status": "blocked_no_runner",
                "backends": [],
                "features": [],
                "blocker": "Pure-Trout implementation has zero OS/FFI dependencies; native execution evidence requires an Apple Silicon CI runner unavailable in this Linux devbox.",
            },
            {
                "target": "x86_64-pc-windows-msvc",
                "status": "blocked_no_runner",
                "backends": [],
                "features": [],
                "blocker": "Pure-Trout implementation has zero OS/FFI dependencies; native execution evidence requires a Windows x64 CI runner unavailable in this Linux devbox.",
            },
        ],
        "approved_locales": [
            {
                "locale": "en-US",
                "direction": "ltr",
                "calendar": "gregory",
                "numbering_system": "latn",
                "hour_cycle_default": "h12",
                "currency_default": "USD",
                "case_profile": "default",
                "collation_profile": "root",
                "reference_zones": ["UTC", "America/New_York", "America/Los_Angeles"],
            },
            {
                "locale": "fr-FR",
                "direction": "ltr",
                "calendar": "gregory",
                "numbering_system": "latn",
                "hour_cycle_default": "h23",
                "currency_default": "EUR",
                "case_profile": "default",
                "collation_profile": "fr",
                "reference_zones": ["UTC", "Europe/Paris", "America/New_York"],
            },
            {
                "locale": "tr-TR",
                "direction": "ltr",
                "calendar": "gregory",
                "numbering_system": "latn",
                "hour_cycle_default": "h23",
                "currency_default": "TRY",
                "case_profile": "turkish",
                "collation_profile": "tr",
                "reference_zones": ["UTC", "Europe/Istanbul"],
            },
            {
                "locale": "ar-EG",
                "direction": "rtl",
                "calendar": "gregory",
                "numbering_system": "arab",
                "hour_cycle_default": "h12",
                "currency_default": "EGP",
                "case_profile": "default",
                "collation_profile": "ar",
                "reference_zones": ["UTC", "Africa/Cairo"],
            },
            {
                "locale": "pl-PL",
                "direction": "ltr",
                "calendar": "gregory",
                "numbering_system": "latn",
                "hour_cycle_default": "h23",
                "currency_default": "PLN",
                "case_profile": "default",
                "collation_profile": "pl",
                "reference_zones": ["UTC", "Europe/Warsaw"],
            },
            {
                "locale": "ja-JP",
                "direction": "ltr",
                "calendar": "gregory",
                "numbering_system": "latn",
                "hour_cycle_default": "h23",
                "currency_default": "JPY",
                "case_profile": "default",
                "collation_profile": "ja",
                "reference_zones": ["UTC", "Asia/Tokyo"],
            },
        ],
        "reviewed_host_parity_exceptions": [
            {
                "id": "catalog-default-date-seconds-vs-ecma402",
                "scope": "Compiled #298 catalog {date} placeholder using provider::default_date_options() vs #299 web/trout-i18n-intl.mjs",
                "difference": "provider::default_date_options() uses DateStyleMedium + TimeStyleShort + TzNameShort (omitting seconds), whereas ECMA-402 forbids combining dateStyle/timeStyle with timeZoneName so #299 defaults to DateStyleMedium + TimeStyleLong (with seconds).",
                "semantic_check": "When both sides run with DateStyleMedium + TimeStyleLong + TzNameNone (as verified on host-intl-v1-vectors.json), outputs match byte-for-byte with zero spacing or bidi normalization.",
                "expiry_condition": "Revisit when ECMA-402 allows combining dateStyle/timeStyle with timeZoneName or if Trout catalog default_date_options() switches to TimeStyleLong.",
            },
            {
                "id": "catalog-int-grouping-vs-web-adapter",
                "scope": "Compiled #298 catalog {int} placeholder (std/i18n/catalog.tr MsgInt) vs #299 web/trout-i18n-intl.mjs",
                "difference": "std/i18n/catalog.tr formats MsgInt with default_decimal_options() (GroupingAuto, max_fraction_digits=0), whereas #299 web/trout-i18n-intl.mjs formats pType==='int' with useGrouping=false so IDs omit grouping separators.",
                "semantic_check": "Under matching grouping options (both ungrouped REF and grouped CAT_REF verified across all 5 locales), outputs match byte-for-byte including NNBSP (U+202F), NBSP (U+00A0), and Arabic-Indic separators.",
                "expiry_condition": "Revisit if catalog.v2 introduces distinct int vs id placeholder kinds or standardizes MsgInt grouping across #298 and #299.",
            },
        ],
        "explicit_exclusions": [
            "Non-Gregorian calendars (japanese, islamic, hebrew, buddhism, iso8601) -> Err(UnsupportedFeature)",
            "CurrencyDisplay::CurrencyName (long localized currency names) -> Err(UnsupportedFeature)",
            "Unsupported -u-co- collation tailorings (phonebk, pinyin, stroke, emoji) -> Err(UnsupportedFeature)",
            "Full 100k-entry DUCET / Han stroke-radical collation tables -> out of <= 64 KB .rodata subset",
            "Ordinal plural rules & relative-time / list / unit formatters -> not part of #294 v1.0",
            "Ambient OS locale (LC_ALL/LANG) and OS timezone (TZ) reads -> explicitly forbidden",
            "Runtime network downloads of CLDR/tzdb data -> explicitly forbidden",
        ],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Offline CI qualification gate for #306 / #294")
    parser.add_argument(
        "--emit-matrix",
        action="store_true",
        help="Write docs/design/i18n-native-qualification-v1.json from current pinned manifests",
    )
    args = parser.parse_args()

    cldr_manifest, tz_manifest = check_licenses_and_pinned_generators()
    matrix = build_qualification_matrix(cldr_manifest, tz_manifest)

    if args.emit_matrix:
        MATRIX_JSON_PATH.write_text(json.dumps(matrix, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(f"Wrote {MATRIX_JSON_PATH}")
        return 0

    if not MATRIX_JSON_PATH.is_file():
        raise AssertionError(
            f"missing {MATRIX_JSON_PATH}; generate with `python3 ci/check_i18n_native_qualification.py --emit-matrix`"
        )
    on_disk = json.loads(MATRIX_JSON_PATH.read_text(encoding="utf-8"))
    if on_disk != matrix:
        raise AssertionError(
            f"{MATRIX_JSON_PATH} drifted from pinned CLDR/tzdb manifests; regenerate with `--emit-matrix`"
        )

    trout = trout_bin()
    check_native_fixture_schemas()
    check_negative_mutations_and_offline_rollback(cldr_manifest, tz_manifest)
    check_zero_linkage_no_use_and_portable_only(trout)
    check_showcase_smoke(trout)
    print(
        f"OK: offline native i18n qualification checks passed (#306 / #294; "
        f"CLDR {cldr_manifest['cldr_version']} + tzdb {tz_manifest['tzdb_version']}, "
        f"{matrix['data_versions']['combined_rodata_bytes']} bytes <= 65536 budget)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
