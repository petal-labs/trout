#!/usr/bin/env python3
"""Reproducible benchmark and regression driver for `trout describe` (Epic #269).

Measures:
  1. New `trout describe` commands (fresh processes after warm-up, separate first-run
     observation, launch-to-exit wall time including stdout/stderr drain, peak RSS,
     output bytes, and absolute p95 acceptance targets: <10 ms for features/lookups,
     <25 ms for index and remaining full topics).
  2. Protected existing controls (`--version` launch floor, `guide --json`, `check` and
     `verify` on `examples/prefix_sums` and a failing mutant, cold/warm builds of
     `examples/project_demo` across Cranelift/LLVM/ThinLTO, deterministic `sieve`
     executable control with separate compiler vs generated-program measurements, and
     identically stripped CLI binary size).
  3. Paired alternating AB/BA comparisons with provenance validation, correctness parity,
     95% bootstrap confidence intervals, and strict regression / precision / size gates.

Examples:
  # Fast smoke check on a single binary
  python3 benchmarks/describe_bench.py capture --suite smoke --out benchmarks/out/describe-smoke.json

  # Same-binary noise measurement
  python3 benchmarks/describe_bench.py ab --base-trout target/release/trout --cand-trout target/release/trout \\
      --suite controlled --out-dir benchmarks/out/describe-noise

  # Paired comparison against a pre-D01 baseline binary
  python3 benchmarks/describe_bench.py ab --base-trout /path/to/pre-d01/trout --base-rt /path/to/pre-d01/libtrout_rt.a \\
      --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a \\
      --base-is-pre-d01 --suite controlled --out-dir benchmarks/out/describe-d01-ab

  # Compare two saved reports
  python3 benchmarks/describe_bench.py compare base.json cand.json --strict-gate
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

import concurrency as conc  # noqa: E402
import run as bench_run  # noqa: E402

SCHEMA_VERSION = 1

PREFIX_SPEC = REPO / "examples/prefix_sums/prefix.spec.tr"
PREFIX_IMPL = REPO / "examples/prefix_sums/prefix.tr"
PREFIX_MUTANT = REPO / "examples/mutants/prefix_sums_wrong_len.tr"
PROJECT_DEMO = REPO / "examples/project_demo/trout.toml"
SIEVE_SRC = REPO / "benchmarks/trout/sieve.tr"

SUITE_PRESETS: dict[str, dict[str, int]] = {
    "smoke": {"describe_runs": 5, "control_runs": 3, "warmup": 1},
    "controlled": {"describe_runs": 100, "control_runs": 30, "warmup": 2},
}


# ---------------------------------------------------------------------------
# Subprocess Timing (reusing measure_rss / measure_windows launcher)
# ---------------------------------------------------------------------------

def measure_command(
    cmd: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout_s: float = 300.0,
) -> dict[str, Any]:
    """Run one fresh process and measure monotonic launch-to-exit wall time + peak RSS.

    Unlike `bench_run.run_timed_child_rusage`, this accepts non-zero exit codes so callers
    can time expected-failure commands (such as refuted verification or unknown lookups)
    and validate exit code + output strictly outside the timing window.
    """
    launcher = bench_run.ensure_launcher()
    if launcher is not None:
        with tempfile.TemporaryDirectory() as tmp:
            stats_path = Path(tmp) / "stats"
            t0 = time.perf_counter()
            proc = subprocess.run(
                bench_run.launcher_command(launcher, stats_path, cmd, timeout_s),
                cwd=str(cwd) if cwd else None,
                env=env,
                capture_output=True,
                text=True,
                check=False,
                timeout=timeout_s + 10.0,
            )
            harness_wall_ms = (time.perf_counter() - t0) * 1000.0
            rc, child_wall_s, maxrss_kib, user_ms, sys_ms = bench_run.read_usage(stats_path)
            if rc != proc.returncode:
                raise RuntimeError(f"inconsistent child exit status: {rc} != {proc.returncode}")
            # Include stdout/stderr drain if slightly larger than launcher wait4 window.
            wall_ms = max(child_wall_s * 1000.0, 0.0)
            stdout = proc.stdout
            stderr = proc.stderr
    else:
        t0 = time.perf_counter()
        if sys.platform != "win32":
            with tempfile.TemporaryFile(mode="w+") as out, tempfile.TemporaryFile(mode="w+") as err:
                proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=out, stderr=err)
                _, status, rusage = os.wait4(proc.pid, 0)
                rc = os.waitstatus_to_exitcode(status)
                out.seek(0)
                err.seek(0)
                stdout = out.read()
                stderr = err.read()
            wall_ms = (time.perf_counter() - t0) * 1000.0
            harness_wall_ms = wall_ms
            maxrss_kib = int(rusage.ru_maxrss // 1024) if sys.platform == "darwin" else int(rusage.ru_maxrss)
            user_ms = rusage.ru_utime * 1000.0
            sys_ms = rusage.ru_stime * 1000.0
        else:
            proc = subprocess.run(
                cmd,
                cwd=str(cwd) if cwd else None,
                env=env,
                capture_output=True,
                text=True,
                check=False,
                timeout=timeout_s,
            )
            wall_ms = (time.perf_counter() - t0) * 1000.0
            harness_wall_ms = wall_ms
            rc = proc.returncode
            stdout = proc.stdout
            stderr = proc.stderr
            maxrss_kib = 0
            user_ms = 0.0
            sys_ms = 0.0

    output_bytes = len(stdout.encode("utf-8")) + len(stderr.encode("utf-8"))
    return {
        "returncode": rc,
        "stdout": stdout,
        "stderr": stderr,
        "wall_ms": wall_ms,
        "harness_wall_ms": harness_wall_ms,
        "maxrss_kib": maxrss_kib,
        "user_ms": user_ms,
        "sys_ms": sys_ms,
        "output_bytes": output_bytes,
    }


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


# ---------------------------------------------------------------------------
# Describe Command Cases (extensible as topics D02-D07 land)
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class DescribeCase:
    case_id: str
    args: tuple[str, ...]
    fmt: str  # "text" | "json"
    kind: str  # "list" | "lookup" | "help" | "error"
    expected_exit: int
    budget_p95_ms: float
    validator: Callable[[dict[str, Any]], tuple[bool, str, str]]


def _validate_describe_index_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "TOPICS:" in run_res["stdout"]
        and "trout describe" in run_res["stdout"]
    )
    detail = "ok" if ok else f"unexpected index text output (rc={run_res['returncode']})"
    return ok, sha256_text(run_res["stdout"]), detail


def _validate_describe_index_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and isinstance(doc.get("toolchain"), str)
        and doc.get("kind") == "index"
        and doc.get("topic") is None
        and doc.get("selector") is None
        and isinstance(doc.get("results"), dict)
        and isinstance(doc["results"].get("topics"), list)
    )
    # Normalize toolchain out of content digest so cross-commit A/B parity holds.
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    digest = sha256_text(json.dumps(norm, sort_keys=True))
    return ok, digest, "ok" if ok else "v1 index JSON envelope mismatch"


def _validate_describe_help_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "USAGE:" in run_res["stdout"]
        and "trout describe [topic [item]] [--json]" in run_res["stdout"]
    )
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else "help text mismatch"


def _validate_describe_unknown_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 1 or run_res["stderr"] != "":
        return False, "", f"expected rc=1 and empty stderr, got rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid error JSON: {exc}"
    err = doc.get("error") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and isinstance(err, dict)
        and err.get("code") == "unknown_topic"
        and err.get("topic") == "__nonexistent__"
    )
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    digest = sha256_text(json.dumps(norm, sort_keys=True))
    return ok, digest, "ok" if ok else "v1 error JSON envelope mismatch"


def _validate_describe_features_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "FEATURES:" in run_res["stdout"]
        and "TARGETS:" in run_res["stdout"]
    )
    # Normalize compiler toolchain commit out of digest.
    lines = [ln for ln in run_res["stdout"].splitlines() if not ln.startswith("Compiler:")]
    return ok, sha256_text("\n".join(lines)), "ok" if ok else "features text mismatch"


def _validate_describe_features_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    res = doc.get("results") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and doc.get("kind") == "topic"
        and doc.get("topic") == "features"
        and isinstance(res, dict)
        and isinstance(res.get("features"), list)
        and len(res["features"]) > 0
        and isinstance(res.get("targets"), list)
        and len(res["targets"]) == 6
    )
    norm = None
    if isinstance(doc, dict) and isinstance(res, dict):
        norm_res = dict(res)
        if isinstance(norm_res.get("compiler"), dict):
            norm_res["compiler"] = {k: v for k, v in norm_res["compiler"].items() if k != "toolchain"}
        norm = {**{k: v for k, v in doc.items() if k != "toolchain"}, "results": norm_res}
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "features JSON mismatch"


def _validate_describe_features_lookup_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "Feature: contracts" in run_res["stdout"]
        and "Status: supported" in run_res["stdout"]
    )
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else "features lookup text mismatch"


def _validate_describe_features_lookup_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    res = doc.get("results") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and doc.get("kind") == "item"
        and doc.get("topic") == "features"
        and doc.get("selector") == "wasm32-wasip1"
        and isinstance(res, dict)
        and res.get("entry_kind") == "target"
    )
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "features lookup JSON mismatch"


def _validate_describe_syntax_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "RESERVED KEYWORDS (40):" in run_res["stdout"]
        and "OPERATORS" in run_res["stdout"]
    )
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else "syntax text mismatch"


def _validate_describe_syntax_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    res = doc.get("results") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and doc.get("kind") == "topic"
        and doc.get("topic") == "syntax"
        and isinstance(res, dict)
        and isinstance(res.get("keywords"), list)
        and len(res["keywords"]) == 40
        and isinstance(res.get("operators"), list)
        and len(res["operators"]) >= 30
    )
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "syntax JSON mismatch"


def _validate_describe_syntax_item(expected_id: str, expected_kind: str) -> Callable[[dict[str, Any]], tuple[bool, str, str]]:
    def _val(run_res: dict[str, Any]) -> tuple[bool, str, str]:
        if run_res["returncode"] != 0 or run_res["stderr"] != "":
            return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
        try:
            doc = json.loads(run_res["stdout"])
        except json.JSONDecodeError as exc:
            return False, "", f"invalid JSON: {exc}"
        res = doc.get("results") if isinstance(doc, dict) else None
        ok = (
            isinstance(doc, dict)
            and doc.get("schema_version") == 1
            and doc.get("kind") == "item"
            and doc.get("topic") == "syntax"
            and doc.get("selector") == expected_id
            and isinstance(res, dict)
            and res.get("entry_kind") == expected_kind
        )
        norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
        return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else f"syntax item {expected_id} mismatch"

    return _val


def _validate_describe_types_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "TROUT TYPES" in run_res["stdout"]
        and "TROUT WORDS VS PLATFORM C ABI:" in run_res["stdout"]
    )
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else "types text mismatch"


def _validate_describe_types_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    res = doc.get("results") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and doc.get("kind") == "topic"
        and doc.get("topic") == "types"
        and isinstance(res, dict)
        and isinstance(res.get("types"), list)
        and len(res["types"]) >= 30
    )
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "types JSON mismatch"


def _validate_describe_type_item(expected_id: str) -> Callable[[dict[str, Any]], tuple[bool, str, str]]:
    def _val(run_res: dict[str, Any]) -> tuple[bool, str, str]:
        if run_res["returncode"] != 0 or run_res["stderr"] != "":
            return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
        try:
            doc = json.loads(run_res["stdout"])
        except json.JSONDecodeError as exc:
            return False, "", f"invalid JSON: {exc}"
        res = doc.get("results") if isinstance(doc, dict) else None
        ok = (
            isinstance(doc, dict)
            and doc.get("schema_version") == 1
            and doc.get("kind") == "item"
            and doc.get("topic") == "types"
            and doc.get("selector") == expected_id
            and isinstance(res, dict)
            and res.get("entry_kind") == "type"
        )
        norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
        return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else f"types item {expected_id} mismatch"

    return _val


def _validate_query_layout(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0:
        return False, "", f"rc={run_res['returncode']}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    ok = isinstance(doc, dict) and "structs" in doc
    return ok, sha256_text(json.dumps(doc, sort_keys=True)), "ok" if ok else "query layout mismatch"


def _validate_describe_diagnostics_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "ACTIVE DIAGNOSTIC CODES" in run_res["stdout"]
        and "V0104" in run_res["stdout"]
    )
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else "diagnostics text mismatch"


def _validate_describe_diagnostics_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    res = doc.get("results") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and doc.get("kind") == "topic"
        and doc.get("topic") == "diagnostics"
        and isinstance(res, dict)
        and isinstance(res.get("diagnostics"), list)
        and len(res["diagnostics"]) >= 88
    )
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "diagnostics JSON mismatch"


def _validate_describe_diag_item(expected_code: str) -> Callable[[dict[str, Any]], tuple[bool, str, str]]:
    def _val(run_res: dict[str, Any]) -> tuple[bool, str, str]:
        if run_res["returncode"] != 0 or run_res["stderr"] != "":
            return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
        try:
            doc = json.loads(run_res["stdout"])
        except json.JSONDecodeError as exc:
            return False, "", f"invalid JSON: {exc}"
        res = doc.get("results") if isinstance(doc, dict) else None
        ok = (
            isinstance(doc, dict)
            and doc.get("schema_version") == 1
            and doc.get("kind") == "item"
            and doc.get("topic") == "diagnostics"
            and doc.get("selector") == expected_code
            and isinstance(res, dict)
            and res.get("entry_kind") == "diagnostic"
        )
        norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
        return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else f"diag {expected_code} mismatch"

    return _val


def _validate_describe_diag_unknown(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 1 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    err = doc.get("error") if isinstance(doc, dict) else None
    ok = isinstance(err, dict) and err.get("code") == "unknown_item"
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "unknown diag JSON mismatch"


BIT_INTRINSICS_SOURCE = """\
pub fn main() -> i64 ! IO {
    let mut acc: u64 = 0x123456789ABCDEF0 as u64
    let mut i: i64 = 0
    while i < 200000 {
        let a: u64 = acc.rotate_left((i & 31) + 1)
        let b: u64 = core::rotate_right(a, (i & 15) + 3)
        let c: u64 = b.swap_bytes()
        let d: i64 = c.count_ones() + core::leading_zeros(c) + core::trailing_zeros(a)
        acc = (c ^ (d as u64)) +% 0x9E3779B97F4A7C15 as u64
        i = i + 1
    }
    println(acc as i64)
    0
}
"""


def _validate_describe_builtins_text(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = (
        run_res["returncode"] == 0
        and run_res["stderr"] == ""
        and "PUBLIC BUILTINS & INTRINSICS" in run_res["stdout"]
        and "rotate_left" in run_res["stdout"]
    )
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else "builtins text mismatch"


def _validate_describe_builtins_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    res = doc.get("results") if isinstance(doc, dict) else None
    ok = (
        isinstance(doc, dict)
        and doc.get("schema_version") == 1
        and doc.get("kind") == "topic"
        and doc.get("topic") == "builtins"
        and isinstance(res, dict)
        and isinstance(res.get("builtins"), list)
        and len(res["builtins"]) >= 25
    )
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "builtins JSON mismatch"


def _validate_describe_builtin_item(expected_id: str) -> Callable[[dict[str, Any]], tuple[bool, str, str]]:
    def _val(run_res: dict[str, Any]) -> tuple[bool, str, str]:
        if run_res["returncode"] != 0 or run_res["stderr"] != "":
            return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
        try:
            doc = json.loads(run_res["stdout"])
        except json.JSONDecodeError as exc:
            return False, "", f"invalid JSON: {exc}"
        res = doc.get("results") if isinstance(doc, dict) else None
        ok = (
            isinstance(doc, dict)
            and doc.get("schema_version") == 1
            and doc.get("kind") == "item"
            and doc.get("topic") == "builtins"
            and doc.get("selector") == expected_id
            and isinstance(res, dict)
            and res.get("entry_kind") == "builtin"
        )
        norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
        return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else f"builtin {expected_id} mismatch"

    return _val


def _validate_describe_builtin_unknown(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 1 or run_res["stderr"] != "":
        return False, "", f"rc={run_res['returncode']} stderr={run_res['stderr']!r}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    err = doc.get("error") if isinstance(doc, dict) else None
    ok = isinstance(err, dict) and err.get("code") == "unknown_item"
    norm = {k: v for k, v in doc.items() if k != "toolchain"} if isinstance(doc, dict) else doc
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "unknown builtin JSON mismatch"


DESCRIBE_CASES: list[DescribeCase] = [
    DescribeCase(
        case_id="describe_index_text",
        args=("describe",),
        fmt="text",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_index_text,
    ),
    DescribeCase(
        case_id="describe_index_json",
        args=("describe", "--json"),
        fmt="json",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_index_json,
    ),
    DescribeCase(
        case_id="describe_help_text",
        args=("describe", "--help"),
        fmt="text",
        kind="help",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_help_text,
    ),
    DescribeCase(
        case_id="describe_unknown_topic_json",
        args=("describe", "__nonexistent__", "--json"),
        fmt="json",
        kind="error",
        expected_exit=1,
        budget_p95_ms=10.0,
        validator=_validate_describe_unknown_json,
    ),
    DescribeCase(
        case_id="describe_features_text",
        args=("describe", "features"),
        fmt="text",
        kind="list",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_features_text,
    ),
    DescribeCase(
        case_id="describe_features_json",
        args=("describe", "features", "--json"),
        fmt="json",
        kind="list",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_features_json,
    ),
    DescribeCase(
        case_id="describe_features_lookup_text",
        args=("describe", "features", "contracts"),
        fmt="text",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_features_lookup_text,
    ),
    DescribeCase(
        case_id="describe_features_lookup_json",
        args=("describe", "features", "wasm32-wasip1", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_features_lookup_json,
    ),
    DescribeCase(
        case_id="describe_syntax_text",
        args=("describe", "syntax"),
        fmt="text",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_syntax_text,
    ),
    DescribeCase(
        case_id="describe_syntax_json",
        args=("describe", "syntax", "--json"),
        fmt="json",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_syntax_json,
    ),
    DescribeCase(
        case_id="describe_syntax_match_json",
        args=("describe", "syntax", "match", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_syntax_item("match", "construct"),
    ),
    DescribeCase(
        case_id="describe_syntax_contracts_json",
        args=("describe", "syntax", "contracts", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_syntax_item("contracts", "construct"),
    ),
    DescribeCase(
        case_id="describe_syntax_op_json",
        args=("describe", "syntax", "+%", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_syntax_item("op.add_wrap", "operator"),
    ),
    DescribeCase(
        case_id="describe_types_text",
        args=("describe", "types"),
        fmt="text",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_types_text,
    ),
    DescribeCase(
        case_id="describe_types_json",
        args=("describe", "types", "--json"),
        fmt="json",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_types_json,
    ),
    DescribeCase(
        case_id="describe_types_i64_json",
        args=("describe", "types", "i64", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_type_item("i64"),
    ),
    DescribeCase(
        case_id="describe_types_str_json",
        args=("describe", "types", "Str", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_type_item("Str"),
    ),
    DescribeCase(
        case_id="describe_types_int_json",
        args=("describe", "types", "int", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_type_item("int"),
    ),
    DescribeCase(
        case_id="describe_diagnostics_text",
        args=("describe", "diagnostics"),
        fmt="text",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_diagnostics_text,
    ),
    DescribeCase(
        case_id="describe_diagnostics_json",
        args=("describe", "diagnostics", "--json"),
        fmt="json",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_diagnostics_json,
    ),
    DescribeCase(
        case_id="describe_diagnostics_e0305_json",
        args=("describe", "diagnostics", "E0305", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_diag_item("E0305"),
    ),
    DescribeCase(
        case_id="describe_diagnostics_v0104_json",
        args=("describe", "diagnostics", "V0104", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_diag_item("V0104"),
    ),
    DescribeCase(
        case_id="describe_diagnostics_l0101_json",
        args=("describe", "diagnostics", "L0101", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_diag_item("L0101"),
    ),
    DescribeCase(
        case_id="describe_diagnostics_unknown_json",
        args=("describe", "diagnostics", "E9999", "--json"),
        fmt="json",
        kind="error",
        expected_exit=1,
        budget_p95_ms=10.0,
        validator=_validate_describe_diag_unknown,
    ),
    DescribeCase(
        case_id="describe_builtins_text",
        args=("describe", "builtins"),
        fmt="text",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_builtins_text,
    ),
    DescribeCase(
        case_id="describe_builtins_json",
        args=("describe", "builtins", "--json"),
        fmt="json",
        kind="list",
        expected_exit=0,
        budget_p95_ms=25.0,
        validator=_validate_describe_builtins_json,
    ),
    DescribeCase(
        case_id="describe_builtins_method_json",
        args=("describe", "builtins", "rotate_left", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_builtin_item("rotate_left"),
    ),
    DescribeCase(
        case_id="describe_builtins_qualified_json",
        args=("describe", "builtins", "core::rotate_left", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_builtin_item("rotate_left"),
    ),
    DescribeCase(
        case_id="describe_builtins_verify_json",
        args=("describe", "builtins", "old", "--json"),
        fmt="json",
        kind="lookup",
        expected_exit=0,
        budget_p95_ms=10.0,
        validator=_validate_describe_builtin_item("old"),
    ),
    DescribeCase(
        case_id="describe_builtins_unknown_json",
        args=("describe", "builtins", "core::fs_open", "--json"),
        fmt="json",
        kind="error",
        expected_exit=1,
        budget_p95_ms=10.0,
        validator=_validate_describe_builtin_unknown,
    ),
]


# ---------------------------------------------------------------------------
# Protected Control Workloads
# ---------------------------------------------------------------------------

def _validate_version(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = run_res["returncode"] == 0 and run_res["stdout"].strip().startswith("trout ")
    # Normalize commit SHA out of parity digest so base/cand comparisons match.
    prefix = run_res["stdout"].strip().split("+", 1)[0]
    return ok, sha256_text(prefix), "ok" if ok else f"unexpected --version output: {run_res['stdout']!r}"


def _validate_guide_json(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0:
        return False, "", f"rc={run_res['returncode']}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    ok = isinstance(doc, dict) and isinstance(doc.get("topics"), list) and len(doc["topics"]) > 0
    return ok, sha256_text(json.dumps(doc, sort_keys=True)), "ok" if ok else "unexpected guide --json"


def _validate_check_prefix(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0:
        return False, "", f"rc={run_res['returncode']}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    ok = isinstance(doc, list) and len(doc) == 0
    return ok, sha256_text(json.dumps(doc, sort_keys=True)), "ok" if ok else f"unexpected check diagnostics: {doc}"


def _validate_fmt_check(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    ok = run_res["returncode"] == 0 and run_res["stderr"] == ""
    return ok, sha256_text(run_res["stdout"]), "ok" if ok else f"fmt --check failed (rc={run_res['returncode']})"


def _normalize_verify_doc(doc: dict[str, Any]) -> dict[str, Any]:
    reports = []
    for rep in doc.get("reports", []):
        obligations = [
            {"code": o.get("code"), "status": o.get("status")}
            for o in rep.get("obligations", [])
        ]
        reports.append({
            "symbol": rep.get("symbol"),
            "status": rep.get("status"),
            "obligation_count": rep.get("obligation_count"),
            "obligations": obligations,
        })
    return {
        "verified": doc.get("verified"),
        "total_obligations": doc.get("total_obligations"),
        "reports": reports,
    }


def _validate_verify_prefix_ok(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 0:
        return False, "", f"rc={run_res['returncode']}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    norm = _normalize_verify_doc(doc)
    ok = norm["verified"] is True and norm["total_obligations"] > 0
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else "verify did not pass"


def _validate_verify_prefix_mutant(run_res: dict[str, Any]) -> tuple[bool, str, str]:
    if run_res["returncode"] != 1:
        return False, "", f"expected rc=1, got {run_res['returncode']}"
    try:
        doc = json.loads(run_res["stdout"])
    except json.JSONDecodeError as exc:
        return False, "", f"invalid JSON: {exc}"
    norm = _normalize_verify_doc(doc)
    codes = {
        o["code"]
        for r in norm["reports"]
        for o in r["obligations"]
        if o["status"] in ("refuted", "unknown")
    }
    ok = norm["verified"] is False and "V0104" in codes
    return ok, sha256_text(json.dumps(norm, sort_keys=True)), "ok" if ok else f"expected V0104 refutation, got {codes}"


def _build_env(rt_archive: Path | None) -> dict[str, str]:
    env = os.environ.copy()
    if rt_archive is not None:
        env["TROUT_RT_ARCHIVE"] = str(rt_archive)
    return env


def _measure_simple_case(
    trout_bin: Path,
    args: list[str],
    validator: Callable[[dict[str, Any]], tuple[bool, str, str]],
    *,
    runs: int,
    warmup: int,
    cwd: Path,
    env: dict[str, str],
) -> dict[str, Any]:
    cmd = [str(trout_bin), *args]
    first_res = measure_command(cmd, cwd=cwd, env=env)
    ok, digest, detail = validator(first_res)
    if not ok:
        raise RuntimeError(f"validation failed for {' '.join(args)}: {detail}")
    first_run_ms = round(first_res["wall_ms"], 4)

    for _ in range(max(warmup - 1, 0)):
        w_res = measure_command(cmd, cwd=cwd, env=env)
        w_ok, w_digest, w_detail = validator(w_res)
        if not w_ok or w_digest != digest:
            raise RuntimeError(f"warmup validation failed for {' '.join(args)}: {w_detail}")

    wall_samples: list[float] = []
    rss_samples: list[float] = []
    out_bytes_samples: list[int] = []
    for _ in range(runs):
        res = measure_command(cmd, cwd=cwd, env=env)
        c_ok, c_digest, c_detail = validator(res)
        if not c_ok:
            raise RuntimeError(f"trial validation failed for {' '.join(args)}: {c_detail}")
        if c_digest != digest:
            raise RuntimeError(f"non-deterministic output for {' '.join(args)}: {c_digest} != {digest}")
        wall_samples.append(res["wall_ms"])
        rss_samples.append(float(res["maxrss_kib"]))
        out_bytes_samples.append(res["output_bytes"])

    return {
        "status": "ok",
        "args": args,
        "first_run_ms": first_run_ms,
        "output_bytes": int(statistics.median(out_bytes_samples)) if out_bytes_samples else 0,
        "correctness": {
            "verified": True,
            "expected_exit": first_res["returncode"],
            "digest": digest,
            "detail": detail,
        },
        "metrics": {
            "wall_ms": conc.summarize_samples(wall_samples),
            "maxrss_kib": conc.summarize_samples(rss_samples),
        },
    }


def _measure_project_build_pair(
    trout_bin: Path,
    rt_archive: Path | None,
    *,
    profile_flags: list[str],
    runs: int,
    warmup: int,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Measure cold (cache miss) and warm (cache hit) builds of examples/project_demo."""
    env = _build_env(rt_archive)

    def _one_pair() -> tuple[dict[str, Any], dict[str, Any], int]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cache_dir = tmp_path / "cache"
            out_obj = tmp_path / "demo.o"
            cmd = [
                str(trout_bin),
                "build",
                *profile_flags,
                "--cache-dir",
                str(cache_dir),
                "--json",
                "-o",
                str(out_obj),
                "--manifest",
                str(PROJECT_DEMO),
            ]
            cold = measure_command(cmd, cwd=REPO, env=env)
            if cold["returncode"] != 0:
                raise RuntimeError(f"cold build failed ({cold['returncode']}): {cold['stderr']}")
            cold_doc = json.loads(cold["stdout"])
            if cold_doc.get("object_cache_hit") is not False:
                raise RuntimeError(f"expected cold cache miss, got {cold_doc}")

            warm = measure_command(cmd, cwd=REPO, env=env)
            if warm["returncode"] != 0:
                raise RuntimeError(f"warm build failed ({warm['returncode']}): {warm['stderr']}")
            warm_doc = json.loads(warm["stdout"])
            if warm_doc.get("object_cache_hit") is not True:
                raise RuntimeError(f"expected warm cache hit, got {warm_doc}")

            obj_size = out_obj.stat().st_size if out_obj.is_file() else int(cold_doc.get("size_bytes", 0))
            return cold, warm, obj_size

    cold_first, warm_first, ref_size = _one_pair()
    for _ in range(max(warmup - 1, 0)):
        _one_pair()

    cold_wall, cold_rss = [], []
    warm_wall, warm_rss = [], []
    for _ in range(runs):
        c_res, w_res, _ = _one_pair()
        cold_wall.append(c_res["wall_ms"])
        cold_rss.append(float(c_res["maxrss_kib"]))
        warm_wall.append(w_res["wall_ms"])
        warm_rss.append(float(w_res["maxrss_kib"]))

    digest = sha256_text(json.dumps({"flags": profile_flags, "cache_transition": ["miss", "hit"]}))
    cold_rec = {
        "status": "ok",
        "args": ["build", *profile_flags, "--manifest", "examples/project_demo/trout.toml"],
        "cache_state": "cold",
        "first_run_ms": round(cold_first["wall_ms"], 4),
        "artifact_bytes": ref_size,
        "correctness": {"verified": True, "expected_exit": 0, "digest": digest, "detail": "miss->hit verified"},
        "metrics": {
            "wall_ms": conc.summarize_samples(cold_wall),
            "maxrss_kib": conc.summarize_samples(cold_rss),
        },
    }
    warm_rec = {
        "status": "ok",
        "args": ["build", *profile_flags, "--manifest", "examples/project_demo/trout.toml"],
        "cache_state": "warm",
        "first_run_ms": round(warm_first["wall_ms"], 4),
        "artifact_bytes": ref_size,
        "correctness": {"verified": True, "expected_exit": 0, "digest": digest, "detail": "miss->hit verified"},
        "metrics": {
            "wall_ms": conc.summarize_samples(warm_wall),
            "maxrss_kib": conc.summarize_samples(warm_rss),
        },
    }
    return cold_rec, warm_rec


