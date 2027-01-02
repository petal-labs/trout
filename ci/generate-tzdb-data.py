#!/usr/bin/env python3
"""Deterministic offline IANA tzdb -> Trout TRTZ1 data generator (#303 / #294).

Generates:
  - Immutable `TRTZ1` v1.0 time-zone transition & alias bundles (raw `.trtz` or
    pure-Trout `std/i18n/tz_data.tr`) with fixed-stride 12-byte packed hex
    transitions for O(log N) binary search, pre-parsed POSIX TZ future rules,
    explicit horizon bounds (`min_year..=max_year`), and FNV-1a64 integrity
    checksums.
  - Machine-readable provenance manifest (`data/i18n/tzdb-2026e-manifest.json`).

Supports explicit zone subsetting (`--zones`) so unused zones and their aliases
are completely excluded from minimal builds. Operates 100% offline using the
pinned snapshot `data/i18n/tzdb-2026e-subset.json`.
"""

from __future__ import annotations

import argparse
import calendar
import datetime as dt
import hashlib
import json
import os
import re
import struct
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SOURCE = REPO_ROOT / "data/i18n/tzdb-2026e-subset.json"
DEFAULT_TROUT_OUT = REPO_ROOT / "std/i18n/tz_data.tr"
DEFAULT_MANIFEST_OUT = REPO_ROOT / "data/i18n/tzdb-2026e-manifest.json"

SCHEMA_MAJOR = 1
SCHEMA_MINOR = 0
TS_BIAS = 1 << 39  # 549_755_813_888: order-preserving 40-bit unsigned hex bias

DEFAULT_ZONES = [
    "UTC",
    "Africa/Cairo",
    "America/Los_Angeles",
    "America/New_York",
    "Asia/Kathmandu",
    "Asia/Tokyo",
    "Australia/Lord_Howe",
    "Europe/Istanbul",
    "Europe/Paris",
    "Europe/Warsaw",
]


def fnv1a64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def year_start_epoch(year: int) -> int:
    return int(calendar.timegm((year, 1, 1, 0, 0, 0, 0, 0, 0)))


def year_end_epoch(year: int) -> int:
    return int(calendar.timegm((year, 12, 31, 23, 59, 59, 0, 0, 0)))


def parse_posix_offset(s: str, pos: int) -> tuple[int, int]:
    """Parses POSIX TZ offset `[+|-]hh[:mm[:ss]]`. Note POSIX sign is west-positive,
    so we negate to return UTC offset in seconds east of UTC."""
    sign = 1
    if pos < len(s) and s[pos] in "+-":
        if s[pos] == "-":
            sign = -1
        pos += 1
    m = re.match(r"(\d+)(?::(\d+)(?::(\d+))?)?", s[pos:])
    if not m:
        raise ValueError(f"invalid POSIX offset at {s[pos:]!r}")
    hh = int(m.group(1))
    mm = int(m.group(2) or 0)
    ss = int(m.group(3) or 0)
    secs_west = sign * (hh * 3600 + mm * 60 + ss)
    return -secs_west, pos + m.end()


def parse_posix_abbr(s: str, pos: int) -> tuple[str, int]:
    if pos < len(s) and s[pos] == "<":
        end = s.index(">", pos + 1)
        return s[pos + 1 : end], end + 1
    m = re.match(r"[A-Za-z]+", s[pos:])
    if not m:
        raise ValueError(f"invalid POSIX abbr at {s[pos:]!r}")
    return m.group(0), pos + m.end()


def parse_posix_time(s: str) -> int:
    """Parses POSIX rule transition time `[+|-]hh[:mm[:ss]]` (east/local seconds)."""
    sign = 1
    idx = 0
    if s and s[0] in "+-":
        if s[0] == "-":
            sign = -1
        idx = 1
    parts = s[idx:].split(":")
    hh = int(parts[0])
    mm = int(parts[1]) if len(parts) > 1 else 0
    ss = int(parts[2]) if len(parts) > 2 else 0
    return sign * (hh * 3600 + mm * 60 + ss)


def parse_posix_mrule(rule_str: str) -> tuple[int, int, int, int]:
    if "/" in rule_str:
        date_part, time_part = rule_str.split("/", 1)
        secs = parse_posix_time(time_part)
    else:
        date_part = rule_str
        secs = 7200  # POSIX default 02:00:00
    m = re.fullmatch(r"M(\d+)\.(\d+)\.(\d+)", date_part)
    if not m:
        raise ValueError(f"unsupported POSIX transition rule {rule_str!r}")
    return int(m.group(1)), int(m.group(2)), int(m.group(3)), secs


