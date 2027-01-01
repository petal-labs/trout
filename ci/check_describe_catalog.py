#!/usr/bin/env python3
"""Deterministic CI drift detector for `trout describe`.

Independently extracts compiler facts directly from repository sources (never from
`describe_*.rs` renderers), compares them against live `trout describe --json`
output across all five topics, checks structural/v1 compatibility invariants, and
executes standalone and wrapped examples through the `trout` CLI.

Run locally:
    cargo build --locked -p trout-cli
    python3 ci/check_describe_catalog.py
    python3 -m unittest -v ci/test_describe_catalog.py
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from typing import Any, Callable

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_TROUT = Path(os.environ.get("TROUT_BIN", ROOT / "target/debug/trout")).resolve()

# Reviewed allowlist of retired/docs-only diagnostic codes that must NEVER appear in active codes.
RETIRED_DIAGNOSTIC_ALLOWLIST: dict[str, str] = {
    "E0178": "Retired; replaced by E0174/E0175/E0176.",
    "V0105": "Retired; replaced by V0104/V0108.",
    "V0106": "Retired; replaced by V0101.",
}

# Mapping from parser.rs `BinOp` enum variant to canonical `describe syntax` operator ID.
BINOP_VARIANT_TO_OP_ID: dict[str, str] = {
    "Or": "op.or",
    "And": "op.and",
    "Eq": "op.eq",
    "Ne": "op.ne",
    "Lt": "op.lt",
    "Le": "op.le",
    "Gt": "op.gt",
    "Ge": "op.ge",
    "Range": "op.range",
    "BitOr": "op.bit_or",
    "BitXor": "op.bit_xor",
    "BitAnd": "op.bit_and",
    "Add": "op.add",
    "Sub": "op.sub",
    "AddWrap": "op.add_wrap",
    "SubWrap": "op.sub_wrap",
    "AddSat": "op.add_sat",
    "SubSat": "op.sub_sat",
    "AddChk": "op.add_chk",
    "SubChk": "op.sub_chk",
    "Mul": "op.mul",
    "Div": "op.div",
    "Rem": "op.rem",
    "MulWrap": "op.mul_wrap",
    "MulSat": "op.mul_sat",
    "MulChk": "op.mul_chk",
    "Shl": "op.shl",
    "Shr": "op.shr",
}

PRIVATE_SYMBOL_PREFIXES = (
    "trout_rt_",
    "__trout_",
    "core::fs_",
    "core::net_",
    "core::io_",
    "core::env_",
    "core::clock_",
    "core::rand_",
    "core::process_",
    "core::thread_",
    "core::channel_",
    "core::signal_",
    "core::hmac_",
    "core::hkdf_",
    "core::aes256_",
    "core::chacha20_",
    "core::ed25519_",
    "core::ecdsa_",
    "core::x25519_",
    "core::ml_dsa",
    "core::argon2id_",
    "core::secret_",
)

# Multi-variant / conditional diagnostics that must retain distinct variant coverage.
REQUIRED_DIAGNOSTIC_VARIANTS: dict[str, set[str]] = {
    "V0101": {"proven", "refuted"},
    "V0104": {"proven", "refuted"},
    "V0108": {"proven", "refuted"},
}
REQUIRED_MULTI_VARIANT_MIN: dict[str, int] = {
    "E0316": 2,
}


# ---------------------------------------------------------------------------
# Independent Compiler-Fact Extraction (never reads describe_*.rs)
# ---------------------------------------------------------------------------

def _strip_cfg_test(src: str) -> str:
    idx = src.find("#[cfg(test)]")
    return src if idx == -1 else src[:idx]


def extract_keywords(repo_root: Path) -> list[str]:
    text = (repo_root / "crates/trout-syntax/src/lexer.rs").read_text(encoding="utf-8")
    m = re.search(r"pub const ALL_KEYWORDS:\s*\[&str;\s*\d+\]\s*=\s*\[(.*?)\];", text, re.S)
    if not m:
        raise RuntimeError("failed to extract ALL_KEYWORDS from lexer.rs")
    return re.findall(r'"([^"]+)"', m.group(1))


def extract_operator_precedence(repo_root: Path) -> dict[str, tuple[int, int]]:
    text = (repo_root / "crates/trout-syntax/src/parser.rs").read_text(encoding="utf-8")
    cast_m = re.search(r"pub const CAST_LEFT_BP:\s*u8\s*=\s*(\d+);", text)
    pref_m = re.search(r"pub const PREFIX_RIGHT_BP:\s*u8\s*=\s*(\d+);", text)
    fn_m = re.search(
        r"pub const fn bin_op_binding_power\(op:\s*BinOp\)\s*->\s*\(u8,\s*u8\)\s*\{\s*match op \{(.*?)\}\s*\}",
        text,
        re.S,
    )
    if not (cast_m and pref_m and fn_m):
        raise RuntimeError("failed to extract binding powers from parser.rs")

    out: dict[str, tuple[int, int]] = {
        "op.cast": (int(cast_m.group(1)), int(cast_m.group(1))),
        "op.neg": (0, int(pref_m.group(1))),
        "op.not": (0, int(pref_m.group(1))),
        "op.bit_not": (0, int(pref_m.group(1))),
    }
    body = fn_m.group(1)
    for arm in re.finditer(r"(BinOp::[A-Za-z0-9_:\s|]+?)=>\s*\((\d+),\s*(\d+)\)", body):
        lhs, l_bp, r_bp = arm.group(1), int(arm.group(2)), int(arm.group(3))
        for variant in re.findall(r"BinOp::([A-Za-z0-9_]+)", lhs):
            op_id = BINOP_VARIANT_TO_OP_ID.get(variant)
            if not op_id:
                raise RuntimeError(f"unmapped BinOp variant in parser.rs: {variant}")
            out[op_id] = (l_bp, r_bp)
    return out


def extract_target_profiles(repo_root: Path) -> dict[str, dict[str, Any]]:
    text = (repo_root / "crates/trout-check/src/target.rs").read_text(encoding="utf-8")
    triples = re.findall(r'triple:\s*"([^"]+)"', text)
    profiles: dict[str, dict[str, Any]] = {}
    for triple in triples:
        c_long = 4 if ("windows" in triple or "wasm32" in triple) else 8
        ptr = 4 if "wasm32" in triple else 8
        profiles[triple] = {
            "triple": triple,
            "pointer_bytes": ptr,
            "c_long_bytes": c_long,
            "sim_test": "unsupported" if triple == "wasm32-unknown-unknown" else "supported",
        }
    return profiles


def extract_primitive_layouts(repo_root: Path) -> tuple[int, dict[str, tuple[int, int]]]:
    text = (repo_root / "crates/trout-check/src/layout.rs").read_text(encoding="utf-8")
    ov_m = re.search(r"pub const POOL_SLICE_OVERHEAD:\s*u64\s*=\s*(\d+);", text)
    fn_m = re.search(
        r"pub fn primitive_layout\(name:\s*&str\)\s*->\s*Option<TypeLayout>\s*\{\s*Some\(match name \{(.*?)\}\)\s*\}",
        text,
        re.S,
    )
    if not (ov_m and fn_m):
        raise RuntimeError("failed to extract primitive_layout from layout.rs")
    layouts: dict[str, tuple[int, int]] = {}
    for arm in re.finditer(
        r'((?:"[^"]+"\s*\|\s*)*"[^"]+")\s*=>\s*TypeLayout\s*\{\s*size:\s*(\d+),\s*align:\s*(\d+)\s*\}',
        fn_m.group(1),
    ):
        names = re.findall(r'"([^"]+)"', arm.group(1))
        sz, al = int(arm.group(2)), int(arm.group(3))
        for name in names:
            layouts[name] = (sz, al)
    return int(ov_m.group(1)), layouts


def extract_registry_error_codes(repo_root: Path) -> dict[str, str]:
    text = (repo_root / "crates/trout-registry/src/error.rs").read_text(encoding="utf-8")
    fn_m = re.search(
        r"pub fn code\(self\)\s*->\s*&'static str\s*\{\s*match self \{(.*?)\}\s*\}",
        text,
        re.S,
    )
    if not fn_m:
        raise RuntimeError("failed to extract ErrorKind::code from trout-registry/src/error.rs")
    return {m.group(1): m.group(2) for m in re.finditer(r'Self::([A-Za-z0-9_]+)\s*=>\s*"(E\d{4})"', fn_m.group(1))}


def extract_active_diagnostic_codes(repo_root: Path) -> dict[str, list[str]]:
    pat = re.compile(r'"([EVLQ]\d{4})(?:"|:\s)')
    found: dict[str, set[str]] = {}
    crates_dir = repo_root / "crates"
    for p in sorted(crates_dir.rglob("*.rs")):
        rel = str(p.relative_to(repo_root)).replace("\\", "/")
        if "/tests/" in rel or rel.endswith("_tests.rs") or "describe_" in rel:
            continue
        text = _strip_cfg_test(p.read_text(encoding="utf-8"))
        for m in pat.finditer(text):
            found.setdefault(m.group(1), set()).add(rel)
    return {k: sorted(v) for k, v in sorted(found.items())}


def extract_public_intrinsics_and_builtins(repo_root: Path) -> dict[str, Any]:
    checker_src = _strip_cfg_test((repo_root / "crates/trout-check/src/checker.rs").read_text(encoding="utf-8"))
    fn_m = re.search(r"fn check_bit_intrinsic_call\(.*?\n\}", checker_src, re.S)
    if not fn_m:
        raise RuntimeError("failed to locate check_bit_intrinsic_call in checker.rs")
    bit_intrinsics = sorted(
        set(
            re.findall(
                r'"(leading_zeros|trailing_zeros|count_ones|swap_bytes|rotate_left|rotate_right|[a-z0-9_]+)"',
                fn_m.group(0).split("if !is_unary_count")[0],
            )
        )
    )

    lower_src = _strip_cfg_test((repo_root / "crates/trout-mir/src/lower.rs").read_text(encoding="utf-8"))
    required_public = set(bit_intrinsics)
    for token in (
        "assert",
        "assert_eq",
        "println",
        "layout_of",
        "Bytes::try_alloc",
        "Bytes::from_str",
        "Bytes::into_str",
        "Bytes::into_str_prefix",
        "Str::from_lit",
        "Str::from_bytes",
        "Box::try_new_in",
    ):
        if f'"{token}"' in lower_src:
            required_public.add(token)

    return {
        "bit_intrinsics": bit_intrinsics,
        "required_public_builtins": sorted(required_public),
    }


def extract_compiler_facts(repo_root: Path = ROOT) -> dict[str, Any]:
    pool_overhead, layouts = extract_primitive_layouts(repo_root)
    return {
        "keywords": extract_keywords(repo_root),
        "operator_precedence": extract_operator_precedence(repo_root),
        "targets": extract_target_profiles(repo_root),
        "pool_slice_overhead_bytes": pool_overhead,
        "primitive_layouts": layouts,
        "registry_error_codes": extract_registry_error_codes(repo_root),
        "active_diagnostics": extract_active_diagnostic_codes(repo_root),
        "retired_allowlist": dict(RETIRED_DIAGNOSTIC_ALLOWLIST),
        "builtins": extract_public_intrinsics_and_builtins(repo_root),
    }


# ---------------------------------------------------------------------------
# Live CLI Collection & Example Execution
# ---------------------------------------------------------------------------

def _run_describe_json(trout_bin: Path, args: list[str]) -> dict[str, Any]:
    proc = subprocess.run(
        [str(trout_bin), "describe", *args, "--json"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if proc.returncode != 0 or proc.stderr != "":
        raise RuntimeError(
            f"trout describe {' '.join(args)} --json failed (rc={proc.returncode}): {proc.stderr}\n{proc.stdout}"
        )
    return json.loads(proc.stdout)


def collect_cli_catalogs(trout_bin: Path) -> dict[str, Any]:
    index = _run_describe_json(trout_bin, [])
    topics: dict[str, Any] = {}
    items: dict[tuple[str, str], Any] = {}
    for t in index["results"]["topics"]:
        tid = t["id"]
        topics[tid] = _run_describe_json(trout_bin, [tid])

    # Representative item lookups to verify item/list parity across all 5 topics.
    for topic, sel in [
        ("features", "contracts"),
        ("syntax", "match"),
        ("syntax", "while"),
        ("syntax", "+%"),
        ("types", "i64"),
        ("diagnostics", "V0104"),
        ("diagnostics", "E0316"),
        ("builtins", "rotate_left"),
        ("builtins", "core::rotate_left"),
        ("builtins", "old"),
    ]:
        if topic in topics:
            items[(topic, sel)] = _run_describe_json(trout_bin, [topic, sel])

    return {"index": index, "topics": topics, "items": items}


def run_example_via_cli(
    trout_bin: Path,
    *,
    kind: str,
    code: str,
    expected: str = "",
    wrapper: str | None = None,
) -> tuple[bool, list[str], str]:
    """Compile/check/verify/run one catalog example via `trout` CLI.

    Returns (ok, observed_codes, summary_detail).
    """
    src = wrapper.replace("{code}", code) if (wrapper and "{code}" in wrapper) else code
    mode = expected if kind in ("standalone", "fragment") else kind

    with tempfile.TemporaryDirectory() as td:
        f = Path(td) / "example.tr"
        f.write_text(src, encoding="utf-8")

        if mode in ("parse_ok", "parse_fail"):
            # `trout fmt --check` / `trout check --json` parses; check emits E00*/E01* on parse failures.
            if mode == "parse_ok":
                proc = subprocess.run(
                    [str(trout_bin), "fmt", "--check", str(f)],
                    cwd=td,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    check=False,
                )
                # `fmt --check` returns 1 for formatting differences even if parse succeeded; check parse via stderr.
                parsed_ok = "parse error" not in proc.stderr.lower() and "E01" not in proc.stderr and "E00" not in proc.stderr
                return parsed_ok, [], (proc.stderr or proc.stdout).strip()[:200]
            proc = subprocess.run(
                [str(trout_bin), "check", "--json", str(f)],
                cwd=td,
                capture_output=True,
                text=True,
                encoding="utf-8",
                check=False,
            )
            codes: list[str] = []
            try:
                doc = json.loads(proc.stdout)
                if isinstance(doc, list):
                    codes = [d["code"] for d in doc if isinstance(d, dict) and isinstance(d.get("code"), str)]
            except json.JSONDecodeError:
                pass
            if proc.returncode != 0 and not codes:
                codes = re.findall(r"\b[EVLQ]\d{4}\b", proc.stderr)
                if not codes and "error:" in proc.stderr:
                    codes = ["PARSE_ERROR"]
            return proc.returncode == 0, codes, (proc.stderr or proc.stdout).strip()[:200]

        if mode in ("check", "check_ok", "check_fail", "standalone_check", "standalone_check_fail"):
            proc = subprocess.run(
                [str(trout_bin), "check", "--json", str(f)],
                cwd=td,
                capture_output=True,
                text=True,
                encoding="utf-8",
                check=False,
            )
            codes = []
            try:
                doc = json.loads(proc.stdout)
                if isinstance(doc, list):
                    codes = [d["code"] for d in doc if isinstance(d, dict) and isinstance(d.get("code"), str)]
            except json.JSONDecodeError:
                pass
            return proc.returncode == 0, codes, (proc.stderr or proc.stdout).strip()[:200]

        if mode in ("verify", "verify_ok", "verify_fail", "standalone_verify"):
            proc = subprocess.run(
                [str(trout_bin), "verify", "--json", str(f)],
                cwd=td,
                capture_output=True,
                text=True,
                encoding="utf-8",
                check=False,
            )
            codes = []
            verified = False
            try:
                doc = json.loads(proc.stdout)
                verified = bool(doc.get("verified"))
                for d in doc.get("check_diagnostics", []):
                    if isinstance(d, dict) and isinstance(d.get("code"), str):
                        codes.append(d["code"])
                for r in doc.get("reports", []):
                    for ob in r.get("obligations", []):
                        if isinstance(ob, dict) and ob.get("status") in ("refuted", "unknown") and ob.get("code"):
                            codes.append(ob["code"])
            except json.JSONDecodeError:
                pass
            return proc.returncode == 0 and verified, codes, (proc.stderr or proc.stdout).strip()[:200]

        if mode in ("standalone_run", "run"):
            proc = subprocess.run(
                [str(trout_bin), "run", "--backend", "cranelift", str(f)],
                cwd=td,
                capture_output=True,
                text=True,
                encoding="utf-8",
                check=False,
            )
            return proc.returncode == 0, [], (proc.stderr or proc.stdout).strip()[:200]

    return False, [], f"unknown example mode `{mode}` (kind={kind!r}, expected={expected!r})"


# ---------------------------------------------------------------------------
# Pure Catalog Validator (used by CI & synthetic drift mutation tests)
# ---------------------------------------------------------------------------

def _check_v1_envelope(name: str, doc: Any, expected_kind: str, errors: list[str]) -> bool:
    if not isinstance(doc, dict):
        errors.append(f"{name}: expected JSON object, got {type(doc).__name__}")
        return False
    if doc.get("schema_version") != 1:
        errors.append(f"{name}: incompatible schema_version={doc.get('schema_version')!r} (expected 1)")
    if not isinstance(doc.get("toolchain"), str) or not doc["toolchain"].startswith("trout "):
        errors.append(f"{name}: invalid toolchain field {doc.get('toolchain')!r}")
    if doc.get("kind") != expected_kind:
        errors.append(f"{name}: expected kind={expected_kind!r}, got {doc.get('kind')!r}")
    if not isinstance(doc.get("results"), dict):
        errors.append(f"{name}: results must be a JSON object")
        return False
    return True


def _check_sorted_unique(scope: str, ids: list[str], errors: list[str]) -> None:
    seen: set[str] = set()
    for x in ids:
        if x in seen:
            errors.append(f"{scope}: duplicate id `{x}`")
        seen.add(x)
    if ids != sorted(ids):
        errors.append(f"{scope}: entries are not in canonical sorted order")


def validate_catalogs(
    catalogs: dict[str, Any],
    facts: dict[str, Any],
    run_example_fn: Callable[..., tuple[bool, list[str], str]] | None = None,
) -> list[str]:
    """Validate all 5 describe catalogs against independent compiler facts.

    Returns a list of human-readable drift messages naming every affected record.
    """
    errors: list[str] = []

    index_doc = catalogs.get("index")
    topics_map = catalogs.get("topics", {})
    items_map = catalogs.get("items", {})

    if not _check_v1_envelope("index", index_doc, "index", errors):
        return errors

    index_topics = [t["id"] for t in index_doc["results"].get("topics", []) if isinstance(t, dict) and "id" in t]
    _check_sorted_unique("index.topics", index_topics, errors)
    for req_topic in ("builtins", "diagnostics", "features", "syntax", "types"):
        if req_topic not in index_topics:
            errors.append(f"index.topics: missing registered topic `{req_topic}`")

    # 1. Features & Targets
    feat_doc = topics_map.get("features")
    if _check_v1_envelope("features", feat_doc, "topic", errors):
        fres = feat_doc["results"]
        if fres.get("advertised_topics") != index_topics:
            errors.append(
                f"features.advertised_topics: {fres.get('advertised_topics')!r} != index {index_topics!r}"
            )
        feats = fres.get("features", [])
        if not isinstance(feats, list):
            errors.append("features.features: must be a list")
        else:
            _check_sorted_unique("features.features", [f.get("id", "") for f in feats], errors)
            for f in feats:
                fid = f.get("id", "<missing>")
                if f.get("status") not in ("supported", "restricted", "unsupported"):
                    errors.append(f"features.{fid}: invalid status {f.get('status')!r}")
                if not isinstance(f.get("evidence"), str) or not f["evidence"]:
                    errors.append(f"features.{fid}: missing evidence")
                for rel in f.get("related_topics", []):
                    if rel not in index_topics:
                        errors.append(f"features.{fid}: broken related_topics link `{rel}`")

        targets = fres.get("targets", [])
        if not isinstance(targets, list):
            errors.append("features.targets: must be a list")
        else:
            by_triple = {t.get("triple"): t for t in targets if isinstance(t, dict)}
            expected_targets = facts["targets"]
            for triple, tfact in expected_targets.items():
                if triple not in by_triple:
                    errors.append(f"features.targets: missing target `{triple}`")
                    continue
                trec = by_triple[triple]
                if trec.get("pointer_bytes") != tfact["pointer_bytes"]:
                    errors.append(
                        f"features.targets.{triple}: pointer_bytes={trec.get('pointer_bytes')!r} != {tfact['pointer_bytes']}"
                    )
                if trec.get("c_long_bytes") != tfact["c_long_bytes"]:
                    errors.append(
                        f"features.targets.{triple}: c_long_bytes={trec.get('c_long_bytes')!r} != {tfact['c_long_bytes']}"
                    )
                if trec.get("sim_test") != tfact["sim_test"]:
                    errors.append(
                        f"features.targets.{triple}: stale restriction sim_test={trec.get('sim_test')!r} != {tfact['sim_test']}"
                    )
            for extra_t in sorted(set(by_triple) - set(expected_targets)):
                errors.append(f"features.targets: unknown extra target `{extra_t}`")

    # 2. Syntax (keywords, operator precedence, cross-links, examples)
    syn_doc = topics_map.get("syntax")
    if _check_v1_envelope("syntax", syn_doc, "topic", errors):
        sres = syn_doc["results"]
        kw_list = sres.get("keywords", [])
        cat_kws = [k.get("word") for k in kw_list if isinstance(k, dict)]
        expected_kws = facts["keywords"]
        for kw in expected_kws:
            if kw not in cat_kws:
                errors.append(f"syntax.keywords: missing reserved keyword `{kw}`")
        for kw in cat_kws:
            if kw not in expected_kws:
                errors.append(f"syntax.keywords: extra keyword `{kw}` not in ALL_KEYWORDS")

        ops = sres.get("operators", [])
        ops_by_id = {o.get("id"): o for o in ops if isinstance(o, dict)}
        expected_ops = facts["operator_precedence"]
        for op_id, (exp_l, exp_r) in sorted(expected_ops.items()):
            if op_id not in ops_by_id:
                errors.append(f"syntax.operators: missing operator `{op_id}`")
                continue
            orec = ops_by_id[op_id]
            if not isinstance(orec.get("left_bp"), int) or not isinstance(orec.get("right_bp"), int):
                errors.append(
                    f"syntax.operators.{op_id}: non-integer binding power ({orec.get('left_bp')!r}, {orec.get('right_bp')!r})"
                )
            elif (orec["left_bp"], orec["right_bp"]) != (exp_l, exp_r):
                errors.append(
                    f"syntax.operators.{op_id}: precedence ({orec['left_bp']}, {orec['right_bp']}) != parser ({exp_l}, {exp_r})"
                )

        constructs = sres.get("constructs", [])
        construct_ids = {c.get("id") for c in constructs if isinstance(c, dict)}
        valid_syntax_ids = construct_ids | set(cat_kws) | set(ops_by_id) | {
            cf.get("id") for cf in sres.get("contextual_forms", []) if isinstance(cf, dict)
        }
        for c in constructs:
            cid = c.get("id", "<missing>")
            for rel in c.get("related_ids", []):
                if rel not in valid_syntax_ids:
                    errors.append(f"syntax.constructs.{cid}: broken related_ids link `{rel}`")
            if run_example_fn is not None:
                for ex in c.get("examples", []):
                    _validate_example(f"syntax.{cid}", ex, run_example_fn, errors)

    # 3. Types & Layouts
    types_doc = topics_map.get("types")
    known_type_ids: set[str] = set()
    if _check_v1_envelope("types", types_doc, "topic", errors):
        tres = types_doc["results"]
        if tres.get("pool_slice_overhead_bytes") != facts["pool_slice_overhead_bytes"]:
            errors.append(
                f"types.pool_slice_overhead_bytes: {tres.get('pool_slice_overhead_bytes')!r} != {facts['pool_slice_overhead_bytes']}"
            )
        tlist = tres.get("types", [])
        _check_sorted_unique("types.types", [t.get("id", "") for t in tlist if isinstance(t, dict)], errors)
        by_type_id = {t.get("id"): t for t in tlist if isinstance(t, dict)}
        known_type_ids = set(by_type_id)
        for tname, (exp_sz, exp_al) in sorted(facts["primitive_layouts"].items()):
            if tname not in by_type_id:
                errors.append(f"types.types: missing compiler layout type `{tname}`")
                continue
            lay = by_type_id[tname].get("layout")
            if not isinstance(lay, dict):
                errors.append(f"types.{tname}: missing layout object")
                continue
            sz, al = lay.get("size_bytes"), lay.get("align_bytes")
            if not isinstance(sz, int) or isinstance(sz, bool) or not isinstance(al, int) or isinstance(al, bool):
                errors.append(f"types.{tname}: incompatible layout field types size_bytes={sz!r}, align_bytes={al!r}")
            elif (sz, al) != (exp_sz, exp_al):
                errors.append(f"types.{tname}: wrong layout ({sz}B, align {al}B) != compiler ({exp_sz}B, align {exp_al}B)")

    # 4. Diagnostics (source scan, ErrorKind mapping, variants, allowlist, cross-links, examples)
    diag_doc = topics_map.get("diagnostics")
    if _check_v1_envelope("diagnostics", diag_doc, "topic", errors):
        dres = diag_doc["results"]
        dlist = dres.get("diagnostics", [])
        _check_sorted_unique("diagnostics.diagnostics", [d.get("code", "") for d in dlist if isinstance(d, dict)], errors)
        by_code = {d.get("code"): d for d in dlist if isinstance(d, dict)}

        # Registry ErrorKind enum mapping check.
        for variant, code in sorted(facts["registry_error_codes"].items()):
            if code not in by_code:
                errors.append(f"diagnostics.{code}: missing registry ErrorKind::{variant} code")

        # Full non-test active diagnostic code scan.
        active_scanned = set(facts["active_diagnostics"].keys())
        retired = {r.get("code") for r in dres.get("retired_exclusions", []) if isinstance(r, dict)}
        for code in sorted(active_scanned - set(by_code)):
            errors.append(f"diagnostics.{code}: active compiler diagnostic missing from catalog")
        for code in sorted(set(by_code) - active_scanned):
            errors.append(f"diagnostics.{code}: stale diagnostic in catalog not emitted in compiler sources")
        for code in sorted(retired & set(by_code)):
            errors.append(f"diagnostics.{code}: retired code must not appear in active diagnostics")
        for code in sorted(set(facts["retired_allowlist"]) - retired):
            errors.append(f"diagnostics.{code}: missing retired exclusion record")

        # Variant coverage & cross-links & examples.
        for code, req_statuses in sorted(REQUIRED_DIAGNOSTIC_VARIANTS.items()):
            if code in by_code:
                got_statuses = {v.get("status") for v in by_code[code].get("variants", []) if isinstance(v, dict)}
                missing = sorted(req_statuses - got_statuses)
                if missing:
                    errors.append(f"diagnostics.{code}: missing documented variant status(es) {missing}")
        for code, min_n in sorted(REQUIRED_MULTI_VARIANT_MIN.items()):
            if code in by_code:
                got_n = len(by_code[code].get("variants", []))
                if got_n < min_n:
                    errors.append(f"diagnostics.{code}: expected >= {min_n} variants, got {got_n}")
        for code, rec in sorted(by_code.items()):
            for rel in rec.get("related_codes", []):
                if rel not in by_code:
                    errors.append(f"diagnostics.{code}: broken related_codes link `{rel}`")
            ex = rec.get("example")
            if run_example_fn is not None and isinstance(ex, dict):
                ok_fail, obs_codes, detail = run_example_fn(kind="check_fail", code=ex.get("failing", ""))
                if ok_fail or code not in obs_codes:
                    # Try verify_fail for V* codes.
                    ok_v, obs_v, detail_v = run_example_fn(kind="verify_fail", code=ex.get("failing", ""))
                    if ok_v or code not in obs_v:
                        errors.append(
                            f"diagnostics.{code}: failing example `{ex.get('title')}` did not emit {code} (check={obs_codes}, verify={obs_v}, detail={detail_v or detail})"
                        )
                ok_fix, _, detail_fix = run_example_fn(
                    kind="verify" if code.startswith("V") else "check",
                    code=ex.get("corrected", ""),
                )
                if not ok_fix:
                    errors.append(
                        f"diagnostics.{code}: corrected example `{ex.get('title')}` failed ({detail_fix})"
                    )

    # 5. Builtins (intrinsics, private symbol guard, D04 type links, restrictions, examples)
    b_doc = topics_map.get("builtins")
    if _check_v1_envelope("builtins", b_doc, "topic", errors):
        bres = b_doc["results"]
        blist = bres.get("builtins", [])
        _check_sorted_unique("builtins.builtins", [b.get("id", "") for b in blist if isinstance(b, dict)], errors)
        by_bid = {b.get("id"): b for b in blist if isinstance(b, dict)}

        for req_b in facts["builtins"]["required_public_builtins"]:
            if req_b not in by_bid:
                errors.append(f"builtins.{req_b}: unclassified public builtin/intrinsic missing from catalog")

        for bit_id in facts["builtins"]["bit_intrinsics"]:
            if bit_id in by_bid:
                rec = by_bid[bit_id]
                forms = {cf.get("form") for cf in rec.get("call_forms", []) if isinstance(cf, dict)}
                if "method" not in forms or "qualified" not in forms:
                    errors.append(f"builtins.{bit_id}: must document both method and qualified call_forms")
                if f"core::{bit_id}" not in rec.get("aliases", []):
                    errors.append(f"builtins.{bit_id}: missing alias `core::{bit_id}`")

        # StackPool::virtual must retain freestanding wasm restriction & Mem effect.
        spv = by_bid.get("StackPool::virtual")
        if spv is not None:
            if not any("wasm32-unknown-unknown" in r for r in spv.get("target_restrictions", [])):
                errors.append("builtins.StackPool::virtual: stale restriction missing wasm32-unknown-unknown note")
            if "Mem" not in spv.get("effects", []):
                errors.append("builtins.StackPool::virtual: missing required `Mem` effect")

        for bid, rec in sorted(by_bid.items()):
            # Private ABI / internal host op exposure check.
            for sym in [bid, *rec.get("aliases", [])]:
                if any(sym.startswith(pref) for pref in PRIVATE_SYMBOL_PREFIXES):
                    errors.append(f"builtins.{bid}: exposed private/internal symbol `{sym}`")
            # Cross-link to D04 types.
            for tid in rec.get("referenced_type_ids", []):
                if tid not in known_type_ids:
                    errors.append(f"builtins.{bid}: broken referenced_type_ids link `{tid}`")
            if run_example_fn is not None:
                for ex in rec.get("examples", []):
                    _validate_example(f"builtins.{bid}", ex, run_example_fn, errors)

    # 6. Item/List Parity
    for (topic, sel), item_doc in sorted(items_map.items()):
        if not _check_v1_envelope(f"item.{topic}.{sel}", item_doc, "item", errors):
            continue
        topic_doc = topics_map.get(topic)
        if not isinstance(topic_doc, dict):
            continue
        ires = item_doc["results"]
        ek = ires.get("entry_kind")
        tres = topic_doc["results"]
        canonical = item_doc.get("selector")
        if ek == "feature":
            match = [x for x in tres.get("features", []) if x.get("id") == canonical]
            if match != [ires.get("feature")]:
                errors.append(f"parity.features.{canonical}: item payload disagrees with topic list")
        elif ek == "type":
            match = [x for x in tres.get("types", []) if x.get("id") == canonical]
            if match != [ires.get("type")]:
                errors.append(f"parity.types.{canonical}: item payload disagrees with topic list")
        elif ek == "diagnostic":
            match = [x for x in tres.get("diagnostics", []) if x.get("code") == canonical]
            if match != [ires.get("diagnostic")]:
                errors.append(f"parity.diagnostics.{canonical}: item payload disagrees with topic list")
        elif ek == "builtin":
            match = [x for x in tres.get("builtins", []) if x.get("id") == canonical]
            if match != [ires.get("builtin")]:
                errors.append(f"parity.builtins.{canonical}: item payload disagrees with topic list")

    return errors


def _validate_example(
    owner: str,
    ex: dict[str, Any],
    run_example_fn: Callable[..., tuple[bool, list[str], str]],
    errors: list[str],
) -> None:
    title = ex.get("title", "<untitled>")
    kind = ex.get("kind", "")
    expected = ex.get("expected", "")
    code = ex.get("code", "")
    wrapper = ex.get("wrapper")
    expected_code = ex.get("expected_code")

    ok, codes, detail = run_example_fn(kind=kind, code=code, expected=expected, wrapper=wrapper)
    is_fail = kind in ("check_fail", "standalone_check_fail", "parse_fail", "verify_fail") or expected in (
        "parse_fail",
        "check_fail",
        "verify_fail",
        "error",
    )
    if is_fail:
        if ok:
            errors.append(f"{owner} example `{title}`: expected failure ({expected_code}), but succeeded")
        elif expected_code and expected_code not in codes:
            if not (expected == "parse_fail" and "PARSE_ERROR" in codes):
                errors.append(
                    f"{owner} example `{title}`: expected code `{expected_code}`, got {codes!r} ({detail})"
                )
    else:
        if not ok:
            errors.append(f"{owner} example `{title}`: expected success ({kind}/{expected}), but failed ({detail})")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trout-bin", type=Path, default=DEFAULT_TROUT)
    parser.add_argument("--skip-examples", action="store_true")
    args = parser.parse_args(argv)

    facts = extract_compiler_facts(ROOT)
    catalogs = collect_cli_catalogs(args.trout_bin)
    runner = None if args.skip_examples else (lambda **kw: run_example_via_cli(args.trout_bin, **kw))
    errors = validate_catalogs(catalogs, facts, run_example_fn=runner)
    if errors:
        print(f"DESCRIBE CATALOG DRIFT DETECTED ({len(errors)} issue(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        f"describe catalog drift check passed: "
        f"{len(facts['keywords'])} keywords, "
        f"{len(facts['operator_precedence'])} operators, "
        f"{len(facts['targets'])} targets, "
        f"{len(facts['primitive_layouts'])} layouts, "
        f"{len(facts['active_diagnostics'])} diagnostics, "
        f"{len(facts['builtins']['required_public_builtins'])} required builtins"
        + (" (examples skipped)" if args.skip_examples else " (examples executed)")
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