def _measure_executable_control(
    trout_bin: Path,
    rt_archive: Path | None,
    *,
    runs: int,
    warmup: int,
    src_path: Path = SIEVE_SRC,
    fixture_label: str = "benchmarks/trout/sieve.tr",
    exe_stem: str = "sieve_control",
) -> dict[str, Any]:
    """Build and run a Trout executable control, separating compiler and generated program metrics."""
    env = _build_env(rt_archive)
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        cache_dir = tmp_path / "cache"
        exe_path = tmp_path / bench_run.executable(exe_stem)
        build_cmd = [
            str(trout_bin),
            "build",
            "--bin",
            "--release",
            *bench_run.native_flags(rt_archive),
            "--cache-dir",
            str(cache_dir),
            "-o",
            str(exe_path),
            str(src_path),
        ]

        build_res = measure_command(build_cmd, cwd=REPO, env=env)
        if build_res["returncode"] != 0 or not exe_path.is_file():
            raise RuntimeError(f"executable control build failed ({build_res['returncode']}): {build_res['stderr']}")

        raw_bytes = exe_path.stat().st_size
        stripped_bytes = bench_run.stripped_size(exe_path, tmp_path)

        first_exec = measure_command([str(exe_path)], cwd=tmp_path)
        if first_exec["returncode"] != 0 or not first_exec["stdout"].strip():
            raise RuntimeError(f"{exe_stem} failed ({first_exec['returncode']}): {first_exec['stderr']}")
        checksum = first_exec["stdout"].strip()

        for _ in range(max(warmup - 1, 0)):
            w_res = measure_command([str(exe_path)], cwd=tmp_path)
            if w_res["returncode"] != 0 or w_res["stdout"].strip() != checksum:
                raise RuntimeError(f"{exe_stem} warmup checksum mismatch")

        exec_wall: list[float] = []
        exec_rss: list[float] = []
        for _ in range(runs):
            r = measure_command([str(exe_path)], cwd=tmp_path)
            if r["returncode"] != 0 or r["stdout"].strip() != checksum:
                raise RuntimeError(f"{exe_stem} checksum mismatch: {r['stdout'].strip()!r} != {checksum!r}")
            exec_wall.append(r["wall_ms"])
            exec_rss.append(float(r["maxrss_kib"]))

        return {
            "status": "ok",
            "fixture": fixture_label,
            "compiler": {
                "build_ms": round(build_res["wall_ms"], 4),
                "build_maxrss_kib": build_res["maxrss_kib"],
            },
            "generated_program": {
                "raw_bytes": raw_bytes,
                "stripped_bytes": stripped_bytes,
                "first_run_ms": round(first_exec["wall_ms"], 4),
            },
            "correctness": {
                "verified": True,
                "expected_exit": 0,
                "checksum": checksum,
                "digest": sha256_text(checksum),
                "detail": "ok",
            },
            "metrics": {
                "wall_ms": conc.summarize_samples(exec_wall),
                "maxrss_kib": conc.summarize_samples(exec_rss),
            },
        }