def parse_posix_tz(footer: str) -> dict[str, Any]:
    """Parses a TZif v2/v3 POSIX TZ footer into a normalized dictionary."""
    pos = 0
    std_abbr, pos = parse_posix_abbr(footer, pos)
    std_off, pos = parse_posix_offset(footer, pos)
    if pos >= len(footer):
        return {
            "raw": footer,
            "has_dst": False,
            "std_offset_secs": std_off,
            "std_abbr": std_abbr,
        }
    dst_abbr, pos = parse_posix_abbr(footer, pos)
    if pos < len(footer) and footer[pos] != ",":
        dst_off, pos = parse_posix_offset(footer, pos)
    else:
        dst_off = std_off + 3600
    if pos >= len(footer) or footer[pos] != ",":
        raise ValueError(f"POSIX TZ with DST missing transition rules: {footer!r}")
    rules = footer[pos + 1 :].split(",")
    if len(rules) != 2:
        raise ValueError(f"expected 2 POSIX transition rules in {footer!r}")
    sm, sw, sd, ssec = parse_posix_mrule(rules[0])
    em, ew, ed, esec = parse_posix_mrule(rules[1])
    return {
        "raw": footer,
        "has_dst": True,
        "std_offset_secs": std_off,
        "std_abbr": std_abbr,
        "dst_offset_secs": dst_off,
        "dst_abbr": dst_abbr,
        "start": {"month": sm, "week": sw, "weekday": sd, "secs": ssec},
        "end": {"month": em, "week": ew, "weekday": ed, "secs": esec},
    }


def format_posix_rule_field(pr: dict[str, Any]) -> str:
    if not pr["has_dst"]:
        return f"{pr['std_offset_secs']},{pr['std_abbr']}"
    st = pr["start"]
    en = pr["end"]
    return (
        f"{pr['std_offset_secs']},{pr['std_abbr']},"
        f"{pr['dst_offset_secs']},{pr['dst_abbr']},"
        f"{st['month']},{st['week']},{st['weekday']},{st['secs']},"
        f"{en['month']},{en['week']},{en['weekday']},{en['secs']}"
    )


def parse_tzif_file(path: Path) -> dict[str, Any]:
    data = path.read_bytes()
    if data[:4] != b"TZif":
        raise ValueError(f"not a TZif file: {path}")
    # Skip v1 block to reach 64-bit v2/v3 block
    isut1, isstd1, leap1, timecnt1, typecnt1, charcnt1 = struct.unpack(
        ">6I", data[20:44]
    )
    off = (
        44
        + timecnt1 * 4
        + timecnt1
        + typecnt1 * 6
        + charcnt1
        + leap1 * 8
        + isstd1
        + isut1
    )
    if data[off : off + 4] != b"TZif":
        raise ValueError(f"missing TZif v2/v3 section in {path}")
    isut, isstd, leap, timecnt, typecnt, charcnt = struct.unpack(
        ">6I", data[off + 20 : off + 44]
    )
    p = off + 44
    times = list(struct.unpack(f">{timecnt}q", data[p : p + timecnt * 8]))
    p += timecnt * 8
    tidxs = list(data[p : p + timecnt])
    p += timecnt
    raw_types = []
    for _ in range(typecnt):
        utoff, isdst, abbr_idx = struct.unpack(">iBB", data[p : p + 6])
        p += 6
        raw_types.append((utoff, bool(isdst), abbr_idx))
    abbrs = data[p : p + charcnt]
    p += charcnt
    p += leap * 12 + isstd + isut
    footer = data[p:].decode("ascii").strip()

    def get_abbr(idx: int) -> str:
        end = abbrs.index(0, idx)
        return abbrs[idx:end].decode("ascii")

    types = [
        {"offset_secs": u, "is_dst": d, "abbr": get_abbr(a)}
        for (u, d, a) in raw_types
    ]
    transitions = [[t, i] for (t, i) in zip(times, tidxs)]
    return {
        "types": types,
        "transitions": transitions,
        "posix": parse_posix_tz(footer),
    }


