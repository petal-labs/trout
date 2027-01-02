#!/usr/bin/env python3
"""Reproducible offline CLDR 48.0 native locale data generator (#301 / #294).

Uses only the Python standard library and requires zero network access.
Supports explicit locale subsetting (automatically closing over actual CLDR
parent dependencies) and feature subsetting, emitting deterministic pure-Trout
`.rodata` modules (`std/i18n/native_data.tr`), standalone `TRLD1` data bundles,
and a SHA-256 provenance manifest (`data/i18n/cldr-48-manifest.json`).

Usage:
  python3 ci/generate-cldr-data.py                  # regenerate default 6-locale data & manifest
  python3 ci/generate-cldr-data.py --check          # fail if checked-in data drifts
  python3 ci/generate-cldr-data.py --locales en-US --features decimals --emit-bundle out.trld
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_SOURCE = ROOT / "data/i18n/cldr-48-subset.json"
DEFAULT_TROUT_OUT = ROOT / "std/i18n/native_data.tr"
DEFAULT_MANIFEST_OUT = ROOT / "data/i18n/cldr-48-manifest.json"

SCHEMA_MAJOR = 1
SCHEMA_MINOR = 0

DEFAULT_LOCALES = ("en-US", "fr-FR", "tr-TR", "ar-EG", "pl-PL", "ja-JP")

# Capability bitmask constants matching std/i18n/provider.tr.
FEATURE_BITS = {
    "plurals": 2,       # CAP_PLURALS
    "decimals": 4,      # CAP_DECIMALS
    "currency": 8,      # CAP_CURRENCY
    "dates": 16,        # CAP_DATES
    "collation": 64,    # CAP_COLLATION
    "casing": 128,      # CAP_CASE_MAPPING
}
DEFAULT_FEATURES = ("plurals", "decimals", "currency", "dates", "collation", "casing")


def fnv1a64(data: bytes) -> str:
    h = 0xCBF29CE484222325
    prime = 0x100000001B3
    mask = 0xFFFFFFFFFFFFFFFF
    for b in data:
        h ^= b
        h = (h * prime) & mask
    return f"{h:016x}"


def utf8_hex(s: str) -> str:
    return s.encode("utf-8").hex()


def hex_list(items: list[str]) -> str:
    return ",".join(utf8_hex(x) for x in items)


def resolve_locale_closure(source: dict, requested: list[str]) -> list[str]:
    """Select only requested locales plus their actual parent dependencies."""
    all_locales = source["locales"]
    included: set[str] = set()
    stack = list(requested)
    while stack:
        tag = stack.pop()
        if tag in included:
            continue
        if tag not in all_locales:
            raise ValueError(f"requested locale {tag!r} is not present in pinned source")
        included.add(tag)
        parent = all_locales[tag].get("parent", "")
        if parent:
            if parent not in all_locales:
                raise ValueError(f"parent locale {parent!r} of {tag!r} is missing from pinned source")
            stack.append(parent)
    return sorted(included)


def compute_feature_flags(features: list[str]) -> int:
    flags = 0
    for feat in features:
        if feat not in FEATURE_BITS:
            valid = ", ".join(sorted(FEATURE_BITS))
            raise ValueError(f"unknown feature {feat!r} (expected one of: {valid})")
        flags |= FEATURE_BITS[feat]
    return flags


def build_trld1_bundle(source: dict, locales: list[str], features: list[str]) -> tuple[str, dict]:
    selected_locales = resolve_locale_closure(source, locales)
    flags = compute_feature_flags(features)
    include_currency = (flags & FEATURE_BITS["currency"]) != 0
    include_dates = (flags & FEATURE_BITS["dates"]) != 0

    body_lines: list[str] = []

    currency_count = 0
    if include_currency:
        for code in sorted(source["currencies"].keys()):
            frac = int(source["currencies"][code]["fraction_digits"])
            body_lines.append(f"C|{code}|{frac}")
            currency_count += 1

    for tag in selected_locales:
        loc = source["locales"][tag]
        fields = [
            "L",
            tag,
            loc.get("parent", ""),
            loc["direction"],
            loc["default_calendar"],
            loc["numbering_system"],
            loc["plural_rule"],
            str(int(loc["min_grouping_digits"])),
            str(int(loc["primary_group_size"])),
            str(int(loc["secondary_group_size"])),
            loc["currency_position"],
            loc["hour_cycle"],
            loc["case_profile"],
            loc["collation_profile"],
            loc["default_currency"] if include_currency else "",
            utf8_hex(loc["digits"]),
            utf8_hex(loc["decimal_sep"]),
            utf8_hex(loc["group_sep"]),
            utf8_hex(loc["minus_sign"]),
            utf8_hex(loc["currency_sep"]) if include_currency else "",
            utf8_hex(loc["currency_bidi_prefix"]) if include_currency else "",
            utf8_hex(loc["currency_bidi_suffix"]) if include_currency else "",
        ]
        body_lines.append("|".join(fields))

    if include_currency:
        for tag in selected_locales:
            syms = source["locales"][tag].get("currency_symbols", {})
            for code in sorted(syms.keys()):
                body_lines.append(f"S|{tag}|{code}|{utf8_hex(syms[code])}")

    if include_dates:
        for tag in selected_locales:
            dt_obj = source["locales"][tag].get("date_time")
            if dt_obj is None:
                continue
            dp = dt_obj["date_patterns"]
            tp = dt_obj["time_patterns"]
            d_fields = [
                "D",
                tag,
                hex_list(dt_obj["weekdays_wide"]),
                hex_list(dt_obj["months_wide"]),
                hex_list(dt_obj["months_abbr"]),
                utf8_hex(dt_obj["am"]),
                utf8_hex(dt_obj["pm"]),
                utf8_hex(dp["full"]),
                utf8_hex(dp["long"]),
                utf8_hex(dp["medium"]),
                utf8_hex(dp["short"]),
                utf8_hex(tp["h12_short"]),
                utf8_hex(tp["h12_medium"]),
                utf8_hex(tp["h23_short"]),
                utf8_hex(tp["h23_medium"]),
                utf8_hex(dt_obj["dt_join_medium"]),
                utf8_hex(dt_obj["dt_join_short"]),
                utf8_hex(dt_obj["gmt_prefix"]),
                utf8_hex(dt_obj["gmt_minus"]),
            ]
            body_lines.append("|".join(d_fields))
            znames = dt_obj.get("zone_names", {})
            for z_id in sorted(znames.keys()):
                vals = znames[z_id]
                body_lines.append(
                    "|".join(
                        [
                            "Z",
                            tag,
                            z_id,
                            utf8_hex(vals[0]),
                            utf8_hex(vals[1]),
                            utf8_hex(vals[2]),
                            utf8_hex(vals[3]),
                        ]
                    )
                )

    body = "\n".join(body_lines) + "\n"
    body_bytes = body.encode("utf-8")
    checksum = fnv1a64(body_bytes)
    header = "|".join(
        [
            "TRLD1",
            str(SCHEMA_MAJOR),
            str(SCHEMA_MINOR),
            str(flags),
            source["cldr_version"],
            source["unicode_version"],
            str(len(selected_locales)),
            str(currency_count),
            str(len(body_bytes)),
            checksum,
        ]
    )
    bundle = header + "\n" + body
    bundle_sha = hashlib.sha256(bundle.encode("utf-8")).hexdigest()
    meta = {
        "schema_major": SCHEMA_MAJOR,
        "schema_minor": SCHEMA_MINOR,
        "cldr_version": source["cldr_version"],
        "unicode_version": source["unicode_version"],
        "iana_tzdb_pin": source["iana_tzdb_pin"],
        "locales": selected_locales,
        "features": sorted(set(features)),
        "feature_flags": flags,
        "bundle_bytes": len(bundle.encode("utf-8")),
        "bundle_sha256": bundle_sha,
        "body_fnv1a64": checksum,
    }
    return bundle, meta


def trout_str_literal(s: str) -> str:
    escaped = s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return f'"{escaped}"'


def render_trout_module(source_sha256: str, bundle: str, meta: dict) -> str:
    locales_comment = ", ".join(meta["locales"])
    features_comment = ", ".join(meta["features"])
    return (
        "// Generated offline from data/i18n/cldr-48-subset.json by ci/generate-cldr-data.py.\n"
        "// CLDR data © Unicode, Inc. (Unicode-3.0); see data/i18n/LICENSE.txt.\n"
        "// Do not edit by hand; regenerate with `python3 ci/generate-cldr-data.py`.\n"
        f"// Locales: {locales_comment}\n"
        f"// Features: {features_comment}\n"
        "/// Pinned CLDR release embedded in this immutable `.rodata` bundle.\n"
        "pub fn cldr_version() -> Str {\n"
        f"    {trout_str_literal(meta['cldr_version'])}\n"
        "}\n"
        "\n"
        "/// Pinned Unicode version aligned with `std::unicode::version()`.\n"
        "pub fn unicode_version() -> Str {\n"
        f"    {trout_str_literal(meta['unicode_version'])}\n"
        "}\n"
        "\n"
        "/// SHA-256 digest of the pinned source file `data/i18n/cldr-48-subset.json`.\n"
        "pub fn source_sha256() -> Str {\n"
        f"    {trout_str_literal(source_sha256)}\n"
        "}\n"
        "\n"
        "/// SHA-256 digest of the generated immutable `TRLD1` bundle payload.\n"
        "pub fn bundle_sha256() -> Str {\n"
        f"    {trout_str_literal(meta['bundle_sha256'])}\n"
        "}\n"
        "\n"
        "/// Feature bitmask compiled into this immutable locale bundle.\n"
        "pub fn feature_flags() -> u32 {\n"
        f"    {meta['feature_flags']}\n"
        "}\n"
        "\n"
        "/// Immutable `TRLD1` locale data bundle stored purely in read-only `.rodata`.\n"
        "pub fn default_bundle_raw() -> Str {\n"
        f"    {trout_str_literal(bundle)}\n"
        "}\n"
    )


def _clean_path(path: Path) -> Path:
    s = str(path)
    if s.startswith("\\\\?\\"):
        return Path(s[4:])
    return path


def _posix_rel(path: Path) -> str:
    clean_root = _clean_path(ROOT).resolve()
    clean_path = _clean_path(path).resolve()
    if clean_path.is_relative_to(clean_root):
        return clean_path.relative_to(clean_root).as_posix()
    return clean_path.as_posix()


def render_manifest(source_path: Path, source_sha256: str, meta: dict) -> str:
    manifest = {
        "schema": "trout.i18n.cldr.manifest.v1",
        "cldr_version": meta["cldr_version"],
        "unicode_version": meta["unicode_version"],
        "iana_tzdb_pin": meta["iana_tzdb_pin"],
        "license": "Unicode-3.0",
        "license_file": "data/i18n/LICENSE.txt",
        "source_file": _posix_rel(source_path),
        "source_sha256": source_sha256,
        "regeneration_command": "python3 ci/generate-cldr-data.py",
        "check_command": "python3 ci/generate-cldr-data.py --check",
        "default_profile": {
            "locales": meta["locales"],
            "features": meta["features"],
            "feature_flags": meta["feature_flags"],
            "bundle_bytes": meta["bundle_bytes"],
            "bundle_sha256": meta["bundle_sha256"],
            "body_fnv1a64": meta["body_fnv1a64"],
            "generated_module": "std/i18n/native_data.tr",
        },
    }
    return json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate reproducible offline Trout CLDR 48.0 native locale data")
    parser.add_argument("--input", type=Path, default=DEFAULT_SOURCE, help="Path to pinned CLDR subset JSON")
    parser.add_argument(
        "--locales",
        default=",".join(DEFAULT_LOCALES),
        help="Comma-separated locales to include (actual parent dependencies are added automatically)",
    )
    parser.add_argument(
        "--features",
        default=",".join(DEFAULT_FEATURES),
        help="Comma-separated features to include (plurals,decimals,currency,dates,collation,casing)",
    )
    parser.add_argument("--emit-trout", type=Path, help="Output path for generated Trout `.rodata` module")
    parser.add_argument("--emit-bundle", type=Path, help="Output path for standalone TRLD1 bundle file")
    parser.add_argument("--emit-manifest", type=Path, help="Output path for provenance manifest JSON")
    parser.add_argument("--check", action="store_true", help="Verify checked-in files match deterministic output")
    args = parser.parse_args()

    source_bytes = args.input.read_bytes().replace(b"\r\n", b"\n")
    source_sha256 = hashlib.sha256(source_bytes).hexdigest()
    source = json.loads(source_bytes.decode("utf-8"))

    locales = [x.strip() for x in args.locales.split(",") if x.strip()]
    features = [x.strip() for x in args.features.split(",") if x.strip()]

    bundle, meta = build_trld1_bundle(source, locales, features)
    trout_src = render_trout_module(source_sha256, bundle, meta)
    manifest_src = render_manifest(args.input, source_sha256, meta)

    if args.check:
        trout_path = args.emit_trout or DEFAULT_TROUT_OUT
        manifest_path = args.emit_manifest or DEFAULT_MANIFEST_OUT
        drift = []
        if not trout_path.is_file() or trout_path.read_text(encoding="utf-8") != trout_src:
            drift.append(str(trout_path))
        if not manifest_path.is_file() or manifest_path.read_text(encoding="utf-8") != manifest_src:
            drift.append(str(manifest_path))
        if drift:
            print(f"CLDR data drift detected in: {', '.join(drift)}", file=sys.stderr)
            return 1
        print(
            f"OK: CLDR {meta['cldr_version']} native data matches pinned source "
            f"(sha256:{meta['bundle_sha256'][:16]}..., {meta['bundle_bytes']} bytes, {len(meta['locales'])} locales)"
        )
        return 0

    if args.emit_bundle:
        args.emit_bundle.parent.mkdir(parents=True, exist_ok=True)
        args.emit_bundle.write_bytes(bundle.encode("utf-8"))

    if args.emit_trout or (not args.emit_bundle and not args.emit_manifest):
        out_tr = args.emit_trout or DEFAULT_TROUT_OUT
        out_tr.parent.mkdir(parents=True, exist_ok=True)
        out_tr.write_text(trout_src, encoding="utf-8", newline="\n")

    if args.emit_manifest or (not args.emit_bundle and not args.emit_trout):
        out_mf = args.emit_manifest or DEFAULT_MANIFEST_OUT
        out_mf.parent.mkdir(parents=True, exist_ok=True)
        out_mf.write_text(manifest_src, encoding="utf-8", newline="\n")

    print(
        f"Generated CLDR {meta['cldr_version']} bundle: {len(meta['locales'])} locales "
        f"({', '.join(meta['locales'])}), {meta['bundle_bytes']} bytes, sha256={meta['bundle_sha256']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