# ---------------------------------------------------------------------------
# Report Capture
# ---------------------------------------------------------------------------

def collect_toolchain_with_sizes(
    trout_bin: Path | None,
    trout_rt: Path | None,
    strict_toolchain: bool,
) -> tuple[Path, Path | None, dict[str, Any]]:
    tc = conc.resolve_toolchain(trout_bin, trout_rt, strict_toolchain, repo=REPO)
    bin_path = Path(tc["trout_bin"])
    rt_path = Path(tc["trout_rt_archive"]) if tc.get("trout_rt_archive") else None
    with tempfile.TemporaryDirectory() as tmp:
        tc["cli_raw_bytes"] = bin_path.stat().st_size
        tc["cli_stripped_bytes"] = bench_run.stripped_size(bin_path, Path(tmp))
    return bin_path, rt_path, tc


def _stage_prefix_mutant(directory: Path) -> list[str]:
    spec, impl = directory / "prefix.spec.tr", directory / "prefix.tr"
    shutil.copyfile(PREFIX_SPEC, spec)
    shutil.copyfile(PREFIX_MUTANT, impl)
    return ["verify", "--json", str(spec), str(impl)]


def capture_report(
    *,
    trout_bin_arg: Path | None,
    trout_rt_arg: Path | None,
    suite_tier: str,
    describe_runs: int,
    control_runs: int,
    warmup: int,
    include_describe: bool = True,
    include_controls: bool = True,
    strict_toolchain: bool = False,
    label: str = "single",
) -> dict[str, Any]:
    bin_path, rt_path, tc = collect_toolchain_with_sizes(trout_bin_arg, trout_rt_arg, strict_toolchain)
    env = _build_env(rt_path)

    new_commands: dict[str, Any] = {}
    if include_describe:
        with tempfile.TemporaryDirectory() as empty_cwd:
            empty_path = Path(empty_cwd)
            for case in DESCRIBE_CASES:
                rec = _measure_simple_case(
                    bin_path,
                    list(case.args),
                    case.validator,
                    runs=describe_runs,
                    warmup=warmup,
                    cwd=empty_path,
                    env=env,
                )
                rec["category"] = "new_command"
                rec["format"] = case.fmt
                rec["kind"] = case.kind
                rec["budget_p95_ms"] = case.budget_p95_ms
                new_commands[case.case_id] = rec
    else:
        for case in DESCRIBE_CASES:
            new_commands[case.case_id] = {
                "status": "unsupported",
                "category": "new_command",
                "format": case.fmt,
                "kind": case.kind,
                "budget_p95_ms": case.budget_p95_ms,
                "reason": "base binary predates `trout describe` (pre-D01)",
            }

    controls: dict[str, Any] = {}
    if include_controls:
        with tempfile.TemporaryDirectory() as empty_cwd:
            empty_path = Path(empty_cwd)
            controls["startup_version"] = _measure_simple_case(
                bin_path, ["--version"], _validate_version, runs=control_runs, warmup=warmup, cwd=empty_path, env=env
            )
            controls["guide_json"] = _measure_simple_case(
                bin_path, ["guide", "--json"], _validate_guide_json, runs=control_runs, warmup=warmup, cwd=empty_path, env=env
            )
        controls["check_prefix_sums"] = _measure_simple_case(
            bin_path,
            ["check", "--json", str(PREFIX_SPEC), str(PREFIX_IMPL)],
            _validate_check_prefix,
            runs=control_runs,
            warmup=warmup,
            cwd=REPO,
            env=env,
        )
        controls["verify_prefix_sums"] = _measure_simple_case(
            bin_path,
            ["verify", "--json", str(PREFIX_SPEC), str(PREFIX_IMPL)],
            _validate_verify_prefix_ok,
            runs=control_runs,
            warmup=warmup,
            cwd=REPO,
            env=env,
        )
        with tempfile.TemporaryDirectory() as mutant_dir:
            mutant_args = _stage_prefix_mutant(Path(mutant_dir))
            controls["verify_prefix_sums_mutant"] = _measure_simple_case(
                bin_path,
                mutant_args,
                _validate_verify_prefix_mutant,
                runs=control_runs,
                warmup=warmup,
                cwd=REPO,
                env=env,
            )


        for name, flags in [
            ("cranelift", ["--backend", "cranelift"]),
            ("llvm", ["--release"]),
            ("thinlto", ["--release", "--lto=thin"]),
        ]:
            cold_rec, warm_rec = _measure_project_build_pair(
                bin_path, rt_path, profile_flags=flags, runs=control_runs, warmup=warmup
            )
            controls[f"build_demo_{name}_cold"] = cold_rec
            controls[f"build_demo_{name}_warm"] = warm_rec

        controls["exec_control_sieve"] = _measure_executable_control(
            bin_path, rt_path, runs=control_runs, warmup=warmup
        )
        with tempfile.TemporaryDirectory() as fix_tmp:
            bit_src = Path(fix_tmp) / "bit_intrinsics.tr"
            bit_src.write_text(BIT_INTRINSICS_SOURCE, encoding="utf-8")
            controls["exec_control_bit_intrinsics"] = _measure_executable_control(
                bin_path,
                rt_path,
                runs=control_runs,
                warmup=warmup,
                src_path=bit_src,
                fixture_label="inline:bit_intrinsics.tr",
                exe_stem="bit_intrinsics_control",
            )

    return {
        "schema_version": SCHEMA_VERSION,
        "suite": "describe",
        "label": label,
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "git": conc.git_info(REPO),
        "host": conc.host_info(),
        "toolchain": tc,
        "config": {
            "suite_tier": suite_tier,
            "describe_runs": describe_runs,
            "control_runs": control_runs,
            "warmup": warmup,
            "include_describe": include_describe,
            "include_controls": include_controls,
            "strict_toolchain": strict_toolchain,
        },
        "new_commands": new_commands,
        "controls": controls,
    }