def extract_from_zoneinfo(zoneinfo_dir: Path, out_source: Path) -> None:
    tzdata_zi = zoneinfo_dir / "tzdata.zi"
    tzdb_version = "unknown"
    aliases: dict[str, str] = {}
    target_set = set(DEFAULT_ZONES) | {"Etc/UTC"}
    if tzdata_zi.exists():
        for line in tzdata_zi.read_text(encoding="utf-8").splitlines():
            if line.startswith("# version "):
                tzdb_version = line.split("# version ", 1)[1].strip()
            parts = line.split()
            if len(parts) >= 3 and parts[0] in ("L", "Link") and parts[1] in target_set:
                target = "UTC" if parts[1] == "Etc/UTC" else parts[1]
                alias = parts[2]
                if alias != target:
                    aliases[alias] = target
        aliases["Etc/UTC"] = "UTC"

    zones_out: dict[str, Any] = {}
    for z in sorted(DEFAULT_ZONES):
        zpath = zoneinfo_dir / z
        zones_out[z] = parse_tzif_file(zpath)

    payload = {
        "schema": "trout.i18n.tzdb.source.v1",
        "tzdb_version": tzdb_version,
        "license": "Public Domain (IANA Time Zone Database)",
        "default_horizon": {"min_year": 1900, "max_year": 2100},
        "aliases": dict(sorted(aliases.items())),
        "zones": zones_out,
    }
    out_source.parent.mkdir(parents=True, exist_ok=True)
    out_source.write_text(
        json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    print(
        f"Extracted IANA tzdb {tzdb_version} snapshot ({len(zones_out)} zones, "
        f"{len(aliases)} aliases) -> {out_source}"
    )


def pack_transition(t_secs: int, type_idx: int) -> str:
    biased = t_secs + TS_BIAS
    if biased < 0 or biased >= (1 << 40):
        raise ValueError(f"transition timestamp out of 40-bit biased range: {t_secs}")
    if not (0 <= type_idx <= 0xFF):
        raise ValueError(f"type_idx out of u8 range: {type_idx}")
    return f"{biased:010x}{type_idx:02x}"


def build_bundle(
    source: dict[str, Any],
    selected_zones: list[str],
    min_year: int,
    max_year: int,
) -> tuple[bytes, dict[str, Any]]:
    if min_year < 1800 or max_year > 2500 or min_year > max_year:
        raise ValueError(f"invalid horizon [{min_year}, {max_year}]")
    all_zones: dict[str, Any] = source["zones"]
    all_aliases: dict[str, str] = source["aliases"]

    # Resolve any alias in requested zone list to its canonical zone and deduplicate.
    canonical_set: set[str] = set()
    for z in selected_zones:
        canon = all_aliases.get(z, z)
        if canon not in all_zones:
            raise ValueError(f"unknown zone in source snapshot: {z!r}")
        canonical_set.add(canon)
    ordered_zones = sorted(canonical_set)

    # Include ONLY aliases whose canonical target is in the selected zone set.
    included_aliases = sorted(
        (alias, target)
        for alias, target in all_aliases.items()
        if target in canonical_set
    )

    min_epoch = year_start_epoch(min_year)
    max_epoch = year_end_epoch(max_year)

    body_lines: list[str] = []
    for alias, target in included_aliases:
        body_lines.append(f"A|{alias}|{target}")

    total_transitions = 0
    per_zone_stats: dict[str, dict[str, Any]] = {}

    for z in ordered_zones:
        zdata = all_zones[z]
        raw_types = zdata["types"]
        raw_trans = zdata["transitions"]

        # Determine initial type active at min_epoch (last transition < min_epoch).
        init_raw_idx = 0
        kept_raw: list[tuple[int, int]] = []
        for t_secs, t_idx in raw_trans:
            if t_secs < min_epoch:
                init_raw_idx = t_idx
            elif t_secs <= max_epoch:
                kept_raw.append((t_secs, t_idx))

        # Prune unused types while preserving deterministic order.
        used_raw_order: list[int] = [init_raw_idx]
        for _, t_idx in kept_raw:
            if t_idx not in used_raw_order:
                used_raw_order.append(t_idx)
        remap = {old: new for new, old in enumerate(used_raw_order)}
        pruned_types = [raw_types[old] for old in used_raw_order]
        init_idx = remap[init_raw_idx]

        # Ensure strictly ascending transitions and pack into 12-char hex stride.
        prev_t: int | None = None
        packed_parts: list[str] = []
        for t_secs, t_idx in kept_raw:
            if prev_t is not None and t_secs <= prev_t:
                raise ValueError(f"non-ascending transitions in {z}: {prev_t} -> {t_secs}")
            prev_t = t_secs
            packed_parts.append(pack_transition(t_secs, remap[t_idx]))
        packed_hex = "".join(packed_parts)
        total_transitions += len(kept_raw)

        types_spec = ";".join(
            f"{t['offset_secs']},{1 if t['is_dst'] else 0},{t['abbr']}"
            for t in pruned_types
        )
        posix_field = format_posix_rule_field(zdata["posix"])
        line = (
            f"Z|{z}|{init_idx}|{len(pruned_types)}|{len(kept_raw)}|"
            f"{posix_field}|{types_spec}|{packed_hex}"
        )
        body_lines.append(line)
        per_zone_stats[z] = {
            "types": len(pruned_types),
            "transitions": len(kept_raw),
            "posix_rule": zdata["posix"]["raw"],
            "record_bytes": len(line.encode("utf-8")) + 1,
        }

    body_str = "\n".join(body_lines) + ("\n" if body_lines else "")
    body_bytes = body_str.encode("utf-8")
    checksum = f"{fnv1a64(body_bytes):016x}"
    tzdb_ver = source["tzdb_version"]
    header = (
        f"TRTZ1|{SCHEMA_MAJOR}|{SCHEMA_MINOR}|{tzdb_ver}|{min_year}|{max_year}|"
        f"{len(ordered_zones)}|{len(included_aliases)}|{total_transitions}|"
        f"{len(body_bytes)}|{checksum}\n"
    )
    bundle_bytes = header.encode("utf-8") + body_bytes

    meta = {
        "schema": "trout.i18n.tzdb.manifest.v1",
        "bundle_schema": f"TRTZ1 v{SCHEMA_MAJOR}.{SCHEMA_MINOR}",
        "tzdb_version": tzdb_ver,
        "license": source["license"],
        "horizon": {
            "min_year": min_year,
            "max_year": max_year,
            "min_epoch_secs": min_epoch,
            "max_epoch_secs": max_epoch,
        },
        "zones": ordered_zones,
        "aliases": dict(included_aliases),
        "zone_count": len(ordered_zones),
        "alias_count": len(included_aliases),
        "transition_count": total_transitions,
        "bundle_bytes": len(bundle_bytes),
        "bundle_fnv1a64": checksum,
        "bundle_sha256": sha256_hex(bundle_bytes),
        "per_zone": per_zone_stats,
    }
    return bundle_bytes, meta


def escape_trout_string(raw: str) -> str:
    out: list[str] = []
    for ch in raw:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\t":
            out.append("\\t")
        else:
            out.append(ch)
    return "".join(out)


def render_trout_module(bundle_bytes: bytes, meta: dict[str, Any]) -> str:
    raw_text = bundle_bytes.decode("utf-8")
    escaped = escape_trout_string(raw_text)
    zones_csv = ", ".join(meta["zones"])
    return (
        f"// GENERATED FILE — DO NOT EDIT BY HAND.\n"
        f"// Regenerate offline via: python3 ci/generate-tzdb-data.py\n"
        f"// IANA tzdb {meta['tzdb_version']} (Public Domain) · Horizon: {meta['horizon']['min_year']}..={meta['horizon']['max_year']}\n"
        f"// Zones ({meta['zone_count']}): {zones_csv}\n"
        f"// Bundle SHA-256: {meta['bundle_sha256']} ({meta['bundle_bytes']} bytes, {meta['transition_count']} transitions)\n"
        f"/// Returns the pinned IANA tzdb {meta['tzdb_version']} immutable TRTZ1 data bundle.\n"
        f"pub fn default_tz_bundle_raw() -> Str {{\n"
        f'    "{escaped}"\n'
        f"}}\n"
        f"\n"
        f"/// Returns the pinned IANA tzdb release identifier baked into this module.\n"
        f"pub fn tzdb_version() -> Str {{\n"
        f'    "{meta["tzdb_version"]}"\n'
        f"}}\n"
        f"\n"
        f"/// Returns the SHA-256 hex digest of `default_tz_bundle_raw()`.\n"
        f"pub fn default_tz_bundle_sha256() -> Str {{\n"
        f'    "{meta["bundle_sha256"]}"\n'
        f"}}\n"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--source", type=Path, default=DEFAULT_SOURCE)
    ap.add_argument("--zones", type=str, default=None, help="Comma-separated zone list")
    ap.add_argument("--min-year", type=int, default=1900)
    ap.add_argument("--max-year", type=int, default=2100)
    ap.add_argument("--emit-trout", type=Path, default=None)
    ap.add_argument("--emit-bundle", type=Path, default=None)
    ap.add_argument("--emit-manifest", type=Path, default=None)
    ap.add_argument("--check", action="store_true")
    ap.add_argument(
        "--extract-from-zoneinfo",
        type=Path,
        default=None,
        help="Extract pinned JSON snapshot from a local zoneinfo directory",
    )
    args = ap.parse_args()

    if args.extract_from_zoneinfo is not None:
        extract_from_zoneinfo(args.extract_from_zoneinfo, args.source)

    source_bytes = args.source.read_bytes().replace(b"\r\n", b"\n")
    source = json.loads(source_bytes.decode("utf-8"))
    source_sha = sha256_hex(source_bytes)

    if args.zones is not None:
        selected = [z.strip() for z in args.zones.split(",") if z.strip()]
    else:
        selected = sorted(source["zones"].keys())

    bundle_bytes, meta = build_bundle(source, selected, args.min_year, args.max_year)
    clean_root = Path(str(REPO_ROOT).removeprefix("\\\\?\\")).resolve()
    clean_src = Path(str(args.source).removeprefix("\\\\?\\")).resolve()
    meta["source_file"] = (
        clean_src.relative_to(clean_root).as_posix()
        if clean_src.is_relative_to(clean_root)
        else clean_src.as_posix()
    )
    meta["source_sha256"] = source_sha

    trout_src = render_trout_module(bundle_bytes, meta)
    manifest_src = json.dumps(meta, indent=2, ensure_ascii=False) + "\n"

    if args.check:
        trout_path = args.emit_trout or DEFAULT_TROUT_OUT
        manifest_path = args.emit_manifest or DEFAULT_MANIFEST_OUT
        actual_trout = trout_path.read_text(encoding="utf-8") if trout_path.exists() else ""
        actual_manifest = manifest_path.read_text(encoding="utf-8") if manifest_path.exists() else ""
        if actual_trout != trout_src:
            print(f"ERROR: {trout_path} is out of date; run `python3 ci/generate-tzdb-data.py`", file=sys.stderr)
            return 1
        if actual_manifest != manifest_src:
            print(f"ERROR: {manifest_path} is out of date; run `python3 ci/generate-tzdb-data.py`", file=sys.stderr)
            return 1
        print(
            f"OK: IANA tzdb {meta['tzdb_version']} data matches pinned source "
            f"(sha256:{meta['bundle_sha256'][:16]}..., {meta['bundle_bytes']} bytes, "
            f"{meta['zone_count']} zones, {meta['transition_count']} transitions)"
        )
        return 0

    wrote_any = False
    if args.emit_bundle is not None:
        args.emit_bundle.parent.mkdir(parents=True, exist_ok=True)
        args.emit_bundle.write_bytes(bundle_bytes)
        wrote_any = True
    if args.emit_trout is not None:
        args.emit_trout.parent.mkdir(parents=True, exist_ok=True)
        args.emit_trout.write_text(trout_src, encoding="utf-8", newline="\n")
        wrote_any = True
    if args.emit_manifest is not None:
        args.emit_manifest.parent.mkdir(parents=True, exist_ok=True)
        args.emit_manifest.write_text(manifest_src, encoding="utf-8", newline="\n")
        wrote_any = True

    if not wrote_any:
        DEFAULT_TROUT_OUT.parent.mkdir(parents=True, exist_ok=True)
        DEFAULT_TROUT_OUT.write_text(trout_src, encoding="utf-8", newline="\n")
        DEFAULT_MANIFEST_OUT.parent.mkdir(parents=True, exist_ok=True)
        DEFAULT_MANIFEST_OUT.write_text(manifest_src, encoding="utf-8", newline="\n")

    print(
        f"Generated IANA tzdb {meta['tzdb_version']} bundle: {meta['zone_count']} zones, "
        f"{meta['alias_count']} aliases, {meta['transition_count']} transitions, "
        f"{meta['bundle_bytes']} bytes, sha256={meta['bundle_sha256']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