# ---------------------------------------------------------------------------
# Alternating Paired AB/BA Capture
# ---------------------------------------------------------------------------

def _measure_paired_simple(
    base_bin: Path,
    base_env: dict[str, str],
    cand_bin: Path,
    cand_env: dict[str, str],
    args: list[str],
    validator: Callable[[dict[str, Any]], tuple[bool, str, str]],
    *,
    runs: int,
    warmup: int,
    cwd: Path,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Run alternating AB / BA trials for two binaries on the same command."""
    base_cmd = [str(base_bin), *args]
    cand_cmd = [str(cand_bin), *args]

    b_first = measure_command(base_cmd, cwd=cwd, env=base_env)
    b_ok, b_dig, b_det = validator(b_first)
    if not b_ok:
        raise RuntimeError(f"base validation failed for {' '.join(args)}: {b_det}")

    c_first = measure_command(cand_cmd, cwd=cwd, env=cand_env)
    c_ok, c_dig, c_det = validator(c_first)
    if not c_ok:
        raise RuntimeError(f"cand validation failed for {' '.join(args)}: {c_det}")
    if b_dig != c_dig:
        raise RuntimeError(f"base/cand output mismatch for {' '.join(args)}: {b_dig} != {c_dig}")

    for i in range(max(warmup - 1, 0)):
        order = [(base_cmd, base_env), (cand_cmd, cand_env)] if i % 2 == 0 else [(cand_cmd, cand_env), (base_cmd, base_env)]
        for cmd, env in order:
            r = measure_command(cmd, cwd=cwd, env=env)
            ok, dig, det = validator(r)
            if not ok or dig != b_dig:
                raise RuntimeError(f"warmup parity failed for {' '.join(args)}: {det}")

    b_wall, b_rss, b_out = [], [], []
    c_wall, c_rss, c_out = [], [], []
    for i in range(runs):
        if i % 2 == 0:
            rb = measure_command(base_cmd, cwd=cwd, env=base_env)
            rc = measure_command(cand_cmd, cwd=cwd, env=cand_env)
        else:
            rc = measure_command(cand_cmd, cwd=cwd, env=cand_env)
            rb = measure_command(base_cmd, cwd=cwd, env=base_env)
        for tag, r in (("base", rb), ("cand", rc)):
            ok, dig, det = validator(r)
            if not ok or dig != b_dig:
                raise RuntimeError(f"{tag} trial {i} parity failed for {' '.join(args)}: {det}")
        b_wall.append(rb["wall_ms"])
        b_rss.append(float(rb["maxrss_kib"]))
        b_out.append(rb["output_bytes"])
        c_wall.append(rc["wall_ms"])
        c_rss.append(float(rc["maxrss_kib"]))
        c_out.append(rc["output_bytes"])

    def _pack(first_res: dict[str, Any], wall: list[float], rss: list[float], out_b: list[int]) -> dict[str, Any]:
        return {
            "status": "ok",
            "args": args,
            "first_run_ms": round(first_res["wall_ms"], 4),
            "output_bytes": int(statistics.median(out_b)) if out_b else 0,
            "correctness": {
                "verified": True,
                "expected_exit": first_res["returncode"],
                "digest": b_dig,
                "detail": "ok",
            },
            "metrics": {
                "wall_ms": conc.summarize_samples(wall),
                "maxrss_kib": conc.summarize_samples(rss),
            },
        }

    return _pack(b_first, b_wall, b_rss, b_out), _pack(c_first, c_wall, c_rss, c_out)


def _measure_paired_project_build_pair(
    base_bin: Path,
    base_rt: Path | None,
    cand_bin: Path,
    cand_rt: Path | None,
    *,
    profile_flags: list[str],
    runs: int,
    warmup: int,
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any], dict[str, Any]]:
    """Run alternating AB/BA cold+warm project builds with isolated caches per trial."""
    base_env = _build_env(base_rt)
    cand_env = _build_env(cand_rt)

    def _one_build_pair(trout_bin: Path, env: dict[str, str]) -> tuple[dict[str, Any], dict[str, Any], int]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cache_dir = tmp_path / "cache"
            out_obj = tmp_path / "demo.o"
            cmd = [
                str(trout_bin),
                "build",
                *profile_flags,
                "--cache-dir",
                str(cache_dir),
                "--json",
                "-o",
                str(out_obj),
                "--manifest",
                str(PROJECT_DEMO),
            ]
            cold = measure_command(cmd, cwd=REPO, env=env)
            if cold["returncode"] != 0:
                raise RuntimeError(f"cold build failed ({cold['returncode']}): {cold['stderr']}")
            cold_doc = json.loads(cold["stdout"])
            if cold_doc.get("object_cache_hit") is not False:
                raise RuntimeError(f"expected cold cache miss, got {cold_doc}")

            warm = measure_command(cmd, cwd=REPO, env=env)
            if warm["returncode"] != 0:
                raise RuntimeError(f"warm build failed ({warm['returncode']}): {warm['stderr']}")
            warm_doc = json.loads(warm["stdout"])
            if warm_doc.get("object_cache_hit") is not True:
                raise RuntimeError(f"expected warm cache hit, got {warm_doc}")

            obj_size = out_obj.stat().st_size if out_obj.is_file() else int(cold_doc.get("size_bytes", 0))
            return cold, warm, obj_size

    bc_first, bw_first, b_size = _one_build_pair(base_bin, base_env)
    cc_first, cw_first, c_size = _one_build_pair(cand_bin, cand_env)
    for i in range(max(warmup - 1, 0)):
        if i % 2 == 0:
            _one_build_pair(base_bin, base_env)
            _one_build_pair(cand_bin, cand_env)
        else:
            _one_build_pair(cand_bin, cand_env)
            _one_build_pair(base_bin, base_env)

    bc_wall, bc_rss, bw_wall, bw_rss = [], [], [], []
    cc_wall, cc_rss, cw_wall, cw_rss = [], [], [], []
    for i in range(runs):
        if i % 2 == 0:
            bc, bw, _ = _one_build_pair(base_bin, base_env)
            cc, cw, _ = _one_build_pair(cand_bin, cand_env)
        else:
            cc, cw, _ = _one_build_pair(cand_bin, cand_env)
            bc, bw, _ = _one_build_pair(base_bin, base_env)
        bc_wall.append(bc["wall_ms"])
        bc_rss.append(float(bc["maxrss_kib"]))
        bw_wall.append(bw["wall_ms"])
        bw_rss.append(float(bw["maxrss_kib"]))
        cc_wall.append(cc["wall_ms"])
        cc_rss.append(float(cc["maxrss_kib"]))
        cw_wall.append(cw["wall_ms"])
        cw_rss.append(float(cw["maxrss_kib"]))

    digest = sha256_text(json.dumps({"flags": profile_flags, "cache_transition": ["miss", "hit"]}))

    def _pack(cache_state: str, first: dict[str, Any], wall: list[float], rss: list[float], sz: int) -> dict[str, Any]:
        return {
            "status": "ok",
            "args": ["build", *profile_flags, "--manifest", "examples/project_demo/trout.toml"],
            "cache_state": cache_state,
            "first_run_ms": round(first["wall_ms"], 4),
            "artifact_bytes": sz,
            "correctness": {"verified": True, "expected_exit": 0, "digest": digest, "detail": "miss->hit verified"},
            "metrics": {
                "wall_ms": conc.summarize_samples(wall),
                "maxrss_kib": conc.summarize_samples(rss),
            },
        }

    return (
        _pack("cold", bc_first, bc_wall, bc_rss, b_size),
        _pack("warm", bw_first, bw_wall, bw_rss, b_size),
        _pack("cold", cc_first, cc_wall, cc_rss, c_size),
        _pack("warm", cw_first, cw_wall, cw_rss, c_size),
    )


def _measure_paired_executable_control(
    base_bin: Path,
    base_rt: Path | None,
    cand_bin: Path,
    cand_rt: Path | None,
    *,
    runs: int,
    warmup: int,
    src_path: Path = SIEVE_SRC,
    fixture_label: str = "benchmarks/trout/sieve.tr",
    exe_stem: str = "sieve_control",
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Build an executable control with both compilers and run alternating AB/BA executions."""
    base_env = _build_env(base_rt)
    cand_env = _build_env(cand_rt)
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)

        def _compile(tag: str, trout_bin: Path, rt: Path | None, env: dict[str, str]) -> tuple[Path, dict[str, Any], int, int]:
            sub = tmp_path / tag
            sub.mkdir(parents=True)
            exe = sub / bench_run.executable(exe_stem)
            cmd = [
                str(trout_bin),
                "build",
                "--bin",
                "--release",
                *bench_run.native_flags(rt),
                "--cache-dir",
                str(sub / "cache"),
                "-o",
                str(exe),
                str(src_path),
            ]
            res = measure_command(cmd, cwd=REPO, env=env)
            if res["returncode"] != 0 or not exe.is_file():
                raise RuntimeError(f"{tag} {exe_stem} build failed ({res['returncode']}): {res['stderr']}")
            return exe, res, exe.stat().st_size, bench_run.stripped_size(exe, sub)

        b_exe, b_build, b_raw, b_strip = _compile("base", base_bin, base_rt, base_env)
        c_exe, c_build, c_raw, c_strip = _compile("cand", cand_bin, cand_rt, cand_env)

        b_first = measure_command([str(b_exe)], cwd=tmp_path)
        c_first = measure_command([str(c_exe)], cwd=tmp_path)
        if b_first["returncode"] != 0 or c_first["returncode"] != 0:
            raise RuntimeError(f"{exe_stem} execution failed")
        checksum = b_first["stdout"].strip()
        if not checksum or c_first["stdout"].strip() != checksum:
            raise RuntimeError(f"{exe_stem} checksum mismatch: {b_first['stdout']!r} != {c_first['stdout']!r}")

        for i in range(max(warmup - 1, 0)):
            order = (b_exe, c_exe) if i % 2 == 0 else (c_exe, b_exe)
            for exe in order:
                r = measure_command([str(exe)], cwd=tmp_path)
                if r["returncode"] != 0 or r["stdout"].strip() != checksum:
                    raise RuntimeError(f"{exe_stem} warmup checksum mismatch")

        b_wall, b_rss, c_wall, c_rss = [], [], [], []
        for i in range(runs):
            if i % 2 == 0:
                rb = measure_command([str(b_exe)], cwd=tmp_path)
                rc = measure_command([str(c_exe)], cwd=tmp_path)
            else:
                rc = measure_command([str(c_exe)], cwd=tmp_path)
                rb = measure_command([str(b_exe)], cwd=tmp_path)
            if rb["returncode"] != 0 or rb["stdout"].strip() != checksum:
                raise RuntimeError(f"base {exe_stem} trial checksum mismatch")
            if rc["returncode"] != 0 or rc["stdout"].strip() != checksum:
                raise RuntimeError(f"cand {exe_stem} trial checksum mismatch")
            b_wall.append(rb["wall_ms"])
            b_rss.append(float(rb["maxrss_kib"]))
            c_wall.append(rc["wall_ms"])
            c_rss.append(float(rc["maxrss_kib"]))

        def _pack(build_res: dict[str, Any], raw_b: int, strip_b: int, first: dict[str, Any], wall: list[float], rss: list[float]) -> dict[str, Any]:
            return {
                "status": "ok",
                "fixture": fixture_label,
                "compiler": {
                    "build_ms": round(build_res["wall_ms"], 4),
                    "build_maxrss_kib": build_res["maxrss_kib"],
                },
                "generated_program": {
                    "raw_bytes": raw_b,
                    "stripped_bytes": strip_b,
                    "first_run_ms": round(first["wall_ms"], 4),
                },
                "correctness": {
                    "verified": True,
                    "expected_exit": 0,
                    "checksum": checksum,
                    "digest": sha256_text(checksum),
                    "detail": "ok",
                },
                "metrics": {
                    "wall_ms": conc.summarize_samples(wall),
                    "maxrss_kib": conc.summarize_samples(rss),
                },
            }

        return (
            _pack(b_build, b_raw, b_strip, b_first, b_wall, b_rss),
            _pack(c_build, c_raw, c_strip, c_first, c_wall, c_rss),
        )


def run_ab_capture(
    *,
    base_trout: Path,
    base_rt: Path | None,
    cand_trout: Path,
    cand_rt: Path | None,
    suite_tier: str,
    describe_runs: int,
    control_runs: int,
    warmup: int,
    base_is_pre_d01: bool,
    strict_toolchain: bool,
) -> tuple[dict[str, Any], dict[str, Any]]:
    b_bin_orig, b_rt, b_tc = collect_toolchain_with_sizes(base_trout, base_rt, strict_toolchain)
    c_bin_orig, c_rt, c_tc = collect_toolchain_with_sizes(cand_trout, cand_rt, strict_toolchain)
    b_env = _build_env(b_rt)
    c_env = _build_env(c_rt)

    # Stage both executables in symmetric sibling directories outside the repo so neither
    # binary gets an asymmetric `exe_dir/../../std/` filesystem lookup advantage.
    with tempfile.TemporaryDirectory(prefix="trout_describe_ab_") as stage_root:
        stage_path = Path(stage_root)
        b_dir = stage_path / "lane_a"
        c_dir = stage_path / "lane_b"
        b_dir.mkdir()
        c_dir.mkdir()
        exe_name = bench_run.executable("trout")
        b_bin = b_dir / exe_name
        c_bin = c_dir / exe_name
        shutil.copy2(b_bin_orig, b_bin)
        shutil.copy2(c_bin_orig, c_bin)

        b_new: dict[str, Any] = {}
        c_new: dict[str, Any] = {}
        with tempfile.TemporaryDirectory() as empty_cwd:
            empty_path = Path(empty_cwd)
            for case in DESCRIBE_CASES:
                if base_is_pre_d01:
                    b_new[case.case_id] = {
                        "status": "unsupported",
                        "category": "new_command",
                        "format": case.fmt,
                        "kind": case.kind,
                        "budget_p95_ms": case.budget_p95_ms,
                        "reason": "base binary predates `trout describe` (pre-D01)",
                    }
                    rec = _measure_simple_case(
                        c_bin, list(case.args), case.validator, runs=describe_runs, warmup=warmup, cwd=empty_path, env=c_env
                    )
                    rec["category"] = "new_command"
                    rec["format"] = case.fmt
                    rec["kind"] = case.kind
                    rec["budget_p95_ms"] = case.budget_p95_ms
                    c_new[case.case_id] = rec
                else:
                    rb, rc = _measure_paired_simple(
                        b_bin, b_env, c_bin, c_env, list(case.args), case.validator,
                        runs=describe_runs, warmup=warmup, cwd=empty_path,
                    )
                    for rec in (rb, rc):
                        rec["category"] = "new_command"
                        rec["format"] = case.fmt
                        rec["kind"] = case.kind
                        rec["budget_p95_ms"] = case.budget_p95_ms
                    b_new[case.case_id] = rb
                    c_new[case.case_id] = rc

        b_ctrl: dict[str, Any] = {}
        c_ctrl: dict[str, Any] = {}
        with tempfile.TemporaryDirectory() as empty_cwd:
            empty_path = Path(empty_cwd)
            for key, args, val in [
                ("startup_version", ["--version"], _validate_version),
                ("guide_json", ["guide", "--json"], _validate_guide_json),
            ]:
                b_ctrl[key], c_ctrl[key] = _measure_paired_simple(
                    b_bin, b_env, c_bin, c_env, args, val, runs=control_runs, warmup=warmup, cwd=empty_path
                )
        for key, args, val in [
            ("fmt_check_prefix_sums", ["fmt", "--check", str(PREFIX_SPEC), str(PREFIX_IMPL)], _validate_fmt_check),
            ("check_prefix_sums", ["check", "--json", str(PREFIX_SPEC), str(PREFIX_IMPL)], _validate_check_prefix),
            ("query_layout_demo", ["query", "layout", "--json", "--manifest", str(PROJECT_DEMO)], _validate_query_layout),
            ("verify_prefix_sums", ["verify", "--json", str(PREFIX_SPEC), str(PREFIX_IMPL)], _validate_verify_prefix_ok),
            ("verify_prefix_sums_mutant", _stage_prefix_mutant(stage_path), _validate_verify_prefix_mutant),
        ]:
            b_ctrl[key], c_ctrl[key] = _measure_paired_simple(
                b_bin, b_env, c_bin, c_env, args, val, runs=control_runs, warmup=warmup, cwd=REPO
            )

        for name, flags in [
            ("cranelift", ["--backend", "cranelift"]),
            ("llvm", ["--release"]),
            ("thinlto", ["--release", "--lto=thin"]),
        ]:
            b_cold, b_warm, c_cold, c_warm = _measure_paired_project_build_pair(
                b_bin, b_rt, c_bin, c_rt, profile_flags=flags, runs=control_runs, warmup=warmup
            )
            b_ctrl[f"build_demo_{name}_cold"] = b_cold
            b_ctrl[f"build_demo_{name}_warm"] = b_warm
            c_ctrl[f"build_demo_{name}_cold"] = c_cold
            c_ctrl[f"build_demo_{name}_warm"] = c_warm

        b_ctrl["exec_control_sieve"], c_ctrl["exec_control_sieve"] = _measure_paired_executable_control(
            b_bin, b_rt, c_bin, c_rt, runs=control_runs, warmup=warmup
        )
        with tempfile.TemporaryDirectory() as fix_tmp:
            bit_src = Path(fix_tmp) / "bit_intrinsics.tr"
            bit_src.write_text(BIT_INTRINSICS_SOURCE, encoding="utf-8")
            (
                b_ctrl["exec_control_bit_intrinsics"],
                c_ctrl["exec_control_bit_intrinsics"],
            ) = _measure_paired_executable_control(
                b_bin,
                b_rt,
                c_bin,
                c_rt,
                runs=control_runs,
                warmup=warmup,
                src_path=bit_src,
                fixture_label="inline:bit_intrinsics.tr",
                exe_stem="bit_intrinsics_control",
            )

    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    git_meta = conc.git_info(REPO)
    host_meta = conc.host_info()
    cfg = {
        "suite_tier": suite_tier,
        "describe_runs": describe_runs,
        "control_runs": control_runs,
        "warmup": warmup,
        "include_describe": True,
        "include_controls": True,
        "strict_toolchain": strict_toolchain,
    }
    base_report = {
        "schema_version": SCHEMA_VERSION,
        "suite": "describe",
        "label": "base",
        "timestamp_utc": ts,
        "git": git_meta,
        "host": host_meta,
        "toolchain": b_tc,
        "config": {**cfg, "include_describe": not base_is_pre_d01},
        "new_commands": b_new,
        "controls": b_ctrl,
    }
    cand_report = {
        "schema_version": SCHEMA_VERSION,
        "suite": "describe",
        "label": "candidate",
        "timestamp_utc": ts,
        "git": git_meta,
        "host": host_meta,
        "toolchain": c_tc,
        "config": cfg,
        "new_commands": c_new,
        "controls": c_ctrl,
    }
    return base_report, cand_report


# ---------------------------------------------------------------------------
# Strict Provenance Validation & Regression Gate Comparator
# ---------------------------------------------------------------------------

def _validate_samples(entry: dict[str, Any], name: str, min_samples: int, errors: list[str]) -> list[float]:
    corr = entry.get("correctness")
    if not isinstance(corr, dict) or corr.get("verified") is not True:
        errors.append(f"{name}: correctness check not verified ({corr})")
        return []
    wall = entry.get("metrics", {}).get("wall_ms", {})
    samples = wall.get("samples")
    if not isinstance(samples, list) or len(samples) < min_samples:
        errors.append(
            f"{name}: missing samples (got {0 if not isinstance(samples, list) else len(samples)}, need >= {min_samples})"
        )
        return []
    if any(not isinstance(x, (int, float)) or x < 0 for x in samples):
        errors.append(f"{name}: invalid negative or non-numeric sample")
        return []
    return [float(x) for x in samples]


def compare_reports(
    base: dict[str, Any],
    cand: dict[str, Any],
    *,
    median_limit_pct: float = 2.0,
    p95_limit_pct: float = 5.0,
    max_cli_size_growth_pct: float = 2.0,
    min_samples: int = 3,
    reject_stale: bool = False,
) -> dict[str, Any]:
    """Compare candidate against baseline, separating new commands from protected controls."""
    errors: list[str] = []

    if base.get("schema_version") != SCHEMA_VERSION or cand.get("schema_version") != SCHEMA_VERSION:
        errors.append(
            f"schema_version mismatch: base={base.get('schema_version')} cand={cand.get('schema_version')}"
        )
    if base.get("suite") != "describe" or cand.get("suite") != "describe":
        errors.append(f"suite mismatch: base={base.get('suite')} cand={cand.get('suite')}")

    for section, field in [
        ("host", "os"),
        ("host", "arch"),
        ("toolchain", "rss_source"),
    ]:
        bv = base.get(section, {}).get(field)
        cv = cand.get(section, {}).get(field)
        if not bv or not cv or bv != cv:
            errors.append(f"provenance mismatch on {section}.{field}: base={bv!r} vs cand={cv!r}")

    for side_name, rep in (("base", base), ("cand", cand)):
        tc = rep.get("toolchain", {})
        if not tc.get("trout_sha256"):
            errors.append(f"{side_name}: missing toolchain.trout_sha256 provenance digest")
        if reject_stale and (tc.get("trout_stale") or tc.get("trout_rt_stale")):
            errors.append(f"{side_name}: stale toolchain binary detected")

    # Stripped CLI size gate (<= 2% growth).
    size_result: dict[str, Any] = {"verdict": "pass"}
    b_size = base.get("toolchain", {}).get("cli_stripped_bytes")
    c_size = cand.get("toolchain", {}).get("cli_stripped_bytes")
    if isinstance(b_size, int) and isinstance(c_size, int) and b_size > 0:
        delta_bytes = c_size - b_size
        delta_pct = (delta_bytes / b_size) * 100.0
        size_verdict = "regression" if delta_pct > max_cli_size_growth_pct else "pass"
        size_result = {
            "base_stripped_bytes": b_size,
            "cand_stripped_bytes": c_size,
            "delta_bytes": delta_bytes,
            "delta_pct": round(delta_pct, 4),
            "limit_pct": max_cli_size_growth_pct,
            "verdict": size_verdict,
        }
    else:
        errors.append("missing toolchain.cli_stripped_bytes for CLI size comparison")

    # 1. Protected existing controls (paired comparison).
    control_results: dict[str, Any] = {}
    base_controls = base.get("controls", {})
    cand_controls = cand.get("controls", {})
    for name in sorted(set(base_controls) | set(cand_controls)):
        if name not in base_controls or name not in cand_controls:
            errors.append(f"control {name}: missing from {'base' if name not in base_controls else 'cand'}")
            continue
        b_ent = base_controls[name]
        c_ent = cand_controls[name]
        b_samples = _validate_samples(b_ent, f"base.controls.{name}", min_samples, errors)
        c_samples = _validate_samples(c_ent, f"cand.controls.{name}", min_samples, errors)
        b_dig = b_ent.get("correctness", {}).get("digest")
        c_dig = c_ent.get("correctness", {}).get("digest")
        if b_dig != c_dig:
            errors.append(f"control {name}: output/checksum mismatch ({b_dig} != {c_dig})")
            continue
        if not b_samples or not c_samples:
            continue

        med_ci = conc.paired_delta_ci95(b_samples, c_samples, stat="median")
        p95_ci = conc.paired_delta_ci95(b_samples, c_samples, stat="p95")
        verdict, detail = conc.classify_gate(med_ci, p95_ci, median_limit_pct=median_limit_pct, p95_limit_pct=p95_limit_pct)

        # Check generated executable size parity if present.
        gen_size_delta = None
        if "generated_program" in b_ent and "generated_program" in c_ent:
            bg = b_ent["generated_program"].get("stripped_bytes")
            cg = c_ent["generated_program"].get("stripped_bytes")
            if isinstance(bg, int) and isinstance(cg, int) and bg > 0:
                gpct = ((cg - bg) / bg) * 100.0
                gen_size_delta = {"base_bytes": bg, "cand_bytes": cg, "delta_bytes": cg - bg, "delta_pct": round(gpct, 4)}
                if gpct > max_cli_size_growth_pct:
                    verdict = "regression"
                    detail = f"{detail}; generated binary grew +{gpct:.2f}%"

        control_results[name] = {
            "verdict": verdict,
            "detail": detail,
            "median_ms": med_ci,
            "p95_ms": p95_ci,
            "generated_size": gen_size_delta,
        }

    # 2. New `describe` commands (absolute p95 budget + paired comparison when both support it).
    new_command_results: dict[str, Any] = {}
    base_new = base.get("new_commands", {})
    cand_new = cand.get("new_commands", {})
    for name in sorted(cand_new):
        c_ent = cand_new[name]
        if c_ent.get("status") != "ok":
            errors.append(f"cand.new_commands.{name}: expected status='ok', got {c_ent.get('status')!r}")
            continue
        c_samples = _validate_samples(c_ent, f"cand.new_commands.{name}", min_samples, errors)
        if not c_samples:
            continue
        budget = float(c_ent.get("budget_p95_ms", 25.0))
        cand_p95 = conc.percentile(sorted(c_samples), 95.0)
        cand_med = float(statistics.median(c_samples))
        budget_ok = cand_p95 < budget

        b_ent = base_new.get(name)
        if b_ent and b_ent.get("status") == "ok":
            b_samples = _validate_samples(b_ent, f"base.new_commands.{name}", min_samples, errors)
            b_dig = b_ent.get("correctness", {}).get("digest")
            c_dig = c_ent.get("correctness", {}).get("digest")
            if b_dig != c_dig:
                errors.append(f"new_command {name}: output mismatch ({b_dig} != {c_dig})")
                continue
            med_ci = conc.paired_delta_ci95(b_samples, c_samples, stat="median")
            p95_ci = conc.paired_delta_ci95(b_samples, c_samples, stat="p95")
            paired_verdict, paired_detail = conc.classify_gate(
                med_ci, p95_ci, median_limit_pct=median_limit_pct, p95_limit_pct=p95_limit_pct
            )
            verdict = "regression" if (not budget_ok or paired_verdict == "regression") else paired_verdict
            detail = (
                f"p95 {cand_p95:.2f} ms exceeds budget {budget:.1f} ms"
                if not budget_ok
                else f"p95 {cand_p95:.2f} ms < {budget:.1f} ms; {paired_detail}"
            )
            new_command_results[name] = {
                "mode": "paired_and_budget",
                "verdict": verdict,
                "detail": detail,
                "budget_p95_ms": budget,
                "cand_median_ms": round(cand_med, 4),
                "cand_p95_ms": round(cand_p95, 4),
                "median_ms": med_ci,
                "p95_ms": p95_ci,
            }
        else:
            verdict = "pass" if budget_ok else "regression"
            detail = (
                f"introduced: p95 {cand_p95:.2f} ms < budget {budget:.1f} ms"
                if budget_ok
                else f"introduced: p95 {cand_p95:.2f} ms exceeds budget {budget:.1f} ms"
            )
            new_command_results[name] = {
                "mode": "introduced_budget_only",
                "verdict": verdict,
                "detail": detail,
                "budget_p95_ms": budget,
                "cand_median_ms": round(cand_med, 4),
                "cand_p95_ms": round(cand_p95, 4),
            }

    compatible = len(errors) == 0
    all_verdicts = (
        [size_result["verdict"]]
        + [r["verdict"] for r in control_results.values()]
        + [r["verdict"] for r in new_command_results.values()]
    )
    if not compatible or "regression" in all_verdicts:
        overall = "regression" if compatible else "invalid"
    elif "inconclusive" in all_verdicts:
        overall = "inconclusive"
    else:
        overall = "pass"

    return {
        "schema_version": SCHEMA_VERSION,
        "compatible": compatible,
        "verdict": overall,
        "errors": errors,
        "cli_size": size_result,
        "controls": control_results,
        "new_commands": new_command_results,
    }


def print_comparison_summary(comp: dict[str, Any]) -> None:
    print(f"overall verdict: {comp['verdict']} (compatible={comp['compatible']})")
    for err in comp.get("errors", []):
        print(f"  ERROR: {err}")
    sz = comp.get("cli_size", {})
    if "delta_pct" in sz:
        print(
            f"  cli_stripped_bytes: {sz['base_stripped_bytes']} -> {sz['cand_stripped_bytes']} "
            f"({sz['delta_bytes']:+d} B, {sz['delta_pct']:+.3f}%, limit +{sz['limit_pct']:.1f}%) [{sz['verdict']}]"
        )
    if comp.get("new_commands"):
        print("New describe commands:")
        for name, row in comp["new_commands"].items():
            print(f"  {name:<30} [{row['verdict']:<12}] {row['detail']}")
    if comp.get("controls"):
        print("Protected controls:")
        for name, row in comp["controls"].items():
            print(f"  {name:<30} [{row['verdict']:<12}] {row['detail']}")


def exit_code_for_comparison(comp: dict[str, Any], strict_gate: bool) -> int:
    if not comp["compatible"] or comp["verdict"] in ("invalid", "regression"):
        return 1
    if comp["verdict"] == "inconclusive" and strict_gate:
        return 2
    return 0


# ---------------------------------------------------------------------------
# CLI Entry Point
# ---------------------------------------------------------------------------

def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_cap = sub.add_parser("capture", help="Capture a single binary benchmark report")
    p_cap.add_argument("--trout-bin", type=Path, default=None)
    p_cap.add_argument("--trout-rt", type=Path, default=None)
    p_cap.add_argument("--suite", choices=sorted(SUITE_PRESETS), default="smoke")
    p_cap.add_argument("--describe-runs", type=int, default=None)
    p_cap.add_argument("--control-runs", type=int, default=None)
    p_cap.add_argument("--warmup", type=int, default=None)
    p_cap.add_argument("--skip-describe", action="store_true")
    p_cap.add_argument("--skip-controls", action="store_true")
    p_cap.add_argument("--strict-toolchain", action="store_true")
    p_cap.add_argument("--out", type=Path, required=True)

    p_ab = sub.add_parser("ab", help="Run paired AB/BA capture and compare base vs candidate")
    p_ab.add_argument("--base-trout", type=Path, required=True)
    p_ab.add_argument("--base-rt", type=Path, default=None)
    p_ab.add_argument("--cand-trout", type=Path, required=True)
    p_ab.add_argument("--cand-rt", type=Path, default=None)
    p_ab.add_argument("--base-is-pre-d01", action="store_true")
    p_ab.add_argument("--suite", choices=sorted(SUITE_PRESETS), default="smoke")
    p_ab.add_argument("--describe-runs", type=int, default=None)
    p_ab.add_argument("--control-runs", type=int, default=None)
    p_ab.add_argument("--warmup", type=int, default=None)
    p_ab.add_argument("--strict-toolchain", action="store_true")
    p_ab.add_argument("--strict-gate", action="store_true")
    p_ab.add_argument("--out-dir", type=Path, required=True)

    p_cmp = sub.add_parser("compare", help="Compare two saved describe benchmark reports")
    p_cmp.add_argument("base", type=Path)
    p_cmp.add_argument("cand", type=Path)
    p_cmp.add_argument("--strict-gate", action="store_true")
    p_cmp.add_argument("--reject-stale", action="store_true")
    p_cmp.add_argument("--min-samples", type=int, default=3)
    p_cmp.add_argument("--out", type=Path, default=None)

    args = parser.parse_args(argv)

    if args.cmd == "capture":
        preset = SUITE_PRESETS[args.suite]
        report = capture_report(
            trout_bin_arg=args.trout_bin,
            trout_rt_arg=args.trout_rt,
            suite_tier=args.suite,
            describe_runs=args.describe_runs or preset["describe_runs"],
            control_runs=args.control_runs or preset["control_runs"],
            warmup=args.warmup if args.warmup is not None else preset["warmup"],
            include_describe=not args.skip_describe,
            include_controls=not args.skip_controls,
            strict_toolchain=args.strict_toolchain,
        )
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(report, indent=2) + "\n")
        print(f"wrote {args.out}")
        return 0

    if args.cmd == "ab":
        preset = SUITE_PRESETS[args.suite]
        d_runs = args.describe_runs or preset["describe_runs"]
        c_runs = args.control_runs or preset["control_runs"]
        warm = args.warmup if args.warmup is not None else preset["warmup"]
        base_rep, cand_rep = run_ab_capture(
            base_trout=args.base_trout,
            base_rt=args.base_rt,
            cand_trout=args.cand_trout,
            cand_rt=args.cand_rt,
            suite_tier=args.suite,
            describe_runs=d_runs,
            control_runs=c_runs,
            warmup=warm,
            base_is_pre_d01=args.base_is_pre_d01,
            strict_toolchain=args.strict_toolchain,
        )
        comp = compare_reports(base_rep, cand_rep, min_samples=min(3, c_runs), reject_stale=args.strict_toolchain)
        args.out_dir.mkdir(parents=True, exist_ok=True)
        (args.out_dir / "base.json").write_text(json.dumps(base_rep, indent=2) + "\n")
        (args.out_dir / "cand.json").write_text(json.dumps(cand_rep, indent=2) + "\n")
        (args.out_dir / "comparison.json").write_text(json.dumps(comp, indent=2) + "\n")
        print_comparison_summary(comp)
        return exit_code_for_comparison(comp, args.strict_gate)

    if args.cmd == "compare":
        base_rep = json.loads(args.base.read_text())
        cand_rep = json.loads(args.cand.read_text())
        comp = compare_reports(base_rep, cand_rep, min_samples=args.min_samples, reject_stale=args.reject_stale)
        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(comp, indent=2) + "\n")
        print_comparison_summary(comp)
        return exit_code_for_comparison(comp, args.strict_gate)

    return 1


if __name__ == "__main__":
    sys.exit(main())
